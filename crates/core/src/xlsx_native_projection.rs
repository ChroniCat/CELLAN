//! 只在明确要求跨簿复制的入口解析本地图片。原始 vm 是包内位置；
//! 临时引用随工作表和历史移动，只有在保存目标包时才决定真实 XML 编号。
use super::*;
use crate::{CellRef, Sheet, Value, Workbook, fixups, package_rels as opc, pic::MediaDigest};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const ALBUM_NS: &str = "http://schemas.microsoft.com/office/spreadsheetml/2022/richvaluerel";
const ALBUM_KIND: &str = "http://schemas.microsoft.com/office/2022/10/relationships/richValueRel";
const ALBUM_TYPE: &str = "application/vnd.ms-excel.richvaluerel+xml";
const ALBUM_PATH: &str = "xl/richData/richValueRel.xml";
const IMAGE_KIND: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const NATIVE: &str = "_localImage";
const IMAGE_KEY: &str = "_rvRel:LocalImageIdentifier";
const RICH_KIND: &str = "XLRICHVALUE";

// 元数据部件本身有 64 MiB 上限，每个 <bk> 至少占 1 字节。
// 此区间内标识只在进程中有效，不写入 XML，不发送至房间。
const FIRST_HANDLE: u32 = 1 << 31;
const _: () = assert!(fixups::MAX_META_PART_BYTES < FIRST_HANDLE as u64);
pub(crate) fn transient(id: u32) -> bool {
    id >= FIRST_HANDLE
}

fn next_handle() -> Result<u32> {
    static NEXT: AtomicU32 = AtomicU32::new(u32::MAX);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |i| {
        (i >= FIRST_HANDLE).then(|| i - 1)
    })
    .map_err(|_| anyhow::anyhow!("本次会话已无可用图片编号，请保存后重新打开"))
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Fields {
    origin: u32,
    text: Option<Arc<str>>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct NativeImage {
    fields: Fields,
    digest: MediaDigest,
    bytes: Arc<Vec<u8>>,
    ext: &'static str,
    mime: &'static str,
}
impl std::fmt::Debug for NativeImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeImage")
            .field("bytes", &self.digest.byte_len)
            .finish()
    }
}
impl Hash for NativeImage {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.fields.hash(h);
        self.digest.hash(h);
    }
}

fn one<T>(mut iter: impl Iterator<Item = T>) -> Option<T> {
    let first = iter.next()?;
    iter.next().is_none().then_some(first)
}

fn owner(links: &[opc::Rel], kind: &str) -> Result<Option<String>> {
    let mut matches = links.iter().filter(|l| l.kind == kind);
    let Some(link) = matches.next() else {
        return Ok(None);
    };
    ensure!(
        matches.next().is_none()
            && !link.id.is_empty()
            && links.iter().filter(|l| l.id == link.id).count() == 1,
        "富值关系不唯一"
    );
    Ok(Some(link.part(RELS).context("富值关系未指向本文件")?))
}

// 仅支持已能完整表达的原生类型，允许键顺序不同。不把未知键当作默认值。
fn layout(s: Node<'_, '_>) -> Option<Vec<&'static str>> {
    if s.unqualified_attr("t")? != NATIVE {
        return None;
    }
    let mut result = Vec::new();
    for k in s.children().filter(Node::is_element) {
        if !k.has_tag_name((RICH, "k")) {
            return None;
        }
        let field = match (k.unqualified_attr("n")?, k.unqualified_attr("t")?) {
            (IMAGE_KEY, "i") => IMAGE_KEY,
            ("CalcOrigin", "i") => "CalcOrigin",
            ("Text", "s") => "Text",
            _ => return None,
        };
        if result.contains(&field) {
            return None;
        }
        result.push(field);
    }
    (result.contains(&IMAGE_KEY) && result.contains(&"CalcOrigin")).then_some(result)
}

fn image_record(rv: Node<'_, '_>, keys: &[&str]) -> Option<(usize, Fields)> {
    let mut values = rv.children().filter(Node::is_element);
    let mut image = None;
    let mut origin = None;
    let mut text = None;
    for key in keys {
        let value = values.next()?;
        if !value.has_tag_name((RICH, "v")) || value.children().any(|n| n.is_element()) {
            return None;
        }
        let s = value
            .children()
            .filter(Node::is_text)
            .filter_map(|n| n.text())
            .collect::<String>();
        match *key {
            IMAGE_KEY => image = Some(s.trim().parse().ok()?),
            "CalcOrigin" => origin = Some(s.trim().parse().ok()?),
            "Text" => text = Some(Arc::<str>::from(s)),
            _ => return None,
        }
    }
    if values.next().is_some() {
        return None;
    }
    Some((
        image?,
        Fields {
            origin: origin?,
            text,
        },
    ))
}

