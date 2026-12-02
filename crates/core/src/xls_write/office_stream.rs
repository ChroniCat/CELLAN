//! Relocate positions in a private, unencrypted BIFF8 Workbook stream produced by Office.
//! Sheet row blocks are copied as a unit, so the offsets *within* DBCell remain valid.
use super::{BOF, BOUNDSHEET, CONTINUE, EOF, FONT, LABELSST, SST};
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, ops::Range, sync::Arc};

const EXTSST: u16 = 0xff;
const INDEX: u16 = 0x020b;
const DBCELL: u16 = 0xd7;
const DEF_COL_WIDTH: u16 = 0x55;

#[derive(Debug)]
pub(super) struct Label {
    pub(super) sheet: usize,
    pub(super) row: u16,
    pub(super) col: u16,
    pub(super) index: u32,
    field: usize,
}

pub(super) struct Layout {
    pub(super) fonts: Vec<Vec<u8>>,
    pub(super) palette: Option<Vec<u8>>,
    pub(super) sst: (usize, usize),
    pub(super) sheets: Vec<String>,
    pub(super) labels: Vec<Label>,
    end_fonts: usize,
    strings: Range<usize>,
    has_extsst: bool,
    pointers: Vec<(usize, usize)>,
    original_len: usize,
}

fn word(b: &[u8], i: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(i..i + 2).context("缺少 BIFF8 字段")?.try_into()?,
    ))
}
fn dword(b: &[u8], i: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(i..i + 4).context("缺少 BIFF8 位置")?.try_into()?,
    ))
}
fn record(b: &[u8], at: usize) -> Result<(u16, &[u8])> {
    let n = usize::from(word(b, at + 2)?);
    ensure!(n <= 8224, "Office BIFF8 记录长度不适用");
    Ok((
        word(b, at)?,
        b.get(at + 4..at + 4 + n)
            .context("Office BIFF8 记录不完整")?,
    ))
}
fn bof(b: &[u8], at: usize, kind: u16) -> Result<()> {
    let (tag, body) = record(b, at)?;
    ensure!(
        tag == BOF && word(body, 0)? == 0x0600 && word(body, 2)? == kind,
        "Office 工作簿的子流类型或位置不适用"
    );
    Ok(())
}

fn sheet_name(b: &[u8]) -> Result<String> {
    ensure!(b.len() >= 8 && b[5] == 0, "仅能重定位普通工作表");
    let count = usize::from(b[6]);
    let text = &b[8..];
    ensure!(
        (1..=31).contains(&count) && b[7] <= 1 && text.len() == count * (1 + usize::from(b[7])),
        "Office 工作表名无效"
    );
    if b[7] == 0 {
        Ok(text.iter().map(|&c| char::from(c)).collect())
    } else {
        Ok(String::from_utf16(
            &text
                .chunks_exact(2)
                .map(|u| u16::from_le_bytes([u[0], u[1]]))
                .collect::<Vec<_>>(),
        )?)
    }
}

// These global records describe settings, formats, names, or workbook-local IDs.
// Private records, encryption, pivot caches, and macro/chart substreams require
// a different relocation inventory. Do not guess whether they contain positions.
fn global_record(tag: u16) -> bool {
    matches!(
        tag,
        BOF | 0x000e
            | 0x0012
            | 0x0013
            | 0x0017
            | 0x0018
            | 0x0019
            | 0x0022
            | 0x003d
            | 0x0040
            | 0x0042
            | 0x005c
            | 0x008c
            | 0x008d
            | 0x009c
            | 0x00c1
            | 0x00da
            | 0x00e0
            | 0x00e1
            | 0x00e2
            | 0x013d
            | 0x0160
            | 0x0161
            | 0x01ae
            | 0x01af
            | 0x01b7
            | 0x01bc
            | 0x01c0
            | 0x01c1
            | 0x0293
            | 0x041e
            | 0x0863
            | 0x087c
            | 0x087d
            | 0x088c
            | 0x088d
            | 0x088e
            | 0x0892
            | 0x0896
            | 0x089a
            | 0x089b
            | 0x08a3
    )
}

