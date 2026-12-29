//! 原件只活到删除历史和在途快照全部释放。存的是一张表或一个外部透视表
//! 的部件及必要的登记，绝不把旧工作簿作为新的写入基准。
use super::{Origin, RetainedZip, SheetOrigins, SourceCells, delta, read_zip_text};
use crate::{
    Sheet, Workbook, fixups, package_rels as rels,
    xml_scope::{self, UnqualifiedAttrs},
};
use anyhow::{Context, Result, ensure};
use roxmltree::Document;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};
use zip::{ZipArchive, ZipWriter};

#[path = "xlsx_retained_charts.rs"]
mod charts;
#[path = "xlsx_retained_controls.rs"]
mod controls;

type Reader = ZipArchive<BufReader<File>>;
const BOOK: &str = "xl/workbook.xml";
const TYPES: &str = "[Content_Types].xml";
const STYLES: &str = "xl/styles.xml";

#[derive(Default, Debug)]
pub(crate) struct Generation {
    archives: Leases<Archive>,
    receipts: Leases<DeferredSource>,
}

// 来源只用于文件归属。业务值相等不依赖来源，归属必须用指针检查。
impl PartialEq for Generation {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Generation {}

type Slot<T> = Mutex<Option<Arc<T>>>;

#[derive(Debug)]
struct Leases<T>(Mutex<Vec<Weak<Slot<T>>>>);

impl<T> Default for Leases<T> {
    fn default() -> Self {
        Self(Mutex::new(Vec::new()))
    }
}

impl<T> Leases<T> {
    fn keep(&self, value: T) -> Arc<Slot<T>> {
        let slot = Arc::new(Mutex::new(Some(Arc::new(value))));
        let mut weak = self.0.lock().unwrap_or_else(|e| e.into_inner());
        weak.retain(|w| w.strong_count() != 0);
        weak.push(Arc::downgrade(&slot));
        slot
    }
}

impl<T> Drop for Leases<T> {
    fn drop(&mut self) {
        for slot in self.0.get_mut().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade) {
            slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
}

#[derive(Debug)]
struct DeferredSource {
    predecessor: (u32, u64),
    source: SourceCells,
    cleared: crate::model::CellJournal,
    needs_repair: bool,
    comments: super::super::SavedComments,
}

#[derive(Clone, Debug)]
pub(super) struct DelayedReceipt(Arc<Slot<DeferredSource>>);

impl DelayedReceipt {
    pub(super) fn keep(
        old: &Origin, written: &Origin, saved: &super::SavedSheet,
    ) -> Option<Self> {
        let lifetime = old.generation.upgrade()?;
        let src = saved.source_cells.as_ref()?;
        // Only the confirmed successor can be kept here. Keeping the predecessor
        // itself would pin this deletion history after its last undo entry died.
        if saved.part != written.part || !written.generation.ptr_eq(&Arc::downgrade(&src.origin))
            || Arc::ptr_eq(&lifetime, &src.origin) || src.store.version != saved.cells
        {
            return None;
        }
        Some(Self(lifetime.receipts.keep(DeferredSource {
            predecessor: old.signature,
            source: src.clone(),
            cleared: saved.cleared.clone(),
            needs_repair: saved.source_needs_dom_repair,
            comments: saved.dirty.comments.clone(),
        })))
    }

    pub(super) fn apply(&self, sheet: &mut Sheet) {
        let Some(old) = sheet.source_cells.as_ref() else { return };
        let Some(saved) = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
        if old.trusted_signatures().0 != saved.predecessor {
            return;
        }
        // Preserve the original undo token only in the restored tab. The
        // receipt owns a different token and never points back to the old one.
        let mut source = saved.source.clone();
        source.origin = old.origin.clone();
        sheet.saved_cells = Some(source.store.version.clone());
        sheet.source_cells = Some(source);
        sheet.source_needs_dom_repair = saved.needs_repair;
        saved.comments.reconcile(sheet);
        if !saved.cleared.is_empty() {
            sheet.cleared.subtract(&saved.cleared);
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Retained(Arc<Slot<Archive>>);
impl Retained {
    fn open(&self) -> Result<Arc<Archive>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .context("原始撤销记录已释放")
    }
    #[cfg(test)]
    pub(super) fn path(&self) -> PathBuf {
        self.open().unwrap().path()
    }
}

#[derive(Clone, Debug)]
pub(super) struct PivotOwner {
    sheet: u64,
    name: String,
    generation: Weak<Generation>,
    retired: bool,
    controls: Vec<String>,
    charts: Vec<charts::Original>,
    archive: Option<Retained>,
}

fn fingerprint(input: &mut impl Read) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finalize().into());
        }
        h.update(&buf[..n]);
    }
}