struct Item {
    part: Arc<str>,
    fields: Fields,
}

#[derive(Default)]
struct Catalog {
    items: HashMap<u32, Item>,
    links: usize,
    future: usize,
    records: usize,
    values: usize,
    schemas: Vec<Option<Vec<&'static str>>>,
    // Appending one new image grows three zero-based tables in lockstep.
    // Keep the gap to the first already-claimed missing slot of any of them.
    free_records: usize,
    first_missing_schema: usize,
    unbound_ids: HashSet<String>,
}

fn slots_before(index: usize, len: usize) -> usize {
    index.checked_sub(len).unwrap_or(usize::MAX)
}

fn table<'a>(root: Node<'a, 'a>, tag: &'static str, group: bool) -> Result<Option<Node<'a, 'a>>> {
    let mut matches = children(root, MAIN, tag)
        .filter(|n| !group || n.unqualified_attr("name") == Some(RICH_KIND));
    let first = matches.next();
    ensure!(matches.next().is_none(), "富值表 {tag} 的来源不唯一");
    Ok(first)
}

// 一次解析列中的所有指针，保留原序号。未识别的条目不会挤掉后续合法映射。
fn catalog(
    meta: &str,
    values: &str,
    structures: &str,
    album: &str,
    links: &[opc::Rel],
    rel_part: &str,
) -> Result<Catalog> {
    let m = Document::parse(meta)?;
    let v = Document::parse(values)?;
    let s = Document::parse(structures)?;
    let a = Document::parse(album)?;
    let root = m.root_element();
    ensure!(
        root.has_tag_name((MAIN, "metadata"))
            && v.root_element().has_tag_name((RICH, "rvData"))
            && s.root_element().has_tag_name((RICH, "rvStructures"))
            && a.root_element().has_tag_name((ALBUM_NS, "richValueRels")),
        "格内图片表的类型不匹配"
    );
    let mut targets = HashMap::new();
    for link in links {
        ensure!(
            !link.id.is_empty() && targets.insert(link.id.as_str(), link).is_none(),
            "格内图片关系编号重复或缺失"
        );
    }
    let mut unbound_ids = HashSet::new();
    let parts: Vec<_> = children(a.root_element(), ALBUM_NS, "rel")
        .map(|node| {
            let id = node
                .attributes()
                .find(|n| n.name() == "id" && n.namespace() == Some(REL_NS))?
                .value();
            let Some(link) = targets.get(id) else {
                unbound_ids.insert(id.to_owned());
                return None;
            };
            if link.kind != IMAGE_KIND || link.target.contains('#') {
                return None;
            }
            let path = link.part(rel_part)?;
            crate::pic::valid_media_part(&path).then(|| Arc::<str>::from(path))
        })
        .collect();
    let schemas: Vec<_> = children(s.root_element(), RICH, "s").map(layout).collect();
    let mut free_records = usize::MAX;
    let mut first_missing_schema = usize::MAX;
    let entries: Vec<_> = children(v.root_element(), RICH, "rv")
        .map(|item| {
            let schema = integer(item, "s")?;
            let Some(keys) = schemas.get(schema) else {
                first_missing_schema = first_missing_schema.min(schema);
                return None;
            };
            let image = image_record(item, keys.as_ref()?)?;
            free_records = free_records.min(slots_before(image.0, parts.len()));
            Some(image)
        })
        .collect();
    let futures: Vec<_> = table(root, "futureMetadata", true)?
        .into_iter()
        .flat_map(|node| children(node, MAIN, "bk"))
        .map(|bk| {
            let list = one(children(bk, MAIN, "extLst"))?;
            let extension = one(children(list, MAIN, "ext"))?;
            if !extension.unqualified_attr("uri")?.eq_ignore_ascii_case(EXT) {
                return None;
            }
            let i = integer(one(children(extension, RICH, "rvb"))?, "i")?;
            free_records = free_records.min(slots_before(i, entries.len()));
            Some(i)
        })
        .collect();
    let blocks = table(root, "valueMetadata", false)?;
    let mut out = Catalog {
        free_records,
        first_missing_schema,
        unbound_ids,
        schemas,
        links: parts.len(),
        future: futures.len(),
        records: entries.len(),
        values: blocks.map_or(0, |n| children(n, MAIN, "bk").count()),
        items: Default::default(),
    };
    let Some(types) = table(root, "metadataTypes", false)? else {
        return Ok(out);
    };
    let mut rich = children(types, MAIN, "metadataType")
        .enumerate()
        .filter(|(_, n)| n.unqualified_attr("name") == Some(RICH_KIND));
    let Some((t, ty)) = rich.next() else {
        return Ok(out);
    };
    ensure!(
        rich.next().is_none()
            && matches!(ty.unqualified_attr("cellMeta"), None | Some("false" | "0")),
        "XLRICHVALUE 类型不唯一或属于单元格元数据"
    );
    let Some(blocks) = blocks else {
        return Ok(out);
    };
    for (vm, bk) in children(blocks, MAIN, "bk").enumerate() {
        // A block may also have metadata our image reader does not project.
        for rc in children(bk, MAIN, "rc") {
            if integer(rc, "t") == Some(t + 1)
                && let Some(v) = integer(rc, "v")
            {
                out.free_records = out.free_records.min(slots_before(v, futures.len()));
            }
        }
        let record = || {
            let rc = one(bk.children().filter(Node::is_element))?;
            if !rc.has_tag_name((MAIN, "rc")) || integer(rc, "t")? != t + 1 {
                return None;
            }
            let link = (*futures.get(integer(rc, "v")?)?)?;
            let (id, fields) = entries.get(link)?.as_ref()?;
            Some(Item {
                part: parts.get(*id)?.clone()?,
                fields: fields.clone(),
            })
        };
        if let Some(info) = record() {
            out.items.insert(u32::try_from(vm + 1)?, info);
        }
    }
    Ok(out)
}