// The OfficeArt drawing group for comments and validation controls has no BLIP
// store. Other drawing groups may have delayed file references (OfficeArtFBSE).
fn drawing_group(b: &[u8]) -> Result<()> {
    ensure!(
        word(b, 2)? == 0xf000 && dword(b, 4)? as usize == b.len() - 8,
        "暂不支持此 Office 绘图组"
    );
    let mut p = 8;
    while p < b.len() {
        ensure!(
            matches!(word(b, p + 2)?, 0xf006 | 0xf00b | 0xf11e | 0xf122),
            "绘图组含未核验的图片或定位信息"
        );
        p = p
            .checked_add(8 + dword(b, p + 4)? as usize)
            .context("绘图组长度越界")?;
    }
    ensure!(p == b.len(), "绘图组边界错误");
    Ok(())
}

fn sheet_record(tag: u16) -> bool {
    matches!(tag, BOF | 0x0006 | 0x000c | 0x000d | 0x000f | 0x0010 | 0x0011
        | 0x0012 | 0x0013 | 0x0014 | 0x0015 | 0x001a | 0x001b | 0x001c | 0x001d
        | 0x0026..=0x002b | 0x003c | 0x0041 | 0x005f | 0x007d
        | 0x0080..=0x0084 | 0x0099 | 0x009b | 0x009d | 0x009e | 0x00a1
        | 0x00bd | 0x00be | 0x00d6 | 0x00e5 | 0x00ec | 0x00ef | 0x01b0 | 0x01b1
        | 0x01b2 | 0x01b6 | 0x01b8 | 0x01be | 0x0200..=0x0205 | 0x0207 | 0x0208
        | 0x0221 | 0x0225 | 0x0236 | 0x023e | 0x027e | 0x04bc | 0x0800 | 0x087b
        | 0x088b | 0x089c)
}

impl Layout {
    pub(super) fn read(
        data: &[u8],
        mut validated_filepass: Option<(usize, usize)>,
    ) -> Result<Self> {
        bof(data, 0, 5)?;
        let mut layout = Self {
            fonts: Vec::new(),
            palette: None,
            sst: (0, 0),
            sheets: Vec::new(),
            labels: Vec::new(),
            end_fonts: 0,
            strings: 0..0,
            has_extsst: false,
            pointers: Vec::new(),
            original_len: data.len(),
        };
        let mut sheet_offsets = Vec::new();
        let after_bof = 4 + record(data, 0)?.1.len();
        let mut header_position = after_bof;
        let mut p = 0;
        loop {
            let (tag, b) = record(data, p)?;
            let end = p + 4 + b.len();
            match tag {
                BOF => ensure!(p == 0, "全局子流含嵌套 BOF"),
                0x0086 if p == after_bof && b.is_empty() => header_position = end,
                CONTINUE if p == header_position && validated_filepass == Some((p, b.len())) => {
                    ensure!(
                        b.iter().all(|&byte| byte == 0),
                        "解密后的密码记录占位含非零数据"
                    );
                    validated_filepass = None;
                }
                FONT => {
                    ensure!(
                        layout.sst.0 == 0 && b.len() >= 16,
                        "字体表顺序或记录长度错误"
                    );
                    layout.fonts.push(b.to_vec());
                    layout.end_fonts = end;
                }
                0x0092 => ensure!(layout.palette.replace(b.to_vec()).is_none(), "重复的调色板"),
                0x00eb => drawing_group(b)?,
                BOUNDSHEET => {
                    let offset = dword(b, 0)? as usize;
                    layout.pointers.push((p + 4, offset));
                    sheet_offsets.push((offset, layout.sheets.len()));
                    layout.sheets.push(sheet_name(b)?);
                }
                SST => {
                    ensure!(
                        layout.sst.0 == 0 && layout.end_fonts > 0 && b.len() >= 8,
                        "Office 共享字符串表缺失或重复"
                    );
                    layout.sst = (p + 4, b.len());
                    let mut tail = end;
                    while data.get(tail..tail + 2) == Some(&CONTINUE.to_le_bytes()) {
                        let (_, part) = record(data, tail)?;
                        tail += 4 + part.len();
                    }
                    layout.strings = p..tail;
                    p = tail;
                    continue;
                }
                EXTSST => {
                    ensure!(
                        !layout.has_extsst
                            && p == layout.strings.end
                            && b.len() >= 2
                            && word(b, 0)? > 0
                            && (b.len() - 2) % 8 == 0,
                        "ExtSST 边界无效"
                    );
                    // An ISSTInf points at the string itself. Subtracting its
                    // cbOffset (which includes the four-byte record header)
                    // must recover the owning SST/Continue record.
                    let buckets = usize::from(word(b, 0)?);
                    let unique = dword(data, layout.sst.0 + 4)? as usize;
                    ensure!(
                        (b.len() - 2) / 8 == unique.div_ceil(buckets),
                        "ExtSST 引用数量错误"
                    );
                    let mut owner = layout.strings.start;
                    let mut previous = None;
                    for item in b[2..].chunks_exact(8) {
                        let absolute = dword(item, 0)? as usize;
                        let relative = usize::from(word(item, 4)?);
                        let wanted = absolute
                            .checked_sub(relative)
                            .context("ExtSST 字符位置无效")?;
                        while owner < wanted && owner < p {
                            owner += record(data, owner)?.1.len() + 4;
                        }
                        ensure!(
                            owner == wanted
                                && owner < p
                                && relative >= if owner == layout.strings.start { 12 } else { 4 }
                                && relative < record(data, owner)?.1.len() + 4
                                && previous.is_none_or(|v| v < absolute),
                            "ExtSST 未指向所属的字符串记录"
                        );
                        previous = Some(absolute);
                    }
                    layout.has_extsst = true;
                    layout.strings.end = end;
                }
                EOF => {
                    ensure!(b.is_empty(), "全局 EOF 无效");
                    p = end;
                    break;
                }
                _ => ensure!(global_record(tag), "全局记录 0x{tag:04X} 的位置尚未核验"),
            }
            p = end;
        }
        ensure!(
            layout.sst.0 != 0 && !sheet_offsets.is_empty(),
            "缺少 SST 或工作表"
        );
        ensure!(validated_filepass.is_none(), "没有找到已验证的密码记录占位");
        let total = dword(data, layout.sst.0)? as usize;
        let unique = dword(data, layout.sst.0 + 4)?;
        sheet_offsets.sort_unstable();
        for &(start, si) in &sheet_offsets {
            ensure!(start == p, "工作表偏移重叠、缺失或含未识别的子流");
            p = layout.read_sheet(data, start, si, unique)?;
        }
        ensure!(data[p..].iter().all(|&b| b == 0), "工作表外含未识别的数据");
        ensure!(
            total == layout.labels.len(),
            "共享字符串引用数量与 SST 不一致"
        );
        Ok(layout)
    }