// 在同一文件句柄上核实模板摘要并读取包，不能因表自身相同而接受错代的绘图或批注。
pub(super) fn verified_zip(path: &Path, digest: [u8; 32]) -> Result<Reader> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
    }
    let mut f = options.open(path)?;
    ensure!(fingerprint(&mut f)? == digest, "原件内容已变化");
    f.rewind()?;
    Ok(ZipArchive::new(BufReader::new(f))?)
}

#[derive(Debug)]
struct SheetSlot {
    tag: String,
    link: rels::Rel,
    index: u32,
    grid: (u32, u64),
    pivots: Vec<String>,
    charts: usize,
    dependencies: Vec<(String, Option<(u32, u64)>)>,
}
#[derive(Debug)]
struct PivotSlot {
    sheet_part: String,
    table: rels::Rel,
    cache: rels::Rel,
    cache_id: u32,
    controls: controls::Controls,
    markers: Vec<charts::Markers>,
    connection: Option<(String, (u32, u64))>,
}
#[derive(Debug)]
enum Owner {
    Sheet(SheetSlot),
    Pivot(PivotSlot),
}

#[derive(Debug)]
struct Archive {
    dir: crate::xlsx::PrivateWorkbookDir,
    digest: [u8; 32],
    owner: Owner,
    overrides: Vec<(String, String)>,
    defaults: Vec<(String, String)>,
}
impl Archive {
    fn path(&self) -> PathBuf {
        self.dir.path().join("members.zip")
    }
}

fn native(r: &rels::Rel, name: &str) -> bool {
    !r.external
        && r.kind
            .rsplit_once('/')
            .is_some_and(|(ns, local)| xml_scope::is_office_rels_ns(ns) && name == local)
}
fn binding(
    links: &[rels::Rel],
    relationships: &str,
    name: &str,
    target: &str,
) -> Result<rels::Rel> {
    let mut found = links
        .iter()
        .filter(|r| native(r, name) && r.part(relationships).as_deref() == Some(target));
    let link = found
        .next()
        .with_context(|| format!("缺少 {target} 的 {name} 关系"))?;
    ensure!(
        found.next().is_none()
            && !link.id.is_empty()
            && links.iter().filter(|l| l.id == link.id).count() == 1,
        "{target} 关系不唯一"
    );
    Ok(link.clone())
}
fn links(zip: &mut Reader, part: &str) -> Result<Vec<rels::Rel>> {
    rels::parse(&read_zip_text(zip, part)?)
}