type SourceZip = zip::ZipArchive<std::io::BufReader<std::fs::File>>;
struct Source {
    zip: SourceZip,
    catalog: Catalog,
    media: HashMap<Arc<str>, NativeImage>,
    content: HashMap<String, String>,
}

impl Source {
    fn open(wb: &Workbook) -> Result<Self> {
        let mut zip = super::super::restored_sheet::verified_native_zip(wb)
            .context("格内图片来源已变化或无法验证，请重新打开源文件")?;
        let owners = opc::parse(&part(&mut zip, RELS)?)?;
        let mut read = |kind| {
            let name = owner(&owners, kind)?.context("缺少格内图片对应的富值关系")?;
            part(&mut zip, &name)
        };
        let meta = read(META_REL)?;
        let values = read(VALUE_REL)?;
        let structures = read(STRUCT_REL)?;
        let name = owner(&owners, ALBUM_KIND)?.context("缺少格内图片关系表")?;
        let rel_part = opc::part_for(&name);
        let album = part(&mut zip, &name)?;
        let links = opc::parse(&part(&mut zip, &rel_part)?)?;
        let catalog = catalog(&meta, &values, &structures, &album, &links, &rel_part)?;
        let types = part(&mut zip, TYPES)?;
        let doc = fixups::types_document(&types)?;
        let mut content = HashMap::new();
        for n in doc.root_element().children() {
            let key = if n.has_tag_name((CONTENT, "Override")) {
                n.unqualified_attr("PartName")
            } else if n.has_tag_name((CONTENT, "Default")) {
                n.unqualified_attr("Extension")
            } else {
                continue;
            };
            if let Some((k, ty)) = key.zip(n.unqualified_attr("ContentType")) {
                ensure!(
                    content
                        .insert(k.to_ascii_lowercase(), ty.to_owned())
                        .is_none(),
                    "源图片包内存在重复的内容类型"
                );
            }
        }
        Ok(Self {
            zip,
            catalog,
            content,
            media: HashMap::new(),
        })
    }

