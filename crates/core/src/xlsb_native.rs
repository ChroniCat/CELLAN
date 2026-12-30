//! Conservative BIFF12 source edit. Worksheet records never change size, so the
//! binary row index and references from opaque parts remain valid.
use super::{format, load_xlsb};
use crate::{Value, Workbook};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, Read, Seek, Write},
    ops::Range,
    path::Path,
};

pub(super) fn read_and_digest(path: &Path) -> Result<(Vec<u8>, [u8; 32])> {
    let mut file = File::open(path)?;
    let cap = file
        .metadata()
        .ok()
        .and_then(|m| usize::try_from(m.len()).ok())
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        bytes.extend_from_slice(&buf[..n]);
    }
    Ok((bytes, h.finalize().into()))
}

pub(crate) fn digest(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

fn word(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(b[p..p + 4].try_into().unwrap())
}
fn next(b: &[u8], pos: &mut usize) -> Result<Option<(u16, Range<usize>)>> {
    if *pos == b.len() {
        return Ok(None);
    }
    let mut byte = || -> Result<u8> {
        let n = *b.get(*pos).context("BIFF12 记录被截断")?;
        *pos += 1;
        Ok(n)
    };
    let first = byte()?;
    let mut id = u16::from(first & 127);
    if first & 128 != 0 {
        let high = byte()?;
        ensure!(high < 128, "无效记录号");
        id |= u16::from(high) << 7;
    }
    let mut n = 0usize;
    for i in 0..4 {
        let v = byte()?;
        n |= usize::from(v & 127) << (7 * i);
        if v < 128 {
            break;
        }
        ensure!(i < 3, "无效记录长度");
    }
    let start = *pos;
    *pos = start
        .checked_add(n)
        .filter(|end| *end <= b.len())
        .context("BIFF12 记录被截断")?;
    Ok(Some((id, start..*pos)))
}

pub(in crate::xlsx) fn rk(value: f64) -> Option<u32> {
    if !value.is_finite() {
        return None;
    }
    for (scaled, bit) in [(value, 0u32), (value * 100., 1u32)] {
        let integer = scaled.round();
        if (-536870912. ..=536870911.).contains(&integer) {
            let stored = integer as i32;
            let decoded = if bit == 1 { f64::from(stored) / 100.0 } else { f64::from(stored) };
            if decoded.to_bits() == value.to_bits() {
                return Some(((stored as u32) << 2) | 2 | bit);
            }
        }
        let bits = scaled.to_bits();
        if bits & 0x3_ffff_ffff == 0 && (if bit == 1 { scaled / 100. } else { scaled }).to_bits() == value.to_bits() {
            return Some((bits >> 32) as u32 | bit);
        }
    }
    None
}

/// Accept ordinary RichStr values and Excel's empty phonetic display settings.
/// Keep actual formatting runs and phonetic annotations opaque.
fn plain_string(b: &[u8]) -> Option<String> {
    let units = u32::from_le_bytes(b.get(1..5)?.try_into().ok()?);
    let end = usize::try_from(units)
        .ok()?
        .checked_mul(2)?
        .checked_add(5)?;
    let suffix = b.get(end..)?;
    if !(b[0] == 0 && suffix.is_empty()
        || b[0] == 2 && suffix.len() == 12 && suffix[..8].iter().all(|&v| v == 0))
    {
        return None;
    }
    let units = b[5..end]
        .chunks_exact(2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .collect::<Vec<_>>();
    String::from_utf16(&units).ok()
}

#[derive(Default)]
struct Shared {
    plain: Vec<bool>,
    reserved: HashSet<u32>,
    can_replace: bool,
    total: usize,
    uses: Vec<u32>,
    uses_counted: bool,
    edits: HashMap<u32, String>,
    added: Vec<String>,
    indices: HashMap<String, u32>,
}
impl Shared {
    fn index(&mut self, old: u32, text: &str) -> Result<u32> {
        ensure!(
            self.plain.get(old as usize) == Some(&true),
            "富文本或无效的共享字符串"
        );
        ensure!(
            text.encode_utf16().count() <= 32767,
            "文本超出 Excel 单元格上限"
        );
        let old_becomes_unused = if self.uses_counted {
            let uses = self
                .uses
                .get_mut(old as usize)
                .context("共享字符串引用无法核验")?;
            ensure!(*uses > 0, "共享字符串引用数不一致");
            *uses -= 1;
            *uses == 0
        } else {
            false
        };
        if let Some(&i) = self.indices.get(text) {
            return Ok(i);
        }
        if old_becomes_unused && self.can_replace && !self.reserved.contains(&old) {
            self.edits.insert(old, text.to_owned());
            self.indices.insert(text.to_owned(), old);
            return Ok(old);
        }
        let i = u32::try_from(self.plain.len() + self.added.len())?;
        ensure!(
            usize::try_from(i)? < self.total,
            "没有可安全追加的共享字符串项，请另存副本"
        );
        self.added.push(text.to_owned());
        self.indices.insert(text.to_owned(), i);
        Ok(i)
    }
    fn append(&self, b: &mut Vec<u8>) -> Result<()> {
        fn record(s: &str, flags: u8, suffix: &[u8]) -> Vec<u8> {
            let units: Vec<_> = s.encode_utf16().collect();
            let mut n = 5 + 2 * units.len() + suffix.len();
            let mut out = vec![0x13];
            while n >= 128 {
                out.push((n as u8 & 127) | 128);
                n >>= 7;
            }
            out.push(n as u8);
            out.push(flags);
            out.extend((units.len() as u32).to_le_bytes());
            out.extend(units.into_iter().flat_map(u16::to_le_bytes));
            out.extend_from_slice(suffix);
            out
        }
        if !self.edits.is_empty() {
            let mut output = Vec::with_capacity(b.len());
            let mut p = 0;
            let mut index = 0;
            while p < b.len() {
                let start = p;
                let (id, range) = next(b, &mut p)?.unwrap();
                if id == 0x13 {
                    if let Some(s) = self.edits.get(&index) {
                        let source = &b[range];
                        let end = 5 + usize::try_from(word(source, 1))? * 2;
                        output.extend(record(s, source[0], &source[end..]));
                    } else {
                        output.extend(&b[start..p]);
                    }
                    index += 1;
                } else {
                    output.extend(&b[start..p]);
                }
            }
            *b = output;
        }
        if self.added.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        let mut found = false;
        while pos < b.len() {
            let head = pos;
            let (id, r) = next(b, &mut pos)?.unwrap();
            if id == 0x9f {
                ensure!(
                    r.len() == 8 && word(b, r.start + 4) as usize == self.plain.len(),
                    "共享字符串计数有误"
                );
                b[r.start + 4..r.end].copy_from_slice(
                    &u32::try_from(self.plain.len() + self.added.len())?.to_le_bytes(),
                );
                found = true;
            }
            if id == 0xa0 {
                ensure!(found, "缺少共享字符串表记录");
                let mut insert = Vec::new();
                for s in &self.added {
                    insert.extend(record(s, 0, &[]));
                }
                b.splice(head..head, insert);
                return Ok(());
            }
        }
        bail!("缺少共享字符串表结束记录")
    }
}

fn read<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, part: &str) -> Result<Vec<u8>> {
    let mut entry = zip.by_name(part)?;
    Ok(crate::fixups::read_zip_entry_limited(
        &mut entry,
        crate::fixups::open_part_cap(part),
    )?)
}

#[inline]
fn same_verified_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || (x.is_nan() && y.is_nan()),
        _ => a == b,
    }
}