impl SheetSlot {
    fn read(zip: &mut Reader, sheet: &Origin) -> Result<Self> {
        let wr = links(zip, rels::WORKBOOK)?;
        let link = binding(&wr, rels::WORKBOOK, "worksheet", &sheet.part)?;
        let book = read_zip_text(zip, BOOK)?;
        let doc = Document::parse(&book)?;
        let mut nodes = xml_scope::sheet_nodes(xml_scope::sheet_list(&doc)?)
            .filter(|n| xml_scope::sheet_rid(*n) == Some(&link.id));
        let node = nodes.next().context("原工作表没有登记")?;
        ensure!(
            nodes.next().is_none() && node.unqualified_attr("name") == Some(&sheet.name),
            "原工作表归属不明"
        );
        let index = node
            .unqualified_attr("sheetId")
            .context("缺少原工作表编号")?
            .parse()?;
        ensure!(
            delta::signature(zip, &sheet.part) == Some(sheet.signature),
            "原工作表版本不同"
        );
        // 表内序号引用的全局表必须保持一致。工作簿级的这些部件绝不由旧页覆盖。
        let mut globals = vec![
            STYLES.to_owned(),
            rels::shared_strings(zip, &wr)?.to_string(),
        ];
        for r in wr
            .iter()
            .filter(|r| r.is("sheetMetadata") || r.is("richValueRel") || r.is("theme"))
        {
            globals.push(r.part(rels::WORKBOOK).context("全局关系不明")?);
        }
        let dependencies = globals
            .into_iter()
            .map(|part| {
                let sig = delta::signature(zip, &part);
                (part, sig)
            })
            .collect();
        Ok(Self {
            tag: book[node.range()].to_owned(),
            link,
            index,
            grid: sheet.signature,
            charts: 0,
            pivots: {
                let rp = rels::part_for(&sheet.part);
                if zip.index_for_name(&rp).is_none() {
                    Vec::new()
                } else {
                    links(zip, &rp)?
                        .iter()
                        .filter(|r| native(r, "pivotTable"))
                        .map(|r| r.part(&rp).context("透视表关系无效"))
                        .collect::<Result<_>>()?
                }
            },
            dependencies,
        })
    }
}
impl PivotSlot {
    fn read(
        zip: &mut Reader,
        sheet_part: &str,
        part: &str,
        owner: &PivotOwner,
        rows: Option<&Sheet>,
        charts: &mut charts::Capture,
    ) -> Result<Self> {
        let name = owner.name.as_str();
        let sheet_rels = rels::part_for(sheet_part);
        let table = binding(&links(zip, &sheet_rels)?, &sheet_rels, "pivotTable", part)?;
        let pt = read_zip_text(zip, part)?;
        let doc = Document::parse(&pt)?;
        let def = doc.root_element();
        ensure!(
            def.has_tag_name("pivotTableDefinition")
                && matches!(
                    def.tag_name().namespace(),
                    None | Some("http://schemas.openxmlformats.org/spreadsheetml/2006/main")
                        | Some("http://purl.oclc.org/ooxml/spreadsheetml/main")
                )
                && def.unqualified_attr("name") == Some(name),
            "透视表原件名称不符"
        );
        let cache_id = def
            .unqualified_attr("cacheId")
            .context("缺少透视缓存编号")?
            .parse::<u32>()?;
        let table_rels = rels::part_for(part);
        let related = links(zip, &table_rels)?;
        let mut caches = related.iter().filter(|r| native(r, "pivotCacheDefinition"));
        let def_part = caches
            .next()
            .and_then(|r| r.part(&table_rels))
            .context("透视表缓存缺失")?;
        ensure!(caches.next().is_none(), "透视表缓存不唯一");
        let wr = links(zip, rels::WORKBOOK)?;
        let cache = binding(&wr, rels::WORKBOOK, "pivotCacheDefinition", &def_part)?;
        let book = read_zip_text(zip, BOOK)?;
        let dw = Document::parse(&book)?;
        ensure!(
            cache_registered(&dw, cache_id, &cache.id)?,
            "透视缓存与目录不对应"
        );
        let connection = wr
            .iter()
            .find(|r| native(r, "connections"))
            .map(|r| -> Result<_> {
                let p = r.part(rels::WORKBOOK).context("连接路径无效")?;
                let sig = delta::signature(zip, &p).context("连接部件缺失")?;
                Ok((p, sig))
            })
            .transpose()?;
        Ok(Self {
            sheet_part: sheet_part.into(),
            table,
            cache,
            cache_id,
            controls: controls::Controls::read(
                zip,
                sheet_part,
                &binding(&wr, rels::WORKBOOK, "worksheet", sheet_part)?.id,
                name,
                &owner.controls,
                rows.is_some(),
            )?,
            markers: rows
                .map(|s| charts.take(zip, sheet_part, s, owner))
                .unwrap_or_default(),
            connection,
        })
    }
}

