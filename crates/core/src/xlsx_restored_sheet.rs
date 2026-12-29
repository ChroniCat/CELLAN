//! Proof that a saved deletion, rather than a mismatched source package, removed
//! an undoable worksheet. Preserve only the original parts of a removed object,
//! tied to the lifetime of the matching undo record. Never hold the whole old
//! workbook or a second copy of its cell model.

#[path = "xlsx_retained_parts.rs"]
mod parts;
pub(crate) use parts::Generation;

use super::{SavedSheet, SourceCells, delta, read_zip_text};
use crate::{Sheet, Workbook, model::BasePackage, package_rels};
use quick_xml::{Reader, events::Event};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, Read, Seek},
    sync::{Arc, Weak},
};
use zip::ZipArchive;

#[derive(Debug, Clone)]
struct VerifiedDrawing {
    package: Weak<BasePackage>,
    link: package_rels::Rel,
}

#[derive(Debug, Clone)]
struct Origin {
    name: String,
    part: String,
    signature: (u32, u64),
    generation: Weak<Generation>,
    snapshot_source: Weak<Generation>,
    picture_check: Option<Check<VerifiedDrawing>>,
    archive: Option<parts::Retained>,
    delayed: Option<parts::DelayedReceipt>,
}

impl Origin {
    fn new(name: &str, part: &str, source: &SourceCells) -> Self {
        Self {
            name: name.to_owned(),
            part: part.to_owned(),
            signature: source.trusted_signatures().0,
            generation: Arc::downgrade(&source.origin),
            snapshot_source: Weak::new(),
            picture_check: None,
            archive: None,
            delayed: None,
        }
    }

