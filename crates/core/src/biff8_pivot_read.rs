//! Adopt only worksheet-backed BIFF8 reports we can identify and reproduce.
//! An unrecognized report stays an opaque part of the original package. The
//! native writer protects its SXVIEW rectangle even if there is no model here.
use crate::biff8_reloc::WorkbookLayout;
use crate::model::Workbook;
use crate::pivot_engine::{self, PivotTableModel};
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
use std::io::{Read, Seek};
use std::ops::Range;

#[path = "biff8_pivot_read/view.rs"]
mod view;

pub(crate) use view::align_imported_header;

pub(crate) struct Imported {
    pub model: PivotTableModel,
    pub stream: u16,
    pub globals: Range<usize>,
    pub records: Range<usize>,
}

type Rect = (u32, u32, u32, u32);

fn word(b: &[u8], p: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(p..p + 2).context("透视表字段截断")?.try_into()?,
    ))
}

fn text(b: &mut &[u8], count: u16) -> Result<String> {
    ensure!(count <= 255, "透视表名称过长");
    let (&encoding, rest) = b.split_first().context("透视表名称截断")?;
    ensure!(encoding <= 1, "透视表名称格式不支持");
    let (bytes, tail) = rest
        .split_at_checked((count as usize) << encoding)
        .context("透视表名称截断")?;
    *b = tail;
    let s = if encoding == 1 {
        String::from_utf16(
            &bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )?
    } else {
        bytes.iter().copied().map(char::from).collect()
    };
    ensure!(!s.contains('\0'), "透视表名称无效");
    Ok(s)
}

fn name(b: &[u8]) -> Result<String> {
    let count = word(b, 0)?;
    let mut rest = &b[2..];
    let s = text(&mut rest, count)?;
    ensure!(rest.is_empty() && !s.is_empty(), "透视表名称无效");
    Ok(s)
}

#[derive(Clone, Copy)]
struct Records<'a> {
    data: &'a [u8],
    at: usize,
}
impl<'a> Records<'a> {
    fn tag(&self) -> Result<u16> {
        word(self.data, self.at)
    }
    fn next(&mut self) -> Result<(u16, &'a [u8])> {
        let tag = self.tag()?;
        let len = usize::from(word(self.data, self.at + 2)?);
        let start = self.at + 4;
        self.at = start + len;
        Ok((
            tag,
            self.data.get(start..self.at).context("透视表记录截断")?,
        ))
    }
    fn take(&mut self, expected: u16) -> Result<&'a [u8]> {
        let (tag, b) = self.next()?;
        ensure!(tag == expected, "透视表记录不匹配 {tag:x} / {expected:x}");
        Ok(b)
    }
    fn extra(&mut self, class: u8, kind: u8) -> Result<&'a [u8]> {
        let b = self.take(0x0864)?;
        ensure!(
            b.len() >= 12 && b[..6] == [0x64, 8, 0, 0, class, kind],
            "未知透视表扩展"
        );
        Ok(b)
    }
}

struct Cache {
    id: u16,
    sheet: usize,
    source: Rect,
    range: Range<usize>,
    flags: u16,
}