fn cache_registered(doc: &Document<'_>, id: u32, rid: &str) -> Result<bool> {
    let root = doc.root_element();
    let mut found = false;
    if let Some(caches) = xml_scope::child(root, "pivotCaches") {
        for n in caches.children().filter(|n| {
            n.has_tag_name("pivotCache") && n.tag_name().namespace() == root.tag_name().namespace()
        }) {
            let same_number = n
                .unqualified_attr("cacheId")
                .and_then(|v| v.parse::<u32>().ok())
                == Some(id);
            let same_link = xml_scope::sheet_rid(n) == Some(rid);
            if same_number || same_link {
                ensure!(!found && same_number && same_link, "原透视缓存编号已另用");
                found = true;
            }
        }
    }
    Ok(found)
}

impl Archive {
    fn capture(
        zip: &mut Reader,
        start: &str,
        mut owner: Owner,
        lifetime: &Weak<Generation>,
    ) -> Result<Retained> {
        let pin = lifetime.upgrade().context("撤销记录已释放")?;
        let dir = crate::xlsx::private_workbook_dir()?;
        let path = dir.path().join("members.zip");
        let mut out = ZipWriter::new(BufWriter::new(File::create(&path)?));
        let mut members = HashSet::new();
        let mut next = vec![start.to_owned()];
        if let Owner::Pivot(slot) = &owner {
            next.extend(slot.controls.targets().map(str::to_owned));
        }
        let mut total = 0;
        // 只沿内部出边前进。表级外部透视有独立的缓存、会话归属和生命周期。
        // 外部 URL 仅在原关系文件里保留，不打开或刷新。
        let globals = links(zip, rels::WORKBOOK)?
            .into_iter()
            .filter_map(|r| {
                if let Owner::Pivot(slot) = &owner
                    && (r == slot.cache
                        || r.part(rels::WORKBOOK)
                            .is_some_and(|p| slot.controls.targets().any(|t| t == p)))
                {
                    None
                } else {
                    r.part(rels::WORKBOOK)
                }
            })
            .collect::<HashSet<_>>();
        while let Some(part) = next.pop() {
            if !members.insert(part.clone()) {
                continue;
            }
            ensure!(
                part == start
                    || (part != BOOK
                        && part != TYPES
                        && !globals.contains(&part)
                        && !part.ends_with(".rels")),
                "跨工作簿部件无法独立恢复：{part}"
            );
            let rp = rels::part_for(&part);
            if zip.index_for_name(&rp).is_some() {
                let mut ids = HashSet::new();
                for r in links(zip, &rp)? {
                    ensure!(
                        !r.id.is_empty() && ids.insert(r.id.clone()),
                        "重复的关系编号 {rp}"
                    );
                    if r.external {
                        continue;
                    }
                    if native(&r, "pivotTable")
                        && part == start
                        && matches!(&owner, Owner::Sheet(_))
                    {
                        continue;
                    }
                    ensure!(!native(&r, "table"), "不能独立还原结构化表格");
                    if native(&r, "chart") {
                        let Owner::Sheet(slot) = &mut owner else {
                            anyhow::bail!("透视表部件不能直接引用图表")
                        };
                        ensure!(!slot.pivots.is_empty(), "不能单独重新关联图表");
                        slot.charts += 1;
                    }
                    let p = r.part(&rp).context("缺少原件路径")?;
                    if !members.contains(&p) {
                        next.push(p);
                    }
                }
                members.insert(rp);
            }
        }
        let types = read_zip_text(zip, TYPES)?;
        let doc = fixups::types_document(&types)?;
        let mut overrides = Vec::new();
        let mut defaults = Vec::new();
        for n in doc.root_element().children().filter(|n| n.is_element()) {
            let Some(ty) = n.unqualified_attr("ContentType") else {
                continue;
            };
            if n.has_tag_name((fixups::TYPES_NS, "Override"))
                && let Some(part) = n
                    .unqualified_attr("PartName")
                    .and_then(|p| p.strip_prefix('/'))
                && members.contains(part)
            {
                overrides.push((part.to_owned(), ty.to_owned()));
            } else if n.has_tag_name((fixups::TYPES_NS, "Default"))
                && let Some(ext) = n.unqualified_attr("Extension")
            {
                defaults.push((ext.to_owned(), ty.to_owned()));
            }
        }
        // Only record defaults actually used by this closure. Avoid walking
        // the entire type table for each picture in a large drawing.
        let explicit: HashSet<_> = overrides.iter().map(|(p, _)| p.as_str()).collect();
        let used: HashSet<_> = members
            .iter()
            .filter(|p| !explicit.contains(p.as_str()))
            .filter_map(|p| p.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()))
            .collect();
        defaults.retain(|(ext, _)| used.contains(&ext.to_ascii_lowercase()));
        for part in &members {
            let i = zip
                .index_for_name(part)
                .with_context(|| format!("缺少关联部件 {part}"))?;
            let entry = zip.by_index_raw(i)?;
            ensure!(
                entry.size() <= fixups::open_part_cap(part),
                "恢复部件过大：{part}"
            );
            total = crate::capacity::checked_total(
                total,
                usize::try_from(entry.compressed_size())?,
                1,
                fixups::MAX_SHEET_PART_BYTES as usize,
            )
            .context("单份撤销归档过大")?;
            out.raw_copy_file(entry)?;
        }
        out.finish()?.flush()?;
        let digest = fingerprint(&mut File::open(&path)?)?;
        Ok(Retained(pin.archives.keep(Archive {
            dir,
            digest,
            owner,
            overrides,
            defaults,
        })))
    }
}
pub(super) fn capture_sheet(zip: &mut Reader, sheet: &Origin) -> Result<Retained> {
    let slot = SheetSlot::read(zip, sheet)?;
    Archive::capture(zip, &sheet.part, Owner::Sheet(slot), &sheet.generation)
}