    fn read_sheet(&mut self, data: &[u8], start: usize, si: usize, unique: u32) -> Result<usize> {
        bof(data, start, 0x10)?;
        let mut p = start;
        let mut index = None;
        let mut defcol = None;
        let mut dbcells = Vec::new();
        let mut label_positions = HashSet::new();
        loop {
            let (tag, b) = record(data, p)?;
            let end = p + 4 + b.len();
            match tag {
                BOF => ensure!(p == start, "嵌套子流的绝对引用尚未核验"),
                LABELSST => {
                    ensure!(b.len() == 10, "LABELSST 大小不符");
                    let (row, col, i) = (word(b, 0)?, word(b, 2)?, dword(b, 6)?);
                    ensure!(
                        i < unique && col < 256 && label_positions.insert((row, col)),
                        "共享字符串坐标或引用不唯一"
                    );
                    self.labels.push(Label {
                        sheet: si,
                        row,
                        col,
                        index: i,
                        field: p + 10,
                    });
                }
                INDEX => ensure!(
                    b.len() >= 16 && b.len() % 4 == 0 && index.replace(p + 4..end).is_none(),
                    "INDEX 边界无效"
                ),
                DEF_COL_WIDTH => ensure!(defcol.replace(p).is_none(), "重复的 DefColWidth"),
                DBCELL => dbcells.push(p),
                0x005d => ensure!(
                    word(b, 0)? == 0x15 && matches!(word(b, 4)?, 0x19 | 0x14),
                    "Office 对象含未核验的定位信息"
                ),
                0x0867 => ensure!(word(b, 12)? == 2, "Office 共享功能超出已核验的类型"),
                EOF => {
                    ensure!(b.is_empty(), "工作表 EOF 无效");
                    p = end;
                    break;
                }
                _ => ensure!(sheet_record(tag), "工作表记录 0x{tag:04X} 的位置尚未核验"),
            }
            p = end;
        }
        if let Some(index) = index {
            let fields = (index.start + 12..index.end).step_by(4);
            ensure!(
                fields.len() == 1 + dbcells.len(),
                "INDEX 与 DBCell 数量不一致"
            );
            let targets = std::iter::once(defcol.context("INDEX 缺少 DefColWidth")?).chain(dbcells);

            for (field, target) in fields.zip(targets) {
                ensure!(
                    dword(data, field)? as usize == target,
                    "INDEX 指向了不同的行块或工作表"
                );
                self.pointers.push((field, target));
            }
        }
        Ok(p)
    }