fn cache_definition(mut r: Records<'_>, wb: &Workbook) -> Result<Cache> {
    let start = r.at;
    let stream = r.take(0xd5)?;
    let id = word(stream, 0)?;
    ensure!(
        stream.len() == 2 && r.take(0xe3)? == [1, 0],
        "非工作表透视缓存"
    );
    let b = r.take(0x51)?;
    let region = b.get(0..6).context("透视表源区域截断")?;
    let source = (
        word(region, 0)? as u32,
        region[4] as u32,
        word(region, 2)? as u32,
        region[5] as u32,
    );
    let path = name(&b[6..])?;
    let local = path.strip_prefix('\u{2}').context("外部透视缓存")?;
    let sheet = wb
        .sheets
        .iter()
        .position(|s| s.name == local)
        .context("缺少透视表源表")?;
    ensure!(
        source.0 < source.2 && source.1 <= source.3,
        "无效透视表源区域"
    );
    // The SXCCache group belongs to this cache only. Accept Excel's classic
    // and compatibility-mode layouts, never eat arbitrary adjacent FRTs.
    if r.tag()? == 0x864 {
        ensure!(
            word(r.extra(3, 0)?, 6)? == id && r.extra(3, 2)?.len() == 28,
            "透视缓存扩展不匹配"
        );
        r.extra(3, 0x18)?;
        if r.tag()? == 0x864 && r.data.get(r.at + 9) == Some(&1) {
            for kind in [1, 0x41, 0x34, 1] {
                ensure!(r.extra(3, kind)?.len() == 12, "未知透视缓存扩展");
            }
        }
        r.extra(3, 0xff)?;
    }
    ensure!(
        matches!(r.tag()?, 0xd5 | 0x160 | 0x85),
        "透视缓存含未知尾部"
    );
    Ok(Cache {
        id,
        sheet,
        source,
        range: start..r.at,
        flags: 0,
    })
}

// Verify the actual SXDB and every field name, including unused source
// columns. Grouping, calculated or OLAP fields must never be flattened here.
fn cache_flags<F: Read + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    wb: &Workbook,
    cache: &Cache,
) -> Result<u16> {
    let stream = cf.open_stream(format!("/_SX_DB_CUR/{:04X}", cache.id))?;
    ensure!(stream.len() <= 64 * 1024 * 1024, "透视缓存过大");
    let mut bytes = Vec::new();
    stream.take(64 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    let mut r = Records {
        data: &bytes,
        at: 0,
    };
    let db = r.take(0xc6)?;
    let names = pivot_engine::source_field_names(&wb.sheets[cache.sheet], cache.source);
    let flags = word(db, 6)?;
    ensure!(
        word(db, 4)? == cache.id
            && word(db, 10)? as usize == names.len()
            && word(db, 12)? as usize == names.len()
            && word(db, 16)? == 1
            && u32::from_le_bytes(db[..4].try_into()?) == cache.source.2 - cache.source.0,
        "透视缓存范围不一致"
    );
    let ex = r.take(0x122)?;
    ensure!(ex.len() == 12 && ex[8..] == [0; 4], "含计算字段的透视缓存");
    let mut indexed = Vec::new();
    let mut inline = 0;
    for field in names {
        let b = r.take(0xc7)?;
        let count = word(b, 12)?;
        let attr = word(b, 0)?;
        ensure!(
            attr & 0x1c == 0 && name(&b[14..])? == field,
            "透视缓存字段不匹配"
        );
        if attr & 1 != 0 {
            ensure!(count > 0 && count <= 32500, "透视缓存字典大小异常");
            indexed.push((count, attr & 0x200 != 0));
        } else {
            ensure!(count == 0, "非索引字段含字典");
            inline += 1;
        }
        ensure!(r.take(0x1bb)? == [0, 0], "外部透视缓存字段");
        for _ in 0..count {
            ensure!(matches!(r.next()?.0, 0xc9..=0xcf), "复杂透视缓存项目");
        }
    }
    if flags & 1 != 0 {
        for _ in cache.source.0..cache.source.2 {
            if !indexed.is_empty() {
                let row = r.take(0xc8)?;
                let mut pos = 0;
                for &(count, wide) in &indexed {
                    let index = if wide {
                        word(row, pos)?
                    } else {
                        u16::from(*row.get(pos).context("透视缓存索引截断")?)
                    };
                    ensure!(index < count, "透视缓存索引越界");
                    pos += 1 + usize::from(wide);
                }
                ensure!(pos == row.len(), "透视缓存索引长度异常");
            }
            for _ in 0..inline {
                ensure!(matches!(r.next()?.0, 0xc9..=0xcf), "未知透视缓存记录");
            }
        }
    }
    ensure!(
        r.take(0xa)?.is_empty() && r.at == bytes.len(),
        "未知透视缓存尾部"
    );
    Ok(flags)
}

pub(crate) fn read<F: Read + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    data: &[u8],
    wb: &Workbook,
) -> Result<Vec<Imported>> {
    if !cf.is_storage("/_SX_DB_CUR") || wb.has_vba {
        return Ok(vec![]);
    }
    // Import is optional. Damage or an unsupported extension must not
    // disable unrelated grid edits that were legal before pivot import.
    Ok(crate::formula::with_date_system(wb.date_system, || scan(cf, data, wb)).unwrap_or_default())
}