pub(super) fn active_pivots(wb: &Workbook) -> HashMap<String, PivotOwner> {
    let mut active = wb
        .external_pivots
        .iter()
        .map(|p| {
            (
                p.part.clone(),
                PivotOwner {
                    sheet: p.sheet_id,
                    name: p.name.clone(),
                    generation: Arc::downgrade(&p.generation),
                    archive: None,
                    retired: false,
                    controls: p.controls.iter().map(|c| c.name.clone()).collect(),
                    charts: Vec::new(),
                },
            )
        })
        .collect();
    charts::remember(wb, &mut active);
    active
}

pub(super) fn saved_pivots<R: Read + Seek>(
    wb: &Workbook,
    zip: &ZipArchive<R>,
    old: &mut Option<Option<RetainedZip>>,
) -> HashMap<String, PivotOwner> {
    let mut next = active_pivots(wb);
    let mut charts = charts::Capture::default();
    let prior = &wb.package_revision.sheet_origins;
    for (part, p) in &prior.pivots {
        if next.contains_key(part)
            || zip.index_for_name(part).is_some()
            || p.generation.strong_count() == 0
        {
            continue;
        }
        let mut stored = p.clone();
        if stored.archive.is_none()
            && let Some(sheet) = prior.active.get(&p.sheet)
            && let Some(original) = old.get_or_insert_with(|| super::verified_previous(wb))
            && let Ok(slot) = PivotSlot::read(
                &mut original.zip,
                &sheet.part,
                part,
                p,
                if zip.index_for_name(&sheet.part).is_some() {
                    wb.sheets.iter().find(|s| s.identity() == p.sheet)
                } else {
                    None
                },
                &mut charts,
            )
        {
            stored.archive =
                Archive::capture(&mut original.zip, part, Owner::Pivot(slot), &p.generation).ok();
        }
        stored.charts = Vec::new();
        stored.retired = true;
        next.insert(part.clone(), stored);
    }
    next
}

/// 恢复时以当前包为基准。保留存活表、其编辑和所有已有部件，旧清单只取对应条目。
struct Plan {
    book: String,
    links: String,
    types: String,
    patches: HashMap<String, String>,
    footers: HashMap<String, (String, String)>,
    members: HashMap<String, usize>,
    inputs: Vec<Reader>,
    overrides: Vec<(String, String)>,
}