    pub(super) fn write(
        &self,
        data: &[u8],
        added_fonts: &[Arc<[u8]>],
        sst: &[u8],
        starts: &[(usize, usize)],
        new_indices: &[u32],
    ) -> Result<Vec<u8>> {
        ensure!(
            data.len() == self.original_len && self.labels.len() == new_indices.len(),
            "工作簿或标签数量已变化"
        );
        let (tag, b) = record(sst, 0)?;
        ensure!(
            tag == SST
                && dword(b, 0)? as usize == new_indices.len()
                && dword(b, 4)? as usize == starts.len(),
            "新 SST 计数不符"
        );
        let mut p = 0;
        let mut i = 0;
        while p < sst.len() {
            let (tag, b) = record(sst, p)?;
            ensure!(
                tag == if p == 0 { SST } else { CONTINUE },
                "新 SST 续接记录无效"
            );
            let end = p + 4 + b.len();
            while let Some(&(string, owner)) = starts.get(i) {
                if owner != p {
                    break;
                }
                ensure!(
                    string >= p + if p == 0 { 12 } else { 4 }
                        && string < end
                        && (i == 0 || starts[i - 1].0 < string),
                    "新 SST 字符串起点无效"
                );
                i += 1;
            }
            p = end;
        }
        ensure!(i == starts.len(), "字符串起点未对应 SST/CONTINUE");
        let mut out = Vec::with_capacity(data.len());
        out.extend_from_slice(&data[..self.end_fonts]);
        for font in added_fonts {
            ensure!((16..=8224).contains(&font.len()), "新字体大小无效");
            append_record(&mut out, FONT, font)?;
        }
        let font_growth = out.len() - self.end_fonts;
        out.extend_from_slice(&data[self.end_fonts..self.strings.start]);
        let new_start = out.len();
        out.extend_from_slice(sst);
        if self.has_extsst {
            let bucket = u16::try_from((starts.len() / 128 + 1).max(8))?;
            let mut ext = bucket.to_le_bytes().to_vec();
            for &(string, record) in starts.iter().step_by(usize::from(bucket)) {
                ext.extend(u32::try_from(new_start + string)?.to_le_bytes());
                ext.extend(u16::try_from(string - record)?.to_le_bytes());
                ext.extend(0u16.to_le_bytes());
            }
            append_record(&mut out, EXTSST, &ext)?;
        }
        let new_tail = out.len();
        out.extend_from_slice(&data[self.strings.end..]);
        let relocated = |old: usize| -> Result<usize> {
            if old >= self.strings.end {
                return Ok(new_tail + (old - self.strings.end));
            }
            ensure!(old < self.strings.start, "指向被替换的字符串表");
            Ok(if old >= self.end_fonts {
                old + font_growth
            } else {
                old
            })
        };
        for &(field, target) in &self.pointers {
            ensure!(dword(data, field)? as usize == target, "Office 位置已变化");
            let dst = relocated(field)?;
            out[dst..dst + 4].copy_from_slice(&u32::try_from(relocated(target)?)?.to_le_bytes());
        }
        for (label, &index) in self.labels.iter().zip(new_indices) {
            ensure!(
                dword(data, label.field)? == label.index && (index as usize) < starts.len(),
                "Office 共享字符串引用已变化或超出范围"
            );
            let dst = relocated(label.field)?;
            out[dst..dst + 4].copy_from_slice(&index.to_le_bytes());
        }
        Ok(out)
    }
}