    fn matches(&self, sheet: &Sheet) -> bool {
        sheet.source_part.as_deref() == Some(self.part.as_str())
            && sheet
                .source_cells
                .as_ref()
                .is_some_and(|c| self.generation.ptr_eq(&Arc::downgrade(&c.origin)))
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SheetOrigins {
    active: HashMap<u64, Origin>,
    pivots: HashMap<String, parts::PivotOwner>,
    // Only assignments made during this editing session can recycle a part
    // still referenced by undo. Drop them with the corresponding package.
    chart_owners: HashMap<String, (u64, u64)>,
    retired: HashMap<u64, (Origin, Option<&'static str>)>,
}

impl Workbook {
    /// Names and package parts belong to the last loaded or adopted snapshot.
    /// Live tabs may already have moved, been renamed or been removed.
    pub fn committed_sheet_binding(&self, identity: u64) -> Option<(&str, &str)> {
        let origin = self.package_revision.sheet_origins.active.get(&identity)?;
        Some((&origin.name, &origin.part))
    }
}

impl SheetOrigins {
    pub(super) fn loaded(wb: &Workbook) -> Arc<Self> {
        let active = wb
            .sheets
            .iter()
            .filter_map(|s| {
                Some((
                    s.identity,
                    Origin::new(s.name(), s.source_part.as_deref()?, s.source_cells.as_ref()?),
                ))
            })
            .collect();
        Arc::new(Self {
            active,
            pivots: parts::active_pivots(wb),
            ..Self::default()
        })
    }

    pub(super) fn saved<R: Read + Seek>(
        wb: &Workbook,
        sheets: &HashMap<u64, SavedSheet>,
        zip: &mut ZipArchive<R>,
        created: &HashMap<(u64, usize), (String, String)>,
    ) -> Arc<Self> {
        let prior = &wb.package_revision.sheet_origins;
        let active = wb
            .sheets
            .iter()
            .filter_map(|sheet| {
                let s = sheets.get(&sheet.identity)?;
                let mut origin = Origin::new(sheet.name(), &s.part, s.source_cells.as_ref()?);
                if let Some(source) = &sheet.source_cells
                    && sheet.source_part.as_deref() == Some(s.part.as_str())
                {
                    origin.snapshot_source = Arc::downgrade(&source.origin);
                }
                Some((sheet.identity, origin))
            })
            .collect();
        // A weak generation expires with the last undo/worker snapshot. Forget
        // it also on reattachment, even when the part name will be reused.
        let absent = |id: u64, old: &Origin| {
            !sheets.contains_key(&id)
                && old.generation.strong_count() != 0
                && zip.index_for_name(&old.part).is_none()
        };
        let mut retired: HashMap<_, _> = prior
            .retired
            .iter()
            .filter_map(|(&id, r)| absent(id, &r.0).then(|| (id, r.clone())))
            .collect();
        // No extra package open or worksheet scan on ordinary saves. Inspect a
        // deleted part once while its previous template is still available.
        let mut previous = None;
        for (&id, origin) in &prior.active {
            if absent(id, origin) {
                let original = previous.get_or_insert_with(|| verified_previous(wb));
                let reason = inspect_removed_part(original, origin).err();
                // A receipt of this workbook proved that the tab and its part
                // were both removed. This covers any verified notes as well.
                let mut confirmed = origin.clone();
                confirmed.picture_check = None;
                if let Some(source) = original
                    && (reason.is_some()
                        || source.zip.index_for_name(&package_rels::part_for(&origin.part)).is_some())
                {
                    confirmed.archive = parts::capture_sheet(&mut source.zip, origin).ok();
                }
                retired.insert(id, (confirmed, reason));
            }
        }
        let pivots = parts::saved_pivots(wb, zip, &mut previous);
        let mut chart_owners = HashMap::with_capacity(created.len());
        if !created.is_empty() || !prior.chart_owners.is_empty() {
            for sh in &wb.sheets {
                for (i, ch) in sh.charts.iter().enumerate() {
                    if let Some((part, _)) = created.get(&(sh.identity, i)) {
                        chart_owners.insert(part.clone(), (sh.identity, ch.uid.raw()));
                    } else if prior.chart_owners.contains_key(&ch.part) {
                        chart_owners.insert(ch.part.clone(), (sh.identity, ch.uid.raw()));
                    }
                }
            }
        }
        Arc::new(Self { active, retired, pivots, chart_owners })
    }

    /// An old action may bring back chart A after its package name was
    /// reassigned to B. The current owner's cleanup stays pending. A must
    /// receive its own part again on the next save.
    pub(crate) fn chart_reassigned(&self, identity: u64, ch: &crate::charts::Chart) -> bool {
        !ch.part.is_empty()
            && self.chart_owners.get(&ch.part)
                .is_some_and(|&owner| owner != (identity, ch.uid.raw()))
    }

    pub(crate) fn detach_chart(ch: &mut crate::charts::Chart) -> String {
        ch.content_dirty = true;
        ch.drawing.clear();
        std::mem::take(&mut ch.part)
    }

    pub(super) fn adopting(
        self: &Arc<Self>, wb: &Workbook, sheets: &HashMap<u64, SavedSheet>,
    ) -> Arc<Self> {
        let mut next = self.clone();
        let prior = &wb.package_revision.sheet_origins;
        if self.active.is_empty()
            || (prior.active.is_empty() && prior.retired.is_empty())
            || (wb.sheets.len() == self.active.len()
                && wb
                    .sheets
                    .iter()
                    .all(|s| self.active.contains_key(&s.identity)))
        {
            return next;
        }
        let live: HashSet<_> = wb.sheets.iter().map(|s| s.identity).collect();
        let compact = live.len() == self.active.len()
            && self
                .active
                .keys()
                .all(|id| !wb.package_revision.sheet_origins.active.contains_key(id));
        let mut previous = None;
        // A restored sheet can be deleted again before the receipt for its
        // restoration arrives. Only that receipt can promote a retired part.
        let reinstated = prior.retired.iter().filter_map(|(id, (o, _))| {
            (self.active.contains_key(id) && !prior.active.contains_key(id)).then_some((id, o))
        });
        for (&id, old) in prior.active.iter().chain(reinstated) {
            if live.contains(&id) || old.generation.strong_count() == 0 {
                continue;
            }
            if let Some(saved) = self.active.get(&id) {
                // The user deleted the tab while an earlier save was in flight.
                // Its undo entry never received that save's new SourceCells.
                // Bind that exact snapshot predecessor to the actual saved bytes.
                if saved.part == old.part && saved.snapshot_source.ptr_eq(&old.generation) {
                    let mut source = saved.clone();
                    source.delayed = sheets.get(&id)
                        .and_then(|s| parts::DelayedReceipt::keep(old, saved, s));
                    source.generation = old.generation.clone();
                    Arc::make_mut(&mut next).active.insert(id, source);
                }
            } else if compact
                && old.picture_check.is_some()
                && !self.retired.contains_key(&id)
                && !self.active.values().any(|s| s.part == old.part)
            {
                // A separately built compact copy has no knowledge of this
                // workbook's source. Inspect it before releasing the template.
                let reason =
                    inspect_removed_part(previous.get_or_insert_with(|| previous_zip(wb)), old)
                        .err();
                Arc::make_mut(&mut next)
                    .retired
                    .insert(id, (old.clone(), reason));
            }
        }
        next
    }

    /// The receipt arrived while this tab was absent. Match the same part and
    /// undo token before updating only its file baseline, never its live values.
    pub(crate) fn adopt_restored_source(&self, sheet: &mut Sheet) {
        let origin = self.active.get(&sheet.identity)
            .or_else(|| self.retired.get(&sheet.identity).map(|(o, _)| o));
        if let Some(source) = origin.filter(|o| o.matches(sheet))
            && let Some(delayed) = &source.delayed
        {
            delayed.apply(sheet);
        }
    }

    pub(crate) fn check_hydrated_pictures(wb: &mut Workbook, sheet: &Sheet) {
        let origins = &wb.package_revision.sheet_origins;
        let Some(origin) = origins
            .active
            .get(&sheet.identity)
            .filter(|old| old.matches(sheet))
        else {
            return;
        };
        let result = inspect_drawing(wb, origin, sheet);
        if let Some(old) = Arc::make_mut(&mut wb.package_revision.sheet_origins)
            .active
            .get_mut(&sheet.identity)
        {
            old.picture_check = result.transpose();
        }
    }

    fn retirement(&self, sheet: &Sheet) -> Option<&(Origin, Option<&'static str>)> {
        self.retired
            .get(&sheet.identity)
            .filter(|(source, _)| source.matches(sheet))
    }

    pub(super) fn is_retired(&self, sheet: &Sheet) -> bool {
        self.retirement(sheet).is_some()
    }

    pub(super) fn require_rebuildable(&self, sheet: &Sheet) -> anyhow::Result<()> {
        let reason = match self.retirement(sheet) {
            None => "未经本工作簿保存确认删除的工作表原件",
            Some((_, Some(reason))) => *reason,
            // A compacted copy with different identities can only claim
            // the verified drawing, never a bypass for note conflicts.
            Some((origin, _))
                if origin.picture_check.is_some()
                    && (sheet.notes_dirty || !sheet.notes.is_empty()) =>
            {
                "未随本工作簿保存确认的图片工作表批注"
            }
            Some(_)
                if !sheet
                    .source_cells
                    .as_ref()
                    .is_some_and(SourceCells::has_note_baseline) =>
            {
                "未核实的批注部件"
            }
            Some(_) => return Ok(()),
        };
        anyhow::bail!(
            "无法保存恢复的工作表「{}」：不能完整重建{}。文件未覆盖，修改仍保留。请从删除前的备份恢复，或先保留所需内容，再删除此表并保存。",
            sheet.name,
            reason
        )
    }
}

type Check<T> = Result<T, &'static str>;

struct RetainedZip {
    package: Weak<BasePackage>,
    zip: ZipArchive<BufReader<File>>,
}

fn verified_previous(wb: &Workbook) -> Option<RetainedZip> {
    let source = wb.package_revision.template(None).filter(|p| p.delegated.is_none())?;
    let zip = parts::verified_zip(&source.preserved.ready_path()?, source.wait_digest()?).ok()?;
    Some(RetainedZip { package: Arc::downgrade(&source.preserved), zip })
}

pub(super) fn verified_native_zip(wb: &Workbook) -> Option<ZipArchive<BufReader<File>>> {
    verified_previous(wb).map(|source| source.zip)
}

fn previous_zip(wb: &Workbook) -> Option<RetainedZip> {
    let source = wb
        .package_revision
        .template(None)
        .filter(|p| p.delegated.is_none())?;
    let file = File::open(source.preserved.ready_path()?).ok()?;
    Some(RetainedZip {
        package: Arc::downgrade(&source.preserved),
        zip: ZipArchive::new(BufReader::new(file)).ok()?,
    })
}

const DRAWING: &str = "图表、图片或其他绘图部件";

// Only deletion has the hydrated picture bytes. Do not read the worksheet
// here, even when the picture is anchored below a very large grid.
fn inspect_drawing(
    wb: &Workbook,
    source: &Origin,
    sheet: &Sheet,
) -> Check<Option<VerifiedDrawing>> {
    let RetainedZip { package, mut zip } = previous_zip(wb).ok_or("删除前的图片及绘图原件")?;
    let rels = package_rels::part_for(&source.part);
    if zip.index_for_name(&rels).is_none() {
        return Ok(None);
    }
    let raw = read_zip_text(&mut zip, &rels).map_err(|_| DRAWING)?;
    let links = package_rels::parse(&raw).map_err(|_| DRAWING)?;
    let mut drawings = links.iter().filter(|l| l.has_type("drawing"));
    let Some(link) = drawings.next() else {
        return Ok(None);
    };
    if drawings.next().is_some()
        || links.iter().filter(|l| l.id == link.id).count() != 1
        || *link != package_rels::Rel::office(&link.id, "drawing", &link.target)
    {
        return Err(DRAWING);
    }
    let target = link.part(&rels).ok_or(DRAWING)?;
    if !target.starts_with("xl/drawings/")
        || target == source.part
        || !crate::pic_write::can_rebuild_drawing(&mut zip, sheet, &target)
    {
        return Err(DRAWING);
    }
    Ok(Some(VerifiedDrawing {
        package,
        link: link.clone(),
    }))
}

fn inspect_removed_part(previous: &mut Option<RetainedZip>, source: &Origin) -> Check<()> {
    let RetainedZip { package, zip } = previous.as_mut().ok_or("删除前的工作表原件")?;
    let part = &source.part;
    if delta::signature(zip, part) != Some(source.signature) {
        return Err("删除前版本不一致的工作表部件");
    }
    let entry = zip.by_name(part).map_err(|_| "删除前的工作表原件")?;
    let (legacy, drawing) = inspect_grid(entry)?;
    let rels = package_rels::part_for(part);
    if zip.index_for_name(&rels).is_none()
        && legacy.is_none()
        && drawing.is_none()
        && source.picture_check.is_none()
    {
        return Ok(());
    }
    let raw = read_zip_text(zip, &rels).map_err(|_| "工作表关联部件")?;
    let mut links = package_rels::parse(&raw).map_err(|_| "工作表关联部件")?;
    if raw != package_rels::document(&links) {
        return Err("工作表关联中的附加属性或扩展");
    }
    // Check each native attachment with its own writer. A valid DrawingML
    // picture alone says nothing about the adjacent VML notes, or vice versa.
    match (&source.picture_check, drawing) {
        (None, None) => {}
        (Some(Ok(checked)), Some(id))
            if checked.package.ptr_eq(package) && checked.link.id == id =>
        {
            let index = links
                .iter()
                .position(|link| *link == checked.link)
                .ok_or(DRAWING)?;
            links.swap_remove(index);
        }
        (Some(Err(reason)), _) => return Err(*reason),
        _ => return Err(DRAWING),
    }
    let mut comments = None;
    let mut vml = None;
    for link in links {
        let target = link.part(&rels).ok_or("工作表外部关联")?;
        let slot = if link.is("comments") && comments.is_none() {
            &mut comments
        } else if link.is("vmlDrawing") && vml.is_none() && legacy.as_deref() == Some(&link.id) {
            &mut vml
        } else if link.is("threadedComment") {
            return Err("会话式批注");
        } else {
            return Err("传统批注之外的工作表关联部件");
        };
        if zip
            .index_for_name(&package_rels::part_for(&target))
            .is_some()
        {
            return Err("批注内的附加关联部件");
        }
        // Use the same UTF-8 reader and limits as notes::load_notes_from_zip.
        // XML that a more permissive reader could display was not necessarily loaded.
        *slot = Some(
            crate::fixups::read_zip_part_string_limited(
                zip,
                &target,
                crate::fixups::open_part_cap(&target),
            )
            .ok_or("未能读取的批注或批注绘图")?,
        );
    }
    match (comments, vml) {
        (None, None) if legacy.is_none() => Ok(()),
        (Some(comments), Some(vml)) => {
            let notes: HashMap<_, _> = crate::notes::parse_comments(&comments)
                .into_iter()
                .map(|note| (crate::model::CellRef::new(note.r, note.c), note))
                .collect();
            let (rebuilt, shapes) = crate::notes::encode_legacy_notes(&notes, None);
            if notes.is_empty() || comments != rebuilt {
                return Err("批注的原始格式、属性或扩展");
            }
            if shapes != vml {
                return Err("批注绘图的原始位置、样式或附加内容");
            }
            Ok(())
        }
        _ => Err("未匹配的批注或批注绘图"),
    }
}

#[cfg(test)]
thread_local! {
    static GRID_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Only allow a plain grid and the metadata explicitly rewritten by the new
// worksheet path. Unknown children and attributes cannot be recovered from a
// Sheet. Stream the rows instead of retaining or indexing their XML.
fn inspect_grid(input: impl Read) -> Check<(Option<String>, Option<String>)> {
    #[cfg(test)]
    GRID_CHECKS.set(GRID_CHECKS.get() + 1);
    let mut reader = Reader::from_reader(BufReader::new(input));
    let mut buf = Vec::new();
    let mut legacy = None;
    let mut drawing = None;
    let mut grid = false;
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf).map_err(|_| "工作表 XML")? {
            Event::Start(tag) if tag.name().as_ref() == "dataValidations" => {
                inspect_validations(&mut reader, tag)?;
            }
            Event::Start(tag) | Event::Empty(tag) => {
                let name = tag.name();
                let attrs = match name.as_ref() {
                    "worksheet" | "sheetPr" | "sheetViews" | "cols" | "v" | "is" => "",
                    "sheetData" => {
                        grid = true;
                        ""
                    }
                    "outlinePr" => "summaryBelow summaryRight showOutlineSymbols",
                    "pageSetUpPr" => "fitToPage",
                    "dimension" | "mergeCell" => "ref",
                    "sheetView" => {
                        "workbookViewId tabSelected showGridLines showRowColHeaders zoomScale zoomScaleNormal"
                    }
                    "pane" => "xSplit ySplit topLeftCell activePane state",
                    "selection" => "pane activeCell sqref",
                    "sheetFormatPr" => "defaultRowHeight",
                    "col" => "min max width style hidden customWidth outlineLevel collapsed",
                    "row" => "r spans s customFormat ht customHeight hidden outlineLevel collapsed",
                    "c" => "r t s",
                    "f" => "",
                    "t" => "xml:space",
                    "mergeCells" => "count",
                    "dataValidations" | "dataValidation" => return Err("数据验证或输入提示"),
                    "printOptions" => "gridLines headings horizontalCentered verticalCentered",
                    "pageMargins" => "left right top bottom header footer",
                    "pageSetup" => "paperSize orientation scale fitToWidth fitToHeight",
                    "legacyDrawing" if legacy.is_none() => "r:id",
                    "drawing" if drawing.is_none() => "r:id",
                    "extLst" | "ext" => return Err("工作表扩展（extLst）"),
                    "tableParts" => return Err("结构化表"),
                    "conditionalFormatting" => return Err("条件格式"),
                    "autoFilter" => return Err("自动筛选"),
                    "hyperlinks" => return Err("超链接"),
                    "sheetProtection" => return Err("工作表保护设置"),
                    _ => return Err("普通网格之外的工作表元素"),
                };
                for a in tag.attributes() {
                    let a = a.map_err(|_| "工作表属性")?;
                    let k = a.key.as_ref();
                    if k.starts_with("xmlns:")
                        || (k == "xmlns"
                            && a.value.as_ref()
                                == "http://schemas.openxmlformats.org/spreadsheetml/2006/main")
                    {
                        continue;
                    }
                    if name.as_ref() == "sheetFormatPr"
                        && (k != "defaultRowHeight" || a.value.as_ref() != "15")
                    {
                        return Err("工作表默认行高、列宽或其他默认布局");
                    }
                    if !attrs.split_ascii_whitespace().any(|key| key == k) {
                        return Err(match name.as_ref() {
                            "f" => "特殊公式属性",
                            "c" => "附加单元格属性",
                            "worksheet" if k == "mc:Ignorable" || k == "xr:uid" => {
                                "工作表修订标识或扩展属性"
                            }
                            _ => "未识别的工作表属性",
                        });
                    }
                    if name.as_ref() == "legacyDrawing" {
                        legacy = Some(crate::model::xml_unescape(&a.value));
                    } else if name.as_ref() == "drawing" {
                        drawing = Some(crate::model::xml_unescape(&a.value));
                    }
                }
                if (name.as_ref() == "drawing" && drawing.is_none())
                    || (name.as_ref() == "legacyDrawing" && legacy.is_none())
                {
                    return Err("缺少关联的绘图部件");
                }
            }
            Event::Comment(_) | Event::PI(_) | Event::DocType(_) => {
                return Err("工作表 XML 附加内容");
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !grid {
        return Err("工作表网格");
    }
    Ok((legacy, drawing))
}

// Input-only validation (e.g. a prompt without a type) and extended
// validations can be parsed but cannot necessarily be written again.
fn inspect_validations<R: std::io::BufRead>(
    reader: &mut Reader<R>,
    tag: quick_xml::events::BytesStart<'_>,
) -> Check<()> {
    const REASON: &str = "数据验证或输入提示";
    let mut xml = quick_xml::Writer::new(Vec::new());
    xml.write_event(Event::Start(tag)).map_err(|_| REASON)?;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let event = reader.read_event_into(&mut buf).map_err(|_| REASON)?;
        if matches!(event, Event::Eof) {
            return Err(REASON);
        }
        let done = matches!(&event, Event::End(e) if e.name().as_ref() == "dataValidations");
        xml.write_event(event).map_err(|_| REASON)?;
        if done {
            break;
        }
    }
    let raw = String::from_utf8(xml.into_inner()).map_err(|_| REASON)?;
    let parsed = crate::dv::parse_validations(&raw);
    if raw != crate::patch::dv_xml(&parsed) {
        return Err(REASON);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{GRID_CHECKS, Sheet, Workbook};
    use crate::{pic::Picture, undo::UndoStack, xlsx};
    use base64::Engine;
    use std::sync::Arc;

    #[test]
    fn picture_delete_defers_the_grid_check_until_the_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let png = Arc::new(base64::engine::general_purpose::STANDARD.decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC"
        ).unwrap());
        for compact in [false, true] {
            for opaque in [false, true] {
                let path = dir.path().join(format!("source-{compact}-{opaque}.xlsx"));
                let mut seed = Workbook::new_blank();
                let mut sheet = Sheet::new("Report");
                sheet.pictures.push(Picture {
                    rect: (1, 1, 4, 3),
                    part: crate::pic_write::memory_part(&png, "png"),
                    data: Some(png.clone()),
                    ext: "png".into(),
                    name: "LazyPic".into(),
                    ..Default::default()
                });
                sheet.pictures_dirty = true;
                seed.sheets.push(sheet);
                xlsx::save_atomic(&path, &seed).unwrap();
                if opaque {
                    let part = "xl/worksheets/sheet2.xml";
                    let xml =
                        String::from_utf8(crate::fixups::read_part_file(&path, part).unwrap())
                            .unwrap();
                    let xml = xml.replace("</worksheet>", r#"<extLst><ext uri="urn:m"><m:test xmlns:m="urn:m">keep</m:test></ext></extLst></worksheet>"#);
                    crate::patch::append_entry(&path, part, xml.as_bytes()).unwrap();
                }
                let mut book = xlsx::load(&path).unwrap();
                let mut undo = UndoStack::new();
                GRID_CHECKS.set(0);
                assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
                assert_eq!(
                    GRID_CHECKS.get(),
                    0,
                    "delete may only check the picture and its relationships"
                );
                let (target, snapshot) = if compact {
                    (
                        path.with_file_name(format!("compact-{opaque}.xlsx")),
                        Workbook::new_blank(),
                    )
                } else {
                    (path, book.clone())
                };
                let (receipt, _) = xlsx::save_snapshot_with_receipt(&target, snapshot).unwrap();
                assert_eq!(GRID_CHECKS.get(), usize::from(!compact));
                receipt.adopt_document(&mut book, &target, true);
                assert_eq!(
                    GRID_CHECKS.get(),
                    1,
                    "the retired grid must be checked exactly once"
                );
                undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
                // M0's compact copy has no proof of ownership of the old raw
                // grid. Only a real same-document receipt may restore that grid.
                if opaque && compact {
                    let last = std::fs::read(&target).unwrap();
                    let error = xlsx::save_atomic(&target, &book).unwrap_err();
                    assert!(format!("{error:#}").contains("extLst"), "{error:#}");
                    assert_eq!(std::fs::read(&target).unwrap(), last);
                } else {
                    xlsx::save_atomic(&target, &book).unwrap();
                    let loaded = xlsx::load(&target).unwrap();
                    if opaque {
                        let part = loaded.sheet(1).source_part.as_deref().unwrap();
                        let xml = String::from_utf8(crate::fixups::read_part_file(&target, part).unwrap()).unwrap();
                        assert_eq!(xml.matches(">keep</m:test>").count(), 1);
                    }
                    let pic = &loaded.sheet(1).pictures[0];
                    assert_eq!(loaded.read_picture_bytes(pic).as_ref(), Some(png.as_ref()));
                }
                assert_eq!(GRID_CHECKS.get(), 1);
            }
        }
    }
}

#[cfg(test)]
#[path = "xlsx_restore_lifecycle_tests.rs"]
mod lifecycle;