fn scan<F: Read + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    data: &[u8],
    wb: &Workbook,
) -> Result<Vec<Imported>> {
    let layout = WorkbookLayout::parse(data)?;
    layout.ensure_relocatable()?;
    ensure!(
        layout.substreams.len() == wb.sheets.len() && layout.substreams.iter().all(|s| s.dt == 0),
        "含独立图表页或非普通工作表"
    );
    let mut sources = Vec::new();
    let mut ids = HashSet::new();
    let mut r = Records { data, at: 0 };
    while r.at < layout.globals_end {
        let at = r;
        let (tag, b) = r.next()?;
        if tag == 0xd5 {
            ensure!(
                ids.insert(word(b, 0)?) && sources.len() < 1024,
                "透视缓存重复或过多"
            );
            sources.push(at);
        }
    }
    if sources.is_empty() {
        return Ok(vec![]);
    }
    let mut targets = vec![None; sources.len()];
    let mut shared = HashSet::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        let sub =
            &layout.substreams[*layout.sheet_by_name.get(&sh.name).context("非普通工作表")?];
        let mut r = Records {
            data: &data[..sub.range.end],
            at: sub.range.start,
        };
        let mut depth = 0usize;
        let mut footprints = Vec::new();
        while r.at < sub.range.end {
            let at = r;
            let (tag, b) = r.next()?;
            match tag {
                0x809 => depth += 1,
                0x0a => depth = depth.checked_sub(1).context("工作表子流异常")?,
                0x858 | 0x859 => anyhow::bail!("含透视图引用"),
                0xb0 => {
                    // A malformed view must not lay claim to another view's
                    // cells, even if that other layout is not understood.
                    let (top, bottom, left, right) =
                        (word(b, 0)?, word(b, 2)?, word(b, 4)?, word(b, 6)?);
                    ensure!(
                        footprints.len() < 1024
                            && top <= bottom
                            && left <= right
                            && footprints.iter().all(|&(y0, y1, x0, x1)| bottom < y0
                                || y1 < top
                                || right < x0
                                || x1 < left),
                        "透视区域重叠或边界异常"
                    );
                    footprints.push((top, bottom, left, right));
                    let index = word(b, 14)? as usize;
                    let slot = targets.get_mut(index).context("透视表缓存引用越界")?;
                    if depth != 1 || slot.replace((si, at)).is_some() {
                        shared.insert(index);
                    }
                }
                _ => (),
            }
        }
    }
    // Removing a non-tail cache would renumber every later SXVIEW. Stop as
    // soon as we encounter a shared, unmatched, or unsupported cache.
    let mut out = Vec::new();
    let mut names = HashSet::new();
    for (index, source) in sources.into_iter().enumerate().rev() {
        let Some((sheet, r)) = targets[index] else {
            break;
        };
        if shared.contains(&index) || out.len() >= 64 {
            break;
        }
        let Ok(mut cache) = cache_definition(source, wb) else {
            break;
        };
        let Ok(flags) = cache_flags(cf, wb, &cache) else {
            break;
        };
        cache.flags = flags;
        let Ok((model, records)) = view::parse(r, wb, sheet, &cache) else {
            break;
        };
        ensure!(names.insert(model.name.to_lowercase()), "透视表重名");
        out.push(Imported {
            model,
            stream: cache.id,
            globals: cache.range,
            records,
        });
    }
    out.reverse();
    Ok(out)
}

#[cfg(test)]
#[path = "biff8_pivot_read/tests.rs"]
mod tests;