    fn load(&mut self, id: u32) -> Result<NativeImage> {
        let item = self
            .catalog
            .items
            .get(&id)
            .context("无法完整识别所选格的富值或格内图片关系")?;
        let path = &item.part;
        if let Some(old) = self.media.get(path) {
            return Ok(NativeImage {
                fields: item.fields.clone(),
                ..old.clone()
            });
        }
        let bytes = Arc::new(fixups::read_zip_entry_limited(
            &mut self.zip.by_name(path.as_ref())?,
            crate::sync::MAX_MEDIA_ASSET_BYTES,
        )?);
        let (ext, mime) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            ("png", "image/png")
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            ("jpeg", "image/jpeg")
        } else {
            anyhow::bail!("暂不支持该格内图片格式，请使用 PNG 或 JPEG")
        };
        let key = path.to_ascii_lowercase();
        let declared = self.content.get(&format!("/{key}")).or_else(|| {
            key.rsplit_once('.')
                .and_then(|(_, ext)| self.content.get(ext))
        });
        ensure!(
            declared.is_some_and(|s| s == mime),
            "图片内容不符合声明的类型"
        );
        let photo = NativeImage {
            fields: item.fields.clone(),
            digest: MediaDigest::of_arc(&bytes),
            bytes,
            ext,
            mime,
        };
        self.media.insert(path.clone(), photo.clone());
        Ok(photo)
    }
}

// 一个后台任务只保留当前源的一个句柄。跨文件按完整图片值登记，
// 相同占位符或相同源编号不构成相等；摘要只用于分桶。
#[derive(Default)]
pub(crate) struct NativeProjection<'b> {
    current: Option<(&'b Workbook, Source)>,
    cache: HashMap<u32, u32>,
    unique: HashMap<NativeImage, u32>,
    assets: HashMap<u32, NativeImage>,
}

impl<'b> NativeProjection<'b> {
    pub(crate) fn at(
        &mut self,
        book: &'b Workbook,
        sh: &Sheet,
        r: u32,
        c: u32,
    ) -> Result<Option<u32>> {
        self.lookup(book, sh, sh, r, c)
    }

    fn lookup(
        &mut self,
        book: &'b Workbook,
        owner: &Sheet,
        sh: &Sheet,
        r: u32,
        c: u32,
    ) -> Result<Option<u32>> {
        if sh.rich_vm.is_empty() {
            return Ok(None);
        }
        let Some(&raw) = sh.rich_vm.get(&CellRef::new(r, c)) else {
            return Ok(None);
        };
        match sh.value(r, c) {
            Value::Error(e) if modern(e) => return Ok(None),
            Value::Error(ErrKind::Value) if sh.formula_of(r, c).is_none() => {}
            _ => anyhow::bail!("所选格的富值来源无法完整迁移，请调整选区"),
        }
        let image = if raw >= FIRST_HANDLE {
            sh.native_images
                .get(&raw)
                .context("格内图片未随工作表移交")?
                .clone()
        } else {
            ensure!(
                book.committed_sheet_binding(owner.identity())
                    .is_some_and(|(_, part)| owner
                        .source_part
                        .as_deref()
                        .is_none_or(|p| p == part)),
                "格内图片原工作表身份无法确认，请先保存并重新打开源工作簿"
            );
            if self
                .current
                .as_ref()
                .is_none_or(|(old, _)| !std::ptr::eq(*old, book))
            {
                self.current = None;
                self.cache.clear();
                self.current = Some((book, Source::open(book)?));
            }
            if let Some(&slot) = self.cache.get(&raw) {
                return Ok(Some(slot));
            }
            self.current.as_mut().unwrap().1.load(raw)?
        };
        let id = if let Some(&slot) = self.unique.get(&image) {
            slot
        } else {
            let slot = next_handle()?;
            self.unique.insert(image.clone(), slot);
            self.assets.insert(slot, image);
            slot
        };
        if raw < FIRST_HANDLE {
            self.cache.insert(raw, id);
        }
        Ok(Some(id))
    }

    pub(crate) fn put(&self, out: &mut Sheet, at: CellRef, slot: u32) {
        out.native_images
            .entry(slot)
            .or_insert_with(|| self.assets[&slot].clone());
        out.rich_vm.insert(at, slot);
    }

    // 每人独立文件的输出表自己持有图片。只复用源目录和文件句柄，
    // 不把之前人员的图片一直保留到本轮全部文件写出。
    pub(crate) fn detach_file(
        &mut self,
        book: &'b Workbook,
        src: &Sheet,
        out: &mut Sheet,
    ) -> Result<()> {
        let result = self.detach(book, src, out);
        self.cache.clear();
        self.unique.clear();
        self.assets.clear();
        if let Some((_, source)) = &mut self.current {
            source.media.clear();
        }
        result
    }

