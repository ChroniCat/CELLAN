//! Excel reads SXVIEW + SXStreamID/_SX_DB_CUR and traditional NOTE records.
//! CELLAN also retains interactive field options and the original conversation in
//! a versioned stream. Never apply stale metadata to a changed Workbook stream.
use super::*;
use crate::biff8_pivot::{self, EncodedPivot};
use crate::biff8_pivot_extra as extra;
use crate::notes::ThreadedComment;
use crate::pivot_sync::PortablePivotModel;
use serde::{Deserialize, Serialize};

pub(crate) const STREAM: &str = "/CELLAN.BIFF8";
const MAGIC: &[u8] = b"CELLAN-BIFF8-1\n";
const MAGIC_GRID: &[u8] = b"CELLAN-BIFF8-2\n";
const MAX_CATALOG: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct View {
    model: PortablePivotModel,
    stream: u16,
    globals: [u8; 32],
    cache: [u8; 32],
    records: [u8; 32],
    len: usize,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub(super) struct Catalog {
    workbook: [u8; 32],
    views: Vec<View>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    grids: Vec<(usize, PortablePivotModel)>,
    // Whether the in-memory sheet also owns a traditional fallback.
    threads: Vec<(usize, ThreadedComment, bool)>,
}

fn cache_path(id: u16) -> String {
    format!("/_SX_DB_CUR/{id:04X}")
}

fn sha(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn check_thread(thread: &ThreadedComment) -> Result<()> {
    ensure!(
        thread.r <= 65535
            && thread.c <= 255
            && !thread.entries.is_empty()
            && thread.entries.len() <= crate::sync::MAX_THREAD_ENTRIES
            && thread.entries.iter().all(crate::sync::thread_entry_valid)
            && thread.summary_text().encode_utf16().count() <= 32767,
        "批注超出 .xls 的坐标或文本限制，请另存为 .xlsx"
    );
    Ok(())
}

pub(super) fn project_notes(wb: &mut Workbook) -> Result<()> {
    for sh in &mut wb.sheets {
        for (pos, thread) in sh.threads.iter() {
            check_thread(thread)?;
            let note = thread.summary_note();
            ensure!(
                pos.row == note.r
                    && pos.col == note.c
                    && sh.notes.get(pos).is_none_or(|old| *old == note),
                "同一位置含不同的批注与对话，无法安全写入 .xls"
            );
            sh.notes.insert(*pos, note);
        }
        sh.threads.clear();
    }
    Ok(())
}

fn valid_model(p: &PortablePivotModel, wb: &Workbook) -> bool {
    let (r1, c1, r2, c2) = p.spec.source;
    p.valid(wb.sheets.len())
        && p.id > 0
        && p.id < u64::MAX / 2
        && p.imported_part.is_none()
        && p.imported_cache.is_none()
        && p.preserved_formats_xml.is_none()
        && p.preserved_cf_xml.is_none()
        && p.preserved_chart_formats_xml.is_none()
        && p.anchor == (p.rect.0, p.rect.1)
        && p.last_meta_rect.is_none_or(|r| r == p.rect)
        // Refresh removes these relative merges from the previous report.
        // A catalog cannot claim ownership of cells outside its SXVIEW.
        && p.label_merges.iter().all(|&(_, _, row, col)| {
            p.anchor.0.checked_add(row).is_some_and(|r| r <= p.rect.2)
                && p.anchor.1.checked_add(col).is_some_and(|c| c <= p.rect.3)
        })
        && p.slicer_display_sheets.iter().flatten().all(|n| wb.sheets.iter().any(|s| s.name == *n))
        && p.options.slicer_filters.keys().all(|col| (c1..=c2).contains(col))
        && p.options.slicers.iter().all(|s| (c1..=c2).contains(&s.col))
        && r1 < r2
        && r2 <= 65535
        && c1 <= c2
        && c2 <= 255
        && p.rect.2 <= 65535
        && p.rect.3 <= 255
        && p.anchor.0 <= 65535
        && p.anchor.1 <= 255
        && p.spec
            .rows
            .iter()
            .chain(&p.spec.cols)
            .all(|f| (c1..=c2).contains(&f.col))
        && p.spec.values.iter().all(|f| (c1..=c2).contains(&f.col))
        && p.spec.filters.iter().all(|f| (c1..=c2).contains(&f.col))
        && wb.sheets.iter().any(|s| s.name == p.source_sheet)
}

type Edit = (Range<usize>, Vec<u8>);

impl Catalog {
    pub(super) fn affected_sheets(&self) -> impl Iterator<Item = usize> + '_ {
        self.views
            .iter()
            .map(|v| v.model.target_sheet)
            .chain(self.grids.iter().map(|(_, p)| p.target_sheet))
            .chain(self.threads.iter().map(|t| t.0))
    }

    pub(super) fn read<F: Read + Seek>(
        cf: &mut cfb::CompoundFile<F>,
        data: &[u8],
    ) -> Result<Option<Self>> {
        if !cf.exists(STREAM) {
            return Ok(None);
        }
        let bytes =
            crate::biff8_cfb::read_bounded_stream(cf.open_stream(STREAM)?, MAX_CATALOG, "CELLAN")?;
        let payload = bytes
            .strip_prefix(MAGIC)
            .or_else(|| bytes.strip_prefix(MAGIC_GRID))
            .context("无法识别此文件的 CELLAN 扩展版本")?;
        let (checksum, payload) = payload.split_at_checked(32).context(".xls 扩展被截断")?;
        ensure!(sha(payload) == checksum, ".xls 透视表或对话扩展校验不通过");
        let catalog: Self =
            serde_json::from_slice(payload).context("无法解析 .xls 透视表和批注信息")?;
        ensure!(
            catalog.workbook == sha(data)
                && catalog.views.len() + catalog.grids.len() <= 1024
                && (bytes.starts_with(MAGIC_GRID) == !catalog.grids.is_empty()),
            "原文件的透视表或批注扩展与工作簿不一致"
        );
        let mut streams = HashSet::new();
        for view in &catalog.views {
            ensure!(streams.insert(view.stream), "透视缓存编号重复");
            let mut stream = cf.open_stream(cache_path(view.stream))?;
            let mut h = Sha256::new();
            let mut block = vec![0; 64 * 1024];
            loop {
                let n = stream.read(&mut block)?;
                if n == 0 {
                    break;
                }
                h.update(&block[..n]);
            }
            ensure!(
                <[u8; 32]>::from(h.finalize()) == view.cache,
                "透视缓存内容已改变"
            );
        }
        Ok(Some(catalog))
    }

    pub(super) fn restore(&self, wb: &mut Workbook, data: &[u8]) -> Result<()> {
        if !self.views.is_empty() || !self.grids.is_empty() {
            self.check_placement(data, &WorkbookLayout::parse(data)?, wb)?;
        }
        let mut ids = HashSet::new();
        for v in &self.views {
            ensure!(
                valid_model(&v.model, wb) && ids.insert(v.model.id),
                "透视表范围或标识无效"
            );
        }
        let mut coords = HashSet::new();
        for (i, thread, _) in &self.threads {
            check_thread(thread)?;
            let key = CellRef::new(thread.r, thread.c);
            ensure!(
                coords.insert((*i, key))
                    && wb.sheets.get(*i).and_then(|sh| sh.notes.get(&key))
                        == Some(&thread.summary_note()),
                "批注摘要与对话不一致"
            );
        }
        let mut models = Vec::with_capacity(self.views.len() + self.grids.len());
        for view in &self.views {
            extra::check_work(&view.model, wb, 65536 * 256)?;
            let mut model = view.model.to_model(wb);
            // A larger source might now yield new merges outside the
            // saved report. Only the original merges belong to this view.
            model
                .last_meta
                .label_merges
                .clone_from(&view.model.label_merges);
            crate::biff8_pivot_read::align_imported_header(&mut model, wb);
            models.push(model);
        }
        let mut last = None;
        for (slot, p) in &self.grids {
            ensure!(
                *slot <= models.len()
                    && last.is_none_or(|i| i < *slot)
                    && valid_model(p, wb)
                    && ids.insert(p.id),
                "透视表扩展位置或标识无效"
            );
            ensure!(
                models.iter().all(|m| m.target_sheet != p.target_sheet
                    || !extra::intersects(m.rect, p.rect)),
                "透视表输出区域重叠"
            );
            models.insert(*slot, extra::verified(p, wb)?);
            last = Some(*slot);
        }
        wb.pivots = models;
        for (i, thread, keep) in &self.threads {
            let key = CellRef::new(thread.r, thread.c);
            let sh = &mut wb.sheets[*i];
            sh.threads.insert(key, thread.clone());
            if !keep {
                sh.notes.remove(&key);
            }
        }
        Ok(())
    }

    /// Compare the catalog with the report records of this very stream. Our own
    /// views must be intact, and no grid may cover a native report.
    fn check_placement(&self, data: &[u8], layout: &WorkbookLayout, wb: &Workbook) -> Result<()> {
        if !self.views.is_empty() {
            self.view_edits(data, layout, wb)?;
        }
        let mut native = HashMap::new();
        for (_, p) in &self.grids {
            let sh = wb
                .sheets
                .get(p.target_sheet)
                .context("透视表扩展位置或标识无效")?;
            let target = *layout
                .sheet_by_name
                .get(&sh.name)
                .context("找不到工作表")?;
            if let std::collections::hash_map::Entry::Vacant(slot) = native.entry(target) {
                let start = layout.substreams[target].range.start;
                slot.insert(worksheet_pivot_rects(data, start)?);
            }
            ensure!(
                native[&target]
                    .iter()
                    .all(|&r| !extra::intersects(r, p.rect)),
                "透视表输出区域重叠"
            );
        }
        Ok(())
    }

    // Only remove our own tail of the cache directory and its corresponding
    // report blocks. Foreign SX views remain protected by ensure_outside_pivot_rects.
    pub(super) fn remove_views(
        &self,
        data: Vec<u8>,
        layout: WorkbookLayout,
        wb: &Workbook,
    ) -> Result<(Vec<u8>, WorkbookLayout)> {
        if self.views.is_empty() {
            return Ok((data, layout));
        }
        let edits = self.view_edits(&data, &layout, wb)?;
        crate::biff8_added_sheets::splice_checked(&data, &layout, edits)
    }

    // Never let extension metadata enlarge the area cleared on refresh.
    // Only native source, target and cache records establish ownership.
    fn view_edits(&self, data: &[u8], layout: &WorkbookLayout, wb: &Workbook) -> Result<Vec<Edit>> {
        let mut globals = Vec::new();
        let mut seen_streams = HashSet::new();
        let mut pos = 0;
        while pos < layout.globals_end {
            let start = pos;
            let (id, b) = record(&data, &mut pos)?;
            if id == 0xd5 {
                let stream = word(&data[b], 0)?;
                ensure!(
                    seen_streams.insert(stream),
                    "透视表共享或重复声明了同一缓存流"
                );
                globals.push((start, stream));
            }
        }
        let first = globals
            .len()
            .checked_sub(self.views.len())
            .context("原文件透视缓存缺失")?;
        let mut edits: Vec<Edit> = Vec::new();
        for (view, &(start, id)) in self.views.iter().zip(&globals[first..]) {
            ensure!(view.stream == id, "透视缓存次序已改变");
            let mut p = start;
            for tag in [0xd5, 0xe3, 0x51] {
                ensure!(record(&data, &mut p)?.0 == tag, "透视缓存定义已改变");
            }
            let source = wb
                .sheets
                .iter()
                .find(|s| s.name == view.model.source_sheet)
                .context("找不到透视表源工作表")?;
            ensure!(
                sha(&data[start..p]) == view.globals
                    && data[start..p] == biff8_pivot::globals(id, source, view.model.spec.source)?,
                "透视缓存的源区域已改变"
            );
            edits.push((start..p, vec![]));
        }
        let mut found = HashSet::new();
        for (si, sh) in wb.sheets.iter().enumerate() {
            let sub = &layout.substreams[*layout
                .sheet_by_name
                .get(&sh.name)
                .context("找不到透视表工作表")?];
            worksheet_records(&data, sub.range.start, |tag, b| {
                if tag != 0xb0 {
                    return Ok(());
                }
                let cache = usize::from(word(&data[b.clone()], 14)?);
                if cache < first {
                    return Ok(());
                }
                let view = self
                    .views
                    .get(cache - first)
                    .context("透视表指向无效缓存")?;
                let start = b.start - 4;
                let end = start
                    .checked_add(view.len)
                    .filter(|&e| e <= sub.range.end)
                    .context("透视表记录越界")?;
                ensure!(
                    view.model.target_sheet == si
                        && view.model.rect
                            == biff8_pivot::report_rect(
                                view_rect(&data[b])?,
                                &view.model.spec,
                                &view.model.options
                            )?
                        && found.insert(cache)
                        && sha(&data[start..end]) == view.records,
                    "原有透视表已被更改，无法安全写回"
                );
                check_view_block(data, start, end, &view.model)?;
                edits.push((start..end, Vec::new()));
                Ok(())
            })?;
        }
        ensure!(found.len() == self.views.len(), "原透视表记录缺失");
        Ok(edits)
    }
}

// Derive the ownership boundary from the BIFF records, not just from
// editable JSON. In particular, page fields extend above the native body.
fn check_view_block(
    data: &[u8],
    start: usize,
    end: usize,
    model: &PortablePivotModel,
) -> Result<()> {
    let mut pos = start;
    let (tag, head) = record(data, &mut pos)?;
    let count = model.spec.filters.len();
    ensure!(
        tag == 0xb0 && word(&data[head], 28)? as usize == count,
        "页筛选数量与原生透视表不符"
    );
    let mut pages = false;
    let mut finished = false;
    let mut caption = false;
    let mut extras = false;
    while pos < end {
        let (kind, r) = record(data, &mut pos)?;
        let body = &data[r];
        match kind {
            0xb1 | 0xb2 | 0xb4 | 0xb5 | 0x100 | 0xc5 | 0x3c if !finished => (),
            0xb6 if !finished && !pages && count > 0 => {
                ensure!(body.len() == count * 6, "页筛选记录长度异常");
                for (filter, item) in model.spec.filters.iter().zip(body.chunks_exact(6)) {
                    ensure!(
                        model.spec.source.1.checked_add(u32::from(word(item, 0)?))
                            == Some(filter.col),
                        "页筛选字段已变化"
                    );
                }
                pages = true;
            }
            0xf1 if !finished => {
                if count > 0 {
                    let (rows, cols) = biff8_pivot::page_size(&model.spec, &model.options)?;
                    let flags = word(body, 14)?;
                    ensure!(
                        pages
                            && word(body, 10)? as u32 == rows
                            && word(body, 12)? as u32 == cols
                            && (flags & 1 != 0) == model.options.page_over_then_down
                            && u32::from((flags >> 1) & 255) == model.options.page_wrap,
                        "页筛选范围与原生记录不符"
                    );
                }
                finished = true;
            }
            0x802 if finished && !caption && !extras => {
                ensure!(record(data, &mut pos)?.0 == 0x810, "透视表标题记录不完整");
                caption = true;
            }
            0x864 if finished && !extras => {
                ensure!(
                    word(body, 0)? == 0x864 && word(body, 4)? == 0,
                    "透视表布局记录异常"
                );
                loop {
                    ensure!(pos < end, "透视表布局记录截断");
                    let (kind, r) = record(data, &mut pos)?;
                    let block = &data[r];
                    ensure!(
                        kind == 0x864 && word(block, 0)? == 0x864,
                        "透视表布局记录不连续"
                    );
                    if word(block, 4)? == 0xff00 {
                        break;
                    }
                }
                extras = true;
            }
            _ => bail!("透视表区间含未知或重复记录"),
        }
    }
    ensure!(
        pos == end && finished && matches!(word(data, end)?, 0xb0 | 0x23e),
        "透视表记录边界不完整"
    );
    Ok(())
}

fn view_rect(body: &[u8]) -> Result<(u32, u32, u32, u32)> {
    Ok((
        word(body, 0)? as u32,
        word(body, 4)? as u32,
        word(body, 2)? as u32,
        word(body, 6)? as u32,
    ))
}

fn add_views<F: Read + Seek>(
    cf: &cfb::CompoundFile<F>,
    data: Vec<u8>,
    layout: WorkbookLayout,
    wb: &Workbook,
    old: Option<&Catalog>,
) -> Result<(Vec<u8>, WorkbookLayout, Vec<EncodedPivot>)> {
    if wb.pivots.is_empty() {
        return Ok((data, layout, Vec::new()));
    }
    ensure!(
        data.len() == layout.original_len,
        "工作簿流长度已变化"
    );
    layout.ensure_relocatable()?;
    let mut ids = HashSet::new();
    let mut pos = 0;
    let mut anchor = None;
    while pos < layout.globals_end {
        let start = pos;
        let (tag, b) = record(&data, &mut pos)?;
        if matches!(tag, 0x160 | 0x85) {
            anchor.get_or_insert(start);
        }
        if tag == 0xd5 {
            ensure!(
                anchor.is_none() && ids.insert(word(&data[b], 0)?),
                "原透视缓存声明位置或编号异常"
            );
        }
    }
    let first_id = ids
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("透视缓存编号已满")?;
    let encoded = biff8_pivot::encode(wb, first_id, u16::try_from(ids.len())?)?;
    ensure!(encoded.len() == wb.pivots.len(), "透视表编码数量不一致");
    let anchor = anchor.context("缺少工作表目录")?;
    let mut edits = Vec::new();
    let mut positions = HashMap::new();
    let mut foreign_views = HashMap::new();
    for (p, m) in encoded.iter().zip(&wb.pivots) {
        ensure!(
            p.sheet == m.target_sheet
                && (!cf.exists(cache_path(p.stream_id))
                    || old.is_some_and(|o| o.views.iter().any(|v| v.stream == p.stream_id))),
            "透视表缓存与原有对象冲突"
        );
        let mut pos = 0;
        let (tag, body) = record(&p.records, &mut pos)?;
        ensure!(
            tag == 0xb0
                && biff8_pivot::report_rect(view_rect(&p.records[body])?, &m.spec, &m.options)?
                    == m.rect,
            "透视表范围变化，请刷新后再保存"
        );
        let source = wb
            .sheets
            .iter()
            .find(|s| s.name == m.source_sheet)
            .context("找不到透视表源工作表")?;
        ensure!(
            p.globals == biff8_pivot::globals(p.stream_id, source, m.spec.source)?,
            "透视表源工作表已变化"
        );
        let sh = wb.sheets.get(p.sheet).context("透视表工作表不存在")?;
        let target = *layout
            .sheet_by_name
            .get(&sh.name)
            .context("缺少透视表工作表目录")?;
        let sub = &layout.substreams[target];
        if let std::collections::hash_map::Entry::Vacant(slot) = foreign_views.entry(target) {
            slot.insert(worksheet_pivot_rects(&data, sub.range.start)?);
        }
        ensure!(
            foreign_views[&target]
                .iter()
                .all(|&r| !extra::intersects(r, m.rect)),
            "目标区域与原工作簿的透视表重叠"
        );
        // Historical CELLAN sheets wrote zero for verLowestBiff. Excel's
        // file validation requires BIFF8 for worksheets containing SXVIEW.
        if !positions.contains_key(&target)
            && data.get(sub.range.start + 16) == Some(&0)
            && word(&data, sub.range.start + 2)? == 16
        {
            let at = sub.range.start + 16;
            edits.push((at..at + 1, vec![6]));
        }
        let insert = if let Some(&pos) = positions.get(&target) {
            pos
        } else {
            let mut at = None;
            worksheet_records(&data, sub.range.start, |tag, b| {
                if tag == 0x23e {
                    at.get_or_insert(b.start - 4);
                }
                Ok(())
            })?;
            let pos = at.context("透视表目标缺少 WINDOW2")?;
            positions.insert(target, pos);
            pos
        };
        edits.push((anchor..anchor, p.globals.clone()));
        edits.push((insert..insert, p.records.clone()));
    }
    let (data, layout) = crate::biff8_added_sheets::splice_checked(&data, &layout, edits)?;
    Ok((data, layout, encoded))
}

// CFB doesn't zero sectors when they return to the free chain.
fn retire<F: Read + Write + Seek>(cf: &mut cfb::CompoundFile<F>, path: &str) -> Result<()> {
    let mut stream = cf.open_stream(path)?;
    let n = stream.len();
    std::io::copy(&mut std::io::repeat(0).take(n), &mut stream)?;
    stream.flush()?;
    drop(stream);
    cf.remove_stream(path)?;
    Ok(())
}

pub(super) fn retire_cache<F: Read + Write + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    id: u16,
) -> Result<()> {
    retire(cf, &cache_path(id))
}