fn add_link(xml: &mut String, rel: &rels::Rel) -> Result<()> {
    let current = rels::parse(xml)?;
    if let Some(r) = current.iter().find(|r| r.id == rel.id) {
        ensure!(
            r == rel && current.iter().filter(|e| e.id == rel.id).count() == 1,
            "原关系编号已另用：{}",
            rel.id
        );
    } else {
        *xml = rels::append(xml, std::slice::from_ref(rel))?;
    }
    Ok(())
}
fn check_identical(a: &mut Reader, b: &mut Reader, part: &str) -> Result<()> {
    ensure!(
        delta::signature(a, part) == delta::signature(b, part)
            && fingerprint(&mut a.by_name(part)?)? == fingerprint(&mut b.by_name(part)?)?,
        "原部件路径已被其他内容占用：{part}"
    );
    Ok(())
}

impl Plan {
    fn new(zip: &mut Reader) -> Result<Self> {
        Ok(Self {
            book: read_zip_text(zip, BOOK)?,
            links: read_zip_text(zip, rels::WORKBOOK)?,
            types: read_zip_text(zip, TYPES)?,
            patches: HashMap::new(),
            footers: HashMap::new(),
            members: HashMap::new(),
            inputs: Vec::new(),
            overrides: Vec::new(),
        })
    }

    fn include(&mut self, zip: &mut Reader, a: &Archive) -> Result<()> {
        let mut arc = verified_zip(&a.path(), a.digest)?;
        for index in 0..arc.len() {
            let part = arc
                .name_for_index(index)
                .context("撤销部件名称不可读")??
                .into_owned();
            if zip.index_for_name(&part).is_some() {
                check_identical(zip, &mut arc, &part)?;
            } else if let Some(i) = self.members.get(&part) {
                check_identical(&mut self.inputs[*i], &mut arc, &part)?;
            } else {
                self.members.insert(part, self.inputs.len());
            }
        }
        self.inputs.push(arc);
        self.overrides.extend(a.overrides.iter().cloned());
        if !a.defaults.is_empty() {
            let types = fixups::types_document(&self.types)?;
            for (ext, ty) in &a.defaults {
                ensure!(
                    types.root_element().children().any(|n| n
                        .has_tag_name((fixups::TYPES_NS, "Default"))
                        && n.unqualified_attr("Extension")
                            .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                        && n.unqualified_attr("ContentType") == Some(ty)),
                    "默认部件类型已改变：{ext}"
                );
            }
        }
        Ok(())
    }

    fn attach_sheet(
        &mut self,
        zip: &mut Reader,
        sheet: &Sheet,
        src: &SourceCells,
        a: &Archive,
    ) -> Result<()> {
        let Owner::Sheet(slot) = &a.owner else {
            anyhow::bail!("工作表来源不符")
        };
        let part = sheet.source_part.as_deref().context("未找到工作表的原件")?;
        ensure!(
            zip.index_for_name(part).is_none()
                && slot.link.part(rels::WORKBOOK).as_deref() == Some(part)
                && src.trusted_signatures().0 == slot.grid,
            "原工作表已被另用或版本不符"
        );
        ensure!(
            src.sst_part == rels::shared_strings(zip, &rels::parse(&self.links)?)?,
            "共享字符串关系已改变"
        );
        for (name, sig) in &slot.dependencies {
            ensure!(
                delta::signature(zip, name) == *sig,
                "全局部件已变化，不能套用旧引用：{name}"
            );
        }
        let doc = Document::parse(&self.book)?;
        let list = xml_scope::sheet_list(&doc)?;
        ensure!(
            !xml_scope::sheet_nodes(list).any(|node| node
                .unqualified_attr("sheetId")
                .and_then(|v| v.parse::<u32>().ok())
                == Some(slot.index)
                || xml_scope::sheet_rid(node) == Some(&slot.link.id)),
            "原工作表编号被占用"
        );
        let end = list.range().start + self.book[list.range()].rfind("</").context("目录未闭合")?;
        self.book.insert_str(end, &slot.tag);
        add_link(&mut self.links, &slot.link)?;
        let targets = crate::patch::sheet_targets_xml(Some(&self.book), Some(&self.links));
        ensure!(
            targets.values().filter(|v| v.as_str() == part).count() == 1,
            "不能核对恢复工作表的关系"
        );
        self.include(zip, a)
    }