    // 拆分页、工资条生成器先沿同簿映射写出临时表。只核实入选的引用。
    pub(crate) fn detach(
        &mut self,
        book: &'b Workbook,
        src: &Sheet,
        out: &mut Sheet,
    ) -> Result<()> {
        if out.rich_vm.is_empty() {
            return Ok(());
        }
        ensure!(
            book.sheets
                .iter()
                .any(|s| s.identity == src.identity && s.rich_vm == src.rich_vm),
            "图片原表在准备期间发生变化"
        );
        let mut mapped = Vec::with_capacity(out.rich_vm.len());
        for at in out.rich_vm.keys().copied() {
            if let Some(slot) = self.lookup(book, src, out, at.row, at.col)? {
                mapped.push((at, slot));
            }
        }
        out.rich_vm = Default::default();
        out.native_images = Default::default();
        for (at, slot) in mapped {
            self.put(out, at, slot);
        }
        Ok(())
    }
}

impl Sheet {
    /// 同源临时投影。异簿发布前必须在后台解析引用并分配目标身份。
    pub(crate) fn copy_native_slot(&mut self, from: &Sheet, id: u32, at: CellRef) {
        if matches!(self.value(at.row, at.col), Value::Error(e) if modern(e)) {
            return;
        }
        self.rich_vm.insert(at, id);
        if let Some(photo) = from.native_images.get(&id) {
            self.native_images
                .entry(id)
                .or_insert_with(|| photo.clone());
        }
    }
}

impl Workbook {
    /// 仅导出快照显式保留同一原包的只读来源，普通计算、协作快照不扩大能力。
    /// 没有相同来源时仍可做纯值导出，但不能用当前磁盘文件猜测图片。
    pub fn calc_snapshot_for_export(&self, live: &Self) -> Self {
        let mut out = crate::sync::calc_snapshot_workbook(self);
        if out.sheets.iter().any(|s| !s.rich_vm.is_empty())
            && live.path == out.path
            && live.sheets.len() == out.sheets.len()
            && live
                .sheets
                .iter()
                .zip(&out.sheets)
                .all(|(s, t)| s.identity == t.identity && s.rich_vm == t.rich_vm)
        {
            out.package_revision = live.package_revision.clone();
        }
        out
    }