fn append_record(out: &mut Vec<u8>, tag: u16, b: &[u8]) -> Result<()> {
    ensure!(b.len() <= 8224, "BIFF8 记录过长");
    out.extend(tag.to_le_bytes());
    out.extend(u16::try_from(b.len())?.to_le_bytes());
    out.extend_from_slice(b);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excel_stream() -> Vec<u8> {
        let file = include_bytes!("../../tests/fixtures/real_excel.xls");
        crate::cfb::Compound::open(file.to_vec())
            .unwrap()
            .stream_by_path("Workbook")
            .unwrap()
    }

    fn bodies(data: &[u8]) -> Vec<(u16, usize, &[u8])> {
        let mut left = data;
        let mut records = Vec::new();
        while !left.is_empty() && !left.starts_with(&[0; 4]) {
            let size = u16::from_le_bytes(left[2..4].try_into().unwrap()) as usize;
            records.push((
                u16::from_le_bytes(left[..2].try_into().unwrap()),
                data.len() - left.len(),
                &left[4..4 + size],
            ));
            left = &left[4 + size..];
        }
        records
    }

    #[test]
    fn real_excel_relocates_both_worksheet_indexes_and_preserves_formula_xf_and_row_blocks() {
        let original = excel_stream();
        let layout = Layout::read(&original, None).unwrap();
        assert_eq!(layout.sheets.len(), 2);
        assert_eq!(
            layout
                .labels
                .iter()
                .map(|l| (l.sheet, l.row, l.col, l.index))
                .collect::<Vec<_>>(),
            [(0, 0, 0, 0), (0, 2, 0, 1)]
        );
        let (p, n) = layout.sst;
        let body = &original[p..p + n];
        // Both fixture strings use UTF-16. Move the second string into a new
        // CONTINUE and reorder the LABELSST references without changing any XF.
        let split = 8 + 3 + 2 * usize::from(word(body, 8).unwrap());
        let mut sst = Vec::new();
        append_record(&mut sst, SST, &body[..split]).unwrap();
        let continuation = sst.len();
        append_record(&mut sst, CONTINUE, &body[split..]).unwrap();
        let starts = [(12, 0), (continuation + 4, continuation)];
        let extra = Arc::from(layout.fonts[0].as_slice());
        let out = layout
            .write(&original, &[extra], &sst, &starts, &[1, 0])
            .unwrap();
        let new = Layout::read(&out, None).unwrap();
        assert_eq!(&new.fonts[..layout.fonts.len()], &layout.fonts);
        assert_eq!(
            new.labels.iter().map(|l| l.index).collect::<Vec<_>>(),
            [1, 0]
        );
        let before = bodies(&original);
        let after = bodies(&out);
        let retained = |tag: u16| {
            !matches!(
                tag,
                FONT | SST | CONTINUE | EXTSST | BOUNDSHEET | INDEX | LABELSST
            )
        };
        for (tag, _, _) in &before {
            if retained(*tag) {
                assert_eq!(
                    before
                        .iter()
                        .filter(|r| r.0 == *tag)
                        .map(|r| r.2)
                        .collect::<Vec<_>>(),
                    after
                        .iter()
                        .filter(|r| r.0 == *tag)
                        .map(|r| r.2)
                        .collect::<Vec<_>>()
                );
            }
        }
        let off = |b: &[u8], i| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        for (_, _, index) in after.iter().filter(|r| r.0 == INDEX) {
            assert_eq!(word(&out, off(index, 12)).unwrap(), DEF_COL_WIDTH);
            assert_eq!(word(&out, off(index, 16)).unwrap(), DBCELL);
        }
        let ext = after.iter().find(|r| r.0 == EXTSST).unwrap().2;
        let pos = off(ext, 2);
        assert_eq!((pos, word(ext, 6).unwrap()), (new.sst.0 + 8, 12));
        assert_eq!(&out[pos..pos + 3], &body[8..11]);
    }

    #[test]
    fn shared_labels_and_extsst_buckets_point_to_their_own_continue_records() {
        let mut data = Vec::new();
        for (t, b) in [(BOF, &[0, 6, 5, 0][..]), (FONT, &[0; 16])] {
            append_record(&mut data, t, b).unwrap();
        }
        let bound = data.len() + 4;
        append_record(&mut data, BOUNDSHEET, &[0, 0, 0, 0, 0, 0, 1, 0, b'S']).unwrap();
        append_record(&mut data, SST, &[10, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, b'A']).unwrap();
        let mut old_ext = 8u16.to_le_bytes().to_vec();
        old_ext.extend(((bound + 9 + 12) as u32).to_le_bytes());
        old_ext.extend([12, 0, 0, 0]);
        append_record(&mut data, EXTSST, &old_ext).unwrap();
        append_record(&mut data, EOF, &[]).unwrap();
        let sheet = data.len() as u32;
        data[bound..bound + 4].copy_from_slice(&sheet.to_le_bytes());
        append_record(&mut data, BOF, &[0, 6, 16, 0]).unwrap();
        for r in 0u8..10 {
            append_record(&mut data, LABELSST, &[r, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        }
        append_record(&mut data, EOF, &[]).unwrap();
        let layout = Layout::read(&data, None).unwrap();
        let mut sst = Vec::new();
        let mut body = vec![10, 0, 0, 0, 9, 0, 0, 0];
        let mut starts = Vec::new();
        for letter in b'A'..=b'H' {
            starts.push((body.len() + 4, 0));
            body.extend([1, 0, 0, letter]);
        }
        append_record(&mut sst, SST, &body).unwrap();
        let continuation = sst.len();
        starts.push((continuation + 4, continuation));
        append_record(&mut sst, CONTINUE, &[1, 0, 0, b'Z']).unwrap();
        let ids = [0, 1, 2, 3, 4, 5, 6, 7, 8, 0];
        let out = layout.write(&data, &[], &sst, &starts, &ids).unwrap();
        let records = bodies(&out);
        let ext = records.iter().find(|r| r.0 == EXTSST).unwrap().2;
        assert_eq!(ext.len(), 18);
        let z = dword(ext, 10).unwrap() as usize;
        assert_eq!(
            (word(ext, 14).unwrap(), word(&out, z - 4).unwrap()),
            (4, CONTINUE)
        );
        assert_eq!(&out[z..z + 4], &[1, 0, 0, b'Z']);
        let new = Layout::read(&out, None).unwrap();
        assert_eq!(new.labels.iter().map(|l| l.index).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn only_the_verified_plaintext_filepass_placeholder_is_allowed() {
        let mut stream = Vec::new();
        append_record(&mut stream, BOF, &[0, 6, 5, 0]).unwrap();
        append_record(&mut stream, 0x0086, &[]).unwrap(); // optional WriteProtect
        let marker = stream.len();
        append_record(&mut stream, CONTINUE, &[0; 6]).unwrap();
        append_record(&mut stream, FONT, &[0; 16]).unwrap();
        let offset = stream.len() + 4;
        append_record(&mut stream, BOUNDSHEET, &[0, 0, 0, 0, 0, 0, 1, 0, b'S']).unwrap();
        append_record(&mut stream, SST, &[0; 8]).unwrap();
        append_record(&mut stream, EOF, &[]).unwrap();
        let start = stream.len() as u32;
        stream[offset..offset + 4].copy_from_slice(&start.to_le_bytes());
        append_record(&mut stream, BOF, &[0, 6, 16, 0]).unwrap();
        append_record(&mut stream, EOF, &[]).unwrap();
        assert!(Layout::read(&stream, None).is_err());
        assert!(Layout::read(&stream, Some((marker + 1, 6))).is_err());
        assert!(Layout::read(&stream, Some((marker, 5))).is_err());
        let layout = Layout::read(&stream, Some((marker, 6))).unwrap();
        assert_eq!(
            layout
                .write(&stream, &[], &stream[layout.strings.clone()], &[], &[])
                .unwrap(),
            stream
        );
        stream[marker + 4] = 1;
        assert!(Layout::read(&stream, Some((marker, 6))).is_err());
    }

    #[test]
    fn unknown_position_or_wrong_dbcell_is_not_relocated() {
        let original = excel_stream();
        let mut changed = original.clone();
        let index = bodies(&original)
            .into_iter()
            .find(|r| r.0 == INDEX)
            .unwrap()
            .1;
        let pos = index + 4 + 16;
        let bad = dword(&original, pos).unwrap() + 1;
        changed[pos..pos + 4].copy_from_slice(&bad.to_le_bytes());
        assert!(Layout::read(&changed, None).is_err());
        let unknown = bodies(&original)
            .into_iter()
            .find(|r| r.0 == 0x0080)
            .unwrap()
            .1;
        changed = original;
        changed[unknown..unknown + 2].copy_from_slice(&0x6f55u16.to_le_bytes());
        assert!(Layout::read(&changed, None).is_err());
    }
}
