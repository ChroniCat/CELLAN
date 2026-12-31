//! Pure-Rust BIFF8 incremental container patcher. Opaque streams never enter Office automation.
use super::{
    LoadDiag,
    biff8_reloc::{
        FormulaGlobalsAppender, GlobalsAppend, RelocOptions, SheetRewrite, SstAppender,
        StyleAppender, WorkbookLayout, check_relocatable_cfb,
    },
    biff8_rowblock::{
        CellPatch, CellValuePatch, ColLayoutPatch, HyperlinkPatch, PageSetupPatch, RowLayoutPatch,
        SetupRecordPatch, WorksheetPatch, rewrite_worksheet_patch,
    },
    binary::native::digest,
};
use crate::biff8_structural::StructuralCellEdit;
use crate::model::{BiffRowOp, CellRef, Sheet, Value, Workbook};
use crate::style::CellStyle;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    load_biff_fast_for_stage_filtered(path, stream, has_vba, None)
}

fn load_biff_fast_for_stage_filtered(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
    sheet_mask: Option<&[bool]>,
) -> Result<Option<(Workbook, LoadDiag, bool)>> {
    let res = crate::xls_read::load_biff_fast_stream_filtered(path, stream, has_vba, sheet_mask)?;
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
            0x005b if b.len() < 6 => {
                bail!("FILESHARING 记录截断")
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

fn reject_raw_cfb_encryption<F: Read + Seek>(cf: &mut cfb::CompoundFile<F>) -> Result<()> {
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else if cf.is_stream("/Book") {
        "/Book"
    } else {
        return Ok(());
    };
    let mut stream = cf.open_stream(part)?;
    let mut hdr = [0u8; 4];
    let mut seen_bof = false;
    while stream.read_exact(&mut hdr).is_ok() {
        let id = u16::from_le_bytes([hdr[0], hdr[1]]);
        let len = usize::from(u16::from_le_bytes([hdr[2], hdr[3]]));
        match id {
            0x0809 => {
                ensure!(!seen_bof, "全局子流含嵌套 BOF");
                seen_bof = true;
            }
            0x002f | 0x0086 => bail!("文件含加密或写入保留设置"),
            0x000a => break,
            _ => {}
        }
        stream.seek(SeekFrom::Current(len as i64))?;
    }
    Ok(())
}

/// Fast-path source check reusing already-preflighted container/stream bytes
/// (avoids re-opening the `.xls` container from disk with unbuffered 512B syscalls).
pub(crate) fn check_source_bytes(raw: Option<&[u8]>, stream: &[u8], path: &Path) -> Result<()> {
    if let Some(raw_bytes) = raw {
        if let Ok(mut cf) = cfb::CompoundFile::open(Cursor::new(raw_bytes)) {
            ensure_unsigned(&cf)?;
            ensure!(
                !cf.exists("/\u{6}DataSpaces") && !cf.exists("/EncryptedPackage"),
                "文件含访问控制或加密"
            );
            reject_raw_cfb_encryption(&mut cf)?;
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

struct LazySstAppender<'a> {
    data: &'a [u8],
    layout: &'a WorkbookLayout,
    loaded: Option<Option<SstAppender<'a>>>,
}

impl<'a> LazySstAppender<'a> {
    fn new(data: &'a [u8], layout: &'a WorkbookLayout) -> Self {
        Self {
            data,
            layout,
            loaded: None,
        }
    }

    fn get(&mut self) -> Option<&SstAppender<'a>> {
        self.loaded
            .get_or_insert_with(|| SstAppender::from_stream(self.data, self.layout).ok())
            .as_ref()
    }

    fn get_mut(&mut self) -> Option<&mut SstAppender<'a>> {
        self.loaded
            .get_or_insert_with(|| SstAppender::from_stream(self.data, self.layout).ok())
            .as_mut()
    }

    fn get_loaded(&self) -> Option<&SstAppender<'a>> {
        self.loaded.as_ref().and_then(Option::as_ref)
    }

    fn is_dirty(&self) -> bool {
        self.get_loaded().is_some_and(SstAppender::is_dirty)
    }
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
        && same_biff8_dv(&before.dv, &after.dv)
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
        && same_biff8_cf_sheet(&before.cf, &after.cf)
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

fn normalize_node_for_biff8_equiv(node: &crate::formula::Node) -> crate::formula::Node {
    use crate::formula::Node;
    match node {
        // A grouped root (Add/Sub) deliberately retains the IEEE residue;
        // FinalAdd/FinalSub may round it to zero. Keep that distinction.
        Node::Binary(op, a, b) => {
            Node::Binary(
                *op,
                Box::new(normalize_node_for_biff8_equiv(a)),
                Box::new(normalize_node_for_biff8_equiv(b)),
            )
        }
        Node::Unary(neg, inner) => Node::Unary(*neg, Box::new(normalize_node_for_biff8_equiv(inner))),
        Node::Percent(inner) => Node::Percent(Box::new(normalize_node_for_biff8_equiv(inner))),
        Node::DynRange(a, b) => Node::DynRange(
            Box::new(normalize_node_for_biff8_equiv(a)),
            Box::new(normalize_node_for_biff8_equiv(b)),
        ),
        Node::Intersect(a, b) => Node::Intersect(
            Box::new(normalize_node_for_biff8_equiv(a)),
            Box::new(normalize_node_for_biff8_equiv(b)),
        ),
        Node::Union(items) => Node::Union(items.iter().map(normalize_node_for_biff8_equiv).collect()),
        Node::Func(name, args) => {
            let upper = name.to_ascii_uppercase();
            let bare = upper
                .strip_prefix("_XLFN._XLWS.")
                .or_else(|| upper.strip_prefix("_XLFN."))
                .unwrap_or(&upper);
            Node::Func(
                bare.into(),
                args.iter().map(normalize_node_for_biff8_equiv).collect(),
            )
        }
        Node::Range(a, b) => {
            let mut ra = a.clone();
            let mut rb = b.clone();
            crate::xls_formula::normalize_area(&mut ra, &mut rb);
            ra.sheet = ra.sheet.map(|s| s.to_ascii_lowercase());
            ra.sheet2 = ra.sheet2.map(|s| s.to_ascii_lowercase());
            rb.sheet = rb.sheet.map(|s| s.to_ascii_lowercase());
            rb.sheet2 = rb.sheet2.map(|s| s.to_ascii_lowercase());
            if let (Some(s1), Some(s2)) = (ra.sheet.as_mut(), ra.sheet2.as_mut())
                && *s1 > *s2
            {
                std::mem::swap(s1, s2);
            }
            if let (Some(s1), Some(s2)) = (rb.sheet.as_mut(), rb.sheet2.as_mut())
                && *s1 > *s2
            {
                std::mem::swap(s1, s2);
            }
            if ra.sheet2.is_none()
                && rb.sheet.is_none()
                && let (Some(s1), Some(s2)) = (ra.sheet.as_mut(), rb.sheet2.as_mut())
                && *s1 > *s2
            {
                std::mem::swap(s1, s2);
            }
            Node::Range(ra, rb)
        }
        Node::Ref(r) => {
            let mut rr = r.clone();
            rr.sheet = rr.sheet.map(|s| s.to_ascii_lowercase());
            rr.sheet2 = rr.sheet2.map(|s| s.to_ascii_lowercase());
            if let (Some(s1), Some(s2)) = (rr.sheet.as_mut(), rr.sheet2.as_mut())
                && *s1 > *s2
            {
                std::mem::swap(s1, s2);
            }
            Node::Ref(rr)
        }
        Node::Name(n) => Node::Name(n.to_ascii_lowercase()),
        other => other.clone(),
    }
}

fn nodes_biff8_structural_equiv(expected_mem: &crate::formula::Node, actual_biff8: &crate::formula::Node) -> bool {
    use crate::formula::Node;
    if expected_mem == actual_biff8 {
        return true;
    }
    match (expected_mem, actual_biff8) {
        (Node::Binary(op1, a1, b1), Node::Binary(op2, a2, b2)) => {
            op1 == op2
                && nodes_biff8_structural_equiv(a1, a2)
                && nodes_biff8_structural_equiv(b1, b2)
        }
        (Node::Unary(n1, x1), Node::Unary(n2, x2)) => {
            n1 == n2 && nodes_biff8_structural_equiv(x1, x2)
        }
        (Node::Percent(x1), Node::Percent(x2)) => nodes_biff8_structural_equiv(x1, x2),
        (Node::DynRange(a1, b1), Node::DynRange(a2, b2))
        | (Node::Intersect(a1, b1), Node::Intersect(a2, b2)) => {
            nodes_biff8_structural_equiv(a1, a2) && nodes_biff8_structural_equiv(b1, b2)
        }
        (Node::Union(v1), Node::Union(v2)) => {
            v1.len() == v2.len()
                && v1
                    .iter()
                    .zip(v2)
                    .all(|(x, y)| nodes_biff8_structural_equiv(x, y))
        }
        (Node::Func(f1, a1), Node::Func(f2, a2)) => {
            f1 == f2
                && a1.len() == a2.len()
                && a1
                    .iter()
                    .zip(a2)
                    .all(|(x, y)| nodes_biff8_structural_equiv(x, y))
        }
        (Node::Range(a1, b1), Node::Range(a2, b2)) => {
            let ref_pinned_eq =
                |em: &crate::formula::RefExpr, ab: &crate::formula::RefExpr| -> bool {
                    em.book == ab.book
                        && em.sheet == ab.sheet
                        && em.sheet2 == ab.sheet2
                        && em.row_abs == ab.row_abs
                        && em.col_abs == ab.col_abs
                        && em.row.min(65_535) == ab.row.min(65_535)
                        && em.col.min(255) == ab.col.min(255)
                };
            ref_pinned_eq(a1, a2) && ref_pinned_eq(b1, b2)
        }
        _ => false,
    }
}

/// Symmetric BIFF8 structural formula equivalence: exact match except that bottom/right-pinned
/// BIFF8 range endpoints (`row >= 65535` / `col >= 255`) are compared clamped to `(65535, 255)`.
/// This handles both Save #1 roundtrip (`65536` vs `65535`) and Save #2+ / failover where
/// in-memory `structural.rs` shifted `65535 -> 65535+n` while on-disk BIFF8 clamped at `65535`.
fn formulas_biff8_structural_equiv(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let ta = a.trim().trim_start_matches('=');
    let tb = b.trim().trim_start_matches('=');
    match (crate::formula::parse(ta), crate::formula::parse(tb)) {
        (Ok(na), Ok(nb)) => nodes_biff8_structural_equiv(
            &normalize_node_for_biff8_equiv(&na),
            &normalize_node_for_biff8_equiv(&nb),
        ),
        _ => false,
    }
}

#[inline]
fn same_cell_formula(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(fa), Some(fb)) => formulas_biff8_equiv(fa, fb),
        (None, None) => true,
        _ => false,
    }
}

fn same_biff8_defined_names(
    expected_mem: &[(String, Option<usize>, String)],
    actual_biff8: &[(String, Option<usize>, String)],
) -> bool {
    if expected_mem == actual_biff8 {
        return true;
    }
    expected_mem.len() == actual_biff8.len()
        && expected_mem.iter().zip(actual_biff8).all(|(a, b)| {
            a.0 == b.0 && a.1 == b.1 && formulas_biff8_structural_equiv(&a.2, &b.2)
        })
}

fn formulas_biff8_equiv(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let ta = a.trim().trim_start_matches('=');
    let tb = b.trim().trim_start_matches('=');
    // String literals are case-sensitive. Normalize function and reference names
    // through the AST, never by folding the entire formula text.
    match (crate::formula::parse(ta), crate::formula::parse(tb)) {
        (Ok(na), Ok(nb)) => {
            normalize_node_for_biff8_equiv(&na) == normalize_node_for_biff8_equiv(&nb)
        }
        _ => false,
    }
}

/// A saved formula reads back the same, except that an ordinary record does not say whether its
/// author wrote `@`.
fn formulas_read_back(expected: &str, actual: &str) -> bool {
    let parse = |text: &str| crate::formula::parse(text.trim().trim_start_matches('='));
    formulas_biff8_equiv(expected, actual)
        || matches!((parse(expected), parse(actual)), (Ok(a), Ok(b)) if
            crate::implicit_cells::same_without_implicit(
                &normalize_node_for_biff8_equiv(&a),
                &normalize_node_for_biff8_equiv(&b),
            ))
}

fn same_axis_styles(
    base_wb: &Workbook,
    wb: &Workbook,
    before: &crate::model::AxisStyles,
    after: &crate::model::AxisStyles,
) -> bool {
    if before.len() != after.len() {
        return false;
    }
    if before.is_empty() {
        return true;
    }
    let (a, b) = (before.spans(), after.spans());
    let (mut i, mut j) = (0usize, 0usize);
    let mut ca = a.first().copied();
    let mut cb = b.first().copied();
    while let (Some(sa), Some(sb)) = (ca, cb) {
        if sa.start != sb.start
            || base_wb.styles.get(sa.style_id) != wb.styles.get(sb.style_id)
            || base_wb.styles.quote_of(sa.style_id) != wb.styles.quote_of(sb.style_id)
        {
            return false;
        }
        let ov_end = sa.end.min(sb.end);
        if sa.end > ov_end {
            ca = Some(crate::layout::StyleSpan::new(ov_end + 1, sa.end, sa.style_id));
        } else {
            i += 1;
            ca = a.get(i).copied();
        }
        if sb.end > ov_end {
            cb = Some(crate::layout::StyleSpan::new(ov_end + 1, sb.end, sb.style_id));
        } else {
            j += 1;
            cb = b.get(j).copied();
        }
    }
    ca.is_none() && cb.is_none()
}

/// Semantic BIFF8 `CfSheet` comparison for structural roundtrip verification & Save #2
/// unchanged-metadata checks:
/// 1. Clamps BIFF8 bottom/right-pinned range endpoints (`r2.min(65535)`, `c2.min(255)`) so
///    `structural.rs` shifting `r2=65535 -> 65535+n` matches Excel/BIFF8 pinning at `65535`.
/// 2. Compares each rule's resolved `Dxf` style (rather than raw `dxf` indices or un-GC'd
///    orphaned entries left in `cf.dxfs` when `DeleteRows` wipes a `CfBlock`).
fn cf_kind_biff8_structural_equiv(ka: &crate::cf::CfKind, kb: &crate::cf::CfKind) -> bool {
    if ka == kb {
        return true;
    }
    let mut fa = Vec::new();
    let mut fb = Vec::new();
    ka.visit_formulas(|slot, s| fa.push((slot, s.to_owned())));
    kb.visit_formulas(|slot, s| fb.push((slot, s.to_owned())));
    if fa.len() != fb.len() || fa.is_empty() {
        return false;
    }
    for ((sa, ta), (sb, tb)) in fa.iter().zip(&fb) {
        if sa != sb || !formulas_biff8_structural_equiv(ta, tb) {
            return false;
        }
    }
    let mut ka_stripped = ka.clone();
    let mut kb_stripped = kb.clone();
    ka_stripped.rewrite_formulas(|_| String::new());
    kb_stripped.rewrite_formulas(|_| String::new());
    ka_stripped == kb_stripped
}

fn cf_sheet_drift_detail(a: &crate::cf::CfSheet, b: &crate::cf::CfSheet) -> Option<String> {
    if a == b {
        return None;
    }
    if a.unknown_ext != b.unknown_ext {
        return Some(format!("unknown_ext {}!={}", a.unknown_ext, b.unknown_ext));
    }
    if a.dxf_unsupported != b.dxf_unsupported {
        return Some(format!(
            "dxf_unsupported {}!={}",
            a.dxf_unsupported, b.dxf_unsupported
        ));
    }
    if a.blocks.len() != b.blocks.len() {
        return Some(format!("blocks.len {}!={}", a.blocks.len(), b.blocks.len()));
    }
    const BIFF8_MAX_ROW: u32 = u16::MAX as u32;
    const BIFF8_MAX_COL: u32 = u8::MAX as u32;
    for (bi, (ba, bb)) in a.blocks.iter().zip(&b.blocks).enumerate() {
        if ba.pivot != bb.pivot {
            return Some(format!("block[{bi}].pivot {}!={}", ba.pivot, bb.pivot));
        }
        if ba.ranges.len() != bb.ranges.len() {
            return Some(format!(
                "block[{bi}].ranges.len {}!={}",
                ba.ranges.len(),
                bb.ranges.len()
            ));
        }
        if ba.rules.len() != bb.rules.len() {
            return Some(format!(
                "block[{bi}].rules.len {}!={}",
                ba.rules.len(),
                bb.rules.len()
            ));
        }
        for (ri, (&(ar1, ac1, ar2, ac2), &(br1, bc1, br2, bc2))) in
            ba.ranges.iter().zip(&bb.ranges).enumerate()
        {
            if ar1 != br1
                || ac1 != bc1
                || ar2.min(BIFF8_MAX_ROW) != br2.min(BIFF8_MAX_ROW)
                || ac2.min(BIFF8_MAX_COL) != bc2.min(BIFF8_MAX_COL)
            {
                return Some(format!(
                    "block[{bi}].range[{ri}] {:?}!={:?}",
                    (ar1, ac1, ar2, ac2),
                    (br1, bc1, br2, bc2)
                ));
            }
        }
        for (ri, (ra, rb)) in ba.rules.iter().zip(&bb.rules).enumerate() {
            if ra.stop != rb.stop || ra.priority != rb.priority {
                return Some(format!(
                    "block[{bi}].rule[{ri}] stop/prio ({},{})!=({},{})",
                    ra.stop, ra.priority, rb.stop, rb.priority
                ));
            }
            let dxf_a = ra.kind.dxf_id().and_then(|idx| a.dxfs.get(idx));
            let dxf_b = rb.kind.dxf_id().and_then(|idx| b.dxfs.get(idx));
            if dxf_a != dxf_b {
                return Some(format!(
                    "block[{bi}].rule[{ri}] dxf {dxf_a:?}!={dxf_b:?}"
                ));
            }
            let mut ka = ra.kind.clone();
            let mut kb = rb.kind.clone();
            if let Some(ia) = ka.dxf_id() {
                let map = vec![0usize; ia + 1];
                ka.remap_dxf(&map);
            }
            if let Some(ib) = kb.dxf_id() {
                let map = vec![0usize; ib + 1];
                kb.remap_dxf(&map);
            }
            if !cf_kind_biff8_structural_equiv(&ka, &kb) {
                return Some(format!("block[{bi}].rule[{ri}] kind {ka:?}!={kb:?}"));
            }
        }
    }
    None
}

fn same_biff8_cf_sheet(a: &crate::cf::CfSheet, b: &crate::cf::CfSheet) -> bool {
    cf_sheet_drift_detail(a, b).is_none()
}

fn same_biff8_dv(a: &[crate::dv::DataValidation], b: &[crate::dv::DataValidation]) -> bool {
    if a == b {
        return true;
    }
    if a.len() != b.len() {
        return false;
    }
    const BIFF8_MAX_ROW: u32 = u16::MAX as u32;
    const BIFF8_MAX_COL: u32 = u8::MAX as u32;
    a.iter().zip(b).all(|(da, db)| {
        da.kind == db.kind
            && da.op == db.op
            && da.allow_blank == db.allow_blank
            && da.show_dropdown == db.show_dropdown
            && da.multi_select == db.multi_select
            && da.pill_style == db.pill_style
            && da.option_colors == db.option_colors
            && da.cascade_clear == db.cascade_clear
            && da.error_style == db.error_style
            && da.show_error == db.show_error
            && da.show_prompt == db.show_prompt
            && da.error_title == db.error_title
            && da.error_msg == db.error_msg
            && da.prompt_title == db.prompt_title
            && da.prompt_msg == db.prompt_msg
            && (da.f1 == db.f1 || formulas_biff8_structural_equiv(&da.f1, &db.f1))
            && (da.f2 == db.f2 || formulas_biff8_structural_equiv(&da.f2, &db.f2))
            && da.ranges.len() == db.ranges.len()
            && da.ranges.iter().zip(&db.ranges).all(|(&(ar1, ac1, ar2, ac2), &(br1, bc1, br2, bc2))| {
                ar1 == br1
                    && ac1 == bc1
                    && ar2.min(BIFF8_MAX_ROW) == br2.min(BIFF8_MAX_ROW)
                    && ac2.min(BIFF8_MAX_COL) == bc2.min(BIFF8_MAX_COL)
            })
    })
}