    /// 映射已选择、可完整复制的原生格内图片。只传入尚未发布的独立结果表。
    pub fn project_native_images(
        &self,
        index: usize,
        out: &mut Sheet,
        mut select: impl FnMut(CellRef) -> Option<CellRef>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<usize> {
        let src = self.sheets.get(index).context("找不到图片源工作表")?;
        let mut pool = NativeProjection::default();
        ensure!(out.rich_vm.is_empty(), "输出表已有富值，不能直接套用");
        for pos in src.rich_vm.keys().copied() {
            if cancelled() {
                anyhow::bail!("导出已取消");
            }
            let Some(dst) = select(pos) else { continue };
            let Some(id) = pool.at(self, src, pos.row, pos.col)? else {
                continue;
            };
            ensure!(
                out.value(dst.row, dst.col) == Value::Error(ErrKind::Value)
                    && out.formula_of(dst.row, dst.col).is_none()
                    && !out.rich_vm.contains_key(&dst),
                "导出选区中的图片位置不一致"
            );
            pool.put(out, dst, id);
        }
        Ok(out.rich_vm.len())
    }
}

pub(super) fn validate_incoming(wb: &Workbook, old_meta: &str) -> Result<()> {
    let doc = Document::parse(old_meta)?;
    let blocks = table(doc.root_element(), "valueMetadata", false)?;
    let slots = blocks.map_or(0, |n| children(n, MAIN, "bk").count());
    // If the XLRICHVALUE type is added here its number is one-based.
    let kinds = table(doc.root_element(), "metadataTypes", false)?
        .into_iter()
        .flat_map(|n| children(n, MAIN, "metadataType"));
    if !kinds.clone().any(|k| k.unqualified_attr("name") == Some(RICH_KIND)) {
        let next = kinds.count() + 1;
        ensure!(
            !blocks.into_iter()
                .flat_map(|n| children(n, MAIN, "bk"))
                .flat_map(|bk| children(bk, MAIN, "rc"))
                .any(|rc| integer(rc, "t") == Some(next)),
            "已有富值引用缺少对应类型，不能追加格内图片"
        );
    }
    // 不允许新加的图片记录，给其它工作表中原本悬空的裸 vm 补成另一个含义。
    for s in &wb.sheets {
        for (&k, &id) in s.rich_vm.iter() {
            if id < FIRST_HANDLE && (id == 0 || id as usize > slots) {
                ensure!(
                    matches!(s.value(k.row,k.col), Value::Error(e) if modern(e)),
                    "原有富值引用缺少对应的目标记录，不能追加格内图片"
                );
            }
        }
    }
    Ok(())
}

pub(super) fn pending(wb: &Workbook) -> Result<BTreeMap<u32, NativeImage>> {
    let mut pending = BTreeMap::new();
    if !wb.sheets.iter().any(|sh| !sh.native_images.is_empty()) {
        return Ok(pending);
    }
    for sheet in &wb.sheets {
        if sheet.rich_vm.is_empty() {
            continue;
        }
        for (&at, &id) in sheet.rich_vm.iter() {
            if id < FIRST_HANDLE {
                continue;
            }
            let image = sheet
                .native_images
                .get(&id)
                .context("格内图片原件与引用不匹配")?;
            ensure!(
                sheet.value(at.row, at.col) == Value::Error(ErrKind::Value)
                    && sheet.formula_of(at.row, at.col).is_none(),
                "格内图片位置已变化，未保存"
            );
            if let Some(old) = pending.insert(id, image.clone()) {
                ensure!(&old == image, "格内图片编号有冲突");
            }
        }
    }
    Ok(pending)
}

fn structure(t: &mut Tables, data: &mut Catalog, text: bool) -> Result<usize> {
    let mut keys = vec![IMAGE_KEY, "CalcOrigin"];
    if text {
        keys.push("Text");
    }
    if let Some(i) = data.schemas.iter().position(|n| n.as_ref() == Some(&keys)) {
        return Ok(i);
    }
    let extra = if text { r#"<k n="Text" t="s"/>"# } else { "" };
    let index = append_record(
        &mut t.structures,
        RICH,
        "rvStructures",
        None,
        "s",
        format!(
            r#"<s xmlns="{RICH}" t="_localImage"><k n="{IMAGE_KEY}" t="i"/><k n="CalcOrigin" t="i"/>{extra}</s>"#
        ),
    )?;
    data.schemas.push(Some(keys));
    Ok(index)
}

fn media_path(image: &NativeImage) -> String {
    use sha2::{Digest, Sha256};
    let mut key = Sha256::new();
    key.update(image.digest.sha256);
    key.update(image.fields.origin.to_le_bytes());
    if let Some(text) = &image.fields.text {
        key.update([1u8]);
        key.update(text.as_bytes());
    }
    let id = crate::sync::hex32_serde::encode_hex32(&key.finalize().into());
    format!("xl/media/cellan-native-{id}.{}", image.ext)
}

// 只改写目标包。已有元数据、未来块、结构、媒体及其它关系都保留原序号。
// 按整批拼接，避免对每一张图片重建 XML 树。
pub(super) fn assign<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    images: &BTreeMap<u32, NativeImage>,
    t: &mut Tables,
    rels: &mut String,
    types: &mut String,
    changes: &mut BTreeMap<String, Vec<u8>>,
) -> Result<HashMap<u32, u32>> {
    let mut map = HashMap::new();
    if images.is_empty() {
        return Ok(map);
    }
    let root = opc::parse(rels)?;
    for (kind, standard, _) in PARTS {
        match owner(&root, kind)? {
            Some(path) => ensure!(zip.index_for_name(&path).is_some(), "目标富值表部件缺失"),
            None => ensure!(
                zip.index_for_name(standard).is_none(),
                "目标包中有无主富值部件"
            ),
        }
    }
    let (path, mut album, mut relationships) = if let Some(path) = owner(&root, ALBUM_KIND)? {
        let album = part(zip, &path)?;
        let records = part(zip, &opc::part_for(&path))?;
        (path, album, records)
    } else {
        ensure!(
            zip.index_for_name(ALBUM_PATH).is_none()
                && zip.index_for_name(&opc::part_for(ALBUM_PATH)).is_none(),
            "目标已有无主图片关系表"
        );
        *rels = opc::append(
            rels,
            &[opc::Rel::new(
                opc::next_id_in(rels),
                ALBUM_KIND,
                format!("/{ALBUM_PATH}"),
            )],
        )?;
        (
            ALBUM_PATH.to_owned(),
            format!(r#"<richValueRels xmlns="{ALBUM_NS}"/>"#),
            opc::document(&[]),
        )
    };
    let rel_part = opc::part_for(&path);
    let current = opc::parse(&relationships)?;
    let mut index = catalog(
        &t.meta,
        &t.values,
        &t.structures,
        &album,
        &current,
        &rel_part,
    )?;
    ensure!(
        index.links > 0 || index.schemas.iter().all(Option::is_none),
        "目标表已有格内图片记录但没有可核验的图片关系"
    );
    let mut by_path: HashMap<Arc<str>, Vec<u32>> = HashMap::new();
    for (&i, info) in &index.items {
        by_path.entry(info.part.clone()).or_default().push(i);
    }
    let mut ids = std::mem::take(&mut index.unbound_ids);
    ids.extend(current.iter().map(|l| l.id.clone()));
    let mut paths = HashSet::new();
    for index in 0..zip.len() {
        let name = zip.name_for_index(index).context("目标部件名称缺失")??;
        ensure!(
            paths.insert(name.to_ascii_lowercase()),
            "目标包内存在同名部件"
        );
    }
    let mut unique = HashMap::<NativeImage, u32>::new();
    let t_id = t.rich_type()?;
    let mut album_records = String::new();
    let mut values = String::new();
    let mut blocks = String::new();
    let mut records = String::new();
    let mut links = Vec::new();
    let mut overrides = vec![(path.clone(), ALBUM_TYPE)];
    let mut schema = [None; 2];
    let mut serial = 0usize;
    for (&handle, image) in images {
        if let Some(&vm) = unique.get(image) {
            map.insert(handle, vm);
            continue;
        }
        let name = media_path(image);
        // 再次保存须命中同一物件。即使同名，也要验证关系、结构、字段和字节。
        if paths.contains(&name) {
            let stored = by_path
                .get(name.as_str())
                .and_then(|candidates| {
                    candidates
                        .iter()
                        .copied()
                        .find(|id| index.items[id].fields == image.fields)
                })
                .context("目标已有同名但来源不同的格内图片，未覆盖")?;
            let bytes = fixups::read_zip_entry_limited(
                &mut zip.by_name(&name)?,
                crate::sync::MAX_MEDIA_ASSET_BYTES,
            )?;
            ensure!(
                bytes == *image.bytes,
                "目标已有同名但内容不同的格内图片，未覆盖"
            );
            unique.insert(image.clone(), stored);
            map.insert(handle, stored);
            continue;
        }
        ensure!(
            !by_path.contains_key(name.as_str()),
            "已有富值引用缺少对应媒体，未覆盖"
        );
        let offset = links.len();
        let with_text = image.fields.text.is_some();
        let slot = &mut schema[usize::from(with_text)];
        let st = match *slot {
            Some(i) => i,
            None => {
                let i = structure(t, &mut index, with_text)?;
                *slot = Some(i);
                i
            }
        };
        // Check actual additions after deduplication. Unrelated gaps remain
        // untouched. A different rel id can be chosen, but record slots are positional.
        ensure!(
            offset < index.free_records && index.schemas.len() <= index.first_missing_schema,
            "已有富值引用占用待分配的位置，不能追加格内图片，请修复原件或另存数据"
        );
        let id = loop {
            serial += 1;
            let id = format!("rId{serial}");
            if ids.insert(id.clone()) {
                break id;
            }
        };
        paths.insert(name.clone());
        links.push(opc::Rel::office(&id, "image", format!("/{name}")));
        overrides.push((name.clone(), image.mime));
        changes.insert(name, image.bytes.as_ref().clone());
        let media = index.links + offset;
        let record = index.records + offset;
        let future = index.future + offset;
        let origin = image.fields.origin;
        let caption = image
            .fields
            .text
            .as_ref()
            .map(|s| format!("<v>{}</v>", quick_xml::escape::escape(s.as_ref())))
            .unwrap_or_default();
        album_records.push_str(&format!(
            r#"<rel xmlns="{ALBUM_NS}" xmlns:r="{REL_NS}" r:id="{id}"/>"#
        ));
        values.push_str(&format!(
            r#"<rv xmlns="{RICH}" s="{st}"><v>{media}</v><v>{origin}</v>{caption}</rv>"#
        ));
        blocks.push_str(&format!(r#"<bk xmlns="{MAIN}"><extLst><ext uri="{EXT}"><rvb xmlns="{RICH}" i="{record}"/></ext></extLst></bk>"#));
        records.push_str(&format!(
            r#"<bk xmlns="{MAIN}"><rc t="{t_id}" v="{future}"/></bk>"#
        ));
        let vm = u32::try_from(index.values + offset + 1)?;
        map.insert(handle, vm);
        unique.insert(image.clone(), vm);
    }
    let n = links.len();
    if n != 0 {
        let doc = Document::parse(&album)?;
        let root = doc.root_element();
        let before = children(root, ALBUM_NS, "extLst")
            .next()
            .map(|n| n.range().start);
        let edits = insert(&album, root, before, album_records, None);
        apply(&mut album, edits);
        relationships = opc::append(&relationships, &links)?;
        if let Some(out) = fixups::append_content_types(
            types,
            None,
            overrides.iter().map(|(name, ty)| (name.as_str(), *ty)),
        )? {
            *types = out;
        }
        append_records(&mut t.values, RICH, "rvData", None, "rv", values, n)?;
        append_records(
            &mut t.meta,
            MAIN,
            "futureMetadata",
            Some(RICH_KIND),
            "bk",
            blocks,
            n,
        )?;
        append_records(&mut t.meta, MAIN, "valueMetadata", None, "bk", records, n)?;
        for xml in [
            &t.values,
            &t.meta,
            &t.structures,
            &relationships,
            &album,
            types,
            rels,
        ] {
            ensure!(
                xml.len() as u64 <= fixups::MAX_META_PART_BYTES,
                "格内图片元数据超过上限，请分批导出"
            );
        }
        changes.insert(path, album.into_bytes());
        changes.insert(rel_part, relationships.into_bytes());
    }
    Ok(map)
}

#[cfg(test)]
mod merge_photo_owners {
    use super::*;
    use crate::merge_tables::{MergeMode,MergeOptions,MergeSource,execute_sources};
    use crate::sheet_split::SplitControl;

    #[test]
    fn same_vm_in_different_books_keeps_each_photos_bytes_when_combined_and_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let png = [vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 213, 13, 2, 0, 0, 215, 0, 141, 194, 60, 40, 149, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130],vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 8, 210, 13, 2, 0, 1, 166, 0, 210, 95, 76, 43, 24, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130]];
        let make = |i:usize| {
            let path = dir.path().join(format!("book-{i}.xlsx"));
            let mut w = Workbook::new_blank();
            let k = CellRef::new(0,0);
            let sh = &mut w.sheets[0];
            sh.set(0,0,crate::Cell { value:Value::Error(ErrKind::Value),formula:None });
            let id = next_handle().unwrap();
            let bytes = Arc::new(png[i].clone());
            sh.rich_vm.insert(k,id);
            sh.native_images.insert(id,NativeImage {
                fields:Fields{origin:0,text:None},digest:MediaDigest::of_arc(&bytes),
                bytes,ext:"png",mime:"image/png",
            });
            crate::xlsx::save_atomic(&path,&w).unwrap();
            crate::xlsx::load(&path).unwrap()
        };
        let sources = [make(0),make(1)];
        let k=CellRef::new(0,0);
        assert_eq!(sources[0].sheets[0].rich_vm.get(&k),Some(&1));
        assert_eq!(sources[1].sheets[0].rich_vm.get(&k),Some(&1));
        let refs: Vec<_> = sources.iter().enumerate().map(|(i,book)| MergeSource {
            book_label:format!("b{i}"),book_stem:format!("b{i}"),book,sheet_index:0,is_current_book:false,
        }).collect();
        let result = execute_sources(&refs,sources[0].date_system,
            &MergeOptions { mode:MergeMode::CombineAsSheets,..Default::default() },&SplitControl::default()).unwrap();
        let mut joined = Workbook::new_blank();
        joined.sheets = result.sheets;
        joined.styles = result.styles;
        let path = dir.path().join("joined.xlsx");
        crate::xlsx::save_atomic(&path,&joined).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        let mut source = Source::open(&back).unwrap();
        assert_eq!(back.sheets.len(),2);
        for (i,sh) in back.sheets.iter().enumerate() {
            let id = *sh.rich_vm.get(&k).unwrap();
            let photo = source.load(id).unwrap();
            assert_eq!(&*photo.bytes,&png[i]);
        }
    }
}