/// Targeted post-write read-back verification for a staged `.xlsb` package.
/// Validates ZIP structural integrity, `xl/workbook.bin` metadata/calcPr, any replaced
/// `xl/sharedStrings.bin`, and every patched worksheet part via 64 KiB buffered streaming
/// reads — without decompressing untouched sheets or running a full `load_xlsb(staged)`.
fn verify_staged_patches(
    staged: &Path,
    expected_entry_count: usize,
    changed_input: bool,
    sst_replaced: bool,
    patched_sheets: &[(usize, String, HashMap<(u32, u32), crate::Cell>)],
    wb: &Workbook,
) -> Result<()> {
    let mut staged_zip = zip::ZipArchive::new(BufReader::with_capacity(
        format::STREAM_BUF_CAP,
        File::open(staged)?,
    ))?;
    ensure!(
        staged_zip.len() == expected_entry_count,
        "重读 XLSB 压缩包条目数校验失败"
    );
    let meta = format::read_book_meta(&mut staged_zip)?;
    ensure!(
        meta.sheets.len() == wb.sheets.len(),
        "重读 XLSB 工作表数量校验失败"
    );
    ensure!(
        meta.precision_as_displayed == wb.precision_as_displayed,
        "重读 XLSB 显示精度配置校验失败"
    );
    if changed_input {
        let mut calc_reset_ok = false;
        format::records(staged_zip.by_name("xl/workbook.bin")?, |id, b| {
            if id == 0x9d && b.len() >= 4 && b[..4] == [0, 0, 0, 0] {
                calc_reset_ok = true;
            }
        })?;
        ensure!(calc_reset_ok, "重读 XLSB 计算配置校验失败");
    }
    let need_sst = sst_replaced
        || patched_sheets.iter().any(|(_, _, edits)| {
            edits.values().any(|c| matches!(c.value, Value::Text(_)))
        });
    let staged_sst = if need_sst {
        format::read_shared_strings(&mut staged_zip, meta.sst_part.as_deref(), sst_replaced, &[])?
            .strings
    } else {
        Vec::new()
    };
    for (sheet_idx, part, expected_edits) in patched_sheets {
        let expected_sheet = &wb.sheets[*sheet_idx];
        let mut remaining = expected_edits.clone();
        let mut seen_cells = 0usize;
        let mut mismatch = false;
        let mut row = u32::MAX;
        format::records(staged_zip.by_name(part)?, |id, b| match id {
            0 if b.len() >= 4 => {
                let next_row = word(b, 0);
                row = if next_row < 1_048_576 {
                    next_row
                } else {
                    u32::MAX
                };
            }
            0x0092 => {
                row = u32::MAX;
            }
            0x0002..=0x000b | 0x003e if row < 1_048_576 && b.len() >= 8 => {
                let col = word(b, 0);
                if col >= 16_384 {
                    return;
                }
                if id == 0x0007 && !need_sst {
                    if b.len() < 12 || !matches!(expected_sheet.value(row, col), Value::Text(_)) {
                        mismatch = true;
                    }
                    seen_cells += 1;
                    return;
                }
                let Some(actual_val) = format::decode_cell_value(id, b, &staged_sst) else {
                    mismatch = true;
                    return;
                };
                if actual_val.is_empty() {
                    return;
                }
                seen_cells += 1;
                if let Some(expected_cell) = remaining.remove(&(row, col)) {
                    if !same_verified_value(&actual_val, &expected_cell.value) {
                        mismatch = true;
                    }
                } else {
                    let expected_val = expected_sheet.value(row, col);
                    if !same_verified_value(&actual_val, &expected_val) {
                        mismatch = true;
                    }
                }
            }
            _ => {}
        })?;
        ensure!(
            !mismatch && remaining.is_empty() && seen_cells == expected_sheet.len(),
            "重读 XLSB 单元格校验失败"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn stage(source: &Path, staged: &Path, wb: &Workbook) -> Result<[u8; 32]> {
    stage_with_meta(source, staged, wb).map(|(digest, _)| digest)
}

pub(crate) fn stage_with_meta(
    source: &Path,
    staged: &Path,
    wb: &Workbook,
) -> Result<([u8; 32], u64)> {
    let source_digest = digest(source)?;
    ensure!(wb.xlsb_source == Some(source_digest), "来源已被其他进程修改");
    ensure!(
        wb.encryption.is_none()
            && wb.protection.is_none()
            && wb.file_sharing.is_none()
            && !wb.protection_dirty
            && !wb.names_dirty
            && !wb.links_removed
            && wb.pivot_shifts.is_empty()
            && wb.pivot_calc_fields.is_empty()
            && wb.pivots_removed_parts.is_empty()
            && wb.chart_edits.is_empty()
            && wb.cell_images.is_empty()
            && wb.audit.log.is_none()
            && !wb.audit.strip_on_save,
        "工作簿含数值、布尔值与文本之外的待写入更改"
    );
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(
        format::STREAM_BUF_CAP,
        File::open(source)?,
    ))?;
    ensure!(
        !crate::document_sign::signed_opc(&mut zip)?,
        "工作簿含整份文档数字签名，请打开原件并使用「保存并重新签名」选择本人的证书"
    );
    ensure!(
        zip.index_for_name(crate::audit::AUDIT_CUSTOM_XML_PART)
            .is_none(),
        "包含防篡改审计链的工作簿需在可签署审计记录的格式中编辑"
    );

    // Use the cached CoW baseline snapshot when its digest matches `source_digest`,
    // avoiding a full `load_xlsb(source)` reload on every native `.xlsb` save.
    let fallback_base;
    let baseline: &crate::model::XlsbBaseline = if let Some(cached) = wb
        .xlsb_baseline
        .as_deref()
        .filter(|b| b.digest == source_digest)
    {
        cached
    } else {
        let (base, diag) = load_xlsb(source, wb.has_vba, None)?;
        let diag_clean = diag
            .problems
            .iter()
            .all(|p| p.what == "XLSB 兼容导入" || p.what == "单元格样式");
        fallback_base = crate::model::XlsbBaseline::capture(&base, source_digest, diag_clean);
        &fallback_base
    };
    ensure!(baseline.diag_clean, "存在未能完整读取的工作表");
    ensure!(
        baseline.links == wb.links && !wb.links_removed,
        "工作簿的外部链接或缓存已改变，原包写回不支持修改外部链接，请另存为 .xlsx"
    );
    ensure!(
        baseline.sheets.len() == wb.sheets.len()
            && baseline.names == wb.names
            && baseline.sources == wb.sources
            && baseline.pivots == wb.pivots
            && baseline.external_pivots == wb.external_pivots
            && baseline.date_system == wb.date_system
            && baseline.compatibility_version == wb.compatibility_version
            && baseline.calc_manual == wb.calc_manual
            && baseline.calc_iterate == wb.calc_iterate
            && baseline.calc_max_iterations == wb.calc_max_iterations
            && baseline.calc_max_change == wb.calc_max_change,
        "工作表或计算配置发生改变"
    );
    let mut replaced = HashMap::new();

    // First validate workbook.bin protection & calc mode (tiny part) and resolve
    // worksheet parts from the same in-memory workbook.bin buffer so workbook.bin
    // is decompressed only once and unmodified sheets are never decompressed when
    // no text cells changed.
    let mut book = read(&mut zip, "xl/workbook.bin")?;
    let sheets = format::sheet_parts_from_book(&mut zip, &book)?;
    let mut pos = 0;
    let mut calc = None;
    while let Some((id, r)) = next(&book, &mut pos)? {
        ensure!(
            !matches!(id, 0x216 | 0x224 | 0x2a4 | 0x2a5),
            "工作簿带写入或结构保护"
        );
        if id == 0x9d {
            ensure!(
                r.len() == 26 && word(&book, r.start + 4) == 1,
                "手动或未知计算模式"
            );
            ensure!(calc.is_none(), "重复的工作簿计算配置");
            calc = Some(r);
        }
    }

    let mut per_sheet_changes: Vec<(usize, String, HashMap<(u32, u32), crate::Cell>)> = Vec::new();
    let mut has_text_edits = false;
    for (sheet_idx, (before, after)) in baseline.sheets.iter().zip(&wb.sheets).enumerate() {
        ensure!(
            super::super::biff8::same_sheet_metadata(before, after) && after.protection.is_none(),
            "表名、格式、对象或版式有更改"
        );
        ensure!(before.len() == after.len(), "尚不支持插入或删除单元格");
        if before.cell_version() == after.cell_version() {
            continue;
        }
        let mut changes = HashMap::new();
        for p in after.cells().changed_keys(before.cells()) {
            let old = before.get(p.row, p.col).context("只能写回原有单元格")?;
            let c = after.get(p.row, p.col).context("只能写回原有单元格")?;
            ensure!(c.formula == old.formula, "尚不支持重写 XLSB 公式");
            if c.value != old.value {
                if c.formula.is_none() && matches!(c.value, Value::Text(_)) {
                    has_text_edits = true;
                }
                changes.insert((p.row, p.col), c.into_owned());
            }
        }
        if !changes.is_empty() {
            let part = sheets.get(&after.name).context("缺少工作表关系")?.clone();
            per_sheet_changes.push((sheet_idx, part, changes));
        }
    }

    let mut sst = Vec::new();
    let mut shared = Shared::default();
    let mut refs_counted = true;
    let mut decompressed_modified: HashMap<String, Vec<u8>> = HashMap::new();

    if has_text_edits {
        sst = if zip.index_for_name("xl/sharedStrings.bin").is_some() {
            read(&mut zip, "xl/sharedStrings.bin")?
        } else {
            Vec::new()
        };
        let mut originals = HashMap::<String, u32>::new();
        let mut pos = 0;
        while let Some((id, r)) = next(&sst, &mut pos)? {
            if id == 0x9f && r.len() == 8 {
                shared.total = usize::try_from(word(&sst, r.start))?;
            }
            if id == 0x13 {
                let entry = plain_string(&sst[r]);
                if let Some(value) = &entry {
                    originals
                        .entry(value.clone())
                        .or_insert(u32::try_from(shared.plain.len())?);
                }
                shared.plain.push(entry.is_some());
            }
        }
        // Reserve all original strings requested by edits up front, independent of
        // iteration order (including swaps). Never rewrite a reserved item's text.
        let mut missing_strings: HashSet<&str> = HashSet::new();
        for (_, _, changes) in &per_sheet_changes {
            for cell in changes.values() {
                if let Value::Text(text) = &cell.value {
                    if let Some(&id) = originals.get(text.as_ref()) {
                        shared.reserved.insert(id);
                        shared.indices.insert(text.to_string(), id);
                    } else {
                        missing_strings.insert(text.as_ref());
                    }
                }
            }
        }
        // Fast path 1: every edited text value already exists in `originals`.
        // Neither `office_compat::inspect` nor full-workbook sheet decompression is needed!
        // Fast path 2: appending new strings strictly within `shared.total` never mutates
        // any existing SST index `0..plain.len()`, so only run `office_compat::inspect` and
        // the all-sheets refcount scan when in-place SST slot replacement is actually needed.
        let needs_in_place_replace = !missing_strings.is_empty()
            && shared.plain.len().saturating_add(missing_strings.len()) > shared.total;
        if needs_in_place_replace {
            shared.can_replace = crate::office_compat::inspect(source).is_ok();
            if shared.can_replace && !sst.is_empty() {
                shared.uses = vec![0; shared.plain.len()];
                shared.uses_counted = true;
                let modified_parts: HashSet<&str> = per_sheet_changes
                    .iter()
                    .map(|(_, part, _)| part.as_str())
                    .collect();
                for part in sheets.values() {
                    let source = read(&mut zip, part)?;
                    let mut at = 0;
                    while let Some((id, r)) = next(&source, &mut at)? {
                        if id == 7
                            && r.len() == 12
                            && let Some(count) =
                                shared.uses.get_mut(word(&source, r.start + 8) as usize)
                        {
                            *count += 1;
                        }
                    }
                    if modified_parts.contains(part.as_str()) {
                        decompressed_modified.insert(part.clone(), source);
                    }
                }
                refs_counted = shared
                    .uses
                    .iter()
                    .map(|&count| u64::from(count))
                    .sum::<u64>()
                    == shared.total as u64;
            }
        }
    }

    let mut changed_input = baseline.precision_as_displayed != wb.precision_as_displayed;
    let mut patched_for_verify: Vec<(usize, String, HashMap<(u32, u32), crate::Cell>)> =
        Vec::with_capacity(per_sheet_changes.len());
    for (sheet_idx, part, mut changes) in per_sheet_changes {
        let expected_edits = changes.clone();
        let mut data = match decompressed_modified.remove(&part) {
            Some(buf) => buf,
            None => read(&mut zip, &part)?,
        };
        let mut pos = 0;
        let mut row = u32::MAX;
        while let Some((id, r)) = next(&data, &mut pos)? {
            let b = &mut data[r];
            if id == 0 {
                ensure!(b.len() >= 4, "无效行头");
                row = word(b, 0);
            }
            if id == 0x217 {
                ensure!(b.len() >= 6 && word(b, 2) == 0, "工作表已受保护");
            }
            ensure!(
                !matches!(id, 0x218 | 0x2a6 | 0x2a8 | 0x44f | 0x450 | 0x1aa | 0x1ab),
                "含受保护区域或数组/共享公式"
            );
            if matches!(id, 1..=0xb | 0x3e)
                && b.len() >= 8
                && let Some(c) = changes.remove(&(row, word(b, 0)))
            {
                if c.formula.is_some() {
                    match (&c.value, id) {
                        (Value::Number(n), 9) if b.len() >= 16 && n.is_finite() => {
                            b[8..16].copy_from_slice(&n.to_le_bytes())
                        }
                        _ => bail!("公式缓存类型无法原样写回"),
                    }
                } else {
                    changed_input = true;
                    match (&c.value, id) {
                        (Value::Number(n), 2) if b.len() == 12 => b[8..].copy_from_slice(
                            &rk(*n).context("数值超出原 RK 记录精度")?.to_le_bytes(),
                        ),
                        (Value::Bool(value), 4) if b.len() == 9 && b[8] <= 1 => {
                            b[8] = u8::from(*value);
                        }
                        (Value::Number(n), 5) if b.len() == 16 && n.is_finite() => {
                            b[8..].copy_from_slice(&n.to_le_bytes())
                        }
                        (Value::Text(s), 7) if b.len() == 12 => {
                            let i = shared.index(word(b, 8), s)?;
                            b[8..].copy_from_slice(&i.to_le_bytes());
                        }
                        _ => bail!("仅支持原有数值、布尔值和无格式文本单元格"),
                    }
                }
            }
        }
        ensure!(changes.is_empty(), "现有单元格没有匹配的 BIFF12 记录");
        patched_for_verify.push((sheet_idx, part.clone(), expected_edits));
        replaced.insert(part, data);
    }
    if changed_input {
        let calc = calc.context("缺少工作簿计算配置")?;
        // Zero is the oldest recalc engine ID. Excel rebuilds dependent caches on open.
        book[calc.start..calc.start + 4].fill(0);
        // BrtCalcProp.fFullPrec 与“以显示精度为准”相反。
        if wb.precision_as_displayed {
            book[calc.start + 24] &= !0x08;
        } else {
            book[calc.start + 24] |= 0x08;
        }
        replaced.insert("xl/workbook.bin".into(), book);
    }
    let sst_replaced = !shared.edits.is_empty() || !shared.added.is_empty();
    if sst_replaced {
        ensure!(refs_counted, "共享字符串可能被其他部件引用");
        for n in zip.file_names() {
            let n = n?;
            ensure!(
                !n.starts_with("xl/macrosheets/") && !n.starts_with("xl/dialogsheets/"),
                "不能验证非工作表中的共享字符串引用"
            );
        }
        shared.append(&mut sst)?;
        replaced.insert("xl/sharedStrings.bin".into(), sst);
    }
    if replaced.is_empty() {
        let mut src = File::open(source)?;
        let mut dst = File::create(staged)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut len = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
            h.update(&buf[..n]);
            len += n as u64;
        }
        dst.sync_all()?;
        let staged_digest: [u8; 32] = h.finalize().into();
        ensure!(staged_digest == source_digest, "来源已被其他进程修改");
        return Ok((staged_digest, len));
    }
    let expected_entry_count = zip.len();
    let mut out = zip::ZipWriter::new(std::io::BufWriter::with_capacity(
        256 * 1024,
        File::create(staged)?,
    ));
    out.set_raw_comment(zip.comment().into())?;
    for i in 0..expected_entry_count {
        let f = zip.by_index(i)?;
        let fname = f.name()?.into_owned();
        if let Some(bytes) = replaced.remove(&fname) {
            let opts = f.options();
            out.start_file(&fname, opts)?;
            out.write_all(&bytes)?;
        } else {
            out.raw_copy_file(f)?;
        }
    }
    ensure!(replaced.is_empty(), "待写部件未匹配");
    let file = out
        .finish()?
        .into_inner()
        .map_err(|e| anyhow::Error::from(e.into_error()))?;
    file.sync_all()?;
    let staged_len = file.metadata()?.len();
    drop(file);
    verify_staged_patches(
        staged,
        expected_entry_count,
        changed_input,
        sst_replaced,
        &patched_for_verify,
        wb,
    )?;
    let staged_digest = digest(staged)?;
    Ok((staged_digest, staged_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn cancelled_file_sharing_change_does_not_block_native_xlsb_save() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let (mut wb, _) = load_xlsb(&src, false, None).unwrap();
        wb.file_sharing_dirty = true;
        let dir = tempfile::tempdir().unwrap();
        stage(&src, &dir.path().join("out.xlsb"), &wb).expect("no policy is left to write");
    }

    #[test]
    fn xlsb_native_stage_numeric_and_text_edits_roundtrip_with_buffered_zip() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let (orig_wb, _) = load_xlsb(&src, false, None).expect("load real.xlsb");
        let dir = tempfile::tempdir().unwrap();

        // Find an editable numeric cell (non-formula) and an editable plain text cell (non-formula).
        let mut num_target = None;
        let mut text_target = None;
        for (si, sh) in orig_wb.sheets.iter().enumerate() {
            for (pos, cell) in sh.iter() {
                if cell.formula.is_some() {
                    continue;
                }
                if num_target.is_none() && matches!(cell.value, Value::Number(_)) {
                    num_target = Some((si, pos.row, pos.col));
                }
                if text_target.is_none() && matches!(cell.value, Value::Text(_)) {
                    text_target = Some((si, pos.row, pos.col));
                }
            }
        }

        // 1. Numeric-only edit exercises the `!has_text_edits` fast path (skips sharedStrings.bin
        //    and skips decompressing unmodified worksheets) + 256 KiB BufWriter ZipWriter.
        if let Some((si, r, c)) = num_target {
            let mut wb_num = orig_wb.clone();
            wb_num.sheets[si].set(
                r,
                c,
                crate::Cell {
                    value: Value::Number(42.0),
                    formula: None,
                },
            );
            let out_num = dir.path().join("staged_num.xlsb");
            let d = stage(&src, &out_num, &wb_num).expect("numeric-only XLSB stage must succeed");
            assert_eq!(d, digest(&out_num).unwrap());
            let (re_num, _) = load_xlsb(&out_num, false, None).unwrap();
            assert_eq!(re_num.sheets[si].value(r, c), Value::Number(42.0));
            assert_eq!(re_num.sheets.len(), orig_wb.sheets.len());
        } else {
            panic!("expected at least one numeric cell in real.xlsb");
        }

        // 2. Text edit exercises `has_text_edits` single-pass decompression cache + buffered ZipWriter.
        if let Some((si, r, c)) = text_target {
            let mut wb_txt = orig_wb.clone();
            wb_txt.sheets[si].set(
                r,
                c,
                crate::Cell {
                    value: Value::Text("XLSB-Buffered-Edit-OK".into()),
                    formula: None,
                },
            );
            let out_txt = dir.path().join("staged_txt.xlsb");
            let d = stage(&src, &out_txt, &wb_txt).expect("text XLSB stage must succeed");
            assert_eq!(d, digest(&out_txt).unwrap());
            let (re_txt, _) = load_xlsb(&out_txt, false, None).unwrap();
            assert_eq!(
                re_txt.sheets[si].value(r, c),
                Value::Text("XLSB-Buffered-Edit-OK".into())
            );
        }

        // 3. Boolean fixture edit also exercises `!has_text_edits` fast path.
        let bool_src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/boolean.xlsb");
        let (mut bool_wb, _) = load_xlsb(&bool_src, false, None).expect("load boolean.xlsb");
        let mut flipped = None;
        for (si, sh) in bool_wb.sheets.iter().enumerate() {
            for (pos, cell) in sh.iter() {
                if cell.formula.is_none()
                    && let Value::Bool(b) = cell.value
                {
                    flipped = Some((si, pos.row, pos.col, !b));
                    break;
                }
            }
            if flipped.is_some() {
                break;
            }
        }
        if let Some((si, r, c, next_b)) = flipped {
            bool_wb.sheets[si].set(
                r,
                c,
                crate::Cell {
                    value: Value::Bool(next_b),
                    formula: None,
                },
            );
            let out_bool = dir.path().join("staged_bool.xlsb");
            stage(&bool_src, &out_bool, &bool_wb).expect("boolean XLSB stage must succeed");
            let (re_bool, _) = load_xlsb(&out_bool, false, None).unwrap();
            assert_eq!(re_bool.sheets[si].value(r, c), Value::Bool(next_b));
        }
    }

    #[test]
    fn xlsb_native_save_cached_baseline_consecutive_saves_and_fallback() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cached_roundtrip.xlsb");
        std::fs::copy(&fixture, &path).unwrap();

        let (mut wb, _) = load_xlsb(&path, false, None).unwrap();
        assert!(wb.xlsb_baseline.is_some());
        assert_eq!(
            wb.xlsb_baseline.as_ref().unwrap().digest,
            wb.xlsb_source.unwrap()
        );

        // Find an editable numeric cell and an editable plain text cell.
        let mut num_pos = None;
        let mut text_pos = None;
        for (si, sh) in wb.sheets.iter().enumerate() {
            for (pos, cell) in sh.iter() {
                if cell.formula.is_some() {
                    continue;
                }
                if num_pos.is_none() && matches!(cell.value, Value::Number(_)) {
                    num_pos = Some((si, pos.row, pos.col));
                }
                if text_pos.is_none() && matches!(cell.value, Value::Text(_)) {
                    text_pos = Some((si, pos.row, pos.col));
                }
            }
        }
        let (nsi, nr, nc) = num_pos.expect("numeric cell in real.xlsb");
        let (tsi, tr, tc) = text_pos.expect("text cell in real.xlsb");

        // Consecutive Save #1 via cached CoW baseline.
        wb.sheets[nsi].set(
            nr,
            nc,
            crate::Cell {
                value: Value::Number(11.5),
                formula: None,
            },
        );
        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r1.apply_to(&mut wb);
        let d1 = digest(&path).unwrap();
        assert_eq!(wb.xlsb_source, Some(d1));
        assert_eq!(wb.xlsb_baseline.as_ref().unwrap().digest, d1);

        // Consecutive Save #2 (hits refreshed CoW baseline without reloading source).
        wb.sheets[nsi].set(
            nr,
            nc,
            crate::Cell {
                value: Value::Number(22.75),
                formula: None,
            },
        );
        wb.sheets[tsi].set(
            tr,
            tc,
            crate::Cell {
                value: Value::Text("Consecutive-Save-2".into()),
                formula: None,
            },
        );
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r2.apply_to(&mut wb);
        let d2 = digest(&path).unwrap();
        assert_eq!(wb.xlsb_source, Some(d2));
        assert_eq!(wb.xlsb_baseline.as_ref().unwrap().digest, d2);

        // Save #3 with baseline explicitly cleared -> falls back cleanly to load_xlsb(source)
        // and repopulates baseline via SaveReceipt.
        wb.xlsb_baseline = None;
        wb.sheets[nsi].set(
            nr,
            nc,
            crate::Cell {
                value: Value::Number(33.25),
                formula: None,
            },
        );
        let r3 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r3.apply_to(&mut wb);
        let d3 = digest(&path).unwrap();
        assert_eq!(wb.xlsb_source, Some(d3));
        assert_eq!(wb.xlsb_baseline.as_ref().unwrap().digest, d3);

        let (reloaded, _) = load_xlsb(&path, false, None).unwrap();
        assert_eq!(reloaded.sheets[nsi].value(nr, nc), Value::Number(33.25));
        assert_eq!(
            reloaded.sheets[tsi].value(tr, tc),
            Value::Text("Consecutive-Save-2".into())
        );

        // External source modification must still be rejected even with cached baseline present.
        crate::patch::append_entry(&path, "vendor/external.txt", b"changed-externally").unwrap();
        let err = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap_err();
        assert!(
            format!("{err:#}").contains("其他进程修改")
                || format!("{err:#}").contains("原文件"),
            "unexpected error: {err:#}"
        );

        // Save As .xlsx clears both xlsb_source and xlsb_baseline (M9).
        let xlsx_copy = dir.path().join("converted.xlsx");
        let rx = crate::xlsx::save_atomic_with_receipt(&xlsx_copy, &wb).unwrap();
        rx.apply_to(&mut wb);
        assert!(wb.xlsb_source.is_none());
        assert!(wb.xlsb_baseline.is_none());
    }

    #[test]
    fn xlsb_native_verify_staged_patches_catches_corruption() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("staged.xlsb");

        let (mut wb, _) = load_xlsb(&fixture, false, None).unwrap();
        let (si, nr, nc) = wb
            .sheets
            .iter()
            .enumerate()
            .find_map(|(si, sh)| {
                sh.iter().find_map(|(p, c)| {
                    (c.formula.is_none() && matches!(c.value, Value::Number(_)))
                        .then_some((si, p.row, p.col))
                })
            })
            .expect("numeric cell in real.xlsb");
        let edited_cell = crate::Cell {
            value: Value::Number(99.5),
            formula: None,
        };
        wb.sheets[si].set(nr, nc, edited_cell.clone());
        let (digest_ok, staged_len) = stage_with_meta(&fixture, &staged, &wb).unwrap();
        assert_eq!(digest_ok, digest(&staged).unwrap());
        assert_eq!(staged_len, std::fs::metadata(&staged).unwrap().len());

        let zip_len = zip::ZipArchive::new(File::open(&staged).unwrap())
            .unwrap()
            .len();
        let mut edits = HashMap::new();
        edits.insert((nr, nc), edited_cell);
        let patched = vec![(si, "xl/worksheets/sheet1.bin".to_string(), edits)];

        // Clean staged package passes targeted verification.
        verify_staged_patches(&staged, zip_len, true, false, &patched, &wb).unwrap();

        // 1. Corrupting the patched cell value in sheet1.bin must fail verification.
        let bad_cell = dir.path().join("bad_cell.xlsb");
        std::fs::copy(&staged, &bad_cell).unwrap();
        let mut sheet_bytes = crate::fixups::read_part_file(&bad_cell, "xl/worksheets/sheet1.bin").unwrap();
        let mut pos = 0;
        let mut row = u32::MAX;
        let mut flipped = false;
        while let Some((id, r)) = next(&sheet_bytes, &mut pos).unwrap() {
            if id == 0 {
                row = word(&sheet_bytes[r.clone()], 0);
            } else if matches!(id, 2 | 5) && row == nr && word(&sheet_bytes[r.clone()], 0) == nc {
                sheet_bytes[r.start + 8] ^= 0xff;
                flipped = true;
                break;
            }
        }
        assert!(flipped);
        crate::patch::append_entry(&bad_cell, "xl/worksheets/sheet1.bin", &sheet_bytes).unwrap();
        let err = verify_staged_patches(&bad_cell, zip_len, true, false, &patched, &wb).unwrap_err();
        assert!(format!("{err:#}").contains("重读 XLSB 单元格校验失败"), "{err:#}");

        // 2. Corrupting xl/workbook.bin BrtCalcProp recalc ID must fail verification.
        let bad_calc = dir.path().join("bad_calc.xlsb");
        std::fs::copy(&staged, &bad_calc).unwrap();
        let mut book_bytes = crate::fixups::read_part_file(&bad_calc, "xl/workbook.bin").unwrap();
        let mut pos = 0;
        let mut set_nonzero = false;
        while let Some((id, r)) = next(&book_bytes, &mut pos).unwrap() {
            if id == 0x9d && r.len() >= 4 {
                book_bytes[r.start] = 1;
                set_nonzero = true;
                break;
            }
        }
        assert!(set_nonzero);
        crate::patch::append_entry(&bad_calc, "xl/workbook.bin", &book_bytes).unwrap();
        let err = verify_staged_patches(&bad_calc, zip_len, true, false, &patched, &wb).unwrap_err();
        assert!(format!("{err:#}").contains("重读 XLSB 计算配置校验失败"), "{err:#}");

        // 3. Untouched sharedStrings.bin with unspecified cstUnique=0 passes when sst_replaced=false
        //    even when need_sst=true (text edit reusing an existing SST entry), but fails strict
        //    count validation when sst_replaced=true.
        let zero_unique = dir.path().join("zero_unique_sst.xlsb");
        std::fs::copy(&staged, &zero_unique).unwrap();
        let mut sst_bytes =
            crate::fixups::read_part_file(&zero_unique, "xl/sharedStrings.bin").unwrap();
        let mut pos = 0;
        let mut zeroed = false;
        while let Some((id, r)) = next(&sst_bytes, &mut pos).unwrap() {
            if id == 0x9f && r.len() >= 8 {
                sst_bytes[r.start + 4..r.start + 8].fill(0);
                zeroed = true;
                break;
            }
        }
        assert!(zeroed);
        crate::patch::append_entry(&zero_unique, "xl/sharedStrings.bin", &sst_bytes).unwrap();
        let mut text_edits = HashMap::new();
        if let Some((tp, tc)) = wb.sheets[si]
            .iter()
            .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Text(_)))
        {
            text_edits.insert((tp.row, tp.col), tc.into_owned());
        }
        assert!(!text_edits.is_empty(), "expected text cell in real.xlsb");
        let patched_text = vec![(si, "xl/worksheets/sheet1.bin".to_string(), text_edits)];
        verify_staged_patches(&zero_unique, zip_len, true, false, &patched_text, &wb)
            .expect("untouched SST with cstUnique=0 must not spuriously fail when sst_replaced=false");
        let err = verify_staged_patches(&zero_unique, zip_len, true, true, &patched_text, &wb)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("共享字符串计数不一致"),
            "{err:#}"
        );

        // 4. Truncating the staged ZIP file must fail verification.
        let truncated = dir.path().join("truncated.xlsb");
        let raw = std::fs::read(&staged).unwrap();
        std::fs::write(&truncated, &raw[..raw.len() / 2]).unwrap();
        assert!(verify_staged_patches(&truncated, zip_len, true, false, &patched, &wb).is_err());
    }

    #[test]
    fn h5_empty_brt_cell_rstring_loads_and_saves_inplace_without_false_failure() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h5_empty_rstring.xlsb");
        std::fs::copy(&fixture, &path).unwrap();

        fn push_biff12_rec(out: &mut Vec<u8>, id: u16, body: &[u8]) {
            if id < 128 {
                out.push(id as u8);
            } else {
                out.push((id as u8 & 127) | 128);
                out.push((id >> 7) as u8);
            }
            let mut n = body.len();
            loop {
                let mut byte = (n & 127) as u8;
                n >>= 7;
                if n != 0 {
                    byte |= 128;
                }
                out.push(byte);
                if n == 0 {
                    break;
                }
            }
            out.extend_from_slice(body);
        }

        // Inject an empty BrtCellRString (0x003E, flags=0, cch=0) inside a new row before BrtEndSheetData (0x0092).
        let base_sheet = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.bin").unwrap();
        let mut rebuilt = Vec::with_capacity(base_sheet.len() + 64);
        let mut pos = 0usize;
        let mut injected = false;
        while let Some((id, r)) = next(&base_sheet, &mut pos).unwrap() {
            if id == 0x0092 && !injected {
                // BrtRowHdr (0x0000) for unused row 250
                let mut row_hdr = vec![0u8; 17];
                row_hdr[0..4].copy_from_slice(&250u32.to_le_bytes());
                push_biff12_rec(&mut rebuilt, 0x0000, &row_hdr);
                // BrtCellRString (0x003E): col=3 (4B) + style=0 (4B) + flags=0 (1B) + cch=0 (4B) = 13B
                let mut empty_rstr = vec![0u8; 13];
                empty_rstr[0..4].copy_from_slice(&3u32.to_le_bytes());
                push_biff12_rec(&mut rebuilt, 0x003e, &empty_rstr);
                injected = true;
            }
            push_biff12_rec(&mut rebuilt, id, &base_sheet[r.clone()]);
        }
        assert!(injected, "sheet1.bin must have BrtEndSheetData (0x0092)");
        crate::patch::append_entry(&path, "xl/worksheets/sheet1.bin", &rebuilt).unwrap();

        // Load workbook, edit an existing numeric cell on sheet 0, and save in-place.
        let mut wb = crate::xlsx::load(&path).expect("xlsb with empty BrtCellRString must load");
        assert_eq!(wb.sheets[0].value(250, 3), Value::Empty);
        let (nr, nc, old_num) = wb.sheets[0]
            .iter()
            .find_map(|(p, c)| match (c.formula.as_ref(), &c.value) {
                (None, Value::Number(v)) => Some((p.row, p.col, *v)),
                _ => None,
            })
            .expect("expected numeric cell in real.xlsb sheet 0");
        let new_num = old_num + 77.25;
        wb.sheets[0].set(
            nr,
            nc,
            crate::Cell {
                value: Value::Number(new_num),
                formula: None,
            },
        );
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("in-place XLSB save with untouched empty BrtCellRString must pass verification");
        receipt.adopt_document(&mut wb, &path, true);

        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(nr, nc), Value::Number(new_num));
        assert_eq!(reopened.sheets[0].value(250, 3), Value::Empty);
    }
}
