//! Incremental BIFF8 cell notes. The global FDGG owns shape ID clusters;
//! each sheet's logical OfficeArt stream is split around BIFF OBJ and TxO.
//! Keep unrelated shapes, images, controls and chart substreams verbatim.
use crate::biff8_added_sheets::relocate;
use crate::biff8_reloc::{BOF, CONTINUE, EOF, MAX_BIFF_BODY, MSODRAWINGGROUP, WorkbookLayout};
use crate::model::{CellRef, Sheet, Workbook};
use crate::xls_write::notes;
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

const DRAWING: u16 = 0x00EC;
const OBJ: u16 = 0x005D;
const TXO: u16 = 0x01B6;
const NOTE: u16 = 0x001C;
const CLUSTER: u32 = 1024;
type Edit = (Range<usize>, Vec<u8>);

fn word(src: &[u8], p: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        src.get(p..p + 2).context("批注记录截断")?.try_into()?,
    ))
}
fn dword(src: &[u8], p: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        src.get(p..p + 4).context("绘图记录截断")?.try_into()?,
    ))
}
fn set32(src: &mut [u8], p: usize, value: u32) {
    src[p..p + 4].copy_from_slice(&value.to_le_bytes());
}
fn record(data: &[u8], p: &mut usize) -> Result<(u16, Range<usize>)> {
    let start = *p;
    let tag = word(data, start)?;
    *p += 4 + usize::from(word(data, start + 2)?);
    ensure!(*p <= data.len(), "批注记录长度越界");
    Ok((tag, start..*p))
}
fn emit(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

/// The original OfficeArtBStore (including embedded media) follows the FDGG.
/// Split it off once so allocating a cluster does not move every image.
struct Group {
    range: Range<usize>,
    head: Vec<u8>,
    tail: Vec<u8>,
    clusters: HashMap<u16, usize>,
}
impl Group {
    fn parse(data: &[u8], layout: &WorkbookLayout) -> Result<Self> {
        let at = layout
            .sst_range
            .as_ref()
            .map_or(layout.globals_eof_pos, |r| r.start);
        let mut range = at..at;
        let mut head = Vec::new();
        let mut p = 0;
        while p < layout.globals_end {
            let (tag, r) = record(data, &mut p)?;
            if tag != MSODRAWINGGROUP {
                continue;
            }
            ensure!(range.is_empty(), "工作簿含多个绘图组");
            head.extend_from_slice(&data[r.start + 4..p]);
            while p < layout.globals_end && matches!(word(data, p)?, CONTINUE | MSODRAWINGGROUP) {
                let (_, next) = record(data, &mut p)?;
                head.extend_from_slice(&data[next.start + 4..p]);
            }
            range = r.start..p;
        }
        if range.is_empty() {
            // Empty DggContainer / FDGG. Defaults are appended on first use.
            head.resize(32, 0);
            head[0] = 15;
            head[2..4].copy_from_slice(&0xf000u16.to_le_bytes());
            head[10..12].copy_from_slice(&0xf006u16.to_le_bytes());
            set32(&mut head, 12, 16);
            set32(&mut head, 20, 1);
        }
        let n = dword(&head, 20)? as usize;
        let end = 16 + dword(&head, 12)? as usize;
        ensure!(
            word(&head, 2)? == 0xf000
                && word(&head, 10)? == 0xf006
                && n > 0
                && end == 32 + 8 * (n - 1)
                && end <= head.len(),
            "原文件绘图组的编号表不完整"
        );
        let tail = head.split_off(end);
        let mut clusters = HashMap::new();
        for i in (32..end).step_by(8) {
            let id = dword(&head, i)?;
            ensure!(
                id <= 4095 && dword(&head, i + 4)? <= CLUSTER,
                "原文件绘图编号超出范围"
            );
            clusters.insert(id as u16, i);
        }
        Ok(Self {
            range,
            head,
            tail,
            clusters,
        })
    }
    fn new_drawing(&mut self) -> Result<u16> {
        let id = (1..=4095)
            .find(|id| !self.clusters.contains_key(id))
            .context("工作簿绘图编号不足")?;
        let count = dword(&self.head, 28)?
            .checked_add(1)
            .context("绘图数量溢出")?;
        set32(&mut self.head, 28, count);
        Ok(id)
    }
    fn allocate(&mut self, id: u16) -> Result<u32> {
        let current = self.clusters.get(&id).copied();
        let off = if let Some(i) = current
            && dword(&self.head, i + 4)? < CLUSTER
        {
            i
        } else {
            let i = self.head.len();
            self.head.extend_from_slice(&u32::from(id).to_le_bytes());
            self.head.extend_from_slice(&0u32.to_le_bytes());
            self.clusters.insert(id, i);
            let n = dword(&self.head, 20)?;
            set32(&mut self.head, 20, n + 1);
            i
        };
        let used = dword(&self.head, off + 4)?;
        let cluster = u32::try_from((off - 32) / 8 + 1)?;
        let shape = cluster
            .checked_mul(CLUSTER)
            .and_then(|n| n.checked_add(used))
            .filter(|&n| n < u32::MAX)
            .context("工作簿形状编号不足")?;
        set32(&mut self.head, off + 4, used + 1);
        let max = dword(&self.head, 16)?.max(shape + 1);
        set32(&mut self.head, 16, max);
        let count = dword(&self.head, 24)?
            .checked_add(1)
            .context("形状数量溢出")?;
        set32(&mut self.head, 24, count);
        Ok(shape)
    }
    fn finish(mut self) -> Edit {
        if self.range.is_empty() {
            notes::finish_group(&mut self.head);
        } else {
            notes::finish_art(&mut self.head, 16);
            self.head.extend_from_slice(&self.tail);
            notes::finish_art(&mut self.head, 8);
        }
        let mut out = Vec::new();
        for (i, chunk) in self.head.chunks(MAX_BIFF_BODY).enumerate() {
            emit(
                &mut out,
                if i == 0 { MSODRAWINGGROUP } else { CONTINUE },
                chunk,
            );
        }
        (self.range, out)
    }
}

/// Physical record offsets for a comment. A single logical OfficeArtSpContainer
/// spans the MSODRAWING before OBJ and the 8-byte ClientTextbox after OBJ.
struct Comment {
    shape: Range<usize>,
    shape_end: usize,
    obj: Range<usize>,
    txo: Option<Range<usize>>,
}

#[derive(Default)]
struct Objects {
    header: Option<usize>,
    art: Vec<u8>,
    ids: HashSet<u16>,
    comments: HashMap<u16, Comment>,
    notes: HashMap<CellRef, (u16, Range<usize>)>,
    insert: Option<usize>,
    selected: bool,
}

impl Objects {
    fn parse(data: &[u8], range: Range<usize>) -> Result<Self> {
        let mut out = Self::default();
        let mut p = range.start;
        let mut depth = 0usize;
        let mut drawing = None;
        let mut comment = None;
        // Skip nested chart BOF/EOF and all cell records without collecting
        // offsets for the millions of unrelated cells in a large sheet.
        while p < range.end {
            let (tag, mut r) = record(data, &mut p)?;
            if tag == BOF {
                depth += 1;
                continue;
            }
            if tag == EOF && depth > 1 {
                depth -= 1;
                continue;
            }
            if depth != 1 {
                continue;
            }
            if matches!(tag, OBJ | TXO) {
                while p < range.end && word(data, p)? == CONTINUE {
                    record(data, &mut p)?;
                }
            }
            let body = &data[r.start + 4..r.end];
            match tag {
                0x0012 | 0x0063 => ensure!(word(body, 0)? == 0, "受保护工作表不能更改批注"),
                DRAWING => {
                    if out.header.is_none() {
                        ensure!(body.len() >= 32 && out.art.is_empty(), "工作表绘图头不完整");
                        out.header = Some(r.start + 4);
                    }
                    out.art.extend_from_slice(body);
                    while p < range.end && word(data, p)? == CONTINUE {
                        let (_, next) = record(data, &mut p)?;
                        out.art.extend_from_slice(&data[next.start + 4..next.end]);
                        r = next;
                    }
                    drawing = Some(r);
                }
                OBJ => {
                    ensure!(
                        word(body, 0)? == 0x15 && word(body, 2)? == 18,
                        "无法核验现有对象编号"
                    );
                    let id = word(body, 6)?;
                    ensure!(out.ids.insert(id), "工作表含重复的对象编号");
                    comment = None;
                    if word(body, 4)? == 0x19 {
                        let shape = drawing.take().context("批注对象缺少绘图记录")?;
                        out.comments.insert(
                            id,
                            Comment {
                                shape,
                                shape_end: out.art.len() + 8,
                                obj: r.start..p,
                                txo: None,
                            },
                        );
                        comment = Some(id);
                    }
                }
                TXO => {
                    if let Some(id) = comment.take() {
                        out.comments.get_mut(&id).context("找不到批注对象")?.txo = Some(r.start..p);
                    }
                }
                NOTE => {
                    let key = CellRef::new(word(body, 0)?.into(), word(body, 2)?.into());
                    let id = word(body, 6)?;
                    ensure!(
                        out.notes.insert(key, (id, r.clone())).is_none(),
                        "存在重复的批注位置"
                    );
                    out.insert.get_or_insert(r.start);
                }
                0x00ed | 0x0866 | 0x00b0 | 0x023e | 0x00e5 | 0x01b8 | 0x01b0 | 0x01b2 | EOF => {
                    out.selected |= tag == 0x00ed;
                    out.insert.get_or_insert(r.start);
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

/// Locate the exact set of top-level shapes by their logical end position.
/// Only simple note shapes may be removed, never an enclosing group or an
/// unrecognized tail (e.g. an OfficeArtSolverContainer with references).
fn shape_ranges(art: &[u8]) -> Result<HashMap<usize, (usize, u32)>> {
    ensure!(
        word(art, 2)? == 0xf002
            && dword(art, 4)? as usize + 8 == art.len()
            && word(art, 10)? == 0xf008
            && dword(art, 12)? == 8
            && word(art, 26)? == 0xf003
            && dword(art, 28)? as usize + 32 == art.len(),
        "工作表绘图中含未支持的对象关系，无法增删批注"
    );
    let mut shapes = HashMap::new();
    let mut start = 32;
    while start < art.len() {
        let end = start + 8 + dword(art, start + 4)? as usize;
        ensure!(end <= art.len(), "形状记录截断");
        if word(art, start + 2)? == 0xf004 {
            let mut child = start + 8;
            if word(art, child + 2)? == 0xf009 {
                child += 8 + dword(art, child + 4)? as usize;
            }
            ensure!(
                child + 16 <= end && word(art, child + 2)? == 0xf00a && dword(art, child + 4)? == 8,
                "无法核验形状编号"
            );
            shapes.insert(end, (start, dword(art, child + 8)?));
        }
        start = end;
    }
    Ok(shapes)
}

fn remove_comment(
    data: &[u8],
    art: &[u8],
    obj: &Comment,
    txo: &Range<usize>,
    start: usize,
    edits: &mut Vec<Edit>,
    header: Option<usize>,
    prefix: &mut usize,
) -> Result<usize> {
    let len = obj.shape_end - start;
    let body = obj.shape.len() - 4;
    ensure!(
        len >= 32
            && len - 8 <= body
            && obj.shape.end == obj.obj.start
            && obj.obj.end + 12 == txo.start
            && data.get(obj.obj.end..txo.start)
                == Some(&[0xec, 0, 8, 0, 0, 0, 0x0d, 0xf0, 0, 0, 0, 0])
            && art.get(obj.shape_end - 16..obj.shape_end - 8)
                == Some(&[0, 0, 0x11, 0xf0, 0, 0, 0, 0])
            && word(art, start + 8)? >> 4 == 202,
        "原批注绘图的对象关联不完整，无法安全删除"
    );
    let keep = body - (len - 8);
    if keep == 0 {
        edits.push((obj.shape.start..txo.end, Vec::new()));
    } else {
        // The first drawing shares its MSODRAWING with the group header.
        ensure!(
            Some(obj.shape.start + 4) == header && keep >= 32,
            "批注绘图记录包含其他形状，无法安全删除"
        );
        *prefix = keep;
        edits.push((obj.shape.start + 4 + keep..txo.end, Vec::new()));
    }
    Ok(len)
}

fn patch_sheet(
    data: &[u8],
    range: Range<usize>,
    base: Option<&Sheet>,
    sheet: &Sheet,
    group: &mut Group,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    ensure!(
        !base
            .into_iter()
            .chain([sheet])
            .any(|s| s.protection.as_ref().is_some_and(|p| p.sheet || p.objects)),
        "受保护工作表不能更改批注"
    );
    let objects = Objects::parse(data, range)?;
    let first_edit = edits.len();
    let mut prefix = match objects.header {
        Some(at) => usize::from(word(data, at - 2)?),
        None => 0,
    };
    let mut added = Vec::new();
    for (key, note) in sheet.notes.iter() {
        let old = base.and_then(|s| s.notes.get(key));
        if old != Some(note) {
            notes::validate_note(sheet, key, note)?;
        }
        if old.is_none() {
            ensure!(
                !objects.notes.contains_key(key),
                "不能覆盖原件中未完整读取的批注"
            );
            added.push((key, note));
        }
    }
    added.sort_unstable_by_key(|(k, _)| **k);
    let mut shapes = None;
    let mut deleted = 0u32;
    let mut deleted_len = 0;
    if let Some(before) = base {
        let mut touched = HashSet::new();
        for (key, old) in before.notes.iter() {
            let new = sheet.notes.get(key);
            if new == Some(old) {
                continue;
            }
            let (id, note_range) = objects.notes.get(key).context("找不到原批注记录")?;
            ensure!(touched.insert(*id), "存在重复的批注对象编号");
            let obj = objects.comments.get(id).context("原批注缺少对应的对象")?;
            let txo = obj.txo.as_ref().context("原批注缺少对应的文本框")?;
            if let Some(new) = new {
                if new.text != old.text {
                    let mut buf = Vec::new();
                    notes::write_txo(&mut buf, &new.text);
                    // Retain existing alignment, lock and orientation settings.
                    ensure!(
                        word(data, txo.start + 2)? == 18,
                        "批注文本框含额外设置，无法覆盖"
                    );
                    buf[4..14].copy_from_slice(&data[txo.start + 4..txo.start + 14]);
                    edits.push((txo.clone(), buf));
                }
                if new.author != old.author {
                    let mut buf = Vec::new();
                    notes::write_note(&mut buf, new, *id, word(data, note_range.start + 8)?);
                    edits.push((note_range.clone(), buf));
                }
            } else {
                ensure!(!objects.selected, "工作表含绘图选择引用，无法安全删除批注");
                if shapes.is_none() {
                    shapes = Some(shape_ranges(&objects.art)?)
                }
                let (start, _) = shapes
                    .as_mut()
                    .and_then(|s| s.remove(&obj.shape_end))
                    .context("找不到原批注对应的独立形状")?;
                deleted_len += remove_comment(
                    data,
                    &objects.art,
                    obj,
                    txo,
                    start,
                    edits,
                    objects.header,
                    &mut prefix,
                )?;
                deleted += 1;
                edits.push((note_range.clone(), Vec::new()));
            }
        }
    }
    if added.is_empty() && deleted == 0 {
        return Ok(());
    }
    let remaining = dword(&group.head, 24)?
        .checked_sub(deleted)
        .context("工作簿形状计数无效")?;
    set32(&mut group.head, 24, remaining);
    let count_added = u32::try_from(added.len())?;
    let mut bytes = Vec::new();
    let mut new_notes = Vec::new();
    let (id, count, mut last, mut header) = if objects.header.is_some() {
        if shapes.is_none() {
            shapes = Some(shape_ranges(&objects.art)?)
        }
        let id = word(&objects.art, 8)? >> 4;
        ensure!(
            id > 0 && group.clusters.contains_key(&id),
            "工作表绘图编号缺失"
        );
        let count = dword(&objects.art, 16)?
            .checked_sub(deleted)
            .filter(|&v| v > 0)
            .and_then(|v| v.checked_add(count_added))
            .context("工作表形状计数无效")?;
        let last = if deleted != 0 && added.is_empty() {
            let remaining = shapes.as_ref().context("无法核验剩余形状")?;
            ensure!(remaining.len() == count as usize, "无法核验剩余形状编号");
            remaining
                .iter()
                .max_by_key(|(end, _)| *end)
                .context("缺少绘图组形状")?
                .1
                .1
        } else {
            dword(&objects.art, 20)?
        };
        (id, count, last, Vec::new())
    } else {
        let id = group.new_drawing()?;
        let first = group.allocate(id)?;
        let count = count_added + 1;
        let (header, _, _) = notes::drawing_header(id, first, count);
        (id, count, first, header)
    };
    let mut art_len = objects
        .art
        .len()
        .checked_sub(deleted_len)
        .context("绘图长度无效")?
        + header.len();
    let mut free = (1..=u16::MAX).filter(|n| !objects.ids.contains(n));
    // A stale FDGG.cspidCur can point back into a live chart or note even
    // though the new BIFF OBJ ID is free. Never reuse a surviving shape ID.
    let mut active: HashSet<u32> = shapes
        .iter()
        .flat_map(|m| m.values().map(|&(_, shape)| shape))
        .collect();
    for (key, note) in added {
        let oid = free.next().context("工作表对象编号不足")?;
        last = group.allocate(id)?;
        ensure!(active.insert(last), "工作表绘图编号重复");
        let mut part = std::mem::take(&mut header);
        let prior = part.len();
        notes::note_shape(&mut part, key, last);
        art_len += part.len() - prior;
        let split = part.len() - 8;
        emit(&mut bytes, DRAWING, &part[..split]);
        notes::write_obj(&mut bytes, oid)?;
        emit(&mut bytes, DRAWING, &part[split..]);
        notes::write_txo(&mut bytes, &note.text);
        notes::write_note(&mut new_notes, note, oid, notes::note_flags(sheet, key));
    }
    let mut fields = [0u8; 32];
    let pos = objects.header;
    if let Some(at) = pos {
        fields.copy_from_slice(&data[at..at + 32]);
    } else {
        fields.copy_from_slice(&bytes[4..36]);
    }
    set32(&mut fields, 4, u32::try_from(art_len - 8)?);
    set32(&mut fields, 16, count);
    set32(&mut fields, 20, last);
    set32(&mut fields, 28, u32::try_from(art_len - 32)?);
    if let Some(at) = pos {
        // Excel's file validator requires the first surviving shape to share
        // MSODRAWING with the patriarch, even after deleting the first note.
        // Skip a consecutive run of removed note objects before joining them.
        edits[first_edit..].sort_by_key(|(r, _)| r.start);
        let insert = objects.insert.context("找不到批注写入位置")?;
        let mut next = at + prefix;
        for (r, replacement) in &edits[first_edit..] {
            if next < insert && r.start == next && replacement.is_empty() {
                next = r.end;
            }
        }
        if next == insert && !bytes.is_empty() {
            prefix += usize::from(word(&bytes, 2)?);
            bytes.drain(..4);
        } else if next < insert && word(data, next)? == DRAWING {
            prefix += usize::from(word(data, next + 2)?);
            edits.push((next..next + 4, Vec::new()));
        }
        ensure!(
            prefix <= MAX_BIFF_BODY,
            "原工作表的首个形状过大，无法合并批注绘图记录"
        );
        edits.push((at - 2..at, (prefix as u16).to_le_bytes().to_vec()));
        edits.push((at..at + 32, fields.to_vec()));
    } else {
        bytes[4..36].copy_from_slice(&fields);
    }
    if !bytes.is_empty() {
        let insert = objects.insert.context("找不到批注写入位置")?;
        bytes.extend_from_slice(&new_notes);
        edits.push((insert..insert, bytes));
    }
    Ok(())
}

/// Call after the new worksheets have been written, with projected traditional
/// notes (thread metadata is handled by the caller). No cells are regenerated.
pub(crate) fn patch(data: &[u8], base: &Workbook, wb: &Workbook) -> Result<Vec<u8>> {
    let layout = WorkbookLayout::parse(data)?;
    layout.ensure_relocatable()?;
    let mut group = Group::parse(data, &layout)?;
    let mut edits = Vec::new();
    for sh in &wb.sheets {
        let before = base.sheets.iter().find(|s| s.name == sh.name);
        if before.map_or_else(|| sh.notes.is_empty(), |s| s.notes == sh.notes) {
            continue;
        }
        let idx = *layout
            .sheet_by_name
            .get(&sh.name)
            .context("找不到批注所在工作表")?;
        patch_sheet(
            data,
            layout.substreams[idx].range.clone(),
            before,
            sh,
            &mut group,
            &mut edits,
        )
        .with_context(|| format!("工作表「{}」无法写回 .xls 批注", sh.name))?;
    }
    if edits.is_empty() {
        return Ok(data.to_vec());
    }
    edits.push(group.finish());
    relocate(data, &layout, edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notes::Note;
    use std::io::Read;
    use std::path::Path;

    fn stream(path: &Path) -> Vec<u8> {
        let mut data = Vec::new();
        cfb::open(path)
            .unwrap()
            .open_stream("Workbook")
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        data
    }

    fn add(sh: &mut Sheet, row: u32, col: u32, text: &str) {
        sh.notes.insert(
            CellRef::new(row, col),
            Note {
                r: row,
                c: col,
                text: text.into(),
                author: "甲".into(),
            },
        );
    }

    #[test]
    fn removing_first_note_keeps_chart_and_first_shape_in_the_drawing_record() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office-compat/metadata.xls");
        let data = stream(&path);
        let base = crate::xls_read::load_from_stream(&path, &data).unwrap();
        assert_eq!(base.sheets[0].notes.len(), 1);
        let mut edited = base.clone();
        edited.sheets[0].notes.clear();
        add(&mut edited.sheets[0], 10, 8, "新批注");
        let patched = patch(&data, &base, &edited).unwrap();
        let check = crate::xls_read::load_from_stream(&path, &patched).unwrap();
        assert_eq!(check.sheets[0].notes, edited.sheets[0].notes);
        // The chart OBJ and its entire nested substream must survive verbatim.
        let chart = |bytes: &[u8]| {
            let range = WorkbookLayout::parse(bytes).unwrap().substreams[0]
                .range
                .clone();
            let mut p = range.start;
            while p < range.end {
                let (id, r) = record(bytes, &mut p).unwrap();
                if id == OBJ && word(bytes, r.start + 8).unwrap() == 5 {
                    assert_eq!(word(bytes, p).unwrap(), BOF);
                    while record(bytes, &mut p).unwrap().0 != EOF {}
                    return bytes[r.start..p].to_vec();
                }
            }
            panic!("missing chart");
        };
        assert_eq!(chart(&data), chart(&patched));
        let range = WorkbookLayout::parse(&patched).unwrap().substreams[0]
            .range
            .clone();
        let at = Objects::parse(&patched, range).unwrap().header.unwrap();
        assert_eq!(
            word(&patched, at + usize::from(word(&patched, at - 2).unwrap())).unwrap(),
            OBJ
        );
        // Reject changes to IDs in ambiguous source associations.
        let mut broken = data;
        let target = Objects::parse(
            &broken,
            WorkbookLayout::parse(&broken).unwrap().substreams[0]
                .range
                .clone(),
        )
        .unwrap();
        let note = target.notes.values().next().unwrap().1.start;
        broken[note + 10..note + 12].copy_from_slice(&0xffffu16.to_le_bytes());
        assert!(patch(&broken, &base, &edited).is_err());
    }

    #[test]
    fn stale_cluster_counter_cannot_reuse_a_live_note_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.xls");
        let mut base = Workbook::new_blank();
        add(&mut base.sheets[0], 0, 0, "已有批注");
        crate::xlsx::save_atomic(&path, &base).unwrap();
        let mut data = stream(&path);
        let mut edited = base.clone();
        add(&mut edited.sheets[0], 1, 0, "另一批注");
        let layout = WorkbookLayout::parse(&data).unwrap();
        let group = Group::parse(&data, &layout).unwrap();
        // One cluster, with the patriarch in slot 0 and the note in slot 1.
        assert_eq!(dword(&group.head, 36).unwrap(), 2);
        set32(&mut data, group.range.start + 4 + 36, 1);
        let err = patch(&data, &base, &edited).unwrap_err();
        assert!(format!("{err:#}").contains("工作表绘图编号重复"));
    }

    #[test]
    fn new_note_drawings_cross_clusters_and_survive_delete_then_add() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.xls");
        let base = Workbook::new_blank();
        crate::xlsx::save_atomic(&path, &base).unwrap();
        let data = stream(&path);
        let mut edited = base.clone();
        for row in 0..1025 {
            add(&mut edited.sheets[0], row, 2, "批注");
        }
        add(&mut edited.sheets[0], 65535, 255, &"中文😀".repeat(3000));
        let patched = patch(&data, &base, &edited).unwrap();
        let check = crate::xls_read::load_from_stream(&path, &patched).unwrap();
        assert_eq!(check.sheets[0].notes, edited.sheets[0].notes);
        let layout = WorkbookLayout::parse(&patched).unwrap();
        let group = Group::parse(&patched, &layout).unwrap();
        assert_eq!(dword(&group.head, 20).unwrap(), 3);
        assert_eq!(dword(&group.head, 24).unwrap(), 1027);
        let blank = patch(&patched, &edited, &base).unwrap();
        assert!(crate::notes::parse_xls_notes_stream(&blank).is_empty());
        let mut single = base.clone();
        add(&mut single.sheets[0], 0, 0, "重建");
        let next = patch(&blank, &base, &single).unwrap();
        let check = crate::xls_read::load_from_stream(&path, &next).unwrap();
        assert_eq!(check.sheets[0].notes, single.sheets[0].notes);
        let layout = WorkbookLayout::parse(&next).unwrap();
        let at = Objects::parse(&next, layout.substreams[0].range.clone())
            .unwrap()
            .header
            .unwrap();
        assert_eq!(
            word(&next, at + usize::from(word(&next, at - 2).unwrap())).unwrap(),
            OBJ
        );
    }
}