/// `layout` must describe `data`. The returned layout describes the new stream.
pub(super) fn store<F: Read + Write + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    data: Vec<u8>,
    layout: WorkbookLayout,
    wb: &Workbook,
    old: Option<&Catalog>,
) -> Result<(Vec<u8>, WorkbookLayout, Option<Catalog>)> {
    let mut threads = Vec::new();
    for (i, sh) in wb.sheets.iter().enumerate() {
        for (pos, thread) in sh.threads.iter() {
            threads.push((i, thread.clone(), sh.notes.contains_key(pos)));
        }
    }
    let models: Vec<_> = wb
        .pivots
        .iter()
        .map(|p| PortablePivotModel::from_model(p, wb))
        .collect();
    let mut ids = HashSet::new();
    ensure!(
        models.len() <= 1024
            && models
                .iter()
                .all(|p| valid_model(p, wb) && ids.insert(p.id)),
        "透视表范围或对象不支持 .xls 原包写回，请另存为 .xlsx"
    );
    let mut names = HashSet::new();
    ensure!(
        models.iter().all(|m| names.insert(m.name.to_lowercase())),
        "透视表名称重复"
    );
    for (index, p) in models.iter().enumerate() {
        ensure!(
            models[..index]
                .iter()
                .all(|prev| p.target_sheet != prev.target_sheet
                    || !extra::intersects(p.rect, prev.rect)),
            "透视表区域重叠"
        );
    }
    let mut grids = Vec::new();
    let mut native = Vec::new();
    let mut filtered = None;
    for (i, model) in models.into_iter().enumerate() {
        if extra::needs_grid(&wb.pivots[i]) {
            extra::verified(&model, wb)?;
            grids.push((i, model));
        } else {
            extra::check_work(&model, wb, 65536 * 256)?;
            native.push(model);
        }
    }
    if !grids.is_empty() {
        let mut copy = wb.clone();
        copy.pivots.retain(|p| !extra::needs_grid(p));
        filtered = Some(copy);
    }
    let (data, layout, encoded) =
        add_views(cf, data, layout, filtered.as_ref().unwrap_or(wb), old)?;
    if let Some(old) = old {
        for v in &old.views {
            retire(cf, &cache_path(v.stream))?;
        }
        retire(cf, STREAM)?;
    }
    if encoded.is_empty() && threads.is_empty() && grids.is_empty() {
        return Ok((data, layout, None));
    }
    let mut views = Vec::new();
    if !encoded.is_empty() {
        cf.create_storage_all("/_SX_DB_CUR")?;
    }
    for (model, p) in native.into_iter().zip(encoded) {
        let mut stream = cf.create_new_stream(cache_path(p.stream_id))?;
        stream.write_all(&p.cache)?;
        stream.flush()?;
        views.push(View {
            model,
            stream: p.stream_id,
            globals: sha(&p.globals),
            cache: sha(&p.cache),
            records: sha(&p.records),
            len: p.records.len(),
        });
    }
    let catalog = Catalog {
        workbook: sha(&data),
        views,
        grids,
        threads,
    };
    let mut serialized = if catalog.grids.is_empty() {
        MAGIC
    } else {
        MAGIC_GRID
    }
    .to_vec();
    let body = serde_json::to_vec(&catalog)?;
    serialized.extend_from_slice(&sha(&body));
    serialized.extend_from_slice(&body);
    ensure!(
        serialized.len() <= MAX_CATALOG,
        "透视表和批注信息超出安全上限，请另存为 .xlsx"
    );
    if !catalog.grids.is_empty() {
        // Each grid already matched its source cells above. What is new is the
        // stream, so check ownership against the final native reports too.
        catalog.check_placement(&data, &layout, wb)?;
    }
    let mut stream = cf.create_new_stream(STREAM)?;
    stream.write_all(&serialized)?;
    stream.flush()?;
    Ok((data, layout, Some(catalog)))
}
