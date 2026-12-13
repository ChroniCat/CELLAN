//! Conservative BIFF12 source edit. Worksheet records never change size, so the
//! binary row index and references from opaque parts remain valid.
use super::{format, load_xlsb};
use crate::{Value, Workbook};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Write},
    ops::Range,
    path::Path,
};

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
        let uses = self
            .uses
            .get_mut(old as usize)
            .context("共享字符串引用无法核验")?;
        ensure!(*uses > 0, "共享字符串引用数不一致");
        *uses -= 1;
        if let Some(&i) = self.indices.get(text) {
            return Ok(i);
        }
        if *uses == 0 && self.can_replace && !self.reserved.contains(&old) {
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

fn read(zip: &mut zip::ZipArchive<File>, part: &str) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    zip.by_name(part)?.read_to_end(&mut data)?;
    Ok(data)
}

pub(crate) fn stage(source: &Path, staged: &Path, wb: &Workbook) -> Result<[u8; 32]> {
    ensure!(
        wb.xlsb_source == Some(digest(source)?),
        "来源已被其他进程修改"
    );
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
    let mut zip = zip::ZipArchive::new(File::open(source)?)?;
    crate::office_compat::ensure_unsigned_package(source)?;
    ensure!(
        zip.index_for_name(crate::audit::AUDIT_CUSTOM_XML_PART)
            .is_none(),
        "包含防篡改审计链的工作簿需在可签署审计记录的格式中编辑"
    );
    let (base, diag) = load_xlsb(source, wb.has_vba, None)?;
    ensure!(
        diag.problems
            .iter()
            .all(|p| p.what == "XLSB 兼容导入" || p.what == "单元格样式"),
        "存在未能完整读取的工作表"
    );
    ensure!(
        base.sheets.len() == wb.sheets.len()
            && base.names == wb.names
            && base.sources == wb.sources
            && base.links == wb.links
            && base.pivots == wb.pivots
            && base.external_pivots == wb.external_pivots
            && base.date_system == wb.date_system
            && base.compatibility_version == wb.compatibility_version
            && base.calc_manual == wb.calc_manual
            && base.calc_iterate == wb.calc_iterate
            && base.calc_max_iterations == wb.calc_max_iterations
            && base.calc_max_change == wb.calc_max_change,
        "工作表或计算配置发生改变"
    );
    let (sheets, _, _, _) = format::parts(&mut zip)?;
    let mut replaced = HashMap::new();

    // First validate workbook.bin protection & calc mode (tiny part) and collect
    // per-sheet diffs in memory so unmodified sheets are never decompressed when
    // no text cells changed.
    let mut book = read(&mut zip, "xl/workbook.bin")?;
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
            calc = Some(r);
        }
    }

    let mut per_sheet_changes: Vec<(String, HashMap<(u32, u32), crate::Cell>)> = Vec::new();
    let mut has_text_edits = false;
    for (before, after) in base.sheets.iter().zip(&wb.sheets) {
        ensure!(
            super::super::biff8::same_sheet_metadata(before, after) && after.protection.is_none(),
            "表名、格式、对象或版式有更改"
        );
        ensure!(before.len() == after.len(), "尚不支持插入或删除单元格");
        let mut changes = HashMap::new();
        for (p, c) in after.iter() {
            let old = before.get(p.row, p.col).context("只能写回原有单元格")?;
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
            per_sheet_changes.push((part, changes));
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
        shared.can_replace = crate::office_compat::inspect(source).is_ok();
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
        for (_, changes) in &per_sheet_changes {
            for cell in changes.values() {
                if let Value::Text(text) = &cell.value
                    && let Some(&id) = originals.get(text.as_ref())
                {
                    shared.reserved.insert(id);
                    shared.indices.insert(text.to_string(), id);
                }
            }
        }
        shared.uses = vec![0; shared.plain.len()];
        if !sst.is_empty() {
            let modified_parts: HashSet<&str> = per_sheet_changes
                .iter()
                .map(|(part, _)| part.as_str())
                .collect();
            for part in sheets.values() {
                let source = read(&mut zip, part)?;
                let mut at = 0;
                while let Some((id, r)) = next(&source, &mut at)? {
                    if id == 7
                        && r.len() == 12
                        && let Some(count) = shared.uses.get_mut(word(&source, r.start + 8) as usize)
                    {
                        *count += 1;
                    }
                }
                if modified_parts.contains(part.as_str()) {
                    decompressed_modified.insert(part.clone(), source);
                }
            }
        }
        refs_counted = shared
            .uses
            .iter()
            .map(|&count| u64::from(count))
            .sum::<u64>()
            == shared.total as u64;
    }

    let mut changed_input = false;
    for (part, mut changes) in per_sheet_changes {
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
            if (1..=0xb).contains(&id)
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
        replaced.insert(part, data);
    }
    if changed_input {
        let calc = calc.context("缺少工作簿计算配置")?;
        // Zero is the oldest recalc engine ID. Excel rebuilds dependent caches on open.
        book[calc.start..calc.start + 4].fill(0);
        replaced.insert("xl/workbook.bin".into(), book);
    }
    if !shared.edits.is_empty() || !shared.added.is_empty() {
        ensure!(refs_counted, "共享字符串可能被其他部件引用");
        ensure!(
            !zip.file_names()
                .any(|n| n.starts_with("xl/macrosheets/") || n.starts_with("xl/dialogsheets/")),
            "不能验证非工作表中的共享字符串引用"
        );
        shared.append(&mut sst)?;
        replaced.insert("xl/sharedStrings.bin".into(), sst);
    }
    if replaced.is_empty() {
        std::fs::copy(source, staged)?;
        return digest(staged);
    }
    let mut out = zip::ZipWriter::new(std::io::BufWriter::with_capacity(
        256 * 1024,
        File::create(staged)?,
    ));
    out.set_raw_comment(zip.comment().into())?;
    // Older ZIP writers used this optional field; carry existing bytes through
    // without defining any new application metadata in it.
    #[allow(deprecated)]
    out.set_raw_zip64_comment(zip.zip64_comment().map(Into::into))?;
    for i in 0..zip.len() {
        let f = zip.by_index(i)?;
        if let Some(bytes) = replaced.remove(f.name()) {
            let opts = f.options();
            out.start_file(f.name(), opts)?;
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
    let (verified, _) = load_xlsb(staged, wb.has_vba, None)?;
    for (expected, actual) in wb.sheets.iter().zip(&verified.sheets) {
        ensure!(
            actual.len() == expected.len()
                && expected
                    .iter()
                    .all(|(p, c)| actual.get(p.row, p.col).as_deref() == Some(&*c)),
            "重读 XLSB 单元格校验失败"
        );
    }
    digest(staged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
}