    fn attach_pivot<'a>(
        &mut self,
        zip: &mut Reader,
        sheet: &Sheet,
        table: &str,
        a: &'a Archive,
    ) -> Result<&'a [charts::Markers]> {
        let part = sheet
            .source_part
            .as_deref()
            .context("原外部透视表工作表缺失")?;
        let Owner::Pivot(slot) = &a.owner else {
            anyhow::bail!("透视表来源不符")
        };
        ensure!(
            slot.sheet_part == part && zip.index_for_name(table).is_none(),
            "工作表或透视表归属已变化"
        );
        if let Some((name, sig)) = &slot.connection {
            ensure!(
                delta::signature(zip, name) == Some(*sig),
                "透视表的原连接描述已变化"
            );
        }
        let rels_part = rels::part_for(part);
        if !self.members.contains_key(&rels_part) {
            if !self.patches.contains_key(&rels_part) {
                let links = if zip.index_for_name(&rels_part).is_some() {
                    read_zip_text(zip, &rels_part)?
                } else {
                    rels::document(&[])
                };
                self.patches.insert(rels_part.clone(), links);
            }
            add_link(self.patches.get_mut(&rels_part).unwrap(), &slot.table)?;
        }
        slot.controls.attach(self, zip, part)?;
        add_link(&mut self.links, &slot.cache)?;
        if !cache_registered(&Document::parse(&self.book)?, slot.cache_id, &slot.cache.id)? {
            self.book = String::from_utf8(crate::pivot_xml::add_cache_registration(
                self.book.as_bytes(),
                slot.cache_id,
                &slot.cache.id,
            )?)?;
        }
        self.include(zip, a)?;
        Ok(&slot.markers)
    }

    fn finish(mut self, mut zip: Reader) -> Result<RestoredBase> {
        let dir = crate::xlsx::private_workbook_dir()?;
        let path = dir.path().join("restored.xlsx");
        let mut out = ZipWriter::new(BufWriter::new(File::create(&path)?));
        let types = fixups::append_content_types(
            &self.types,
            None,
            self.overrides.iter().map(|(p, t)| (p.as_str(), t.as_str())),
        )?
        .unwrap_or(self.types);
        self.patches.insert(BOOK.into(), self.book);
        self.patches.insert(rels::WORKBOOK.into(), self.links);
        self.patches.insert(TYPES.into(), types);
        for i in 0..zip.len() {
            let name = zip.name_for_index(i).context("缺少部件名称")??;
            if let Some((prior, restored)) = self.footers.remove(name.as_ref()) {
                out.start_file(
                    name.as_ref(),
                    crate::patch::zip_options_for_part(&name, Some(2)),
                )?;
                let mut input = zip.by_index(i)?;
                let n = input
                    .size()
                    .checked_sub(prior.len() as u64)
                    .context("工作表尾不完整")?;
                ensure!(
                    std::io::copy(&mut (&mut input).take(n), &mut out)? == n,
                    "工作表部件不完整"
                );
                let mut tail = String::new();
                input.read_to_string(&mut tail)?;
                ensure!(tail == prior, "工作表尾与原控件登记不符");
                out.write_all(restored.as_bytes())?;
            } else if !self.patches.contains_key(name.as_ref()) {
                out.raw_copy_file(zip.by_index_raw(i)?)?;
            }
        }
        ensure!(self.footers.is_empty(), "控件工作表缺失");
        for (part, text) in self.patches {
            out.start_file(&part, crate::patch::zip_options_for_part(&part, Some(2)))?;
            out.write_all(text.as_bytes())?;
        }
        for (part, i) in self.members {
            let src = &mut self.inputs[i];
            let idx = src.index_for_name(&part).context("缺失撤销部件")?;
            out.raw_copy_file(src.by_index_raw(idx)?)?;
        }
        out.finish()?.flush()?;
        Ok(RestoredBase { path, _dir: dir })
    }
}
pub(in crate::xlsx) struct RestoredBase {
    pub(in crate::xlsx) path: PathBuf,
    _dir: crate::xlsx::PrivateWorkbookDir,
}