fn biff8_canonical_filter(sheet: &Sheet) -> Option<crate::sort_filter::Filter> {
    let f = sheet.filter.as_ref()?;
    if !crate::xls_autofilter::can_write_sheet(sheet) {
        return None;
    }
    let mut stream = Vec::with_capacity(128);
    // Minimal BOF (0x0809, 16B) + encoded AutoFilter records + EOF (0x000A, 0B)
    stream.extend_from_slice(&0x0809u16.to_le_bytes());
    stream.extend_from_slice(&16u16.to_le_bytes());
    stream.extend_from_slice(&[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    crate::xls_autofilter::encode_sheet_autofilter(sheet, &mut |tag, body| {
        stream.extend_from_slice(&tag.to_le_bytes());
        stream.extend_from_slice(&(body.len() as u16).to_le_bytes());
        stream.extend_from_slice(body);
    });
    stream.extend_from_slice(&0x000Au16.to_le_bytes());
    stream.extend_from_slice(&0u16.to_le_bytes());
    let (decoded, all_modeled) =
        crate::xls_autofilter::decode_sheet_autofilter(&stream, Some(f.range));
    all_modeled.then_some(decoded).flatten()
}

/// Compare worksheet AutoFilters modulo canonical BIFF8 wire normalization
/// (e.g. custom `Eq("foo")` <-> checkbox `allows={"foo"}`, `Ge(lo) AND Le(hi)` <-> `Between(lo, hi)`,
/// `10.0` <-> `10`).
fn same_biff8_filter(a: &Sheet, b: &Sheet) -> bool {
    if a.filter == b.filter {
        return true;
    }
    match (&a.filter, &b.filter) {
        (Some(fa), Some(fb)) if fa.range == fb.range => {
            matches!(
                (biff8_canonical_filter(a), biff8_canonical_filter(b)),
                (Some(ca), Some(cb)) if ca == cb
            )
        }
        _ => false,
    }
}

/// Typing over a cell that had mixed fonts drops its runs. That is an ordinary content edit;
/// adding or changing runs is not, because the in-place writer cannot encode them.
pub(super) fn only_drops_rich_text(before: &RichText, after: &RichText) -> bool {
    before == after || after.iter().all(|(pos, runs)| before.get(pos) == Some(runs))
}

type RichText = crate::model::CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>;

pub(crate) fn same_biff8_unchanged_metadata(
    before: &Sheet,
    after: &Sheet,
) -> bool {
    let unmodeled_dirty_clean = (!after.scenarios_dirty || before.scenarios_dirty)
        && (!after.tab_color_dirty || before.tab_color_dirty)
        && (!after.protect_dirty || before.protect_dirty);
    before.name == after.name
        && unmodeled_dirty_clean
        && before.threads == after.threads
        && before.tab_color == after.tab_color
        && crate::xls_array::same_multi_cell_arrays(before, after)
        && crate::xls_layout::valid_outline(after)
        && before.sparklines == after.sparklines
        && before.textboxes == after.textboxes
        && before.display_shapes == after.display_shapes
        && before.foreign_anchors == after.foreign_anchors
        && only_drops_rich_text(&before.rich, &after.rich)
        && before.protection == after.protection
        && before.protected_ranges == after.protected_ranges
        && before.tables == after.tables
        && same_biff8_dv(&before.dv, &after.dv)
        && before.rows.default_size() == after.rows.default_size()
        && before.cols.default_size() == after.cols.default_size()
        && before.charts.as_slice() == after.charts.as_slice()
        && before.pictures == after.pictures
        && same_biff8_cf_sheet(&before.cf, &after.cf)
        && before.scenarios == after.scenarios
        && before.scenario_settings == after.scenario_settings
        && *before.ignored_errors == *after.ignored_errors
        && before.deleted_charts == after.deleted_charts
        && before.audit_sheet_idx == after.audit_sheet_idx
        && !crate::xls_array::has_dynamic_spill(after)
}

#[derive(Clone, Debug)]
enum CellDiffValue {
    Keep,
    Constant(Value),
    Formula { formula: String, cached: Value },
}

#[derive(Clone, Debug)]
struct CellIncrementalDiff {
    value: CellDiffValue,
    new_style: Option<u16>,
}

#[derive(Clone, Debug, Default)]
struct SheetIncrementalDiff {
    added_sheet: bool,
    fixed_view_meta_changed: bool,
    cells: HashMap<Pos, CellIncrementalDiff>,
    rows: HashMap<u32, RowLayoutPatch>,
    cols: HashMap<u32, ColLayoutPatch>,
    axis_styles: axis_styles::AxisStyleDiff,
    merges: Option<Vec<(u32, u32, u32, u32)>>,
    freeze: Option<Option<(u32, u32)>>,
    zoom_scale: Option<u16>,
    page: Option<PageSetupPatch>,
    note_texts: HashMap<Pos, String>,
    /// Worksheet AutoFilter records (`FILTERMODE`/`AUTOFILTERINFO`/`AUTOFILTER`):
    /// `Some(None)` removes AutoFilter, `Some(Some(recs))` replaces/inserts encoded records.
    autofilter: Option<Option<Vec<(u16, Vec<u8>)>>>,
    /// Globals `_FilterDatabase` (`NAME 0x0018`, `code = 0x0D`) update when AutoFilter range
    /// was added, resized, or removed (`Some(None)` removes, `Some(Some(range))` sets).
    filter_db_range: Option<Option<(u32, u32, u32, u32)>>,
    /// Cell-granular `HLINK (0x01B8)` + `HLINKTOOLTIP (0x0800)` patch.
    hyperlinks: Option<HyperlinkPatch>,
    has_formula_edits: bool,
    has_value_or_formula_edits: bool,
}

impl SheetIncrementalDiff {
    fn is_empty(&self) -> bool {
        !self.fixed_view_meta_changed
            && self.cells.is_empty()
            && self.rows.is_empty()
            && self.cols.is_empty()
            && self.axis_styles.is_empty()
            && self.merges.is_none()
            && self.freeze.is_none()
            && self.zoom_scale.is_none()
            && self.page.as_ref().is_none_or(PageSetupPatch::is_empty)
            && self.note_texts.is_empty()
            && self.autofilter.is_none()
            && self.filter_db_range.is_none()
            && self.hyperlinks.as_ref().is_none_or(HyperlinkPatch::is_empty)
    }

    fn is_pure_constant(&self) -> bool {
        self.rows.is_empty()
            && self.cols.is_empty()
            && self.axis_styles.is_empty()
            && self.merges.is_none()
            && self.freeze.is_none()
            && self.zoom_scale.is_none()
            && self.page.as_ref().is_none_or(PageSetupPatch::is_empty)
            && self.note_texts.is_empty()
            && self.autofilter.is_none()
            && self.filter_db_range.is_none()
            && self.hyperlinks.as_ref().is_none_or(HyperlinkPatch::is_empty)
            && !self.has_formula_edits
            && self.cells.values().all(|cd| {
                cd.new_style.is_none() && matches!(cd.value, CellDiffValue::Constant(_))
            })
    }

    fn as_const_map(&self) -> HashMap<Pos, Value> {
        let mut out = HashMap::with_capacity(self.cells.len());
        for (&pos, cd) in &self.cells {
            if let CellDiffValue::Constant(v) = &cd.value {
                out.insert(pos, v.clone());
            }
        }
        out
    }
}

/// Precomputed O(1) style-equivalence table between two `StyleTable`s.
/// Avoids O(N_cells) deep `CellStyle::eq` comparisons across 400k+ styled cells.
struct StyleEquiv {
    base_canon: Vec<u32>,
    wb_canon: Vec<u32>,
    identity_same: bool,
}

impl StyleEquiv {
    fn new(base: &crate::style::StyleTable, wb: &crate::style::StyleTable) -> Self {
        use std::hash::{Hash, Hasher};
        let quick_hash = |st: &CellStyle, quote: bool| -> u64 {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            st.bold.hash(&mut h);
            st.italic.hash(&mut h);
            st.color.hash(&mut h);
            st.fill.hash(&mut h);
            st.format.hash(&mut h);
            st.font.hash(&mut h);
            let sz = if st.size == 0.0 { 0.0f32 } else { st.size };
            sz.to_bits().hash(&mut h);
            st.halign.hash(&mut h);
            st.valign.hash(&mut h);
            st.wrap.hash(&mut h);
            quote.hash(&mut h);
            h.finish()
        };
        let mut buckets: HashMap<u64, Vec<u32>> = HashMap::with_capacity(base.len().max(wb.len()));
        let mut unique: Vec<(&CellStyle, bool)> = Vec::with_capacity(base.len().max(wb.len()));
        fn intern_ref<'a>(
            buckets: &mut HashMap<u64, Vec<u32>>,
            unique: &mut Vec<(&'a CellStyle, bool)>,
            quick_hash: &impl Fn(&CellStyle, bool) -> u64,
            st: &'a CellStyle,
            quote: bool,
        ) -> u32 {
            let h = quick_hash(st, quote);
            let list = buckets.entry(h).or_default();
            for &id in list.iter() {
                if unique[id as usize] == (st, quote) {
                    return id;
                }
            }
            let id = unique.len() as u32;
            unique.push((st, quote));
            list.push(id);
            id
        }
        let mut base_canon = Vec::with_capacity(base.len());
        for i in 0..base.len() {
            let sid = i as u16;
            base_canon.push(intern_ref(
                &mut buckets,
                &mut unique,
                &quick_hash,
                base.get(sid),
                base.quote_of(sid),
            ));
        }
        let mut wb_canon = Vec::with_capacity(wb.len());
        for i in 0..wb.len() {
            let sid = i as u16;
            wb_canon.push(intern_ref(
                &mut buckets,
                &mut unique,
                &quick_hash,
                wb.get(sid),
                wb.quote_of(sid),
            ));
        }
        let shared = base_canon.len().min(wb_canon.len());
        let identity_same = (0..shared).all(|i| base_canon[i] == wb_canon[i]);
        Self {
            base_canon,
            wb_canon,
            identity_same,
        }
    }

    #[inline]
    fn same(&self, base_sid: u16, wb_sid: u16) -> bool {
        let b = self
            .base_canon
            .get(usize::from(base_sid))
            .copied()
            .unwrap_or_else(|| self.base_canon.first().copied().unwrap_or(0));
        let a = self
            .wb_canon
            .get(usize::from(wb_sid))
            .copied()
            .unwrap_or_else(|| self.wb_canon.first().copied().unwrap_or(0));
        b == a
    }
}

fn diff_sheet_incremental(
    base_wb: &Workbook,
    wb: &Workbook,
    before: &Sheet,
    after: &Sheet,
    default_row_px: Option<f32>,
) -> Result<SheetIncrementalDiff> {
    let equiv = StyleEquiv::new(&base_wb.styles, &wb.styles);
    diff_sheet_incremental_with_equiv(base_wb, wb, before, after, default_row_px, &equiv)
}

fn canonical_breaks(breaks: &[u32]) -> Vec<u32> {
    let mut out = breaks.to_vec();
    out.sort_unstable();
    out.dedup();
    out
}

fn same_biff8_page_setup(a: &crate::page::PageSetup, b: &crate::page::PageSetup) -> bool {
    if a == b {
        return true;
    }
    a.landscape == b.landscape
        && a.paper == b.paper
        && a.scale == b.scale
        && a.fit_to_page == b.fit_to_page
        && a.fit_width == b.fit_width
        && a.fit_height == b.fit_height
        && a.margins == b.margins
        && a.gridlines == b.gridlines
        && a.headings == b.headings
        && a.center_h == b.center_h
        && a.center_v == b.center_v
        && a.header == b.header
        && a.footer == b.footer
        && a.different_first_page == b.different_first_page
        && a.first_header == b.first_header
        && a.first_footer == b.first_footer
        && a.different_odd_even == b.different_odd_even
        && a.even_header == b.even_header
        && a.even_footer == b.even_footer
        && a.print_area == b.print_area
        && a.title_rows == b.title_rows
        && a.title_cols == b.title_cols
        && canonical_breaks(&a.col_breaks) == canonical_breaks(&b.col_breaks)
        && canonical_breaks(&a.row_breaks) == canonical_breaks(&b.row_breaks)
        && a.page_order_over_then_down == b.page_order_over_then_down
        && a.first_page_number == b.first_page_number
        && a.black_and_white == b.black_and_white
        && a.draft == b.draft
        && a.print_comments == b.print_comments
        && a.print_errors == b.print_errors
        && a.watermark == b.watermark
}

fn diff_biff8_page_setup(
    before: &crate::page::PageSetup,
    after: &crate::page::PageSetup,
    outline_summary_below: bool,
    outline_summary_right: bool,
) -> Result<Option<PageSetupPatch>> {
    if same_biff8_page_setup(before, after) {
        return Ok(None);
    }

    // Fail closed on features that cannot be safely patched in BIFF8 worksheet substreams.
    ensure!(
        before.watermark == after.watermark,
        "原包写回暂不支持在旧版 .xls 中保存打印水印，请另存为 .xlsx"
    );
    ensure!(
        before.different_first_page == after.different_first_page
            && before.first_header == after.first_header
            && before.first_footer == after.first_footer
            && before.different_odd_even == after.different_odd_even
            && before.even_header == after.even_header
            && before.even_footer == after.even_footer,
        "原包写回暂不支持在旧版 .xls 中保存首页不同或奇偶页不同的页眉/页脚，请另存为 .xlsx"
    );
    ensure!(
        before.print_area == after.print_area
            && before.title_rows == after.title_rows
            && before.title_cols == after.title_cols,
        "原包写回暂不支持修改旧版 .xls 的打印区域或重复打印标题，请另存为 .xlsx"
    );

    let mut patch = PageSetupPatch {
        outline_summary_below,
        outline_summary_right,
        ..Default::default()
    };

    if before.headings != after.headings {
        patch.headings = Some(after.headings);
    }
    if before.gridlines != after.gridlines {
        patch.gridlines = Some(after.gridlines);
    }
    if before.fit_to_page != after.fit_to_page {
        patch.fit_to_page = Some(after.fit_to_page);
    }

    let before_rb = canonical_breaks(&before.row_breaks);
    let after_rb = canonical_breaks(&after.row_breaks);
    if before_rb != after_rb {
        ensure!(
            after_rb.iter().all(|&r| (1..=u32::from(u16::MAX)).contains(&r)),
            "水平分页符超出 BIFF8 有效行范围 2..=65536"
        );
        patch.row_breaks = Some(after_rb);
    }

    let before_cb = canonical_breaks(&before.col_breaks);
    let after_cb = canonical_breaks(&after.col_breaks);
    if before_cb != after_cb {
        ensure!(
            after_cb.iter().all(|&c| (1..=u32::from(u8::MAX)).contains(&c)),
            "垂直分页符超出 BIFF8 有效列范围 B..=IV"
        );
        patch.col_breaks = Some(after_cb);
    }

    if before.header != after.header {
        crate::xls_layout::check_print_text("页眉", &after.header)?;
        patch.header = Some(after.header.clone());
    }
    if before.footer != after.footer {
        crate::xls_layout::check_print_text("页脚", &after.footer)?;
        patch.footer = Some(after.footer.clone());
    }

    if before.center_h != after.center_h {
        patch.center_h = Some(after.center_h);
    }
    if before.center_v != after.center_v {
        patch.center_v = Some(after.center_v);
    }

    for i in 0..4 {
        if before.margins[i] != after.margins[i] {
            let m = after.margins[i];
            ensure!(
                m.is_finite() && (0.0..=50.0).contains(&f64::from(m)),
                "页边距值 {m} 超出 BIFF8 有效范围 0..=50 英寸"
            );
            patch.margins[i] = Some(m);
        }
    }

    let hdr_margin_changed = before.margins[4] != after.margins[4];
    let ftr_margin_changed = before.margins[5] != after.margins[5];
    let pls_sensitive_changed = before.paper != after.paper
        || before.landscape != after.landscape
        || before.scale != after.scale;
    let setup_changed = pls_sensitive_changed
        || before.fit_width != after.fit_width
        || before.fit_height != after.fit_height
        || before.page_order_over_then_down != after.page_order_over_then_down
        || before.first_page_number != after.first_page_number
        || before.black_and_white != after.black_and_white
        || before.draft != after.draft
        || before.print_comments != after.print_comments
        || before.print_errors != after.print_errors
        || hdr_margin_changed
        || ftr_margin_changed;

    if setup_changed {
        ensure!(after.paper > 0, "纸张编号 {} 无效，无法写回 BIFF8", after.paper);
        ensure!(
            (10..=400).contains(&after.scale),
            "打印缩放比例 {}% 超出 BIFF8 有效范围 10..=400",
            after.scale
        );
        ensure!(
            after.print_comments <= 2,
            "批注打印选项 {} 超出 BIFF8 有效范围",
            after.print_comments
        );
        ensure!(
            after.print_errors <= 3,
            "错误值打印选项 {} 超出 BIFF8 有效范围",
            after.print_errors
        );
        crate::xls_layout::check_first_page_number(after.first_page_number)?;
        for m in [after.margins[4], after.margins[5]] {
            ensure!(
                m.is_finite() && (0.0..=50.0).contains(&f64::from(m)),
                "页眉/页脚边距值 {m} 超出 BIFF8 有效范围 0..=50 英寸"
            );
        }
        patch.setup = Some(SetupRecordPatch {
            paper: after.paper,
            scale: after.scale,
            landscape: after.landscape,
            fit_width: after.fit_width,
            fit_height: after.fit_height,
            page_order_over_then_down: after.page_order_over_then_down,
            first_page_number: after.first_page_number,
            black_and_white: after.black_and_white,
            draft: after.draft,
            print_comments: after.print_comments,
            print_errors: after.print_errors,
            header_margin: hdr_margin_changed.then_some(after.margins[4]),
            fallback_header_margin: after.margins[4],
            footer_margin: ftr_margin_changed.then_some(after.margins[5]),
            fallback_footer_margin: after.margins[5],
            drop_pls: pls_sensitive_changed,
        });
    }

    Ok((!patch.is_empty()).then_some(patch))
}

fn diff_sheet_incremental_with_equiv(
    base_wb: &Workbook,
    wb: &Workbook,
    before: &Sheet,
    after: &Sheet,
    default_row_px: Option<f32>,
    style_equiv: &StyleEquiv,
) -> Result<SheetIncrementalDiff> {
    if !same_biff8_unchanged_metadata(before, after) {
        let reason = meta::describe_biff8_sheet_metadata_drift(before, after)
            .unwrap_or("未建模元数据");
        bail!(
            "原包写回只接受常量、公式、样式、行列版式、合并区、冻结/缩放、显隐设置、页面设置、自动筛选、超链接与原批注文本更改，工作表「{}」修改了{}，无法原位写回旧版 .xls，请点击「另存为」保存为 .xlsx",
            after.name,
            reason
        );
    }

    let mut diff = SheetIncrementalDiff {
        fixed_view_meta_changed: meta::has_fixed_view_visibility_changes(before, after),
        ..Default::default()
    };

    // 0a. AutoFilter edits (`_FilterDatabase` + `FILTERMODE`/`AUTOFILTERINFO`/`AUTOFILTER`).
    if !same_biff8_filter(before, after) {
        match &after.filter {
            None => {
                diff.autofilter = Some(None);
                diff.filter_db_range = Some(None);
            }
            Some(af) => {
                ensure!(
                    crate::xls_autofilter::can_write_sheet(after),
                    "原包写回不支持工作表「{}」当前的自动筛选状态或筛选条件（如按颜色筛选、高于平均值等动态筛选、勾选超过 10000 项，或超出 65536 行 / 256 列范围），请点击「另存为」保存为 .xlsx",
                    after.name
                );
                let mut recs: Vec<(u16, Vec<u8>)> = Vec::new();
                crate::xls_autofilter::encode_sheet_autofilter(after, &mut |tag, body| {
                    recs.push((tag, body.to_vec()));
                });
                diff.autofilter = Some(Some(recs));
                if before.filter.as_ref().map(|f| f.range) != Some(af.range) {
                    diff.filter_db_range = Some(Some(af.range));
                }
            }
        }
    }

    // 0b. Cell-granular Hyperlink edits (`HLINK 0x01B8` + `HLINKTOOLTIP 0x0800`), preserving
    //     untouched complex BIFF8 links (FileMoniker / UNC / displayName / etc.) verbatim.
    if before.hyperlinks != after.hyperlinks {
        let mut hpatch = HyperlinkPatch::default();
        for &(r, c) in before.hyperlinks.keys() {
            if !after.hyperlinks.contains_key(&(r, c)) {
                hpatch.removed.insert((r, c));
            }
        }
        for (&(r, c), after_link) in after.hyperlinks.iter() {
            if before.hyperlinks.get(&(r, c)) != Some(after_link) {
                let encoded = crate::xls_hyperlink::encode_biff8_pair(r, c, after_link).with_context(|| {
                    format!(
                        "工作表「{}」单元格 {} 修改了旧版 .xls 原包写回不支持的单元格超链接（仅支持 http/https/mailto/ftp 链接与工作簿内跳转及 IV65536 以内坐标），请点击「另存为」保存为 .xlsx",
                        after.name,
                        crate::cell_name(r, c),
                    )
                })?;
                hpatch.upserts.insert((r, c), encoded);
            }
        }
        if !hpatch.is_empty() {
            diff.hyperlinks = Some(hpatch);
        }
    }

    // 0. Worksheet-level PageSetup edits (SETUP / MARGINS / WSBOOL / HCENTER / VCENTER / HEADER / FOOTER / BREAKS / PRINTHEADERS / PRINTGRIDLINES).
    diff.page = diff_biff8_page_setup(
        &before.page,
        &after.page,
        after.outline_summary_below,
        after.outline_summary_right,
    )?;
    if before.outline_summary_below != after.outline_summary_below
        || before.outline_summary_right != after.outline_summary_right
    {
        let page = diff.page.get_or_insert_with(Default::default);
        page.fit_to_page = Some(after.page.fit_to_page);
        page.update_outline_summary = true;
        page.outline_summary_below = after.outline_summary_below;
        page.outline_summary_right = after.outline_summary_right;
    }

    // 1. Existing Note text edits only (fail closed on add / delete / move / author change).
    if before.notes != after.notes {
        ensure!(
            before.notes.len() == after.notes.len(),
            "原包写回仅支持修改已有批注文本，暂不支持在含绘图对象的 .xls 工作表上新增或删除批注，请另存为 .xlsx"
        );
        for (key, after_note) in after.notes.iter() {
            let before_note = before.notes.get(key).context(
                "原包写回仅支持修改已有批注文本，暂不支持新增或移动批注，请另存为 .xlsx",
            )?;
            ensure!(
                before_note.r == after_note.r
                    && before_note.c == after_note.c
                    && before_note.author == after_note.author,
                "原包写回仅支持修改已有批注文本，暂不支持修改批注作者或坐标，请另存为 .xlsx"
            );
            if before_note.text != after_note.text {
                ensure!(
                    key.row <= u32::from(u16::MAX) && key.col <= u32::from(u8::MAX),
                    "批注坐标超出 BIFF8 范围"
                );
                diff.note_texts
                    .insert((key.row, key.col), after_note.text.clone());
            }
        }
    }

    // 2. Merges.
    if before.merges.as_slice() != after.merges.as_slice() {
        for &(r1, c1, r2, c2) in &after.merges {
            ensure!(
                r1 <= r2 && r2 <= u32::from(u16::MAX) && c1 <= c2 && c2 <= u32::from(u8::MAX),
                "合并单元格 ({}, {})..({}, {}) 超出 BIFF8 65536 行 / 256 列上限",
                r1 + 1,
                c1 + 1,
                r2 + 1,
                c2 + 1
            );
        }
        diff.merges = Some(after.merges.to_vec());
    }

    // 3. Freeze panes & zoom.
    let before_freeze = before.freeze.filter(|&(r, c)| r != 0 || c != 0);
    let after_freeze = after.freeze.filter(|&(r, c)| r != 0 || c != 0);
    if before_freeze != after_freeze {
        if let Some((r, c)) = after_freeze {
            ensure!(
                r <= u32::from(u16::MAX) && c <= u32::from(u8::MAX),
                "冻结窗格 ({}, {}) 超出 BIFF8 上限",
                r + 1,
                c + 1
            );
        }
        diff.freeze = Some(after_freeze);
    }
    if before.zoom_scale != after.zoom_scale {
        ensure!(
            (10..=400).contains(&after.zoom_scale),
            "工作表缩放比例 {}% 超出 BIFF8 有效范围 10..=400",
            after.zoom_scale
        );
        diff.zoom_scale = Some(after.zoom_scale);
    }

    // Level-only edits must materialize ROW/COLINFO even on empty, default-size axes.
    if before.row_levels != after.row_levels {
        for &row in before.row_levels.keys().chain(after.row_levels.keys()) {
            if before.row_levels.get(&row) != after.row_levels.get(&row) {
                diff.rows.entry(row).or_default().outline_level =
                    Some(after.row_levels.get(&row).copied().unwrap_or(0));
            }
        }
    }
    if before.col_levels != after.col_levels {
        for &col in before.col_levels.keys().chain(after.col_levels.keys()) {
            if before.col_levels.get(&col) != after.col_levels.get(&col) {
                diff.cols.entry(col).or_default().outline_level =
                    Some(after.col_levels.get(&col).copied().unwrap_or(0));
            }
        }
    }

    // 4. Row heights & hidden rows.
    if !same_biff8_row_heights(before, after, default_row_px) {
        let b_map: BTreeMap<u32, f32> = before.rows.entries().map(|(&r, &h)| (r, h)).collect();
        let a_map: BTreeMap<u32, f32> = after.rows.entries().map(|(&r, &h)| (r, h)).collect();
        for (&r, &h) in &a_map {
            ensure!(r <= u32::from(u16::MAX), "自定义行高行号 {} 超出 BIFF8 65536 行上限", r + 1);
            let b_h = b_map.get(&r).copied();
            let a_auto = after.auto_row_heights.contains(&r);
            let b_auto = before.auto_row_heights.contains(&r);
            if b_h != Some(h) || b_auto != a_auto {
                let rp = diff.rows.entry(r).or_default();
                rp.height_px = Some(Some(h));
                rp.auto_height = Some(a_auto);
            }
        }
        for (&r, &h) in &b_map {
            if !a_map.contains_key(&r)
                && default_row_px.is_none_or(|def_px| (h - def_px).abs() >= 0.01)
            {
                ensure!(r <= u32::from(u16::MAX), "行号 {} 超出 BIFF8 65536 行上限", r + 1);
                let rp = diff.rows.entry(r).or_default();
                rp.height_px = Some(None);
                rp.auto_height = Some(false);
            }
        }
    }
    let bh_rows = effective_hidden_rows(before);
    let ah_rows = effective_hidden_rows(after);
    if bh_rows.intervals() != ah_rows.intervals() {
        for &(lo, hi) in ah_rows.intervals() {
            ensure!(
                hi <= u32::from(u16::MAX),
                "隐藏行号 {} 超出 BIFF8 65536 行上限",
                hi + 1
            );
            for r in lo..=hi {
                if !bh_rows.contains(&r) {
                    diff.rows.entry(r).or_default().hidden = Some(true);
                }
            }
        }
        for &(lo, hi) in bh_rows.intervals() {
            for r in lo..=hi {
                if !ah_rows.contains(&r) {
                    ensure!(r <= u32::from(u16::MAX), "行号 {} 超出 BIFF8 65536 行上限", r + 1);
                    diff.rows.entry(r).or_default().hidden = Some(false);
                }
            }
        }
    }

    // 5. Column widths & hidden columns.
    let b_cols: BTreeMap<u32, f32> = before.cols.entries().map(|(&c, &w)| (c, w)).collect();
    let a_cols: BTreeMap<u32, f32> = after.cols.entries().map(|(&c, &w)| (c, w)).collect();
    if b_cols != a_cols {
        for (&c, &w) in &a_cols {
            ensure!(c <= u32::from(u8::MAX), "自定义列宽列号 {} 超出 BIFF8 256 列上限", c + 1);
            if b_cols.get(&c).copied() != Some(w) {
                diff.cols.entry(c).or_default().width_px = Some(Some(w));
            }
        }
        for &c in b_cols.keys() {
            if !a_cols.contains_key(&c) {
                ensure!(c <= u32::from(u8::MAX), "列号 {} 超出 BIFF8 256 列上限", c + 1);
                diff.cols.entry(c).or_default().width_px = Some(None);
            }
        }
    }
    if before.hidden_cols.intervals() != after.hidden_cols.intervals() {
        for &(lo, hi) in after.hidden_cols.intervals() {
            ensure!(
                hi <= u32::from(u8::MAX),
                "隐藏列号 {} 超出 BIFF8 256 列上限",
                hi + 1
            );
            for c in lo..=hi {
                if !before.hidden_cols.contains(&c) {
                    diff.cols.entry(c).or_default().hidden = Some(true);
                }
            }
        }
        for &(lo, hi) in before.hidden_cols.intervals() {
            for c in lo..=hi {
                if !after.hidden_cols.contains(&c) {
                    ensure!(c <= u32::from(u8::MAX), "列号 {} 超出 BIFF8 256 列上限", c + 1);
                    diff.cols.entry(c).or_default().hidden = Some(false);
                }
            }
        }
    }

    diff.axis_styles = axis_styles::diff(base_wb, wb, before, after)?;

    // 6. Cell value / formula diffs (page/slab-level scan + single-pass skip when no deletions).
    let mut cell_val_diffs: HashMap<Pos, CellDiffValue> = HashMap::new();
    let mut matched_in_before = 0usize;
    let before_cells = before.cells();
    let after_cells = after.cells();
    for (pi, after_page) in after_cells.iter_pages() {
        let base_row = pi * crate::store::PAGE_ROWS;
        let before_page = before_cells.page(pi);
        for (col, after_slab) in after_page.cols.iter_entries() {
            let before_slab = before_page.and_then(|p| p.cols.get(col));
            if let Some(bs) = before_slab {
                if std::sync::Arc::ptr_eq(after_slab, bs) {
                    matched_in_before += after_slab.occupied_count();
                    continue;
                }
                if let (
                    crate::store::ColSlab::Numbers(an),
                    crate::store::ColSlab::Numbers(bn),
                ) = (after_slab.as_ref(), bs.as_ref())
                    && an.eq_bits(bn)
                {
                    matched_in_before += an.occupied_count();
                    continue;
                }
            }
            let mask = after_slab.row_mask();
            for (w, mut bits) in mask.into_iter().enumerate() {
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    let ro = (w as u32) * 64 + tz;
                    bits &= bits - 1;
                    let Some(c) = after_slab.get_view(ro) else {
                        continue;
                    };
                    let row = base_row + ro;
                    let coord = (row, col);
                    match before_slab.and_then(|bs| bs.get_view(ro)) {
                        Some(old) => {
                            matched_in_before += 1;
                            let fa = c.formula();
                            let fb = old.formula();
                            if !same_cell_formula(fa, fb) {
                                if let Some(formula) = fa {
                                    diff.has_formula_edits = true;
                                    diff.has_value_or_formula_edits = true;
                                    cell_val_diffs.insert(
                                        coord,
                                        CellDiffValue::Formula {
                                            formula: formula.to_owned(),
                                            cached: c.value().into_owned(),
                                        },
                                    );
                                } else {
                                    diff.has_formula_edits = true;
                                    diff.has_value_or_formula_edits = true;
                                    cell_val_diffs.insert(
                                        coord,
                                        CellDiffValue::Constant(c.value().into_owned()),
                                    );
                                }
                            } else if fa.is_none() && !c.same_stored_value(&old) {
                                diff.has_value_or_formula_edits = true;
                                cell_val_diffs.insert(
                                    coord,
                                    CellDiffValue::Constant(c.value().into_owned()),
                                );
                            }
                        }
                        None => {
                            if let Some(formula) = c.formula() {
                                diff.has_formula_edits = true;
                                diff.has_value_or_formula_edits = true;
                                cell_val_diffs.insert(
                                    coord,
                                    CellDiffValue::Formula {
                                        formula: formula.to_owned(),
                                        cached: c.value().into_owned(),
                                    },
                                );
                            } else {
                                let cv = c.value();
                                if !matches!(cv.as_ref(), Value::Empty) {
                                    diff.has_value_or_formula_edits = true;
                                    cell_val_diffs
                                        .insert(coord, CellDiffValue::Constant(cv.into_owned()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if matched_in_before < before.len() {
        for (pi, before_page) in before_cells.iter_pages() {
            let base_row = pi * crate::store::PAGE_ROWS;
            let after_page = after_cells.page(pi);
            for (col, before_slab) in before_page.cols.iter_entries() {
                let after_slab = after_page.and_then(|p| p.cols.get(col));
                if let Some(aslab) = after_slab
                    && std::sync::Arc::ptr_eq(before_slab, aslab)
                {
                    continue;
                }
                let mask = before_slab.row_mask();
                for (w, mut bits) in mask.into_iter().enumerate() {
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        let ro = (w as u32) * 64 + tz;
                        bits &= bits - 1;
                        if after_slab.and_then(|s| s.get_view(ro)).is_none()
                            && let Some(old) = before_slab.get_view(ro)
                        {
                            let coord = (base_row + ro, col);
                            if old.formula().is_some() {
                                diff.has_formula_edits = true;
                                diff.has_value_or_formula_edits = true;
                                cell_val_diffs.insert(coord, CellDiffValue::Constant(Value::Empty));
                            } else if !matches!(old.value().as_ref(), Value::Empty) {
                                diff.has_value_or_formula_edits = true;
                                cell_val_diffs.insert(coord, CellDiffValue::Constant(Value::Empty));
                            }
                        }
                    }
                }
            }
        }
    }

    if !after.arrays.is_empty() {
        cell_val_diffs.retain(|&at, _| !crate::xls_array::is_array_result(after, at));
    }

    // 6a. The same formula text may gain OR lose one-cell CSE.
    for at in single_array_changes(before, after) {
        if !cell_val_diffs.contains_key(&at)
            && let Some(formula) = after.formula_of(at.0, at.1)
        {
            diff.has_formula_edits = true;
            diff.has_value_or_formula_edits = true;
            let formula = formula.to_owned();
            let cached = after.value(at.0, at.1);
            cell_val_diffs.insert(at, CellDiffValue::Formula { formula, cached });
        }
    }

    // 6b. Retyping the same text over a rich cell only drops its runs. The value matches the old
    //     one, so write it explicitly or the saved file would keep the old formatting.
    if before.rich != after.rich {
        for &(r, c) in before.rich.keys() {
            if !after.rich.contains_key(&(r, c))
                && !cell_val_diffs.contains_key(&(r, c))
                && let text @ Value::Text(_) = after.value(r, c)
            {
                diff.has_value_or_formula_edits = true;
                cell_val_diffs.insert((r, c), CellDiffValue::Constant(text));
            }
        }
    }

    // 7. Cell style diffs (O(1) StyleEquiv lookup, storing only u16 style IDs without cloning CellStyle).
    let mut cell_style_diffs: HashMap<Pos, u16> = HashMap::new();
    let skip_identical_cell_styles = style_equiv.identity_same
        && base_wb.styles.len() == wb.styles.len()
        && before.styles == after.styles
        && before.row_styles == after.row_styles
        && before.col_styles == after.col_styles;
    if !skip_identical_cell_styles {
        let has_after_axis = !after.row_styles.is_empty() || !after.col_styles.is_empty();
        let has_before_axis = !before.row_styles.is_empty() || !before.col_styles.is_empty();
        for (pos, &sid_b) in before.styles.iter() {
            let sid_a = match after.styles.get(&pos) {
                Some(&id) => id,
                None if !has_after_axis => 0,
                None => after.style_of(pos.row, pos.col),
            };
            if !style_equiv.same(sid_b, sid_a) {
                cell_style_diffs.insert((pos.row, pos.col), sid_a);
            }
        }
        for (pos, &sid_a) in after.styles.iter() {
            if before.styles.get(&pos).is_none() {
                let sid_b = if !has_before_axis {
                    0
                } else {
                    before.style_of(pos.row, pos.col)
                };
                if !style_equiv.same(sid_b, sid_a) {
                    cell_style_diffs.insert((pos.row, pos.col), sid_a);
                }
            }
        }
        for &(r, c) in cell_val_diffs.keys() {
            let cref = crate::CellRef::new(r, c);
            if before.styles.get(&cref).is_none() && after.styles.get(&cref).is_none() {
                let sid_b = before.style_of(r, c);
                let sid_a = after.style_of(r, c);
                if !style_equiv.same(sid_b, sid_a) {
                    cell_style_diffs.insert((r, c), sid_a);
                }
            }
        }
    }

    for (coord, val) in cell_val_diffs {
        ensure!(
            coord.0 <= u32::from(u16::MAX) && coord.1 <= u32::from(u8::MAX),
            "单元格坐标 ({}, {}) 超出 BIFF8 上限（65536 行 / 256 列）",
            coord.0 + 1,
            coord.1 + 1
        );
        let new_style = cell_style_diffs.remove(&coord);
        diff.cells.insert(
            coord,
            CellIncrementalDiff {
                value: val,
                new_style,
            },
        );
    }
    for (coord, st) in cell_style_diffs {
        ensure!(
            coord.0 <= u32::from(u16::MAX) && coord.1 <= u32::from(u8::MAX),
            "单元格样式坐标 ({}, {}) 超出 BIFF8 上限（65536 行 / 256 列）",
            coord.0 + 1,
            coord.1 + 1
        );
        diff.cells.insert(
            coord,
            CellIncrementalDiff {
                value: CellDiffValue::Keep,
                new_style: Some(st),
            },
        );
    }

    Ok(diff)
}

/// Collect pivot destination rectangles (`SXVIEW 0x00B0`) from a worksheet substream so
/// incremental edits never corrupt a PivotTable destination region.
fn worksheet_pivot_rects(data: &[u8], start: usize) -> Result<Vec<(u32, u32, u32, u32)>> {
    let mut rects = Vec::new();
    worksheet_records(data, start, |id, r| {
        if id == 0x00B0 && r.len() >= 8 {
            let r1 = u32::from(word(data, r.start)?);
            let r2 = u32::from(word(data, r.start + 2)?);
            let c1 = u32::from(word(data, r.start + 4)?);
            let c2 = u32::from(word(data, r.start + 6)?);
            rects.push((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)));
        }
        Ok(())
    })?;
    Ok(rects)
}

fn ensure_outside_pivot_rects(
    sheet_name: &str,
    pivot_rects: &[(u32, u32, u32, u32)],
    before_merges: &[(u32, u32, u32, u32)],
    diff: &SheetIncrementalDiff,
) -> Result<()> {
    if pivot_rects.is_empty() {
        return Ok(());
    }
    for &(r, c) in diff.cells.keys() {
        for &(pr1, pc1, pr2, pc2) in pivot_rects {
            ensure!(
                !(r >= pr1 && r <= pr2 && c >= pc1 && c <= pc2),
                "工作表「{sheet_name}」单元格 ({}, {}) 位于数据透视表区域内，不能直接原包修改",
                r + 1,
                c + 1
            );
        }
    }
    if let Some(ref after_merges) = diff.merges {
        let before_set: HashSet<(u32, u32, u32, u32)> = before_merges.iter().copied().collect();
        let after_set: HashSet<(u32, u32, u32, u32)> = after_merges.iter().copied().collect();
        for &(r1, c1, r2, c2) in before_set.symmetric_difference(&after_set) {
            for &(pr1, pc1, pr2, pc2) in pivot_rects {
                let overlaps = r1 <= pr2 && r2 >= pr1 && c1 <= pc2 && c2 >= pc1;
                ensure!(
                    !overlaps,
                    "工作表「{sheet_name}」合并单元格变更与数据透视表区域重叠，不能原包修改"
                );
            }
        }
    }
    Ok(())
}

/// Sync WPS `/ETExtData` stream's `0x0FFB` XF extended-attribute table (and `0x0FFB[0..4]`
/// JamCRC style checksum) on an already-open CFB container whenever new Globals `XF` records
/// are appended (`new_xf_count > old_xf_count`). Preserves `/ETExtData` byte-for-byte whenever
/// no new XFs were appended.
fn sync_wps_etextdata_xfs_in_cf<R: Read + Write + Seek>(
    cf: &mut cfb::CompoundFile<R>,
    new_workbook_stream: &[u8],
    old_xf_count: usize,
    new_xf_count: usize,
) -> Result<()> {
    if new_xf_count <= old_xf_count {
        return Ok(());
    }
    let et_path = cf
        .walk()
        .find(|entry| {
            let p = entry.path();
            entry.is_stream()
                && p.parent() == Some(Path::new("/"))
                && entry.name().eq_ignore_ascii_case("ETExtData")
        })
        .map(|entry| entry.path().to_path_buf());
    let Some(et_path) = et_path else {
        return Ok(());
    };
    let mut orig = Vec::new();
    cf.open_stream(&et_path)?.read_to_end(&mut orig)?;

    let new_crc = crate::biff8_cfb::compute_wps_style_checksum(new_workbook_stream)?;
    let rebuilt = crate::biff8_cfb::extend_wps_etextdata_xfs_with_checksum(
        &orig,
        old_xf_count,
        new_xf_count,
        Some(new_crc),
    ).context("无法在保留 WPS 扩展样式的同时追加新样式，请另存为 .xlsx")?;

    {
        let mut stream = cf.open_stream(&et_path)?;
        stream.set_len(rebuilt.len() as u64)?;
        stream.rewind()?;
        stream.write_all(&rebuilt)?;
        stream.flush()?;
    }
    Ok(())
}

fn ensure_staged_on_disk(
    staged: &Path,
    in_mem_cfb: Option<&[u8]>,
    staged_on_disk: &mut bool,
) -> Result<()> {
    if !*staged_on_disk {
        if let Some(bytes) = in_mem_cfb {
            std::fs::write(staged, bytes)?;
        }
        *staged_on_disk = true;
    }
    Ok(())
}

/// Put the stage back to the unmodified source before retrying a failed write.
fn restore_pristine_stage(
    source: &Path,
    staged: &Path,
    src_digest: [u8; 32],
    in_memory: bool,
    in_mem_cfb: &mut Option<Vec<u8>>,
    staged_on_disk: &mut bool,
) -> Result<()> {
    if in_memory {
        let bytes = std::fs::read(source)?;
        let actual: [u8; 32] = Sha256::digest(&bytes).into();
        ensure!(actual == src_digest, "来源已被其他进程修改");
        if *staged_on_disk {
            std::fs::write(staged, &bytes)?;
        }
        *in_mem_cfb = Some(bytes);
    } else {
        std::fs::copy(source, staged)?;
        ensure!(digest(staged)? == src_digest, "来源已被其他进程修改");
        *in_mem_cfb = None;
        *staged_on_disk = true;
    }
    Ok(())
}

fn write_staged_bytes_and_digest(staged: &Path, cfb_bytes: &[u8]) -> Result<[u8; 32]> {
    if cfb_bytes.len() >= 1024 * 1024 {
        let mut write_res: Result<()> = Ok(());
        let mut digest = [0u8; 32];
        std::thread::scope(|s| {
            let h = s.spawn(|| -> [u8; 32] { Sha256::digest(cfb_bytes).into() });
            write_res = (|| -> Result<()> {
                let mut f = std::fs::File::create(staged)?;
                f.write_all(cfb_bytes)?;
                f.flush()?;
                f.sync_all()?;
                Ok(())
            })();
            digest = h.join().expect("sha256 thread panicked");
        });
        write_res?;
        Ok(digest)
    } else {
        let mut f = std::fs::File::create(staged)?;
        f.write_all(cfb_bytes)?;
        f.flush()?;
        f.sync_all()?;
        Ok(Sha256::digest(cfb_bytes).into())
    }
}

/// Compare effective cell styles across both workbooks' `StyleTable`s so:
/// 1. A newly materialized cell inheriting a row/column style on Save #1 does not look like
///    a metadata change on Save #2;
/// 2. Any BIFF8-projected style difference (e.g., `#FFEB9C` in memory vs `#FFFF99` on disk
///    sharing the same raw `u16` `StyleId`) is detected and routed through `ComposedPhase2`
///    (which populates `projected_styles` and deduplicates XFs cleanly); and
/// 3. Any genuine cell/row/column style modification is still rejected in scalar/PureM3 paths.
fn same_effective_cell_styles(
    before_wb: &Workbook,
    after_wb: &Workbook,
    before: &Sheet,
    after: &Sheet,
) -> bool {
    if !same_axis_styles(before_wb, after_wb, &before.row_styles, &after.row_styles)
        || !same_axis_styles(before_wb, after_wb, &before.col_styles, &after.col_styles)
    {
        return false;
    }
    let shared_len = before_wb.styles.len().min(after_wb.styles.len());
    let same_slot: Vec<bool> = (0..shared_len)
        .map(|i| {
            let sid = i as u16;
            before_wb.styles.get(sid) == after_wb.styles.get(sid)
                && before_wb.styles.quote_of(sid) == after_wb.styles.quote_of(sid)
        })
        .collect();
    if before.styles == after.styles
        && before_wb.styles.len() == after_wb.styles.len()
        && same_slot.iter().all(|&ok| ok)
    {
        return true;
    }
    let styles_eq = |sid_b: u16, sid_a: u16| -> bool {
        if sid_b == sid_a && (sid_b as usize) < same_slot.len() {
            same_slot[sid_b as usize]
        } else {
            before_wb.styles.get(sid_b) == after_wb.styles.get(sid_a)
                && before_wb.styles.quote_of(sid_b) == after_wb.styles.quote_of(sid_a)
        }
    };
    before
        .styles
        .iter()
        .all(|(pos, &sid_b)| styles_eq(sid_b, after.style_of(pos.row, pos.col)))
        && after
            .styles
            .iter()
            .all(|(pos, &sid_a)| styles_eq(before.style_of(pos.row, pos.col), sid_a))
}

/// Compare row heights allowing `before` (reloaded from disk after Save #1) to carry
/// default-height entries for newly materialized `ROW` records whose height equals the
/// worksheet's `DEFAULTROWHEIGHT (0x0225)` (e.g., Excel's 285 twips = 19.0 px != CELLAN's 18.0 px),
/// while rejecting any genuine row-height modification in `after`.
fn same_biff8_row_heights(before: &Sheet, after: &Sheet, default_row_px: Option<f32>) -> bool {
    let b: std::collections::BTreeMap<_, _> = before.rows.entries().collect();
    let a: std::collections::BTreeMap<_, _> = after.rows.entries().collect();
    if a == b {
        return before.auto_row_heights == after.auto_row_heights;
    }
    let Some(def_px) = default_row_px else {
        return false;
    };
    let same_auto = |r: &u32| before.auto_row_heights.contains(r) == after.auto_row_heights.contains(r);
    let heights_ok = a.iter().all(|(r, &h)| b.get(r).copied() == Some(h) && same_auto(r))
        && b.iter().all(|(r, &h)| {
            (a.get(r).copied() == Some(h) && same_auto(r))
                || (!a.contains_key(r)
                    && (h - def_px).abs() < 0.01
                    && !after.auto_row_heights.contains(r))
        });
    if !heights_ok {
        return false;
    }
    before
        .auto_row_heights
        .symmetric_difference_intervals(&after.auto_row_heights)
        .into_iter()
        .all(|(lo, hi)| {
            (lo..=hi).all(|r| {
                !a.contains_key(&r)
                    && b.get(&r).is_some_and(|&&h| (h - def_px).abs() < 0.01)
            })
        })
}

fn worksheet_default_row_px(data: &[u8], start: usize) -> Option<f32> {
    let mut def_px = None;
    let _ = worksheet_records(data, start, |id, r| {
        if id == crate::xls_layout::DEFAULTROWHEIGHT && r.len() >= 4 {
            def_px = crate::xls_layout::decode_default_row_height_px(&data[r.clone()]);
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
    before_wb: &Workbook,
    after_wb: &Workbook,
    before: &Sheet,
    after: &Sheet,
    default_row_px: Option<f32>,
) -> bool {
    before.name == after.name
        && unmodeled_sheet_dirty_flags_clean(before, after)
        && same_effective_cell_styles(before_wb, after_wb, before, after)
        && before.notes == after.notes
        && before.threads == after.threads
        && before.tab_color == after.tab_color
        && same_biff8_filter(before, after)
        && crate::xls_array::same_multi_cell_arrays(before, after)
        && same_axis_styles(before_wb, after_wb, &before.row_styles, &after.row_styles)
        && same_axis_styles(before_wb, after_wb, &before.col_styles, &after.col_styles)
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
        && same_biff8_dv(&before.dv, &after.dv)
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
        && same_biff8_cf_sheet(&before.cf, &after.cf)
        && before.scenarios == after.scenarios
        && before.scenario_settings == after.scenario_settings
        && *before.ignored_errors == *after.ignored_errors
        && before.zoom_scale == after.zoom_scale
        && before.deleted_charts == after.deleted_charts
        && before.audit_sheet_idx == after.audit_sheet_idx
        && !crate::xls_array::has_dynamic_spill(after)
}

type Pos = (u32, u32);
fn changes(
    before_wb: &Workbook,
    after_wb: &Workbook,
    before: &Sheet,
    after: &Sheet,
    default_row_px: Option<f32>,
) -> Result<HashMap<Pos, Value>> {
    ensure!(
        same_biff8_sheet_metadata(before_wb, after_wb, before, after, default_row_px),
        "原包写回只接受常量单元格的数值、布尔值、错误值、文本或清空更改"
    );
    let mut result = HashMap::new();
    for (pos, c) in after.iter_views() {
        match before.get_view(pos.row, pos.col) {
            Some(old) => {
                ensure!(
                    same_cell_formula(c.formula(), old.formula()),
                    "原包写回不改写公式"
                );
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
    expected_wb: &Workbook,
    actual_wb: &Workbook,
    expected: &Sheet,
    actual: &Sheet,
    default_row_px: Option<f32>,
) -> bool {
    same_biff8_sheet_metadata(expected_wb, actual_wb, expected, actual, default_row_px)
}

fn structural_changes(
    expected_wb: &Workbook,
    actual_wb: &Workbook,
    si: usize,
    expected: &Sheet,
    actual: &Sheet,
    default_row_px: Option<f32>,
    inserted_rows: &HashSet<u32>,
) -> Result<HashMap<Pos, StructuralCellEdit>> {
    ensure!(
        same_biff8_structural_sheet_metadata(expected_wb, actual_wb, expected, actual, default_row_px),
        "原包结构写回只接受整行增删及单元格内容更改"
    );
    let range_names = crate::xls_array::RangeNames::new(actual_wb);
    let mut result = HashMap::new();
    for (pos, c) in actual.iter_views() {
        if inserted_rows.contains(&pos.row) {
            if let Some(formula) = c.formula() {
                result.insert(
                    (pos.row, pos.col),
                    StructuralCellEdit::Formula {
                        formula: formula.to_owned(),
                        array: crate::xls_array::scalar_needs_array(
                            actual_wb, &range_names, si, (pos.row, pos.col), formula,
                            c.value().as_ref(),
                        ),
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
                ensure!(
                    same_cell_formula(c.formula(), old.formula()),
                    "原包结构写回不改写已有行的公式"
                );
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

fn lift_expected_biff8_bottom_pinned(expected: &mut Workbook, ops: &[BiffRowOp]) {
    let mut del_counts = vec![0u32; expected.sheets.len()];
    for &op in ops {
        if let BiffRowOp::DeleteRows { sheet_idx, count, .. } = op
            && sheet_idx < del_counts.len()
            && count > 0
        {
            del_counts[sheet_idx] = del_counts[sheet_idx].saturating_add(count);
        }
    }
    const BIFF8_MAX_ROW: u32 = u16::MAX as u32;
    let sheet_names: Vec<String> = expected.sheets.iter().map(|s| s.name.clone()).collect();
    for (target_si, &del_count) in del_counts.iter().enumerate() {
        if del_count == 0 || del_count >= BIFF8_MAX_ROW + 1 {
            continue;
        }
        let target_name = &sheet_names[target_si];
        let lifted_row = BIFF8_MAX_ROW.saturating_add(del_count);
        for (_, scope, text) in expected.names.iter_mut() {
            if !text.contains("65536") {
                continue;
            }
            let own = scope
                .and_then(|i| sheet_names.get(i).map(String::as_str))
                .unwrap_or("");
            let nt = crate::refs::lift_biff8_bottom_ranges(text, own, target_name, del_count);
            if nt != *text {
                *text = nt;
            }
        }
        for (si, sh) in expected.sheets.iter_mut().enumerate() {
            let own_name = sheet_names[si].as_str();
            let foreign = (!own_name.eq_ignore_ascii_case(target_name)).then_some(target_name.as_str());
            let _ = sh.cells_mut().rewrite_formulas_parallel(foreign, |old| {
                if !old.contains("65536") {
                    return None;
                }
                let nt = crate::refs::lift_biff8_bottom_ranges(old, own_name, target_name, del_count);
                (nt != old).then(|| nt.into())
            });
            for block in &mut sh.cf.blocks {
                if si == target_si {
                    for (_, _, r2, _) in &mut block.ranges {
                        if *r2 == BIFF8_MAX_ROW {
                            *r2 = lifted_row;
                        }
                    }
                }
                for rule in &mut block.rules {
                    rule.kind.rewrite_formulas(|f| {
                        if f.contains("65536") {
                            crate::refs::lift_biff8_bottom_ranges(f, own_name, target_name, del_count)
                        } else {
                            f.to_owned()
                        }
                    });
                }
            }
            for dv in &mut sh.dv {
                if si == target_si {
                    for (_, _, r2, _) in &mut dv.ranges {
                        if *r2 == BIFF8_MAX_ROW {
                            *r2 = lifted_row;
                        }
                    }
                }
                if dv.f1.contains("65536") {
                    dv.f1 = crate::refs::lift_biff8_bottom_ranges(&dv.f1, own_name, target_name, del_count);
                }
                if dv.f2.contains("65536") {
                    dv.f2 = crate::refs::lift_biff8_bottom_ranges(&dv.f2, own_name, target_name, del_count);
                }
            }
            if si == target_si {
                if let Some(f) = sh.filter.as_mut()
                    && f.range.0 == 0
                    && f.range.2 == BIFF8_MAX_ROW
                {
                    f.range.2 = lifted_row;
                }
                for m in &mut sh.merges {
                    if m.0 == 0 && m.2 == BIFF8_MAX_ROW {
                        m.2 = lifted_row;
                    }
                }
            }
        }
    }
}

fn replay_row_ops(
    base: &Workbook,
    live: &Workbook,
    pin_bottom_on_delete: bool,
) -> Result<(Workbook, Vec<HashSet<u32>>, Vec<HashMap<Pos, u16>>)> {
    let ops = &live.biff8_row_ops;
    let mut expected = base.clone();
    // Replay the same bottom-pinning transform as the live BIFF8 workbook.
    expected.biff8_source = live.biff8_source;
    expected.biff8_row_ops.clear();
    if pin_bottom_on_delete {
        lift_expected_biff8_bottom_pinned(&mut expected, ops);
    }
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
            BiffRowOp::InsertCols { .. } | BiffRowOp::DeleteCols { .. } => {
                bail!("整列操作应先于整行操作写回")
            }
        };
        crate::structural::replay_with_plain_totals(&mut expected, sheet_idx, &s_op);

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
    expected.biff8_source = None;
    expected.biff8_row_ops.clear();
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
                let (sheet_idx, at, n) = op.span();
                let inverse = if op.is_delete() {
                    Structural::InsertRows { at, n }
                } else {
                    Structural::DeleteRows { at, n }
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
    ensure!(
        same_biff8_defined_names(&wb.names, &roundtrip.names),
        "复开后定义名称不一致"
    );
    ensure!(
        wb.sheets.len() == roundtrip.sheets.len(),
        "复开后工作表数量不一致"
    );
    for (a, b) in wb.sheets.iter().zip(&roundtrip.sheets) {
        let mut drifted: Vec<&'static str> = Vec::new();
        if a.name != b.name {
            drifted.push("name");
        }
        if !same_biff8_dv(&a.dv, &b.dv) {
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
        let mut cf_detail: Option<String> = None;
        if let Some(detail) = cf_sheet_drift_detail(&a.cf, &b.cf) {
            drifted.push("cf");
            cf_detail = Some(detail);
        }
        if !same_biff8_filter(a, b) {
            drifted.push("filter");
        }
        if !same_biff8_page_setup(&a.page, &b.page) {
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
            "复开后工作表 {} 结构元数据不一致（{}）{}",
            a.name,
            drifted.join(", "),
            cf_detail
                .map(|d| format!(" [cf: {d}]"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// CFB frees sectors without clearing their bytes. Wipe only the outgoing part of the
/// staged Workbook stream before resizing, including the old chain on a mini-stream move.
fn replace_workbook_stream_in_cf<R: Read + Write + Seek>(
    cf: &mut cfb::CompoundFile<R>,
    part: &str,
    bytes: &[u8],
) -> Result<()> {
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
    Ok(())
}

/// Replace `/Workbook` (and optionally extend WPS `/ETExtData`) inside an in-memory CFB buffer
/// when available (eliminating ~53,000 unbuffered 512-byte Windows disk syscalls on 26 MB `.xls`),
/// then write `staged` ONCE sequentially + `sync_all()` + compute SHA-256.
fn commit_cfb_workbook_stream(
    staged: &Path,
    part: &str,
    bytes: &[u8],
    wps_xf_counts: Option<(usize, usize)>,
    in_mem_cfb: &mut Option<Vec<u8>>,
    staged_on_disk: &mut bool,
) -> Result<Option<(Vec<u8>, [u8; 32])>> {
    if let Some(cfb_bytes) = in_mem_cfb.take() {
        let mut cf = cfb::CompoundFile::open(Cursor::new(cfb_bytes))?;
        replace_workbook_stream_in_cf(&mut cf, part, bytes)?;
        if let Some((old_xfs, new_xfs)) = wps_xf_counts {
            sync_wps_etextdata_xfs_in_cf(&mut cf, bytes, old_xfs, new_xfs)?;
        }
        cf.flush()?;
        let patched = cf.into_inner().into_inner();
        let digest = write_staged_bytes_and_digest(staged, &patched)?;
        *staged_on_disk = true;
        return Ok(Some((patched, digest)));
    }
    let mut cf = cfb::open_rw(staged)?;
    replace_workbook_stream_in_cf(&mut cf, part, bytes)?;
    if let Some((old_xfs, new_xfs)) = wps_xf_counts {
        sync_wps_etextdata_xfs_in_cf(&mut cf, bytes, old_xfs, new_xfs)?;
    }
    cf.flush()?;
    cf.into_inner().sync_all()?;
    *staged_on_disk = true;
    Ok(None)
}

fn commit_cfb_inplace_edits(
    staged: &Path,
    part: &str,
    edits: &[(Range<usize>, Vec<u8>)],
    in_mem_cfb: &mut Option<Vec<u8>>,
    staged_on_disk: &mut bool,
) -> Result<Option<(Vec<u8>, [u8; 32])>> {
    if let Some(cfb_bytes) = in_mem_cfb.take() {
        let patched = if edits.is_empty() {
            cfb_bytes
        } else {
            let mut cf = cfb::CompoundFile::open(Cursor::new(cfb_bytes))?;
            {
                let mut stream = cf.open_stream(part)?;
                for (range, bytes) in edits {
                    ensure!(range.len() == bytes.len(), "记录长度改变");
                    stream.seek(SeekFrom::Start(range.start as u64))?;
                    stream.write_all(bytes)?;
                }
                stream.flush()?;
            }
            cf.flush()?;
            cf.into_inner().into_inner()
        };
        let digest = write_staged_bytes_and_digest(staged, &patched)?;
        *staged_on_disk = true;
        return Ok(Some((patched, digest)));
    }
    let mut cf = cfb::open_rw(staged)?;
    {
        let mut stream = cf.open_stream(part)?;
        for (range, bytes) in edits {
            ensure!(range.len() == bytes.len(), "记录长度改变");
            stream.seek(SeekFrom::Start(range.start as u64))?;
            stream.write_all(bytes)?;
        }
        stream.flush()?;
    }
    cf.into_inner().sync_all()?;
    *staged_on_disk = true;
    Ok(None)
}

fn check_relocatable_cfb_source(
    staged: &Path,
    in_mem_cfb: Option<&[u8]>,
    data: &[u8],
    layout: &WorkbookLayout,
) -> Result<()> {
    let xfs = Some(layout.xf_locked.len());
    let sheets = Some(layout.substreams.len());
    if let Some(bytes) = in_mem_cfb {
        let mut cf = cfb::CompoundFile::open(Cursor::new(bytes))?;
        check_relocatable_cfb(&mut cf, xfs, sheets, Some(data))
    } else {
        let mut cf = cfb::open(staged)?;
        check_relocatable_cfb(&mut cf, xfs, sheets, Some(data))
    }
}

fn single_array_changes(a: &Sheet, b: &Sheet) -> HashSet<Pos> {
    let mut delta = HashSet::new();
    if a.arrays != b.arrays {
        for &(_, (r, c, r2, c2)) in a.arrays.iter().chain(b.arrays.iter()) {
            if (r, c) == (r2, c2) && !delta.insert((r, c)) {
                delta.remove(&(r, c));
            }
        }
    }
    delta
}

/// Verify a single worksheet's roundtrip fidelity across cells, formulas, effective styles,
/// row/col layout, merges, freeze panes, zoom, and notes.
#[allow(clippy::too_many_arguments)]
fn verify_one_sheet_roundtrip(
    wb: &Workbook,
    roundtrip: &Workbook,
    si: usize,
    range_names: &std::sync::OnceLock<crate::xls_array::RangeNames>,
    diff: &SheetIncrementalDiff,
    proj_map: &HashMap<Pos, CellStyle>,
    style_equiv: &StyleEquiv,
    verify_structural_meta: bool,
) -> Result<()> {
    let (s_wb, s_rt) = (&wb.sheets[si], &roundtrip.sheets[si]);
    if diff.added_sheet {
        ensure!(
            s_wb.name == s_rt.name && s_wb.visibility() == s_rt.visibility()
                && s_wb.hyperlinks == s_rt.hyperlinks,
            "新增工作表「{}」名称、可见性或超链接不一致",
            s_wb.name
        );
    }
    // Disk-only ARRAY is allowed for an ordinary formula that needs
    // legacy array evaluation, never as a substitute for an edited CSE.
    if diff.has_formula_edits {
        for at in single_array_changes(s_wb, s_rt) {
            let Some(CellDiffValue::Formula { formula, cached }) =
                diff.cells.get(&at).map(|cd| &cd.value)
            else { continue; };
            ensure!(
                !crate::xls_array::is_single_cell_array(s_wb, at)
                    && crate::xls_array::scalar_needs_array(
                        wb, range_names.get_or_init(|| crate::xls_array::RangeNames::new(wb)),
                        si, at, formula, cached,
                    ),
                "复开后工作表「{}」单元格 ({}, {}) 数组公式模式不一致",
                s_wb.name, at.0 + 1, at.1 + 1
            );
        }
    }
    // 1. Cells & formulas.
    ensure!(
        s_wb.len() == s_rt.len(),
        "复开后工作表「{}」单元格数量不一致 ({} != {})",
        s_wb.name,
        s_wb.len(),
        s_rt.len()
    );
    let rt_cells = s_rt.cells();
    for (pi, wb_page) in s_wb.cells().iter_pages() {
        let base_row = pi * crate::store::PAGE_ROWS;
        let rt_page = rt_cells.page(pi);
        for (col, wb_slab) in wb_page.cols.iter_entries() {
            let rt_slab = rt_page.and_then(|p| p.cols.get(col));
            if let Some(rs) = rt_slab
                && let (
                    crate::store::ColSlab::Numbers(wn),
                    crate::store::ColSlab::Numbers(rn),
                ) = (wb_slab.as_ref(), rs.as_ref())
                && wn.eq_bits(rn)
            {
                continue;
            }
            let mask = wb_slab.row_mask();
            for (w, mut bits) in mask.into_iter().enumerate() {
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    let ro = (w as u32) * 64 + tz;
                    bits &= bits - 1;
                    let Some(c_wb) = wb_slab.get_view(ro) else {
                        continue;
                    };
                    let row = base_row + ro;
                    let c_rt = rt_slab.and_then(|s| s.get_view(ro)).with_context(|| {
                        format!(
                            "复开后工作表「{}」缺少单元格 ({}, {})",
                            s_wb.name,
                            row + 1,
                            col + 1
                        )
                    })?;
                    let is_edited_formula = diff
                        .cells
                        .get(&(row, col))
                        .is_some_and(|cd| matches!(cd.value, CellDiffValue::Formula { .. }));
                    if is_edited_formula {
                        let (Some(fa), Some(fb)) = (c_wb.formula(), c_rt.formula()) else {
                            bail!(
                                "复开后工作表「{}」公式单元格 ({}, {}) 丢失公式",
                                s_wb.name,
                                row + 1,
                                col + 1
                            );
                        };
                        ensure!(
                            formulas_read_back(fa, fb),
                            "复开后工作表「{}」公式 ({}, {}) 不一致: 预期 `{fa}` 实际 `{fb}`",
                            s_wb.name,
                            row + 1,
                            col + 1
                        );
                    } else if c_wb.formula().is_some() && c_rt.formula().is_some() {
                        let (fa, fb) = (c_wb.formula().unwrap(), c_rt.formula().unwrap());
                        ensure!(
                            formulas_read_back(fa, fb),
                            "复开后工作表「{}」单元格 ({}, {}) 公式不一致 (expected=`{fa}`, actual=`{fb}`)",
                            s_wb.name,
                            row + 1,
                            col + 1
                        );
                    } else {
                        ensure!(
                            views_same_input(&c_rt, &c_wb)
                                || crate::xls_array::is_array_result(s_wb, (row, col)),
                            "复开后工作表「{}」单元格 ({}, {}) 内容不一致 (expected={:?}/{:?}, actual={:?}/{:?})",
                            s_wb.name,
                            row + 1,
                            col + 1,
                            c_wb.formula(),
                            c_wb.value(),
                            c_rt.formula(),
                            c_rt.value()
                        );
                    }
                }
            }
        }
    }

    // 2. Effective cell styles (exact match against projected BIFF8 styles for edited cells).
    for (&(r, c), expected_st) in proj_map {
        let rt_sid = s_rt.style_of(r, c);
        let actual_st = roundtrip.styles.get(rt_sid);
        ensure!(
            actual_st == expected_st
                && roundtrip.styles.quote_of(rt_sid) == wb.styles.quote_of(s_wb.style_of(r, c)),
            "复开后工作表「{}」单元格 ({}, {}) 样式不一致",
            s_wb.name,
            r + 1,
            c + 1
        );
    }
    if !proj_map.is_empty() || verify_structural_meta {
        for (pos, &sid_wb) in s_wb.styles.iter() {
            if !proj_map.contains_key(&(pos.row, pos.col)) {
                let sid_rt = s_rt.style_of(pos.row, pos.col);
                ensure!(
                    style_equiv.same(sid_wb, sid_rt),
                    "复开后工作表「{}」未改写单元格 ({}, {}) 样式漂移",
                    s_wb.name,
                    pos.row + 1,
                    pos.col + 1
                );
            }
        }
        for (pos, &sid_rt) in s_rt.styles.iter() {
            if !proj_map.contains_key(&(pos.row, pos.col)) {
                let sid_wb = s_wb.style_of(pos.row, pos.col);
                ensure!(
                    style_equiv.same(sid_wb, sid_rt),
                    "复开后工作表「{}」单元格 ({}, {}) 出现预期外样式",
                    s_wb.name,
                    pos.row + 1,
                    pos.col + 1
                );
            }
        }
    }

    let axes = [
        (&diff.axis_styles.rows, &s_rt.row_styles, "行"),
        (&diff.axis_styles.cols, &s_rt.col_styles, "列"),
    ];
    for (spans, stored, axis) in axes {
        for &(first, _, style) in spans {
            // The palette may change a colour. A default style is read back as no style.
            let styled = style.is_some_and(|id| {
                wb.styles.get(id) != wb.styles.get(0) || wb.styles.quote_of(id) != wb.styles.quote_of(0)
            });
            ensure!(
                stored.get(&first).is_some_and(|&id| {
                    roundtrip.styles.get(id) != roundtrip.styles.get(0)
                        || roundtrip.styles.quote_of(id) != roundtrip.styles.quote_of(0)
                }) == styled,
                "复开后工作表「{}」第 {} {axis}的整{axis}格式不一致",
                s_wb.name,
                first + 1
            );
        }
    }

    // 3. Layout (row heights/hidden, col widths/hidden), merges, freeze, zoom, notes.
    ensure!(
        effective_hidden_rows(s_wb).intervals() == effective_hidden_rows(s_rt).intervals(),
        "复开后工作表「{}」隐藏行不一致",
        s_wb.name
    );
    ensure!(
        s_wb.hidden_cols.intervals() == s_rt.hidden_cols.intervals(),
        "复开后工作表「{}」隐藏列不一致",
        s_wb.name
    );
    ensure!(
        s_wb.row_levels == s_rt.row_levels && s_wb.col_levels == s_rt.col_levels
            && s_wb.outline_summary_below == s_rt.outline_summary_below
            && s_wb.outline_summary_right == s_rt.outline_summary_right
            && s_wb.outline_symbols == s_rt.outline_symbols,
        "复开后工作表「{}」行列分组大纲不一致",
        s_wb.name
    );
    for (&r, rp) in &diff.rows {
        if let Some(h_opt) = rp.height_px {
            let expected_h = h_opt.unwrap_or_else(|| s_wb.rows.default_size());
            let actual_h = s_rt.rows.size(r);
            ensure!(
                (actual_h - expected_h).abs() <= 1.5,
                "复开后工作表「{}」第 {} 行高不一致 (预期 {expected_h} 实际 {actual_h})",
                s_wb.name,
                r + 1
            );
        }
    }
    for (&c, cp) in &diff.cols {
        if let Some(w_opt) = cp.width_px {
            let expected_w = w_opt.unwrap_or_else(|| s_wb.cols.default_size());
            let actual_w = s_rt.cols.size(c);
            ensure!(
                (actual_w - expected_w).abs() <= 1.5,
                "复开后工作表「{}」第 {} 列宽不一致 (预期 {expected_w} 实际 {actual_w})",
                s_wb.name,
                c + 1
            );
        }
    }
    ensure!(
        s_wb.merges.as_slice() == s_rt.merges.as_slice(),
        "复开后工作表「{}」合并单元格不一致",
        s_wb.name
    );
    ensure!(
        s_wb.freeze.filter(|&(r, c)| r != 0 || c != 0)
            == s_rt.freeze.filter(|&(r, c)| r != 0 || c != 0),
        "复开后工作表「{}」冻结窗格不一致",
        s_wb.name
    );
    ensure!(
        s_wb.zoom_scale == s_rt.zoom_scale,
        "复开后工作表「{}」缩放比例不一致 ({} != {})",
        s_wb.name,
        s_wb.zoom_scale,
        s_rt.zoom_scale
    );
    ensure!(
        s_wb.visibility() == s_rt.visibility(),
        "复开后工作表「{}」显隐状态不一致",
        s_wb.name
    );
    ensure!(
        s_wb.show_gridlines == s_rt.show_gridlines
            && s_wb.show_headings == s_rt.show_headings,
        "复开后工作表「{}」网格线或行列标题显隐设置不一致",
        s_wb.name
    );
    ensure!(
        same_biff8_page_setup(&s_wb.page, &s_rt.page),
        "复开后工作表「{}」页面设置不一致",
        s_wb.name
    );
    ensure!(
        s_wb.notes == s_rt.notes,
        "复开后工作表「{}」批注内容不一致",
        s_wb.name
    );
    ensure!(
        same_biff8_filter(s_wb, s_rt),
        "复开后工作表「{}」自动筛选不一致",
        s_wb.name
    );
    ensure!(
        s_wb.hyperlinks == s_rt.hyperlinks,
        "复开后工作表「{}」超链接不一致",
        s_wb.name
    );
    let _ = (wb, roundtrip);
    Ok(())
}

/// Verify post-save roundtrip fidelity across cells, formulas, effective styles,
/// row/col layout, merges, freeze panes, zoom, and notes.
#[allow(clippy::too_many_arguments)]
fn verify_incremental_roundtrip(
    staged: &Path,
    expected_stream: &[u8],
    wb: &Workbook,
    diffs: &[SheetIncrementalDiff],
    projected_styles: &[HashMap<Pos, CellStyle>],
    used_fast_loader: bool,
    in_memory_limit: u64,
    verify_structural_meta: bool,
    in_mem_staged: Option<(&[u8], [u8; 32])>,
    can_filter_unchanged: bool,
) -> Result<([u8; 32], u64)> {
    let (final_digest, staged_len, _) = verify_incremental_roundtrip_with_baseline(
        staged,
        expected_stream,
        wb,
        diffs,
        projected_styles,
        used_fast_loader,
        in_memory_limit,
        verify_structural_meta,
        in_mem_staged,
        can_filter_unchanged,
    )?;
    Ok((final_digest, staged_len))
}

#[allow(clippy::too_many_arguments)]
fn verify_incremental_roundtrip_with_baseline(
    staged: &Path,
    expected_stream: &[u8],
    wb: &Workbook,
    diffs: &[SheetIncrementalDiff],
    projected_styles: &[HashMap<Pos, CellStyle>],
    used_fast_loader: bool,
    in_memory_limit: u64,
    verify_structural_meta: bool,
    in_mem_staged: Option<(&[u8], [u8; 32])>,
    can_filter_unchanged: bool,
) -> Result<([u8; 32], u64, Option<(Workbook, LoadDiag, bool)>)> {
    let (actual, actual_vba, final_digest, staged_len) =
        if let Some((staged_bytes, out_digest)) = in_mem_staged {
            let (_, actual, actual_vba) = workbook_stream_from_bytes(staged_bytes)?;
            (actual, actual_vba, out_digest, staged_bytes.len() as u64)
        } else {
            let staged_len = std::fs::metadata(staged)?.len();
            if staged_len <= in_memory_limit {
                let staged_bytes = std::fs::read(staged)?;
                let out_digest: [u8; 32] = Sha256::digest(&staged_bytes).into();
                let (_, actual, actual_vba) = workbook_stream_from_bytes(&staged_bytes)?;
                (actual, actual_vba, out_digest, staged_len)
            } else {
                let (_, actual, actual_vba) = workbook_stream(staged)?;
                let out_digest = digest(staged)?;
                (actual, actual_vba, out_digest, staged_len)
            }
        };
    ensure!(actual == expected_stream, "原生记录写回核验失败");

    // When only a subset of worksheets changed and pre-existing SST slots were untouched,
    // run full-stream BIFF8 framing verification over all substreams and deep-reparse only
    // the modified sheets (eliminating redundant decoding of 9+ untouched sheets on 26 MB `.xls`).
    let filter_mask: Option<Vec<bool>> = if can_filter_unchanged
        && used_fast_loader
        && !verify_structural_meta
    {
        crate::xls_read::verify_biff8_stream(&actual)?;
        let mask: Vec<bool> = diffs
            .iter()
            .zip(projected_styles.iter())
            .map(|(d, p)| !d.is_empty() || !p.is_empty())
            .collect();
        Some(mask)
    } else {
        None
    };

    let (roundtrip, diag, rt_complete, verify_mask) = if used_fast_loader {
        match load_biff_fast_for_stage_filtered(staged, &actual, actual_vba, filter_mask.as_deref())? {
            Some((wb_rt, d_rt, comp)) => (wb_rt, d_rt, comp, filter_mask),
            None => {
                let (wb_rt, d_rt) = super::load_rust(staged, None)?;
                (wb_rt, d_rt, true, None)
            }
        }
    } else {
        let (wb_rt, d_rt) = super::load_rust(staged, None)?;
        (wb_rt, d_rt, true, None)
    };
    ensure!(
        rt_complete && known_diagnostics(&diag) && wb.sheets.len() == roundtrip.sheets.len(),
        "复开后工作簿诊断或工作表数量不一致"
    );

    let style_equiv = StyleEquiv::new(&wb.styles, &roundtrip.styles);
    let verify_indices: Vec<usize> = (0..wb.sheets.len())
        .filter(|&si| verify_mask.as_ref().is_none_or(|m| m[si]))
        .collect();

    let range_names = std::sync::OnceLock::new();
    if verify_indices.len() >= 2 {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<Result<()>>>> = (0..verify_indices.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        crate::formula::pool::run_parallel(verify_indices.len().min(8), |_| loop {
            let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if idx >= verify_indices.len() {
                break;
            }
            let si = verify_indices[idx];
            let res = verify_one_sheet_roundtrip(
                wb,
                &roundtrip,
                si,
                &range_names,
                &diffs[si],
                &projected_styles[si],
                &style_equiv,
                verify_structural_meta,
            );
            *results[idx].lock().unwrap() = Some(res);
        });
        for slot in results {
            if let Some(r) = slot.into_inner().unwrap() {
                r?;
            }
        }
    } else {
        for &si in &verify_indices {
            verify_one_sheet_roundtrip(
                wb,
                &roundtrip,
                si,
                &range_names,
                &diffs[si],
                &projected_styles[si],
                &style_equiv,
                verify_structural_meta,
            )?;
        }
    }

    if verify_structural_meta {
        verify_structural_roundtrip_metadata(wb, &roundtrip)?;
    }
    let full_baseline = verify_mask
        .is_none()
        .then_some((roundtrip, diag, rt_complete));
    Ok((final_digest, staged_len, full_baseline))
}

type ProjectedStyles = Vec<HashMap<Pos, CellStyle>>;

fn build_phase2(
    data: &[u8],
    layout: &WorkbookLayout,
    base_wb: &Workbook,
    wb: &Workbook,
    diffs: &[SheetIncrementalDiff],
    force_reset_recalc: bool,
) -> Result<(crate::biff8_reloc::RelocResult, ProjectedStyles, bool)> {
    let mut sst = SstAppender::from_stream(data, layout)?;
    let mut style_appender = StyleAppender::from_stream(data, layout)?;
    let mut formula_appender = FormulaGlobalsAppender::from_stream(data, layout)?;
    let mut sheet_rewrites: Vec<SheetRewrite> =
        vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut projected_styles: Vec<HashMap<Pos, CellStyle>> =
        vec![HashMap::new(); wb.sheets.len()];

    // Process Globals `_FilterDatabase` removals and in-place range updates BEFORE compiling
    // modified worksheet formulas so trailing removals shrink `all_names` cleanly and any
    // newly appended `_xlfn.*` stubs get exact post-deletion 1-based NAME indices.
    let mut filter_db_updates: Vec<(usize, Option<(u32, u32, u32, u32)>)> = Vec::new();
    for (s1, diff) in wb.sheets.iter().zip(diffs.iter()) {
        if let Some(range_opt) = diff.filter_db_range {
            let cur_bof_idx = *layout
                .ws_bof_idx_by_name
                .get(&s1.name)
                .context("找不到工作表的 BOUNDSHEET 索引")?;
            filter_db_updates.push((cur_bof_idx, range_opt));
        }
    }
    let pending_new_filter_dbs = formula_appender
        .stage_filter_database_edits_before_formulas(data, layout, &filter_db_updates)?;

    let range_names = crate::xls_array::RangeNames::new(wb);
    let mut has_formulas = false;
    let mut auto_calc = !wb.calc_manual;
    let mut any_value_or_formula_edit = false;

    for (si, ((s0, s1), diff)) in base_wb
        .sheets
        .iter()
        .zip(&wb.sheets)
        .zip(diffs.iter())
        .enumerate()
    {
        let editing = !diff.is_empty();
        let Some(&sub_idx) = layout.sheet_by_name.get(&s1.name) else {
            ensure!(!editing, "只支持普通工作表");
            continue;
        };
        let info = &layout.substreams[sub_idx];
        let start = info.range.start;

        worksheet_records(data, start, |id, r| {
            if id == 0x000d {
                auto_calc &= word(&data[r], 0)? == 1;
            } else if id == 6 {
                has_formulas = true;
            }
            Ok(())
        })?;

        if !editing {
            continue;
        }
        let pivot_rects = worksheet_pivot_rects(data, start)?;
        ensure_outside_pivot_rects(&s1.name, &pivot_rects, &s0.merges, diff)?;

        let cur_bof_idx = *layout
            .ws_bof_idx_by_name
            .get(&s1.name)
            .context("找不到工作表的 BOUNDSHEET 索引")?;

        let mut ws_patch = WorksheetPatch {
            rows: diff.rows.clone(),
            cols: diff.cols.clone(),
            outline_gutters: (s0.row_levels != s1.row_levels || s0.col_levels != s1.col_levels)
                .then(|| crate::xls_layout::outline_gutters(s1)),
            merges: diff.merges.clone(),
            freeze: diff.freeze,
            zoom_scale: diff.zoom_scale,
            page: diff.page.clone(),
            note_texts: diff.note_texts.clone(),
            autofilter: diff.autofilter.clone(),
            hyperlinks: diff.hyperlinks.clone(),
            default_cell_xf: style_appender.default_cell_xf(),
            ..Default::default()
        };

        if diff.has_formula_edits {
            has_formulas = true;
        }
        if diff.has_value_or_formula_edits {
            any_value_or_formula_edit = true;
        }

        for &(first, last, style) in &diff.axis_styles.cols {
            let ixfe = match style {
                Some(sid) => style_appender.resolve_or_append_style_id(&wb.styles, sid)?,
                None => style_appender.default_cell_xf(),
            };
            for col in first..=last {
                ws_patch.cols.entry(col).or_default().ixfe = Some(ixfe);
            }
        }
        for &(first, last, style) in &diff.axis_styles.rows {
            let ixfe = match style {
                Some(sid) => Some(style_appender.resolve_or_append_style_id(&wb.styles, sid)?),
                None => None,
            };
            for row in first..=last {
                ws_patch.rows.entry(row).or_default().ixfe = Some(ixfe);
            }
        }
        let restyled = axis_styles::stored_cells(
            data, start, &diff.axis_styles, &diff.cells, (base_wb, s0), (wb, s1),
        )?;

        // Deterministic coordinate order so new XF / FONT / FORMAT / NAME indices are stable.
        let mut cells: Vec<(Pos, &CellIncrementalDiff)> = diff
            .cells
            .iter()
            .map(|(&at, cd)| (at, cd))
            .chain(restyled.iter().map(|(at, cd)| (*at, cd)))
            .collect();
        cells.sort_unstable_by_key(|cell| cell.0);
        for (coord, cd) in cells {
            let ixfe = if let Some(sid) = cd.new_style {
                let resolved = style_appender.resolve_or_append_style_id(&wb.styles, sid)?;
                projected_styles[si].insert(coord, style_appender.projected_style(resolved));
                Some(resolved)
            } else {
                None
            };
            let value = match &cd.value {
                CellDiffValue::Keep => CellValuePatch::KeepValue,
                CellDiffValue::Constant(v) => CellValuePatch::Constant(v.clone()),
                CellDiffValue::Formula { formula, cached } => {
                    let array = crate::xls_array::is_single_cell_array(s1, coord)
                        || crate::xls_array::scalar_needs_array(
                            wb, &range_names, si, coord, formula, cached,
                        );
                    let (rgce, rgcb) =
                        formula_appender.compile_formula(cur_bof_idx, formula, array)?;
                    CellValuePatch::Formula {
                        rgce,
                        rgcb,
                        array,
                        cached: cached.clone(),
                    }
                }
            };
            ws_patch.cells.insert(coord, CellPatch { value, ixfe });
        }

        let rewritten = rewrite_worksheet_patch(
            &data[info.range.clone()],
            &ws_patch,
            Some(style_appender.xf_locked()),
            &mut |s| sst.intern(s),
        )?;
        sst.adjust_total_refs(rewritten.sst_ref_delta);
        sheet_rewrites[sub_idx] = SheetRewrite::Replaced(rewritten.bytes);
    }

    // Append brand-new `_FilterDatabase` NAME records AFTER formula compilation so formula
    // `PtgName` indices (including newly appended `_xlfn.*` stubs) are never shifted.
    for (bof_idx, range) in pending_new_filter_dbs {
        formula_appender.append_new_filter_database(bof_idx, range)?;
    }

    let reset_recalc = force_reset_recalc || (any_value_or_formula_edit && has_formulas);
    if reset_recalc {
        ensure!(auto_calc, "手动计算工作簿不能保证缓存更新");
        ensure!(!layout.recalc_malformed, "缺少可验证的自动重算记录");
    }

    let names_mutated = formula_appender.has_name_mutations();
    let mut globals_append = GlobalsAppend::default();
    style_appender.apply_to_globals_append(&mut globals_append);
    formula_appender.apply_to_globals_append(&mut globals_append);

    let reloc = layout.relocate_with_globals(
        data,
        &sst,
        &globals_append,
        &sheet_rewrites,
        RelocOptions {
            reset_recalc_id: reset_recalc,
        },
    )?;

    Ok((reloc, projected_styles, names_mutated))
}

/// Apply Phase 2 incremental diffs to `data` (already on disk in `staged`, or in memory from
/// Stage A structural row ops), relocating Globals/substreams, syncing `/ETExtData` if XFs grew,
/// writing `staged`, and verifying roundtrip fidelity.
#[allow(clippy::too_many_arguments)]
fn apply_phase2_incremental(
    staged: &Path,
    part: &'static str,
    data: &[u8],
    layout: &WorkbookLayout,
    base_wb: &Workbook,
    wb: &Workbook,
    diffs: &[SheetIncrementalDiff],
    used_fast_loader: bool,
    in_memory_limit: u64,
    verify_structural_meta: bool,
    force_reset_recalc: bool,
    in_mem_cfb: &mut Option<Vec<u8>>,
    staged_on_disk: &mut bool,
) -> Result<([u8; 32], u64)> {
    let (final_digest, staged_len, _) = apply_phase2_incremental_with_baseline(
        staged,
        part,
        data,
        layout,
        base_wb,
        wb,
        diffs,
        used_fast_loader,
        in_memory_limit,
        verify_structural_meta,
        force_reset_recalc,
        in_mem_cfb,
        staged_on_disk,
    )?;
    Ok((final_digest, staged_len))
}

#[allow(clippy::too_many_arguments)]
fn apply_phase2_incremental_with_baseline(
    staged: &Path,
    part: &'static str,
    data: &[u8],
    layout: &WorkbookLayout,
    base_wb: &Workbook,
    wb: &Workbook,
    diffs: &[SheetIncrementalDiff],
    used_fast_loader: bool,
    in_memory_limit: u64,
    verify_structural_meta: bool,
    force_reset_recalc: bool,
    in_mem_cfb: &mut Option<Vec<u8>>,
    staged_on_disk: &mut bool,
) -> Result<([u8; 32], u64, Option<(Workbook, LoadDiag, bool)>)> {
    layout.ensure_relocatable().map_err(|e| {
        anyhow::anyhow!("原包写回只接受常量单元格的原位更改（工作簿流不可重定位：{e:#}）")
    })?;
    check_relocatable_cfb_source(staged, in_mem_cfb.as_deref(), data, layout)
    .map_err(|e| {
        anyhow::anyhow!("原包写回只接受常量单元格的原位更改（容器不可重定位：{e:#}）")
    })?;

    let (mut reloc, projected_styles, names_mutated) = build_phase2(
        data, layout, base_wb, wb, diffs, force_reset_recalc,
    )?;
    let has_style_projection_drift = diffs
        .iter()
        .zip(projected_styles.iter())
        .enumerate()
        .any(|(si, (diff, proj_map))| {
            !diff.axis_styles.rows.is_empty()
                || !diff.axis_styles.cols.is_empty()
                || proj_map.iter().any(|(&(r, c), expected_st)| {
                    wb.styles.get(wb.sheets[si].style_of(r, c)) != expected_st
                })
        });
    meta::apply_fixed_view_visibility_to_stream(&mut reloc.bytes, &reloc.layout, Some(base_wb), wb)?;
    reloc.bytes = crate::biff8_results::refresh(reloc.bytes, &reloc.layout, wb)?;

    let committed = commit_cfb_workbook_stream(
        staged,
        part,
        &reloc.bytes,
        Some((reloc.old_xf_count, reloc.new_xf_count)),
        in_mem_cfb,
        staged_on_disk,
    )?;

    let (final_digest, staged_len, full_baseline) = verify_incremental_roundtrip_with_baseline(
        staged,
        &reloc.bytes,
        wb,
        diffs,
        &projected_styles,
        used_fast_loader,
        in_memory_limit,
        verify_structural_meta,
        committed.as_ref().map(|(b, d)| (b.as_slice(), *d)),
        !reloc.sst_slots_mutated && !names_mutated && !has_style_projection_drift,
    )?;
    Ok((
        final_digest,
        staged_len,
        has_style_projection_drift.then_some(full_baseline).flatten(),
    ))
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
    in_mem_cfb: &mut Option<Vec<u8>>,
    staged_on_disk: &mut bool,
) -> Result<([u8; 32], u64)> {
    layout.ensure_relocatable()?;
    check_relocatable_cfb_source(staged, in_mem_cfb.as_deref(), data, layout)?;

    let check_wb_struct_invariants = |expected_base: &Workbook, candidate_diag: &LoadDiag| -> Result<()> {
        meta::ensure_biff8_wb_invariants(wb, expected_base, candidate_diag, true)
    };

    enum StructuralPlan {
        PureM3 {
            sheet_edits: Vec<HashMap<Pos, StructuralCellEdit>>,
            style_origins: Vec<HashMap<Pos, u16>>,
            restored: RestoredLinks,
        },
        ComposedPhase2 {
            expected_base: Box<Workbook>,
            stage_a_edits: Vec<HashMap<Pos, StructuralCellEdit>>,
            style_origins: Vec<HashMap<Pos, u16>>,
            restored: RestoredLinks,
            phase2_diffs: Vec<SheetIncrementalDiff>,
        },
    }

    let has_delete_ops = wb
        .biff8_row_ops
        .iter()
        .any(|op| matches!(op, BiffRowOp::DeleteRows { count, .. } if *count > 0));

    let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let mut base_has_formulas = false;
    let mut auto_calc = !wb.calc_manual;
    for s1 in &wb.sheets {
        if let Some(&sub_idx) = layout.sheet_by_name.get(&s1.name) {
            let start = layout.substreams[sub_idx].range.start;
            worksheet_records(data, start, |id, r| {
                if id == 0x000d {
                    auto_calc &= word(&data[r], 0)? == 1;
                } else if id == 6 {
                    base_has_formulas = true;
                }
                Ok(())
            })?;
        }
    }

    let execute_with_pin =
        |pin_bottom_on_delete: bool,
         in_mem_cfb: &mut Option<Vec<u8>>,
         staged_on_disk: &mut bool|
         -> std::result::Result<([u8; 32], u64), (anyhow::Error, bool)> {
        let build_plan = |candidate_base: &Workbook, candidate_diag: &LoadDiag| -> Result<StructuralPlan> {
            let (mut expected_base, inserted_rows, style_origins) =
                replay_row_ops(candidate_base, wb, pin_bottom_on_delete)?;
            check_wb_struct_invariants(&expected_base, candidate_diag)?;
            let restored = reconcile_restored_links(candidate_base, &mut expected_base, wb);

            // Try pure M3 single-pass first.
            let mut pure_edits = Vec::with_capacity(wb.sheets.len());
            let mut pure_ok = true;
            for (si, (s_exp, s_act)) in expected_base.sheets.iter().zip(&wb.sheets).enumerate() {
                let def_row_px = layout
                    .sheet_by_name
                    .get(&s_act.name)
                    .and_then(|&idx| worksheet_default_row_px(data, layout.substreams[idx].range.start));
                match structural_changes(&expected_base, wb, si, s_exp, s_act, def_row_px, &inserted_rows[si]) {
                    Ok(m) => pure_edits.push(m),
                    Err(_) => {
                        pure_ok = false;
                        break;
                    }
                }
            }
            if pure_ok {
                return Ok(StructuralPlan::PureM3 {
                    sheet_edits: pure_edits,
                    style_origins,
                    restored,
                });
            }

            // Compose Stage A (biff8_structural row ops + table-synthesized inserted-row cells)
            // with Stage B (Phase 2 incremental patcher for styles, existing/new formulas, layout, merges, notes).
            let mut phase2_diffs = Vec::with_capacity(wb.sheets.len());
            let mut stage_a_edits: Vec<HashMap<Pos, StructuralCellEdit>> =
                Vec::with_capacity(wb.sheets.len());
            for (si, (s_exp, s_act)) in expected_base.sheets.iter().zip(&wb.sheets).enumerate() {
                let def_row_px = layout
                    .sheet_by_name
                    .get(&s_act.name)
                    .and_then(|&idx| worksheet_default_row_px(data, layout.substreams[idx].range.start));
                let diff = diff_sheet_incremental(&expected_base, wb, s_exp, s_act, def_row_px)?;
                let range_names = crate::xls_array::RangeNames::new(&expected_base);
                let mut synth = HashMap::new();
                for (pos, c) in s_exp.iter_views() {
                    if inserted_rows[si].contains(&pos.row) {
                        if let Some(formula) = c.formula() {
                            synth.insert(
                                (pos.row, pos.col),
                                StructuralCellEdit::Formula {
                                    formula: formula.to_owned(),
                                    array: crate::xls_array::scalar_needs_array(
                                        &expected_base, &range_names, si, (pos.row, pos.col), formula,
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
                stage_a_edits.push(synth);
                phase2_diffs.push(diff);
            }
            Ok(StructuralPlan::ComposedPhase2 {
                expected_base: Box::new(expected_base),
                stage_a_edits,
                style_origins,
                restored,
                phase2_diffs,
            })
        };

        let (plan, used_fast_loader) = match build_plan(base, diag) {
            Ok(p) => (p, used_fast_loader),
            Err(primary_err) if used_fast_loader => {
                if ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), staged_on_disk).is_ok()
                    && let Ok((fb_base, fb_diag)) = super::load_rust(staged, None)
                    && let Ok(p) = build_plan(&fb_base, &fb_diag)
                {
                    (p, false)
                } else {
                    return Err((primary_err, false));
                }
            }
            Err(err) => return Err((err, false)),
        };

        match plan {
            StructuralPlan::PureM3 {
                sheet_edits,
                style_origins,
                restored,
            } => {
                let has_formulas = base_has_formulas
                    || sheet_edits.iter().any(|m| {
                        m.values()
                            .any(|e| matches!(e, StructuralCellEdit::Formula { .. }))
                    });
                if has_formulas {
                    if !auto_calc {
                        return Err((anyhow::anyhow!("手动计算工作簿不能保证缓存更新"), false));
                    }
                    if layout.recalc_malformed {
                        return Err((anyhow::anyhow!("缺少可验证的自动重算记录"), false));
                    }
                }
                match crate::biff8_structural::apply_row_ops_to_stream_with_style_origins(
                    data,
                    &wb.biff8_row_ops,
                    &sheet_names,
                    &sheet_edits,
                    &style_origins,
                    has_formulas,
                    pin_bottom_on_delete,
                ) {
                    Ok(stream) => {
                        let mut expected = patch_restored_links(stream, restored)
                            .map_err(|e| (e, false))?;
                        let post_layout = WorkbookLayout::parse(&expected)
                            .map_err(|e| (e, false))?;
                        meta::apply_fixed_view_visibility_to_stream(
                            &mut expected,
                            &post_layout,
                            Some(base),
                            wb,
                        )
                        .map_err(|e| (e, false))?;
                        expected = crate::biff8_results::refresh(expected, &post_layout, wb)
                            .map_err(|e| (e, false))?;
                        let committed = commit_cfb_workbook_stream(
                            staged,
                            part,
                            &expected,
                            None,
                            in_mem_cfb,
                            staged_on_disk,
                        )
                        .map_err(|e| (e, true))?;
                        let empty_diffs = vec![SheetIncrementalDiff::default(); wb.sheets.len()];
                        let empty_proj = vec![HashMap::new(); wb.sheets.len()];
                        verify_incremental_roundtrip(
                            staged,
                            &expected,
                            wb,
                            &empty_diffs,
                            &empty_proj,
                            used_fast_loader,
                            in_memory_limit,
                            true,
                            committed.as_ref().map(|(b, d)| (b.as_slice(), *d)),
                            false,
                        )
                        .map_err(|e| (e, true))
                    }
                    Err(m3_err) => {
                        // If M3 failed only because an inserted-row formula needed a new EXTERNSHEET
                        // or _xlfn.* stub, fall back to Stage A (empty user edits) + Stage B Phase 2!
                        let (mut expected_base, inserted_rows, _) =
                            replay_row_ops(base, wb, pin_bottom_on_delete)
                                .map_err(|e| (e, false))?;
                        let restored2 = reconcile_restored_links(base, &mut expected_base, wb);
                        let mut stage_a_edits = Vec::with_capacity(wb.sheets.len());
                        let mut phase2_diffs = Vec::with_capacity(wb.sheets.len());
                        for (si, (s_exp, s_act)) in
                            expected_base.sheets.iter().zip(&wb.sheets).enumerate()
                        {
                            let def_row_px = layout.sheet_by_name.get(&s_act.name).and_then(|&idx| {
                                worksheet_default_row_px(data, layout.substreams[idx].range.start)
                            });
                            let Ok(diff) =
                                diff_sheet_incremental(&expected_base, wb, s_exp, s_act, def_row_px)
                            else {
                                return Err((m3_err, false));
                            };
                            let range_names = crate::xls_array::RangeNames::new(&expected_base);
                            let mut synth = HashMap::new();
                            for (pos, c) in s_exp.iter_views() {
                                if inserted_rows[si].contains(&pos.row) {
                                    if let Some(formula) = c.formula() {
                                        synth.insert(
                                            (pos.row, pos.col),
                                            StructuralCellEdit::Formula {
                                                formula: formula.to_owned(),
                                                array: crate::xls_array::scalar_needs_array(
                                                    &expected_base, &range_names, si, (pos.row, pos.col), formula,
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
                            stage_a_edits.push(synth);
                            phase2_diffs.push(diff);
                        }
                        if !phase2_diffs.iter().any(|d| d.has_formula_edits) {
                            return Err((m3_err, false));
                        }
                        let post_struct =
                            crate::biff8_structural::apply_row_ops_to_stream_with_style_origins(
                                data,
                                &wb.biff8_row_ops,
                                &sheet_names,
                                &stage_a_edits,
                                &style_origins,
                                has_formulas,
                                pin_bottom_on_delete,
                            )
                            .map_err(|e| (e, false))?;
                        let post_struct = patch_restored_links(post_struct, restored2)
                            .map_err(|e| (e, false))?;
                        let post_layout = WorkbookLayout::parse(&post_struct)
                            .map_err(|e| (e, false))?;
                        apply_phase2_incremental(
                            staged,
                            part,
                            &post_struct,
                            &post_layout,
                            &expected_base,
                            wb,
                            &phase2_diffs,
                            used_fast_loader,
                            in_memory_limit,
                            true,
                            has_formulas,
                            in_mem_cfb,
                            staged_on_disk,
                        )
                        .map_err(|e| (e, true))
                    }
                }
            }
            StructuralPlan::ComposedPhase2 {
                expected_base,
                stage_a_edits,
                style_origins,
                restored,
                phase2_diffs,
            } => {
                let has_formulas = base_has_formulas
                    || phase2_diffs.iter().any(|d| d.has_formula_edits)
                    || stage_a_edits.iter().any(|m| {
                        m.values()
                            .any(|e| matches!(e, StructuralCellEdit::Formula { .. }))
                    });
                if has_formulas {
                    if !auto_calc {
                        return Err((anyhow::anyhow!("手动计算工作簿不能保证缓存更新"), false));
                    }
                    if layout.recalc_malformed {
                        return Err((anyhow::anyhow!("缺少可验证的自动重算记录"), false));
                    }
                }
                let post_struct =
                    crate::biff8_structural::apply_row_ops_to_stream_with_style_origins(
                        data,
                        &wb.biff8_row_ops,
                        &sheet_names,
                        &stage_a_edits,
                        &style_origins,
                        has_formulas,
                        pin_bottom_on_delete,
                    )
                    .map_err(|e| (e, false))?;
                let post_struct = patch_restored_links(post_struct, restored)
                    .map_err(|e| (e, false))?;
                let post_layout = WorkbookLayout::parse(&post_struct)
                    .map_err(|e| (e, false))?;
                apply_phase2_incremental(
                    staged,
                    part,
                    &post_struct,
                    &post_layout,
                    &expected_base,
                    wb,
                    &phase2_diffs,
                    used_fast_loader,
                    in_memory_limit,
                    true,
                    has_formulas,
                    in_mem_cfb,
                    staged_on_disk,
                )
                .map_err(|e| (e, true))
            }
        }
    };

    match execute_with_pin(false, in_mem_cfb, staged_on_disk) {
        Ok(res) => Ok(res),
        Err((err, false)) if has_delete_ops => match execute_with_pin(true, in_mem_cfb, staged_on_disk) {
            Ok(res) => Ok(res),
            Err(_) => Err(err),
        },
        Err((err, _)) => Err(err),
    }
}

struct Biff8BaselineEntry {
    digest: [u8; 32],
    wb: Workbook,
    diag: LoadDiag,
    complete: bool,
    approx_bytes: usize,
}

const BIFF8_BASELINE_MAX_ENTRIES: usize = 4;
const BIFF8_BASELINE_MAX_BYTES: usize = 256 * 1024 * 1024;

#[cfg(not(test))]
fn with_baseline_cache<R>(f: impl FnOnce(&mut Vec<Biff8BaselineEntry>) -> R) -> R {
    static CACHE: std::sync::Mutex<Vec<Biff8BaselineEntry>> = std::sync::Mutex::new(Vec::new());
    f(&mut CACHE.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Each test thread has its own cache: `.xls` tests running in parallel would otherwise evict
/// the few entries which a cache test is about to look up.
#[cfg(test)]
fn with_baseline_cache<R>(f: impl FnOnce(&mut Vec<Biff8BaselineEntry>) -> R) -> R {
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<Biff8BaselineEntry>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    CACHE.with(|cache| f(&mut cache.borrow_mut()))
}

fn estimate_biff8_baseline_bytes(wb: &Workbook) -> usize {
    wb.sheets
        .iter()
        .map(|s| s.len().saturating_mul(32) + s.styles.len().saturating_mul(8))
        .sum::<usize>()
        .max(4096)
}

/// Cache a CoW baseline snapshot keyed by the `.xls` file's SHA-256 digest so
/// `biff8::stage` can share immutable `Arc<ColSlab>`s with the live workbook
/// and skip unchanged sheets/columns in O(1) via `Arc::ptr_eq`.
pub(crate) fn cache_baseline(digest: [u8; 32], wb: &Workbook, diag: &LoadDiag, complete: bool) {
    let approx_bytes = estimate_biff8_baseline_bytes(wb);
    if approx_bytes > BIFF8_BASELINE_MAX_BYTES {
        return;
    }
    let mut snap = wb.clone();
    snap.biff8_source = Some(digest);
    snap.biff8_row_ops.clear();
    snap.pivot_shifts.clear();
    snap.chart_edits.clear();
    snap.pivot_calc_fields.clear();
    snap.pivots_removed_parts.clear();
    // The incremental baseline models the on-disk grid, before adopting
    // validated SXVIEWs. The object writer separately verifies their ranges.
    if snap.sheets.iter().any(|s| s.biff8_imports.is_some()) {
        snap.pivots.clear();
    }
    snap.protection_dirty = false;
    snap.file_sharing_dirty = false;
    snap.links_removed = false;
    snap.names_dirty = false;
    snap.active_sheet_dirty = false;
    snap.dirty = false;
    let entry = Biff8BaselineEntry {
        digest,
        wb: snap,
        diag: diag.clone(),
        complete,
        approx_bytes,
    };
    with_baseline_cache(|entries| {
        entries.retain(|e| e.digest != digest);
        entries.push(entry);
        while entries.len() > BIFF8_BASELINE_MAX_ENTRIES
            || entries.iter().map(|e| e.approx_bytes).sum::<usize>() > BIFF8_BASELINE_MAX_BYTES
        {
            if entries.len() <= 1 {
                break;
            }
            entries.remove(0);
        }
    });
}

fn evict_baseline(digest: [u8; 32]) {
    with_baseline_cache(|entries| {
        entries.retain(|e| e.digest != digest);
    });
}

fn lookup_baseline(digest: [u8; 32]) -> Option<(Workbook, LoadDiag, bool)> {
    with_baseline_cache(|entries| {
        let pos = entries.iter().position(|e| e.digest == digest)?;
        let entry = entries.remove(pos);
        let out = (entry.wb.clone(), entry.diag.clone(), entry.complete);
        entries.push(entry);
        Some(out)
    })
}

#[cfg(test)]
pub(crate) fn clear_baseline_cache_for_test() {
    with_baseline_cache(Vec::clear);
}

#[path = "biff8_native_meta.rs"]
mod meta;
#[path = "biff8_axis_styles.rs"]
mod axis_styles;
#[path = "biff8_column_ops.rs"]
mod column_ops;
#[path = "biff8_objects.rs"]
pub(super) mod objects;
#[path = "biff8_sheet_order.rs"]
mod sheet_order;
#[path = "biff8_links.rs"]
pub(super) mod links;
#[path = "biff8_pivot_storage.rs"]
mod pivot_storage;

fn check_original(wb: &Workbook, base: &Workbook, diag: &LoadDiag) -> Result<()> {
    meta::ensure_biff8_wb_invariants(wb, base, diag, false)
}

/// Only a continuation of a source outline pushed past IV can be clipped.
/// Trace each such column back through the plan about to be applied to the
/// verified source. A newly inserted column has no predecessor.
fn project_column_outlines(
    wb: &Workbook,
    base: &Workbook,
    plan: &column_ops::ColumnPlan,
) -> Result<Option<Workbook>> {
    const IV: u32 = u8::MAX as u32;
    let mut projected = None;
    for (sheet_idx, sh) in wb.sheets.iter().enumerate() {
        let Some(&last) = sh.col_levels.keys().max().filter(|&&c| c > IV) else { continue };
        let source = sh.biff8_origin
            .filter(|(digest, _)| Some(*digest) == wb.biff8_source)
            .and_then(|(_, slot)| base.sheets.get(slot))
            .context("无法核验越界分组的原工作表，请另存为 .xlsx")?;
        let inverse: Vec<_> = plan.iter().rev()
            .filter(|(name, _)| name == &sh.name)
            .map(|(_, shift)| crate::transform::CoordTransform::AxisShift {
                sheet_idx,
                axis: crate::refs::Axis::Col,
                at: shift.at,
                n: shift.count,
                delete: !shift.delete,
                band: None,
            })
            .collect();
        ensure!(
            last - IV <= source.col_levels.len() as u32
                && sh.col_levels.contains_key(&IV)
                && (IV + 1..=last).all(|col| {
                    inverse.iter().try_fold(col, |c, shift| shift.map_index(c))
                        .and_then(|old| source.col_levels.get(&old))
                        .is_some_and(|level| sh.col_levels.get(&col) == Some(level))
                }),
            "工作表「{}」的列分组超出 .xls 的最后一列（IV），请另存为 .xlsx", sh.name
        );
        let book = projected.get_or_insert_with(|| wb.clone());
        book.sheets[sheet_idx].col_levels.retain(|&c, _| c <= IV);
    }
    Ok(projected)
}

pub(super) fn stage(source: &Path, staged: &Path, wb: &Workbook) -> Result<([u8; 32], u64)> {
    let trimmed = crate::xls_layout::within_xls_columns(wb)?;
    let wb = trimmed.as_ref().unwrap_or(wb);
    ensure!(
        !wb.sheets.iter().any(crate::xls_layout::layout_exceeds_iv),
        "列宽、隐藏列或样式超出旧版 .xls 的最后一列（IV），请另存为 .xlsx"
    );
    if !wb.biff8_row_ops.iter().any(|op| op.is_column()) {
        return stage_with_columns(source, staged, wb, None);
    }
    let live = column_ops::without_column_ops(wb);
    let mut first = None;
    for plan in column_ops::plans(wb)? {
        // Every attempt starts from the source file again.
        match stage_with_columns(source, staged, &live, Some(&plan)) {
            Ok(done) => return Ok(done),
            Err(err) => first = first.or(Some(err)),
        }
    }
    Err(first.context("没有可写回的整列操作")?)
}

fn stage_with_columns(
    source: &Path,
    staged: &Path,
    wb: &Workbook,
    mut plan: Option<&column_ops::ColumnPlan>,
) -> Result<([u8; 32], u64)> {
    const IN_MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
    let src_len = std::fs::metadata(source)?.len();
    let mut in_mem_cfb: Option<Vec<u8>> = None;
    let mut staged_on_disk = false;
    let (src_digest, part, mut data, has_vba) = if src_len <= IN_MEMORY_LIMIT {
        let src_bytes = std::fs::read(source)?;
        let src_digest: [u8; 32] = Sha256::digest(&src_bytes).into();
        ensure!(wb.biff8_source == Some(src_digest), "来源已被其他进程修改");
        let (part, data, has_vba) = workbook_stream_from_bytes(&src_bytes)?;
        in_mem_cfb = Some(src_bytes);
        (src_digest, part, data, has_vba)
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
        staged_on_disk = true;
        let copied_digest: [u8; 32] = hasher.finalize().into();
        ensure!(wb.biff8_source == Some(copied_digest), "来源已被其他进程修改");
        let (part, data, has_vba) = workbook_stream(staged)?;
        (copied_digest, part, data, has_vba)
    };

    let mut layout = WorkbookLayout::parse(&data)?;
    // Prefer the CoW baseline cached on open/previous save (shares immutable
    // `Arc<ColSlab>`s with `wb`, activating the O(1) `Arc::ptr_eq` fast path
    // and skipping unchanged sheets without re-parsing the entire `.xls`).
    let catalog = objects::read_catalog(staged, in_mem_cfb.as_deref(), &data)?;
    // Reports and renamed or moved worksheets are taken apart first; see `objects::stage`.
    let moved_columns = plan.is_some();
    let mut projected = None;
    if catalog.is_none() && !objects::moves_columns_later(wb, &layout) && let Some(plan) = plan.take() {
        layout.ensure_relocatable()?;
        check_relocatable_cfb_source(staged, in_mem_cfb.as_deref(), &data, &layout)?;
        let (base, _, _) = load_biff_fast_for_stage(staged, &data, has_vba)?
            .context("原件包含未完整解析的公式，无法写回插入或删除的列，请另存为 .xlsx")?;
        projected = project_column_outlines(wb, &base, plan)?;
        data = column_ops::move_columns(&data, &base, plan)?;
        layout = WorkbookLayout::parse(&data)?;
        if let Some((bytes, _)) = commit_cfb_workbook_stream(
            staged, part, &data, None, &mut in_mem_cfb, &mut staged_on_disk,
        )? {
            in_mem_cfb = Some(bytes);
        }
    }

    let wb = projected.as_ref().unwrap_or(wb);
    let check_wb_invariants = |base: &Workbook, diag: &LoadDiag| check_original(wb, base, diag);

    // Strict scalar-only check used solely to detect when `biff8_row_ops` was undone back to baseline.
    let collect_strict_scalar_changes = |base: &Workbook| -> Result<Vec<HashMap<Pos, Value>>> {
        let mut per_sheet = Vec::with_capacity(base.sheets.len());
        for (s0, s1) in base.sheets.iter().zip(&wb.sheets) {
            let def_row_px = layout
                .sheet_by_name
                .get(&s1.name)
                .and_then(|&idx| worksheet_default_row_px(&data, layout.substreams[idx].range.start));
            per_sheet.push(changes(base, wb, s0, s1, def_row_px)?);
        }
        Ok(per_sheet)
    };

    let collect_incremental_diffs = |base: &Workbook| -> Result<Vec<SheetIncrementalDiff>> {
        let style_equiv = StyleEquiv::new(&base.styles, &wb.styles);
        let pairs: Vec<(usize, Option<f32>)> = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(si, s1)| {
                let def_row_px = layout
                    .sheet_by_name
                    .get(&s1.name)
                    .and_then(|&idx| worksheet_default_row_px(&data, layout.substreams[idx].range.start));
                (si, def_row_px)
            })
            .collect();
        if pairs.len() >= 2 {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let slots: Vec<std::sync::Mutex<Option<Result<SheetIncrementalDiff>>>> = (0..pairs.len())
                .map(|_| std::sync::Mutex::new(None))
                .collect();
            crate::formula::pool::run_parallel(pairs.len().min(8), |_| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= pairs.len() {
                    break;
                }
                let (si, def_row_px) = pairs[idx];
                let res = diff_sheet_incremental_with_equiv(
                    base,
                    wb,
                    &base.sheets[si],
                    &wb.sheets[si],
                    def_row_px,
                    &style_equiv,
                );
                *slots[idx].lock().unwrap() = Some(res);
            });
            slots
                .into_iter()
                .map(|s| s.into_inner().unwrap().expect("diff slot populated"))
                .collect()
        } else {
            pairs
                .into_iter()
                .map(|(si, def_row_px)| {
                    diff_sheet_incremental_with_equiv(
                        base,
                        wb,
                        &base.sheets[si],
                        &wb.sheets[si],
                        def_row_px,
                        &style_equiv,
                    )
                })
                .collect()
        }
    };

    // The normal cached model can contain rehydrated threads and reports. The
    // object writer needs the original BIFF8 grid with the actual NOTE bodies.
    let cached_baseline = if catalog.is_none() && !moved_columns { lookup_baseline(src_digest) } else { None };
    let cached_hit = cached_baseline.is_some();
    let fast_loaded = match cached_baseline {
        Some(hit) => Some(hit),
        None => load_biff_fast_for_stage(staged, &data, has_vba)?,
    };

    if catalog.is_some() || plan.is_some() || objects::needs_extension(wb, &layout, fast_loaded.as_ref().map(|b| &b.0)) {
        let (base, diag, complete) = fast_loaded.context("原件包含未完整解析的公式，无法写回 .xls 对象，请另存为 .xlsx")?;
        ensure!(complete, "原文件存在未完整解析的格式或数据，无法安全写回 .xls 对象");
        let projected = match plan {
            Some(steps) => project_column_outlines(wb, &base, steps)?,
            None => None,
        };
        return objects::stage(
            staged, part, data, layout, projected.as_ref().unwrap_or(wb), base, diag, catalog, in_mem_cfb, plan,
        ).context("无法原包写回 .xls 工作表、透视表或批注");
    }

    // If whole-row structural ops were recorded (InsertRows / DeleteRows), verify whether they
    // were undone back to baseline scalar edits; otherwise dispatch to structural (+ Phase 2) pipeline.
    if !wb.biff8_row_ops.is_empty() {
        let scalar_matches = fast_loaded.as_ref().is_some_and(|(fb, fd, _)| {
            check_wb_invariants(fb, fd).is_ok() && collect_strict_scalar_changes(fb).is_ok()
        });
        if !scalar_matches {
            if let Some((ref fast_base, ref fast_diag, fast_complete)) = fast_loaded {
                ensure!(
                    fast_complete,
                    "原文件存在未完整解析的字符格式或单元格值，无法原包结构写回，请另存副本"
                );
                match stage_structural_row_ops(
                    staged,
                    part,
                    &data,
                    &layout,
                    wb,
                    fast_base,
                    fast_diag,
                    true,
                    IN_MEMORY_LIMIT,
                    &mut in_mem_cfb,
                    &mut staged_on_disk,
                ) {
                    Ok(out) => return Ok(out),
                    Err(err) if cached_hit => {
                        evict_baseline(src_digest);
                        // The failed attempt may already have committed its stream and grown
                        // the WPS XF table. Retry from the untouched source.
                        restore_pristine_stage(
                            source,
                            staged,
                            src_digest,
                            src_len <= IN_MEMORY_LIMIT,
                            &mut in_mem_cfb,
                            &mut staged_on_disk,
                        )?;
                        if let Some((re_base, re_diag, re_complete)) =
                            load_biff_fast_for_stage(staged, &data, has_vba)?
                        {
                            ensure!(
                                re_complete,
                                "原文件存在未完整解析的字符格式或单元格值，无法原包结构写回，请另存副本"
                            );
                            let out = stage_structural_row_ops(
                                staged,
                                part,
                                &data,
                                &layout,
                                wb,
                                &re_base,
                                &re_diag,
                                true,
                                IN_MEMORY_LIMIT,
                                &mut in_mem_cfb,
                                &mut staged_on_disk,
                            )?;
                            return Ok(out);
                        }
                        return Err(err);
                    }
                    Err(err) => return Err(err),
                }
            }
            ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), &mut staged_on_disk)?;
            let (fb_base, fb_diag) = super::load_rust(staged, None)?;
            if !(check_wb_invariants(&fb_base, &fb_diag).is_ok()
                && collect_strict_scalar_changes(&fb_base).is_ok())
            {
                let out = stage_structural_row_ops(
                    staged,
                    part,
                    &data,
                    &layout,
                    wb,
                    &fb_base,
                    &fb_diag,
                    false,
                    IN_MEMORY_LIMIT,
                    &mut in_mem_cfb,
                    &mut staged_on_disk,
                )?;
                return Ok(out);
            }
        }
    }

    let (base, base_diag, base_complete, diffs, used_fast_loader) = match fast_loaded {
        Some((fast_base, fast_diag, fast_complete)) => {
            match check_wb_invariants(&fast_base, &fast_diag) {
                Ok(()) => match collect_incremental_diffs(&fast_base) {
                    Ok(d) => (fast_base, fast_diag, fast_complete, d, true),
                    Err(fast_err) => {
                        // On a cached baseline miss/mismatch, retry with fresh fast parse first,
                        // then fall back to `load_rust`.
                        if cached_hit {
                            if let Ok(Some((re_base, re_diag, re_complete))) =
                                load_biff_fast_for_stage(staged, &data, has_vba)
                                && check_wb_invariants(&re_base, &re_diag).is_ok()
                                && let Ok(d) = collect_incremental_diffs(&re_base)
                            {
                                (re_base, re_diag, re_complete, d, true)
                            } else if ensure_staged_on_disk(
                                staged,
                                in_mem_cfb.as_deref(),
                                &mut staged_on_disk,
                            )
                            .is_ok()
                                && let Ok((fb_base, fb_diag)) = super::load_rust(staged, None)
                                && check_wb_invariants(&fb_base, &fb_diag).is_ok()
                                && let Ok(d) = collect_incremental_diffs(&fb_base)
                            {
                                (fb_base, fb_diag, false, d, false)
                            } else {
                                return Err(fast_err);
                            }
                        } else if ensure_staged_on_disk(
                            staged,
                            in_mem_cfb.as_deref(),
                            &mut staged_on_disk,
                        )
                        .is_ok()
                            && let Ok((fb_base, fb_diag)) = super::load_rust(staged, None)
                            && check_wb_invariants(&fb_base, &fb_diag).is_ok()
                            && let Ok(d) = collect_incremental_diffs(&fb_base)
                        {
                            (fb_base, fb_diag, false, d, false)
                        } else {
                            return Err(fast_err);
                        }
                    }
                },
                Err(wb_err) => {
                    if cached_hit
                        && let Ok(Some((re_base, re_diag, re_complete))) =
                            load_biff_fast_for_stage(staged, &data, has_vba)
                    {
                        match check_wb_invariants(&re_base, &re_diag) {
                            Ok(()) => {
                                let d = collect_incremental_diffs(&re_base)?;
                                (re_base, re_diag, re_complete, d, true)
                            }
                            Err(re_err) => {
                                ensure_staged_on_disk(
                                    staged,
                                    in_mem_cfb.as_deref(),
                                    &mut staged_on_disk,
                                )?;
                                let (fb_base, fb_diag) = super::load_rust(staged, None)?;
                                if check_wb_invariants(&fb_base, &fb_diag).is_err() {
                                    return Err(re_err);
                                }
                                let d = collect_incremental_diffs(&fb_base)?;
                                (fb_base, fb_diag, false, d, false)
                            }
                        }
                    } else {
                        ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), &mut staged_on_disk)?;
                        let (fb_base, fb_diag) = super::load_rust(staged, None)?;
                        if check_wb_invariants(&fb_base, &fb_diag).is_err() {
                            return Err(wb_err);
                        }
                        let d = collect_incremental_diffs(&fb_base)?;
                        (fb_base, fb_diag, false, d, false)
                    }
                }
            }
        }
        None => {
            ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), &mut staged_on_disk)?;
            let (fb_base, fb_diag) = super::load_rust(staged, None)?;
            check_wb_invariants(&fb_base, &fb_diag)?;
            let d = collect_incremental_diffs(&fb_base)?;
            (fb_base, fb_diag, false, d, false)
        }
    };

    // If ANY sheet has Phase 2 incremental edits (formulas, styles, row/col layout, merges,
    // freeze, zoom, note text), run the full Phase 2 incremental patcher directly.
    let all_pure_constant = diffs.iter().all(SheetIncrementalDiff::is_pure_constant);
    if !all_pure_constant || moved_columns {
        let (final_digest, staged_len, reloaded_baseline) =
            match apply_phase2_incremental_with_baseline(
                staged,
                part,
                &data,
                &layout,
                &base,
                wb,
                &diffs,
                used_fast_loader,
                IN_MEMORY_LIMIT,
                moved_columns,
                false,
                &mut in_mem_cfb,
                &mut staged_on_disk,
            ) {
                Ok(res) => res,
                Err(_) if cached_hit => {
                    // Stale or unprojected cached baseline may have hidden style/value drift;
                    // evict it, restore the pristine source, and retry once with a fresh parse.
                    evict_baseline(src_digest);
                    restore_pristine_stage(
                        source,
                        staged,
                        src_digest,
                        src_len <= IN_MEMORY_LIMIT,
                        &mut in_mem_cfb,
                        &mut staged_on_disk,
                    )?;
                    let (re_base, re_diag, re_complete, re_fast) = if let Some((fb, fd, fc)) =
                        load_biff_fast_for_stage(staged, &data, has_vba)?
                    {
                        if check_wb_invariants(&fb, &fd).is_ok() {
                            (fb, fd, fc, true)
                        } else {
                            ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), &mut staged_on_disk)?;
                            let (rb, rd) = super::load_rust(staged, None)?;
                            check_wb_invariants(&rb, &rd)?;
                            (rb, rd, false, false)
                        }
                    } else {
                        ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), &mut staged_on_disk)?;
                        let (rb, rd) = super::load_rust(staged, None)?;
                        check_wb_invariants(&rb, &rd)?;
                        (rb, rd, false, false)
                    };
                    let re_diffs = collect_incremental_diffs(&re_base)?;
                    let (d, len, rt_opt) = apply_phase2_incremental_with_baseline(
                        staged,
                        part,
                        &data,
                        &layout,
                        &re_base,
                        wb,
                        &re_diffs,
                        re_fast,
                        IN_MEMORY_LIMIT,
                        moved_columns,
                        false,
                        &mut in_mem_cfb,
                        &mut staged_on_disk,
                    )?;
                    if let Some((rt_wb, rt_diag, rt_comp)) = rt_opt {
                        cache_baseline(d, &rt_wb, &rt_diag, rt_comp);
                    } else {
                        cache_baseline(d, wb, &re_diag, re_complete);
                    }
                    return Ok((d, len));
                }
                Err(err) => return Err(err),
            };
        if let Some((rt_wb, rt_diag, rt_comp)) = reloaded_baseline {
            cache_baseline(final_digest, &rt_wb, &rt_diag, rt_comp);
        } else {
            cache_baseline(final_digest, wb, &base_diag, base_complete);
        }
        return Ok((final_digest, staged_len));
    }

    // Pure constant-cell edits: preserve the fast M0/M1a fixed-length in-place path (works even
    // on non-relocatable CFB containers and non-indexed VBA templates for fixed-size edits),
    // escalating to M1b row-block relocation when cell lengths/types change.
    let mut sheet_changes: Vec<HashMap<Pos, Value>> =
        diffs.iter().map(SheetIncrementalDiff::as_const_map).collect();

    let mut reloc_checked: Option<Result<(), String>> = None;
    let mut ensure_can_relocate = || -> Result<()> {
        if reloc_checked.is_none() {
            let res = (|| -> Result<()> {
                layout.ensure_relocatable()?;
                check_relocatable_cfb_source(staged, in_mem_cfb.as_deref(), &data, &layout)?;
                Ok(())
            })();
            reloc_checked = Some(res.map_err(|e| format!("{e:#}")));
        }
        match reloc_checked.as_ref().unwrap() {
            Ok(()) => Ok(()),
            Err(msg) => bail!("{msg}"),
        }
    };

    let mut sst_appender = LazySstAppender::new(&data, &layout);
    let legacy_layout = LazyLegacySst::new(&data, &layout);
    let mut sheet_rewrites: Vec<SheetRewrite> = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut has_formulas = false;
    let mut auto_calc = !wb.calc_manual;
    let mut any_edit = false;
    let mut any_replaced = false;
    let mut legacy_new_text = Vec::new();
    let mut legacy_reused = HashSet::new();

    for (((s0, s1), changed), diff) in base
        .sheets
        .iter()
        .zip(&wb.sheets)
        .zip(sheet_changes.iter_mut())
        .zip(diffs.iter())
    {
        let editing = !changed.is_empty();
        let Some(&sub_idx) = layout.sheet_by_name.get(&s1.name) else {
            ensure!(!editing, "只支持普通工作表");
            continue;
        };
        let info = &layout.substreams[sub_idx];
        let start = info.range.start;

        if editing {
            let pivot_rects = worksheet_pivot_rects(&data, start)?;
            ensure_outside_pivot_rects(&s1.name, &pivot_rects, &s0.merges, diff)?;
        }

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
                    if let Some(target) = sst_appender
                        .get()
                        .and_then(|sst| sst.find_plain(s.as_ref()))
                    {
                        tentative_legacy_reused.push(target);
                        tentative_patches.push((r.start - start + 6, target.to_le_bytes().to_vec()));
                    } else if ensure_can_relocate().is_ok() && sst_appender.get().is_some() {
                        tentative_sst_interns.push((r.start - start + 6, s.as_ref().to_owned()));
                    } else {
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
            if ensure_can_relocate().is_err() {
                return Err(
                    inplace_err.unwrap_or_else(|| anyhow::anyhow!("找不到可写的原单元格记录"))
                );
            }
            let rewritten = super::biff8_rowblock::rewrite_worksheet(
                &data[info.range.clone()],
                changed,
                Some(&layout.xf_locked),
                &mut |s| {
                    let sst = sst_appender.get_mut().context("无法构建共享字符串表")?;
                    sst.intern(s)
                },
            )?;
            if rewritten.sst_ref_delta != 0 {
                let sst = sst_appender.get_mut().context("无法构建共享字符串表")?;
                sst.adjust_total_refs(rewritten.sst_ref_delta);
            }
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
                let sst = sst_appender.get_mut().context("无法构建共享字符串表")?;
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
        ensure_staged_on_disk(staged, in_mem_cfb.as_deref(), &mut staged_on_disk)?;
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
        ensure!(!layout.recalc_malformed, "缺少可验证的自动重算记录");
    }

    let has_orphaned_sst = if !legacy_reused.is_empty() && !any_replaced {
        let sst = sst_appender
            .get()
            .context("无法核实共享文本引用，不能安全清除原文本，请另存副本")?;
        !sst.is_dirty() && layout.has_newly_orphaned_sst(&data, sst, &sheet_rewrites)?
    } else {
        false
    };
    if has_orphaned_sst {
        ensure_can_relocate().context("无法安全清除失去引用的共享文本，请另存副本")?;
    }
    let needs_reloc = any_replaced || sst_appender.is_dirty() || has_orphaned_sst;
    let mut can_filter_unchanged = legacy_sst_edits.is_empty() && !has_orphaned_sst;
    let (expected, committed) = if needs_reloc {
        ensure_can_relocate()?;
        ensure!(
            legacy_sst_edits.is_empty(),
            "重定位与旧原位 SST 补丁不可混用"
        );
        let sst_opt = if sst_appender.is_dirty() || has_orphaned_sst {
            Some(sst_appender.get().context("无法构建共享字符串表")?)
        } else if layout.has_stale_extsst(&data) {
            // Rebuild the string block so the saved copy gets a correct index. If its strings
            // cannot be parsed, the original block is still copied verbatim.
            sst_appender.get()
        } else {
            sst_appender.get_loaded()
        };
        let mut reloc = layout.relocate_with_globals_opt(
            &data,
            sst_opt,
            &GlobalsAppend::default(),
            &sheet_rewrites,
            RelocOptions {
                reset_recalc_id: reset_recalc,
            },
        )?;
        meta::apply_fixed_view_visibility_to_stream(&mut reloc.bytes, &reloc.layout, Some(&base), wb)?;
        reloc.bytes = crate::biff8_results::refresh(reloc.bytes, &reloc.layout, wb)?;
        can_filter_unchanged &= !reloc.sst_slots_mutated;
        let committed = commit_cfb_workbook_stream(
            staged,
            part,
            &reloc.bytes,
            None,
            &mut in_mem_cfb,
            &mut staged_on_disk,
        )?;
        (reloc.bytes, committed)
    } else {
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
        edits.extend(meta::collect_fixed_view_visibility_edits(&data, &layout, Some(&base), wb)?);
        if reset_recalc
            && let Some(r) = layout.recalc_field.clone()
        {
            edits.push((r, vec![0; 4]));
        }
        let results = crate::biff8_results::plan(&data, &layout, wb)?;
        if results.changes_length() {
            ensure_can_relocate().context("更新公式文本缓存需要移动原包记录，当前工作簿无法安全写入")?;
            let mut expected = data;
            for (range, bytes) in edits {
                expected[range].copy_from_slice(&bytes);
            }
            let expected = crate::biff8_results::apply(expected, &layout, results)?;
            let committed = commit_cfb_workbook_stream(
                staged,
                part,
                &expected,
                None,
                &mut in_mem_cfb,
                &mut staged_on_disk,
            )?;
            (expected, committed)
        } else {
            edits.extend(results.fields);
            let committed = commit_cfb_inplace_edits(
                staged,
                part,
                &edits,
                &mut in_mem_cfb,
                &mut staged_on_disk,
            )?;
            let mut expected = data;
            for (range, bytes) in edits {
                expected[range].copy_from_slice(&bytes);
            }
            (expected, committed)
        }
    };

    let empty_proj = vec![HashMap::new(); wb.sheets.len()];
    let out = match verify_incremental_roundtrip(
        staged,
        &expected,
        wb,
        &diffs,
        &empty_proj,
        used_fast_loader,
        IN_MEMORY_LIMIT,
        false,
        committed.as_ref().map(|(b, d)| (b.as_slice(), *d)),
        can_filter_unchanged,
    ) {
        Ok(out) => out,
        Err(err) => {
            if cached_hit {
                evict_baseline(src_digest);
            }
            return Err(err);
        }
    };
    cache_baseline(out.0, wb, &base_diag, base_complete);
    Ok(out)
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

    fn write_native_outline_template(path: &Path, wb: &Workbook) {
        crate::xls_write::write(path, wb).unwrap();
        // Standard Office properties alone can still use the fresh writer.
        // A supported extra storage binds the source to its original container.
        let mut cf = cfb::open_rw(path).unwrap();
        cf.create_storage("/MsoDataStore").unwrap();
        cf.create_stream("/\u{5}SummaryInformation")
            .unwrap()
            .write_all(&[0u8; 64])
            .unwrap();
        cf.flush().unwrap();
    }

    fn insert_before_grouped_columns(path: &Path, grouped: bool) -> Workbook {
        let mut template = Workbook::new_blank();
        let sh = template.sheet_mut(0);
        sh.set(0, 2, crate::model::Cell { value: Value::Number(42.0), formula: None });
        if grouped {
            sh.col_levels.extend([(254, 1), (255, 1)]);
        }
        write_native_outline_template(path, &template);
        let mut wb = crate::xlsx::load(path).unwrap();
        assert!(is_original(&wb, path));
        crate::structural::apply_structural_wb(
            &mut wb, 0, &crate::structural::Structural::InsertCols { at: 1, n: 1 },
        );
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(42.0));
        assert!(wb.biff8_row_ops.iter().any(|op| op.is_column()));
        wb.dirty = true;
        wb
    }

    #[test]
    fn native_outline_refuses_new_or_changed_groups_beyond_iv_after_insertion() {
        let dir = tempfile::tempdir().unwrap();
        for grouped in [false, true] {
            let path = dir.path().join(format!("overflow-{grouped}.xls"));
            let mut wb = insert_before_grouped_columns(&path, grouped);
            let before = std::fs::read(&path).unwrap();
            let sh = wb.sheet_mut(0);
            if grouped {
                // A new nesting level on IW cannot be explained by the insertion.
                assert_eq!(sh.col_levels.insert(256, 2), Some(1));
            } else {
                // Group IV:IX after inserting one unrelated column at B.
                sh.col_levels.extend([(255, 1), (256, 1), (257, 1)]);
            }
            sh.layout_dirty = true;
            let error = stage(&path, &dir.path().join("staged.xls"), &wb).unwrap_err();
            assert!(format!("{error:#}").contains("列分组超出"), "{error:#}");
            assert!(crate::xlsx::save_atomic_with_receipt(&path, &wb).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(wb.dirty && wb.sheet(0).col_levels.contains_key(&256));
        }
    }

    #[test]
    fn native_outline_clips_verified_source_tail_and_preserves_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pushed.xls");
        let mut wb = insert_before_grouped_columns(&path, true);
        assert_eq!(wb.sheet(0).col_levels.get(&256), Some(&1));
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(receipt.biff8_source().is_some());
        assert!(cfb::open(&path).unwrap().exists("/MsoDataStore"));
        let committed = std::fs::read(&path).unwrap();
        for (col, level) in [(256, 2), (257, 1)] {
            let mut later = wb.clone();
            later.sheet_mut(0).col_levels.insert(col, level);
            receipt.adopt_document(&mut later, &path, true);
            assert!(later.dirty && later.sheet(0).layout_dirty);
            assert_eq!(later.sheet(0).col_levels.get(&col), Some(&level));
            assert!(crate::xlsx::save_atomic_with_receipt(&path, &later).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), committed);
        }

        receipt.adopt_document(&mut wb, &path, true);
        assert!(wb.biff8_row_ops.is_empty() && !wb.sheet(0).layout_dirty);
        assert_eq!(wb.sheet(0).col_levels.len(), 1);
        assert_eq!(wb.sheet(0).col_levels.get(&255), Some(&1));
        // A second save has no insertion journal. Memory must now match the disk.
        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheet(0).col_levels, wb.sheet(0).col_levels);
        assert_eq!(reopened.sheet(0).value(0, 3), Value::Number(42.0));
        crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(cfb::open(&path).unwrap().exists("/MsoDataStore"));
    }

    #[test]
    fn native_outline_receipt_allows_later_in_grid_groups_to_save_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("later-group.xls");
        let mut wb = insert_before_grouped_columns(&path, true);
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert_eq!(wb.sheet(0).col_levels.get(&256), Some(&1));

        // Group E:F while the insertion is being saved. Only the old IW fell off the grid.
        wb.sheet_mut(0).col_levels.extend([(4, 1), (5, 1)]);
        receipt.adopt_document(&mut wb, &path, true);
        assert!(wb.biff8_row_ops.is_empty() && wb.pivot_shifts.is_empty());
        assert!(wb.dirty && wb.sheet(0).layout_dirty);
        let expected = crate::model::CellMetadata::from([(4, 1), (5, 1), (255, 1)]);
        assert_eq!(wb.sheet(0).col_levels, expected);

        let next = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(next.biff8_source().is_some());
        next.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheet(0).layout_dirty);
        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheet(0).col_levels, expected);
        assert_eq!(reopened.sheet(0).value(0, 3), Value::Number(42.0));
        assert!(cfb::open(&path).unwrap().exists("/MsoDataStore"));
    }

    #[test]
    fn native_outline_edit_adds_changes_and_removes_gutters() {
        let dir = tempfile::tempdir().unwrap();
        let mut path = dir.path().join("template.xls");
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, crate::model::Cell { value: crate::model::Value::Number(42.0), formula: None });
        sh.rows.set(2, 42.0);
        sh.cols.set(2, 125.0);
        sh.hidden_rows_user.insert(2);
        sh.hidden_cols.insert(2);
        write_native_outline_template(&path, &wb);

        for level in [1u8, 3, 0] {
            let mut live = crate::xlsx::load(&path).unwrap();
            assert!(is_original(&live, &path));
            let sh = live.sheet_mut(0);
            let width = sh.cols.size(2);
            if level == 0 {
                sh.row_levels.clear();
                sh.col_levels.clear();
            } else {
                sh.row_levels.extend([(1, 1), (2, level), (3, 1)]);
                sh.col_levels.extend([(1, 1), (2, level), (3, 1)]);
            }
            sh.layout_dirty = true;
            sh.outline_summary_below = level != 1;
            sh.outline_summary_right = level != 3;
            sh.outline_symbols = level != 1;
            sh.outline_pr_dirty = true;
            live.dirty = true;
            let staged = dir.path().join(format!("group-{level}.xls"));
            // Exercise the native patcher directly. A full rewrite cannot mask a failed patch.
            stage(&path, &staged, &live).unwrap();
            assert!(cfb::open(&staged).unwrap().exists("/\u{5}SummaryInformation"));
            assert!(cfb::open(&staged).unwrap().exists("/MsoDataStore"));
            let raw = crate::cfb::read_workbook_stream_file(&staged).unwrap();
            let mut pos = 0;
            let mut gutters = Vec::new();
            while pos + 4 <= raw.len() {
                let (id, range) = record(&raw, &mut pos).unwrap();
                if id == crate::xls_layout::GUTS {
                    let rec = &raw[range];
                    gutters.push((word(rec, 4).unwrap(), word(rec, 6).unwrap()));
                }
            }
            let count = if level == 0 { 0 } else { u16::from(level) + 1 };
            assert_eq!(gutters, [(count, count)]);
            let saved = crate::xlsx::load(&staged).unwrap();
            let sh = saved.sheet(0);
            assert_eq!(sh.row_levels, live.sheet(0).row_levels);
            assert_eq!(sh.col_levels, live.sheet(0).col_levels);
            assert_eq!(sh.outline_summary_below, level != 1);
            assert_eq!(sh.outline_summary_right, level != 3);
            assert_eq!(sh.outline_symbols, level != 1);
            assert!(sh.hidden_rows_user.contains(&2) && sh.hidden_cols.contains(&2));
            assert_eq!(sh.rows.size(2), 42.0);
            assert_eq!(sh.cols.size(2), width);
            assert_eq!(sh.cols.custom_size_at(1), None);
            path = staged;
        }
    }

    #[test]
    fn native_outline_receipt_keeps_later_edits_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receipt.xls");
        write_native_outline_template(&path, &Workbook::new_blank());
        let mut wb = crate::xlsx::load(&path).unwrap();
        assert!(is_original(&wb, &path));
        let sh = wb.sheet_mut(0);
        sh.row_levels.insert(1, 1);
        sh.layout_dirty = true;
        sh.outline_symbols = false;
        sh.outline_pr_dirty = true;
        wb.dirty = true;
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(receipt.biff8_source().is_some());
        let mut later = wb.clone();
        later.sheet_mut(0).row_levels.insert(1, 2);
        later.sheet_mut(0).outline_symbols = true;
        receipt.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheet(0).layout_dirty && !wb.sheet(0).outline_pr_dirty);
        receipt.adopt_document(&mut later, &path, true);
        assert!(later.dirty && later.sheet(0).layout_dirty && later.sheet(0).outline_pr_dirty);
        let saved = crate::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheet(0).row_levels.get(&1), Some(&1));
        assert!(!saved.sheet(0).outline_symbols);
    }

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

    #[test]
    fn same_biff8_cf_sheet_handles_bottom_pinned_rows_and_renumbered_dxfs() {
        use crate::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Dxf};
        let dxf_red = Dxf {
            bold: true,
            fill: Some([255, 0, 0]),
            ..Default::default()
        };
        let dxf_orphan = Dxf {
            italic: true,
            fill: Some([0, 255, 0]),
            ..Default::default()
        };
        // In-memory after InsertRows(+2) + DeleteRows wiping an earlier block:
        // range bottom shifted 65535 -> 65537, orphaned dxf at index 0, surviving rule at dxf=1.
        let mem = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(21, 0, 65_537, 5)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "10".into(),
                        b: String::new(),
                        dxf: 1,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![dxf_orphan, dxf_red.clone()],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        // BIFF8 reload: bottom pinned at 65535, dense dxfs with surviving rule at dxf=0.
        let reloaded = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(21, 0, 65_535, 5)],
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
            }],
            dxfs: vec![dxf_red.clone()],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        assert!(same_biff8_cf_sheet(&mem, &reloaded));

        // Any genuine Dxf style change MUST be rejected.
        let mut bad_dxf = reloaded.clone();
        bad_dxf.dxfs[0].bold = false;
        assert!(!same_biff8_cf_sheet(&mem, &bad_dxf));

        // Any interior range drift MUST be rejected.
        let mut bad_range = reloaded.clone();
        bad_range.blocks[0].ranges[0].0 = 22;
        assert!(!same_biff8_cf_sheet(&mem, &bad_range));

        // Any operator/formula drift MUST be rejected.
        let mut bad_op = reloaded.clone();
        bad_op.blocks[0].rules[0].kind = CfKind::CellIs {
            op: CfOp::Less,
            a: "10".into(),
            b: String::new(),
            dxf: 0,
        };
        assert!(!same_biff8_cf_sheet(&mem, &bad_op));

        // Directional BIFF8 bottom-pinned range equivalence in formulas & CF Expr rules:
        assert!(formulas_biff8_structural_equiv(
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65537,6,0)",
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65536,6,0)"
        ));
        assert!(!formulas_biff8_structural_equiv(
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65535,6,0)",
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65536,6,0)"
        ));
        assert!(!formulas_biff8_structural_equiv(
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$51,6,0)",
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$50,6,0)"
        ));
        let k_mem = CfKind::Expr {
            formula: "AND(COUNTIF($A$1:$A$11,A1)+COUNTIF($A$20:$A$65537,A1)>1,NOT(ISBLANK(A1)))".into(),
            dxf: 0,
        };
        let k_biff = CfKind::Expr {
            formula: "AND(COUNTIF($A$1:$A$11,A1)+COUNTIF($A$20:$A$65536,A1)>1,NOT(ISBLANK(A1)))".into(),
            dxf: 0,
        };
        assert!(cf_kind_biff8_structural_equiv(&k_mem, &k_biff));
        // Symmetric order (reloaded D1 baseline as `before`, shifted in-memory as `after`)
        // AND multi-save double-shifted (`65537` vs `65538`, `65536` vs `65537`) must also match!
        assert!(cf_kind_biff8_structural_equiv(&k_biff, &k_mem));
        let k_mem2 = CfKind::Expr {
            formula: "AND(COUNTIF($A$1:$A$11,A1)+COUNTIF($A$20:$A$65538,A1)>1,NOT(ISBLANK(A1)))".into(),
            dxf: 0,
        };
        assert!(cf_kind_biff8_structural_equiv(&k_mem, &k_mem2));
        assert!(cf_kind_biff8_structural_equiv(&k_mem2, &k_mem));
        assert!(formulas_biff8_structural_equiv(
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65536,6,0)",
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65537,6,0)"
        ));
        assert!(formulas_biff8_structural_equiv(
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65537,6,0)",
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65538,6,0)"
        ));
        // Row 65535 (0-based 65534) vs 65536 (0-based 65535) must STILL be rejected in both directions!
        assert!(!formulas_biff8_structural_equiv(
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65536,6,0)",
            "=VLOOKUP(A4,货柜跟踪表!A$1:F$65535,6,0)"
        ));
        let k_bad = CfKind::Expr {
            formula: "AND(COUNTIF($A$1:$A$12,A1)+COUNTIF($A$20:$A$65536,A1)>1,NOT(ISBLANK(A1)))".into(),
            dxf: 0,
        };
        assert!(!cf_kind_biff8_structural_equiv(&k_mem, &k_bad));
        assert!(!cf_kind_biff8_structural_equiv(&k_bad, &k_mem));
    }

    #[test]
    fn same_effective_cell_styles_detects_biff8_projected_color_sharing_same_style_id() {
        let mut disk_wb = Workbook::new_blank();
        let mut mem_wb = Workbook::new_blank();
        let disk_sid = disk_wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([0xFF, 0xFF, 0x99]),
            ..Default::default()
        });
        let mem_sid = mem_wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([0xFF, 0xEB, 0x9C]),
            ..Default::default()
        });
        assert_eq!(disk_sid, mem_sid, "both tables must allocate the same raw u16 StyleId");
        disk_wb.sheets[0].set_style(4, 1, disk_sid);
        mem_wb.sheets[0].set_style(4, 1, mem_sid);
        assert!(
            !same_effective_cell_styles(&disk_wb, &mem_wb, &disk_wb.sheets[0], &mem_wb.sheets[0]),
            "projected #FFFF99 vs in-memory #FFEB9C sharing raw StyleId must route to Phase 2"
        );
        // Same resolved CellStyle with identical or different StyleId must still return true.
        let mut same_wb = Workbook::new_blank();
        let dummy = same_wb.styles.intern(CellStyle {
            italic: true,
            ..Default::default()
        });
        let _ = dummy;
        let same_sid = same_wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([0xFF, 0xFF, 0x99]),
            ..Default::default()
        });
        assert_ne!(disk_sid, same_sid);
        same_wb.sheets[0].set_style(4, 1, same_sid);
        assert!(same_effective_cell_styles(
            &disk_wb,
            &same_wb,
            &disk_wb.sheets[0],
            &same_wb.sheets[0]
        ));
    }

    #[test]
    fn wps_style_checksum_matches_real_wps_fixtures() {
        for rel in [
            "tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "tests/fixtures/xls-m0/wps_recon_attendance.xls",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let mut cf = cfb::open(&path).unwrap();
            let mut wb = Vec::new();
            cf.open_stream("/Workbook").unwrap().read_to_end(&mut wb).unwrap();
            let mut et = Vec::new();
            cf.open_stream("/ETExtData").unwrap().read_to_end(&mut et).unwrap();
            let mut p = 0usize;
            let (bof_id, _) = record(&et, &mut p).unwrap();
            assert_eq!(bof_id, 0x0809);
            let (ffb_id, ffb_r) = record(&et, &mut p).unwrap();
            assert_eq!(ffb_id, 0x0FFB);
            let stored = u32::from_le_bytes(et[ffb_r.start..ffb_r.start + 4].try_into().unwrap());
            let computed = crate::biff8_cfb::compute_wps_style_checksum(&wb).unwrap();
            assert_eq!(computed, stored, "JamCRC mismatch on {rel}");
        }
    }

    #[test]
    fn cow_baseline_cache_matches_cold_reparse_on_consecutive_saves() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let warm_path = dir.path().join("warm.xls");
        let cold_path = dir.path().join("cold.xls");
        std::fs::copy(&fixture, &warm_path).unwrap();
        std::fs::copy(&fixture, &cold_path).unwrap();

        // Warm path: load_diag caches the CoW baseline sharing Arc<ColSlab>s.
        clear_baseline_cache_for_test();
        let (mut wb_warm, diag_w) = crate::xlsx::load_diag(&warm_path).unwrap();
        assert!(
            known_diagnostics(&diag_w),
            "unexpected fatal diagnostics: {:?}",
            diag_w.problems
        );
        let src_digest = wb_warm.biff8_source.expect("biff8_source digest set on open");
        assert!(
            lookup_baseline(src_digest).is_some(),
            "load_diag must populate the BIFF8 baseline cache"
        );
        let (edit_r, edit_c) = wb_warm.sheets[0]
            .iter()
            .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Number(_)))
            .map(|(k, _)| (k.row, k.col))
            .expect("numeric cell in fixture");

        wb_warm.sheets[0].set(edit_r, edit_c, crate::model::Cell { value: Value::Number(99.5), formula: None });
        let r1 = crate::xlsx::save_atomic_with_receipt(&warm_path, &wb_warm).unwrap();
        r1.adopt_document(&mut wb_warm, &warm_path, true);
        let new_digest = wb_warm.biff8_source.expect("updated biff8_source after save");
        assert!(
            lookup_baseline(new_digest).is_some(),
            "biff8::stage must refresh the BIFF8 baseline cache for consecutive saves"
        );
        // Second consecutive edit & save hits the refreshed cache.
        wb_warm.sheets[0].set(edit_r, edit_c, crate::model::Cell { value: Value::Number(123.25), formula: None });
        let r2 = crate::xlsx::save_atomic_with_receipt(&warm_path, &wb_warm).unwrap();
        r2.adopt_document(&mut wb_warm, &warm_path, true);

        // Cold path: clear cache before each save so full re-parse runs.
        let (mut wb_cold, _) = crate::xlsx::load_diag(&cold_path).unwrap();
        wb_cold.sheets[0].set(edit_r, edit_c, crate::model::Cell { value: Value::Number(99.5), formula: None });
        clear_baseline_cache_for_test();
        let rc1 = crate::xlsx::save_atomic_with_receipt(&cold_path, &wb_cold).unwrap();
        rc1.adopt_document(&mut wb_cold, &cold_path, true);
        wb_cold.sheets[0].set(edit_r, edit_c, crate::model::Cell { value: Value::Number(123.25), formula: None });
        clear_baseline_cache_for_test();
        let rc2 = crate::xlsx::save_atomic_with_receipt(&cold_path, &wb_cold).unwrap();
        rc2.adopt_document(&mut wb_cold, &cold_path, true);

        let (re_warm, _) = crate::xlsx::load_diag(&warm_path).unwrap();
        let (re_cold, _) = crate::xlsx::load_diag(&cold_path).unwrap();
        assert_eq!(re_warm.sheets[0].value(edit_r, edit_c), Value::Number(123.25));
        assert_eq!(re_warm.sheets[0].value(edit_r, edit_c), re_cold.sheets[0].value(edit_r, edit_c));
        assert_eq!(re_warm.sheets.len(), re_cold.sheets.len());
    }

    #[test]
    fn pure_numeric_biff8_edits_skip_sst_appender_while_text_edits_roundtrip_and_scrub() {
        use crate::biff8_reloc::{
            reset_sst_appender_counters_for_test, sst_appender_counters_for_test,
        };

        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let path = dir.path().join("f27-lazy-sst.xls");
        std::fs::copy(&fixture, &path).unwrap();

        let (mut wb, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(known_diagnostics(&diag), "unexpected fatal diag: {:?}", diag.problems);
        assert!(wb.biff8_source.is_some());

        // 1) Pure numeric in-place edit -> must construct 0 SstAppenders and run 0 ref scans.
        let (num_r, num_c) = wb.sheets[0]
            .iter()
            .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Number(_)))
            .map(|(k, _)| (k.row, k.col))
            .expect("numeric cell in fixture");
        wb.sheets[0].set(num_r, num_c, crate::model::Cell { value: Value::Number(77.5), formula: None });
        reset_sst_appender_counters_for_test();
        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        assert_eq!(
            sst_appender_counters_for_test(),
            (0, 0),
            "in-place numeric BIFF8 edit must not construct SstAppender or scan LABELSST refs"
        );

        // 2) Pure numeric rowblock edit (insert into an empty cell) -> still 0 SstAppenders.
        let empty_r = 200u32;
        let empty_c = 10u32;
        assert_eq!(wb.sheets[0].value(empty_r, empty_c), Value::Empty);
        wb.sheets[0].set(
            empty_r,
            empty_c,
            crate::model::Cell { value: Value::Number(12345.6789), formula: None },
        );
        reset_sst_appender_counters_for_test();
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r2.adopt_document(&mut wb, &path, true);
        assert_eq!(
            sst_appender_counters_for_test(),
            (0, 0),
            "rowblock pure numeric BIFF8 edit must not construct SstAppender"
        );

        // 3) Pure text append into an empty cell -> lazily constructs SstAppender once,
        //    still defers full-workbook count_labelsst_in_substream when no empty slot / orphan exists.
        let text_r = 201u32;
        let text_c = 10u32;
        assert_eq!(wb.sheets[0].value(text_r, text_c), Value::Empty);
        wb.sheets[0].set(
            text_r,
            text_c,
            crate::model::Cell { value: Value::Text("F27-LAZY-TEXT-ALPHA".into()), formula: None },
        );
        reset_sst_appender_counters_for_test();
        let r3 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r3.adopt_document(&mut wb, &path, true);
        let (constructions, scans) = sst_appender_counters_for_test();
        assert_eq!(constructions, 1, "text edit must lazily construct SstAppender once");
        assert_eq!(scans, 0, "append without empty slots or removed LABELSST defers ref scan");

        // 4) Overwrite the newly added text cell -> must scrub orphaned text & roundtrip cleanly.
        wb.sheets[0].set(
            text_r,
            text_c,
            crate::model::Cell { value: Value::Text("F27-LAZY-TEXT-BETA".into()), formula: None },
        );
        let r4 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r4.adopt_document(&mut wb, &path, true);

        let (reopened, diag_re) = crate::xlsx::load_diag(&path).unwrap();
        assert!(known_diagnostics(&diag_re));
        assert_eq!(reopened.sheets[0].value(num_r, num_c), Value::Number(77.5));
        assert_eq!(reopened.sheets[0].value(empty_r, empty_c), Value::Number(12345.6789));
        assert_eq!(
            reopened.sheets[0].value(text_r, text_c),
            Value::Text("F27-LAZY-TEXT-BETA".into())
        );
        let mut cf = cfb::open(&path).unwrap();
        let mut raw_wb = Vec::new();
        cf.open_stream("/Workbook").unwrap().read_to_end(&mut raw_wb).unwrap();
        assert!(
            !raw_wb.windows(b"F27-LAZY-TEXT-ALPHA".len()).any(|w| w == b"F27-LAZY-TEXT-ALPHA"),
            "overwritten text must still be scrubbed from /Workbook"
        );
    }

    #[test]
    fn biff8_external_links_mutation_reports_explicit_save_as_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linked_dv.xls");

        // Build a real BIFF8 workbook with tab_color + Data Validation (so `biff8_source` is
        // bound with `is_preserved_biff_reference_warning == false`) and an external SUPBOOK/XCT/CRN.
        let mut seed = Workbook::new_blank();
        seed.sheets[0].tab_color = Some([0x1F, 0x7A, 0xE0]);
        seed.links.push(crate::xlinks::ExternalBook {
            index: 1,
            target: "rates.xls".into(),
            sheets: vec!["Rates".into(), "Backup".into()],
            ..Default::default()
        });
        seed.sheets[0].dv.push(DataValidation {
            ranges: vec![(0, 0, 5, 0)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });
        seed.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                formula: Some("='[rates.xls]Rates'!$A$1".into()),
                value: Value::Number(42.0),
            },
        );
        seed.sheets[0].set(
            0,
            1,
            crate::model::Cell {
                formula: None,
                value: Value::Number(10.0),
            },
        );
        seed.mark_recalc_synced();
        crate::xls_write::write(&path, &seed).unwrap();

        // Splice XCT + CRN cached value (Rates!A1 = 42.0) after the external SUPBOOK so
        // `xls_read` loads a populated `wb.links[0].cache`.
        let mut stream = crate::cfb::read_workbook_stream_file(&path).unwrap();
        let mut cache = vec![0x59, 0, 4, 0, 1, 0, 0, 0, 0x5a, 0, 13, 0, 0, 0, 0, 0, 1];
        cache.extend_from_slice(&42.0f64.to_le_bytes());
        let mut offset = 0usize;
        while offset + 4 <= stream.len() {
            let tag = u16::from_le_bytes(stream[offset..offset + 2].try_into().unwrap());
            let len = usize::from(u16::from_le_bytes(stream[offset + 2..offset + 4].try_into().unwrap()));
            let body = offset + 4;
            offset = body + len;
            if tag == 0x0085 {
                let start = u32::from_le_bytes(stream[body..body + 4].try_into().unwrap());
                stream[body..body + 4].copy_from_slice(&(start + cache.len() as u32).to_le_bytes());
            }
            if tag == 0x01ae && len > 4 {
                stream.splice(offset..offset, cache.iter().copied());
                break;
            }
            assert_ne!(tag, 0x000a, "missing external SUPBOOK");
        }
        crate::ole_write::write(&path, &stream).unwrap();
        // Attach an allowlisted sibling stream so `load_diag` binds `biff8_source` with
        // `is_preserved_biff_reference_warning == false` (matching real Office/WPS `.xls`).
        {
            let mut cf = cfb::open_rw(&path).unwrap();
            cf.create_stream("/\u{5}SummaryInformation")
                .unwrap()
                .write_all(&[0u8; 64])
                .unwrap();
            cf.flush().unwrap();
        }

        let (mut wb, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(wb.biff8_source.is_some());
        assert!(!crate::xlsx::is_preserved_biff_reference_warning(&wb, &diag));
        assert_eq!(wb.links.len(), 1);
        assert_eq!(wb.links[0].sheets, vec!["Rates", "Backup"]);
        assert_eq!(wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(42.0)));

        // Unmodified links + ordinary constant edit must save cleanly in place.
        wb.sheets[0].set(
            0,
            1,
            crate::model::Cell {
                formula: None,
                value: Value::Number(25.0),
            },
        );
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("in-place save with untouched external links must succeed");
        receipt.adopt_document(&mut wb, &path, true);
        let baseline_bytes = std::fs::read(&path).unwrap();

        // 1) Mutating external link cache/sheets must fail with explicit external-link Save As guidance.
        let mut mutated_cache = wb.clone();
        mutated_cache.links[0].sheets.truncate(1);
        mutated_cache.links[0].refreshed = true;
        let err1 = crate::xlsx::save_atomic_with_receipt(&path, &mutated_cache)
            .expect_err("mutated external link cache must reject in-place .xls writeback");
        let msg1 = format!("{err1:#}");
        assert!(
            msg1.contains("外部链接") && msg1.contains("另存为 .xlsx"),
            "expected explicit external-link Save As message, got: {msg1}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), baseline_bytes);

        // 2) Breaking/removing links must also report the explicit external-link Save As error.
        let mut broken = wb.clone();
        broken.links_removed = true;
        let err2 = crate::xlsx::save_atomic_with_receipt(&path, &broken)
            .expect_err("links_removed must reject in-place .xls writeback");
        let msg2 = format!("{err2:#}");
        assert!(
            msg2.contains("外部链接") && msg2.contains("另存为 .xlsx"),
            "expected explicit external-link Save As message for links_removed, got: {msg2}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), baseline_bytes);

        // 3) Structural row-op save path must surface the same explicit external-link error.
        let mut struct_mut = wb.clone();
        crate::structural::apply_structural_wb(
            &mut struct_mut,
            0,
            &crate::structural::Structural::InsertRows { at: 2, n: 1 },
        );
        struct_mut.links[0].refreshed = true;
        let err3 = crate::xlsx::save_atomic_with_receipt(&path, &struct_mut)
            .expect_err("structural row-op with mutated links must reject in-place .xls writeback");
        let msg3 = format!("{err3:#}");
        assert!(
            msg3.contains("外部链接") && msg3.contains("另存为 .xlsx"),
            "expected explicit external-link Save As message on structural path, got: {msg3}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), baseline_bytes);
    }

    #[test]
    fn h16_save1_custom_rgb_and_save2_bold_preserve_true_rgb_and_avoid_style_drift() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/metadata.xls");
        let path = dir.path().join("h16_rgb_consecutive.xls");
        std::fs::copy(&fixture, &path).unwrap();

        let (mut wb, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(known_diagnostics(&diag), "unexpected fatal diag: {:?}", diag.problems);
        assert!(wb.biff8_source.is_some());

        // Save #1: apply non-palette RGB fill, font color, and diagonal border color to (20, 0).
        let rgb_style = CellStyle {
            color: [0x12, 0x34, 0x56],
            fill: Some([0xAB, 0xCD, 0xEF]),
            diagonal: Some(crate::style_ext::DiagBorder {
                up: true,
                down: false,
                style: "thin".into(),
                color: [0x21, 0x43, 0x65],
                color_theme: None,
            }),
            ..Default::default()
        };
        let sid_rgb = wb.styles.intern(rgb_style);
        wb.sheets[0].set(
            20,
            0,
            crate::model::Cell {
                value: Value::Number(100.0),
                formula: None,
            },
        );
        wb.sheets[0].set_style(20, 0, sid_rgb);
        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("Save #1 with non-palette RGB style must succeed");
        r1.adopt_document(&mut wb, &path, true);

        // Save #2 (warm baseline cache hit!): apply bold to a DIFFERENT cell (21, 0).
        let sid_bold = wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set(
            21,
            0,
            crate::model::Cell {
                value: Value::Number(200.0),
                formula: None,
            },
        );
        wb.sheets[0].set_style(21, 0, sid_bold);
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("Save #2 bold edit must succeed without unedited cell style drift");
        r2.adopt_document(&mut wb, &path, true);

        // Reload and verify true 24-bit RGB survived both saves verbatim!
        let (re, _) = crate::xlsx::load_diag(&path).unwrap();
        let st1 = re.styles.get(re.sheets[0].style_of(20, 0));
        assert_eq!(st1.color, [0x12, 0x34, 0x56], "font RGB must be preserved via XFExt");
        assert_eq!(st1.fill, Some([0xAB, 0xCD, 0xEF]), "fill RGB must be preserved via XFExt");
        assert_eq!(
            st1.diagonal.as_ref().map(|d| d.color),
            Some([0x21, 0x43, 0x65]),
            "diagonal RGB must be preserved via XFExt kind 11"
        );
        assert!(re.styles.get(re.sheets[0].style_of(21, 0)).bold);

        // Save #3 -> Save #4: test genuine projection drift (font size 11.03pt -> 11.0pt twip rounding)
        // so Save #3 caches reloaded roundtrip baseline instead of unprojected wb, keeping Save #4 green.
        let sid_proj = wb.styles.intern(CellStyle {
            size: 11.03,
            ..Default::default()
        });
        wb.sheets[0].set(
            22,
            0,
            crate::model::Cell {
                value: Value::Number(300.0),
                formula: None,
            },
        );
        wb.sheets[0].set_style(22, 0, sid_proj);
        let r3 = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("Save #3 with projected font size must succeed");
        r3.adopt_document(&mut wb, &path, true);

        let sid_italic = wb.styles.intern(CellStyle {
            italic: true,
            ..Default::default()
        });
        wb.sheets[0].set(
            23,
            0,
            crate::model::Cell {
                value: Value::Number(400.0),
                formula: None,
            },
        );
        wb.sheets[0].set_style(23, 0, sid_italic);
        let r4 = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("Save #4 after projected Save #3 must succeed without style drift");
        r4.adopt_document(&mut wb, &path, true);

        // Save #5: inject a deliberately poisoned/unprojected baseline into the cache under the
        // current digest and verify that apply_phase2_incremental evicts it and retries cleanly!
        let cur_digest = wb.biff8_source.unwrap();
        let mut poisoned = wb.clone();
        poisoned.sheets[0].set_style(22, 0, sid_proj); // claims disk has unprojected 11.03pt
        cache_baseline(cur_digest, &poisoned, &diag, true);

        let sid_underline = wb.styles.intern(CellStyle {
            underline: true,
            ..Default::default()
        });
        wb.sheets[0].set(
            24,
            0,
            crate::model::Cell {
                value: Value::Number(500.0),
                formula: None,
            },
        );
        wb.sheets[0].set_style(24, 0, sid_underline);
        let r5 = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("Save #5 with poisoned cache must evict stale baseline and retry once cleanly");
        r5.adopt_document(&mut wb, &path, true);
        let (re_final, _) = crate::xlsx::load_diag(&path).unwrap();
        assert!(re_final.styles.get(re_final.sheets[0].style_of(24, 0)).underline);
    }

    #[test]
    fn h14_velvet_sweatshop_biff8_never_binds_biff8_source_and_forbids_rebuild_on_encryption_err() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("velvet_sweatshop_extra.xls");
        let mut src = Workbook::new_blank();
        src.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Text("默认密码测试".into()),
                formula: None,
            },
        );
        src.encryption = Some(crate::crypto::EncryptionSettings::new(
            crate::crypto::biff::DEFAULT_PASSWORD,
        ));
        crate::xlsx::save_atomic(&path, &src).unwrap();
        // Add an extra CFB stream so `pf.has_extra_streams` is true (which triggers `needs_biff8_source`).
        {
            let mut cf = cfb::open_rw(&path).unwrap();
            cf.create_stream("/\u{5}SummaryInformation")
                .unwrap()
                .write_all(&[0u8; 64])
                .unwrap();
            cf.flush().unwrap();
        }
        assert!(crate::crypto::biff::uses_default_password(&path));

        let (loaded, _diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(
            loaded.biff8_source.is_none(),
            "VelvetSweatshop-encrypted .xls must never bind biff8_source"
        );

        // Even if caller passes decrypted Workbook stream alongside raw CFB bytes,
        // `check_source_bytes` must inspect raw CFB `/Workbook` and reject FILEPASS (0x002F).
        let raw_cfb = std::fs::read(&path).unwrap();
        let plain_bytes =
            crate::crypto::decrypt(&path, crate::crypto::biff::DEFAULT_PASSWORD).unwrap();
        let plain_stream = crate::cfb::parse_biff_container_bytes(&plain_bytes)
            .expect("decrypted BIFF8 container")
            .stream;
        let err = check_source_bytes(Some(&raw_cfb), &plain_stream, &path)
            .expect_err("check_source_bytes must reject FILEPASS in raw CFB");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("文件含加密或写入保留设置"),
            "unexpected error: {msg}"
        );
        assert!(
            crate::xlsx::biff8_stage_err_forbids_rebuild(&err),
            "biff8_stage_err_forbids_rebuild must block fallback on FILEPASS/WRITEPROT error"
        );
    }

    #[test]
    fn m14_save_as_xls_refuses_silent_lossy_rebuild_when_unmodeled_preservation_predicted() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let orig = dir.path().join("orig_with_charts.xls");
        let copy = dir.path().join("copy_with_charts.xls");
        std::fs::copy(&fixture, &orig).unwrap();

        let (mut wb, _diag) = crate::xlsx::load_diag(&orig).unwrap();
        assert!(wb.biff8_source.is_some());
        assert!(
            wb.has_biff8_unmodeled_objects(),
            "wps_invoice_ledger.xls fixture must carry unmodeled objects"
        );
        assert!(
            crate::xlsx::will_preserve_biff8_container(&wb, &copy),
            "clean workbook Save As .xls must predict BIFF8 container preservation"
        );

        // Introduce an edit that `will_preserve_biff8_container` does NOT exclude statically,
        // but `biff8::stage` rejects at runtime (`=LAMBDA(...)`).
        wb.sheets[0].set(
            200,
            0,
            crate::model::Cell {
                value: Value::Number(6.0),
                formula: Some("=LAMBDA(x,x+1)(5)".into()),
            },
        );
        assert!(crate::xlsx::will_preserve_biff8_container(&wb, &copy));
        let err = crate::xlsx::save_atomic_with_receipt(&copy, &wb)
            .expect_err("must NOT silently fall back to lossy xls_write when preservation was predicted");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("未建模对象"),
            "error must warn about refused lossy fallback dropping unmodeled objects: {msg}"
        );
        assert!(!copy.exists(), "aborted Save As must not leave a stripped .xls behind");

        // Once the edit IS outside preservation scope (`will_preserve_biff8_container == false`,
        // so the UI confirmation prompt fires), Save As .xls rebuild succeeds cleanly.
        wb.sheets[0].set(
            200,
            0,
            crate::model::Cell {
                value: Value::Number(6.0),
                formula: None,
            },
        );
        wb.sheets[0].dv_dirty = true;
        assert!(!crate::xlsx::will_preserve_biff8_container(&wb, &copy));
        crate::xlsx::save_atomic_with_receipt(&copy, &wb)
            .expect("confirmed lossy Save As .xls must succeed");
        assert!(copy.exists());
    }
}