impl SheetOrigins {
    pub(in crate::xlsx) fn recover(
        &self,
        base: &Path,
        wb: &Workbook,
    ) -> Result<Option<RestoredBase>> {
        if self.retired.is_empty() && wb.external_pivots.is_empty() {
            return Ok(None);
        }
        let mut sheets = Vec::new();
        for s in &wb.sheets {
            let Some((old, reason)) = self.retirement(s) else {
                continue;
            };
            let Some(backup) = &old.archive else {
                self.require_rebuildable(s)?;
                continue;
            };
            // 原样恢复能处理未建模的附加属性；若同时要求修改不明对象，
            // 仍需 M0 的可重建证明，不能用归档绕过批注和绘图冲突检查。
            if reason.is_some()
                && (s.notes_dirty
                    || s.threads_dirty
                    || s.pictures_dirty
                    || s.textboxes_dirty
                    || s.charts_dirty
                    || s.foreign_anchors_dirty)
            {
                self.require_rebuildable(s)?;
            }
            let archive = backup.open()?;
            let Owner::Sheet(slot) = &archive.owner else {
                anyhow::bail!("工作表原件归属错误")
            };
            // Only external pivots have their own retained cache and generation.
            // Never re-link a chart to a partially restored or renamed report.
            let report = |part: &str| {
                wb.external_pivots
                    .iter()
                    .find(|p| p.sheet_id == s.identity() && p.part == part)
            };
            ensure!(
                slot.pivots.iter().all(|part| report(part).is_some())
                    && s.charts.len() == slot.charts
                    && s.charts.iter().all(|chart| old.name == s.name()
                        && slot
                            .pivots
                            .iter()
                            .filter_map(|part| report(part))
                            .any(|p| chart
                                .pivot_source
                                .ends_with(&format!("]{}!{}", old.name, p.name)))),
                "无法保存恢复的工作表「{}」：图表或透视表来源不完整，修改仍保留",
                s.name()
            );
            sheets.push((s, archive));
        }
        let mut pivots = Vec::new();
        for p in &wb.external_pivots {
            if let Some(owner) = self.pivots.get(&p.part)
                && owner.retired
            {
                let stored = owner.archive.as_ref().context(
                    "无法保存恢复的外部透视表：缺少可核实的原始部件。文件未覆盖，修改仍保留。",
                )?;
                ensure!(
                    p.sheet_id == owner.sheet
                        && p.name == owner.name
                        && owner.generation.ptr_eq(&Arc::downgrade(&p.generation)),
                    "外部透视表「{}」与删除记录不一致，原文件未覆盖",
                    p.name
                );
                let sheet = wb
                    .sheets
                    .iter()
                    .find(|s| s.identity() == owner.sheet)
                    .context("原外部透视表工作表缺失")?;
                pivots.push((sheet, &p.part, stored.open()?));
            }
        }
        if sheets.is_empty() && pivots.is_empty() {
            return Ok(None);
        }
        let mut zip = ZipArchive::new(BufReader::new(
            File::open(base).context("当前基准包不可用，不能还原原件")?,
        ))?;
        let mut plan = Plan::new(&mut zip)?;
        for (s, a) in &sheets {
            plan.attach_sheet(
                &mut zip,
                s,
                s.source_cells.as_ref().context("工作表来源不明")?,
                a,
            )
            .with_context(|| {
                format!(
                    "无法保存恢复的工作表「{}」，未覆盖文件，修改已保留",
                    s.name()
                )
            })?;
        }
        let mut drawings = HashMap::new();
        for (sheet, table, a) in &pivots {
            let markers = plan
                .attach_pivot(&mut zip, sheet, table, a)
                .context("不能完整还原外部透视表，文件未覆盖")?;
            if !markers.is_empty() {
                drawings
                    .entry(sheet.identity())
                    .or_insert_with(|| (*sheet, Vec::new()))
                    .1
                    .extend(markers);
            }
        }
        for (_, (sheet, markers)) in drawings {
            charts::restore(&mut plan, &mut zip, sheet, markers)
                .context("不能完整还原透视图位置，文件未覆盖")?;
        }
        plan.finish(zip).map(Some)
    }
}
