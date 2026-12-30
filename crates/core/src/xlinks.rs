//! 跨工作簿引用：读/写 `xl/externalLinks`，刷新缓存，公式里 `[N]` 与文件名的互转。
//!
//! 文件格式（Excel 实测）：
//!
//! ```text
//! sheet1.xml      <c r="A1"><f>[1]预算!A1</f><v>10</v></c>       ← 方括号里是链接序号
//! workbook.xml    <externalReferences><externalReference r:id="rId2"/></externalReferences>
//! wb rels         rId2 → externalLinks/externalLink1.xml
//! externalLink1   <sheetNames><sheetName val="预算"/></sheetNames>
//!                 <sheetDataSet><sheetData sheetId="0"><row r="1">…</row></sheetData></sheetDataSet>
//! extLink rels    rId1 → ext_plan_src.xlsx（相对）  rId2 → file:///…（绝对）
//! ```
//!
//! 我们内部一律保留 `[N]` 原样，只有给人看的时候才换成文件名；写回绝不改序号。

#[path = "xlinks_package.rs"]
mod package;
use crate::xml_scope::UnqualifiedAttrs;
use crate::package_rels::part_for as part_rels;
use crate::model::{DateSystem, Value, Workbook};
use anyhow::{Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Lazy per-`(slot, col)` columnar index over `ExternalCache` built once in a single linear pass.
/// Eliminates full-width row-major `BTreeMap` scans on single-column external SUMIFS/VLOOKUP reads.
#[derive(Debug, Default)]
pub(crate) struct ExtColIndex {
    pub(crate) cols: crate::formula::fxhash::FxHashMap<(usize, u32), Vec<(u32, Value)>>,
    pub(crate) sheet_bounds: crate::formula::fxhash::FxHashMap<usize, (u32, u32)>,
    /// Conditional indexes over these columns, kept as long as the linked values are unchanged.
    pub(crate) derived: crate::formula::criteria_ranges::ExtDerived,
}

impl ExtColIndex {
    #[inline]
    pub fn col_slice(&self, slot: usize, col: u32, r1: u32, r2: u32) -> &[(u32, Value)] {
        let Some(entries) = self.cols.get(&(slot, col)) else {
            return &[];
        };
        if r1 > r2 {
            return &[];
        }
        let lo = entries.partition_point(|&(r, _)| r < r1);
        let hi = entries[lo..].partition_point(|&(r, _)| r <= r2) + lo;
        &entries[lo..hi]
    }

    #[inline]
    pub fn col_max_row(&self, slot: usize, col: u32) -> Option<u32> {
        self.cols.get(&(slot, col)).and_then(|v| v.last().map(|&(r, _)| r))
    }

    #[inline]
    pub fn bounds(&self, slot: usize) -> (u32, u32) {
        self.sheet_bounds.get(&slot).copied().unwrap_or((0, 0))
    }
}

#[cfg(test)]
pub(crate) static EXT_COL_INDEX_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

type ExtColIndexSlot = std::sync::Arc<
    std::sync::RwLock<
        Option<(
            std::sync::Weak<BTreeMap<(usize, u32, u32), Value>>,
            std::sync::Arc<ExtColIndex>,
        )>,
    >,
>;

/// 引用计数写时复制的外部工作簿单元格缓存，使 `Workbook::clone()`（后台重算、自动保存）为 O(1)。
#[derive(Clone, Debug)]
pub struct ExternalCache(
    pub std::sync::Arc<BTreeMap<(usize, u32, u32), Value>>,
    ExtColIndexSlot,
);

impl Default for ExternalCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalCache {
    pub fn new() -> Self {
        Self(
            std::sync::Arc::new(BTreeMap::new()),
            std::sync::Arc::new(std::sync::RwLock::new(None)),
        )
    }

    pub fn from_map(map: BTreeMap<(usize, u32, u32), Value>) -> Self {
        Self(
            std::sync::Arc::new(map),
            std::sync::Arc::new(std::sync::RwLock::new(None)),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn insert(&mut self, k: (usize, u32, u32), v: Value) -> Option<Value> {
        self.invalidate_col_index();
        std::sync::Arc::make_mut(&mut self.0).insert(k, v)
    }

    pub fn remove(&mut self, k: &(usize, u32, u32)) -> Option<Value> {
        if !self.0.contains_key(k) {
            return None;
        }
        self.invalidate_col_index();
        std::sync::Arc::make_mut(&mut self.0).remove(k)
    }

    #[inline]
    pub fn invalidate_col_index(&mut self) {
        self.1 = std::sync::Arc::new(std::sync::RwLock::new(None));
    }

    pub fn clear(&mut self) {
        if !self.0.is_empty() {
            self.0 = std::sync::Arc::new(BTreeMap::new());
            self.invalidate_col_index();
        }
    }

    /// Lazily build and cache a per-`(slot, col)` columnar index for this `ExternalCache` snapshot.
    /// Automatically invalidates if `self.0` was mutated via `Arc::make_mut`.
    pub(crate) fn col_index(&self) -> std::sync::Arc<ExtColIndex> {
        let ptr = std::sync::Arc::as_ptr(&self.0);
        if let Ok(rg) = self.1.read()
            && let Some((weak, idx)) = rg.as_ref()
            && weak.as_ptr() == ptr
            && weak.strong_count() > 0
        {
            return idx.clone();
        }
        let mut cols: crate::formula::fxhash::FxHashMap<(usize, u32), Vec<(u32, Value)>> =
            Default::default();
        let mut sheet_bounds: crate::formula::fxhash::FxHashMap<usize, (u32, u32)> =
            Default::default();
        for (&(slot, row, col), val) in self.0.iter() {
            cols.entry((slot, col)).or_default().push((row, val.clone()));
            sheet_bounds
                .entry(slot)
                .and_modify(|(mr, mc)| {
                    *mr = (*mr).max(row);
                    *mc = (*mc).max(col);
                })
                .or_insert((row, col));
        }
        #[cfg(test)]
        EXT_COL_INDEX_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let built = std::sync::Arc::new(ExtColIndex { cols, sheet_bounds, derived: Default::default() });
        if let Ok(mut wg) = self.1.write() {
            if let Some((weak, idx)) = wg.as_ref()
                && weak.as_ptr() == ptr
                && weak.strong_count() > 0
            {
                return idx.clone();
            }
            *wg = Some((std::sync::Arc::downgrade(&self.0), built.clone()));
        }
        built
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ExternalCacheEntryWire {
    sheet: usize,
    row: u32,
    col: u32,
    #[serde(flatten, with = "crate::sync::value_fields")]
    value: crate::sync::ValueWire,
}

impl serde::Serialize for ExternalCache {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for (&(sheet, row, col), val) in self.0.iter() {
            let entry = ExternalCacheEntryWire {
                sheet,
                row,
                col,
                value: crate::sync::ValueWire::from(val),
            };
            seq.serialize_element(&entry)?;
        }
        seq.end()
    }
}

impl<'de> serde::Deserialize<'de> for ExternalCache {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let entries = Vec::<ExternalCacheEntryWire>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for e in entries {
            map.insert((e.sheet, e.row, e.col), Value::from(&e.value));
        }
        Ok(Self::from_map(map))
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl std::ops::Deref for ExternalCache {
    type Target = BTreeMap<(usize, u32, u32), Value>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<BTreeMap<(usize, u32, u32), Value>> for ExternalCache {
    fn from(map: BTreeMap<(usize, u32, u32), Value>) -> Self {
        Self::from_map(map)
    }
}

impl PartialEq for ExternalCache {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}

impl PartialEq<BTreeMap<(usize, u32, u32), Value>> for ExternalCache {
    fn eq(&self, other: &BTreeMap<(usize, u32, u32), Value>) -> bool {
        &*self.0 == other
    }
}

/// 一个外部工作簿（对应 `xl/externalLinks/externalLinkN.xml`）
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExternalBook {
    /// 1 起，与公式里的 `[N]` 对应
    pub index: usize,
    /// 包内部件名，例如 `xl/externalLinks/externalLink1.xml`
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part: String,
    /// 相对路径（externalLink rels 里 rId1 的 Target）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    /// 绝对路径（xxl21:absoluteUrl 指向的那个 file:/// URL）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs: Option<String>,
    /// 被引用表的名字，按 sheetId 顺序
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sheets: Vec<String>,
    /// 外部工作簿定义名称：(name, sheetId_0based, refersTo)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defined_names: Vec<(String, Option<usize>, String)>,
    /// (sheetId, row, col) → 缓存值（Arc CoW，O(1) 克隆）
    #[serde(default, skip_serializing_if = "ExternalCache::is_empty")]
    pub cache: ExternalCache,
    /// 本轮是否从磁盘重读过（决定存盘要不要重写 sheetDataSet）
    #[serde(default, skip_serializing_if = "is_false")]
    pub refreshed: bool,
}

impl ExternalBook {
    pub fn file_name(&self) -> String {
        let t = self.target.replace('\\', "/");
        let decoded = percent_decode(t.rsplit('/').next().unwrap_or(&t));
        crate::path_norm::normalize_nfc_owned(&decoded)
    }
}

/// 链接的可读名字：优先文件名，其次绝对路径，最后原样
pub fn label(link: &ExternalBook) -> String {
    let f = link.file_name();
    if f.is_empty() {
        link.abs.clone().unwrap_or_else(|| link.target.clone())
    } else {
        f
    }
}

// ---------------------------------------------------------------- 读

fn read_zip_part<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
) -> Option<String> {
    let bytes = crate::fixups::read_zip_part_limited(zip, name, crate::fixups::open_part_cap(name))?;
    crate::xlsx::sheets::decode_xml_part(bytes, name).ok()
}

/// The cache attributes are unqualified even when the elements are prefixed.
/// Keep the common numeric and A1 cases borrowed, decoding references once.
fn with_cache_attr<T>(
    e: &quick_xml::events::BytesStart<'_>,
    key: &str,
    f: impl FnOnce(&str) -> T,
) -> Option<T> {
    let attr = e.attributes().flatten().find(|a| a.key.as_ref() == key)?;
    let raw: &str = attr.value.as_ref();
    Some(if raw.contains('&') {
        f(&crate::model::xml_unescape(raw))
    } else {
        f(raw)
    })
}

fn link_namespaces(uri: &str) -> Option<(&'static str, &'static str)> {
    const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const STRICT: &str = "http://purl.oclc.org/ooxml/spreadsheetml/main";
    match uri {
        MAIN => Some((MAIN, crate::xml_scope::OFFICE_RELS)),
        STRICT => Some((STRICT, crate::xml_scope::STRICT_RELS)),
        // Legacy fragments without a default namespace.
        "" => Some(("", crate::xml_scope::OFFICE_RELS)),
        _ => None,
    }
}

/// 读取和另存共用同一对关系。与 inject_absolute_url 一样，只认 externalBook
/// 下的 alternateUrls/absoluteUrl。到达缓存区前即停止，避免为定位关系构建整部件 DOM。
fn parse_link_rids(xml: &str) -> (Option<String>, Option<String>) {
    use quick_xml::{NsReader, name::ResolveResult};
    const URL: &str = "http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021";
    let mut main = "";
    let mut rel = crate::xml_scope::OFFICE_RELS;
    let mut book_rid = None;
    let mut abs_rid = None;
    let mut r = NsReader::from_str(xml);
    let mut depth = 0;
    while let Ok((ns, event)) = r.read_resolved_event() {
        let uri = match ns {
            ResolveResult::Bound(n) => n.0,
            ResolveResult::Unbound => "",
            ResolveResult::Unknown(_) => break,
        };
        let paired = matches!(event, Event::Start(_));
        match event {
            Event::Start(e) | Event::Empty(e) => {
                let slot = match (depth, e.local_name().as_ref()) {
                    (0, "externalLink") if paired => {
                        let Some(namespaces) = link_namespaces(uri) else { break };
                        (main, rel) = namespaces;
                        None
                    }
                    (1, "externalBook") if uri == main => Some(&mut book_rid),
                    (2, "alternateUrls") if uri == URL => None,
                    (3, "absoluteUrl") if uri == URL => Some(&mut abs_rid),
                    (2, "sheetNames" | "definedNames" | "sheetDataSet") if uri == main => break,
                    _ => {
                        if paired && r.read_to_end(e.name()).is_err() { break; }
                        continue;
                    }
                };
                if let Some(id) = slot {
                    *id = e.attributes().flatten().find_map(|a| {
                        if a.key.local_name().as_ref() != "id" { return None; }
                        let valid = match r.resolver().resolve_attribute(a.key).0 {
                            ResolveResult::Bound(n) => n.0 == rel,
                            // 旧版无命名空间片段只兼容字面的 r:id。
                            ResolveResult::Unknown(_) => main.is_empty() && a.key.as_ref() == "r:id",
                            _ => false,
                        };
                        valid.then(|| crate::model::xml_unescape(a.value.as_ref()))
                    });
                    if depth == 3 || !paired { break; }
                }
                if paired { depth += 1; }
            }
            Event::End(_) if depth > 2 => depth -= 1,
            Event::End(_) | Event::Eof => break,
            _ => {}
        }
    }
    (book_rid, abs_rid)
}

pub fn read(path: &Path) -> Vec<ExternalBook> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, file)) else {
        return Vec::new();
    };
    read_from_zip(&mut zip)
}

pub(crate) fn read_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Vec<ExternalBook> {
    let Some(xml) = read_zip_part(zip, "xl/workbook.xml") else {
        return Vec::new();
    };
    read_from_workbook(zip, &xml)
}

/// The workbook loader already decoded the workbook part. Reuse its exact
/// reference order instead of opening it again under a different text codec.
pub(crate) fn read_from_workbook<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    xml: &str,
) -> Vec<ExternalBook> {
    let ids = parse_external_ids(xml);
    if ids.is_empty() {
        return Vec::new();
    }
    let rels = read_zip_part(zip, "xl/_rels/workbook.xml.rels")
        .map(|xml| parse_rels(&xml))
        .unwrap_or_default();

    let mut out = Vec::with_capacity(ids.len());
    for (i, rid) in ids.iter().enumerate() {
        let Some((target, _)) = rels.get(rid) else {
            // Preserve 1-based `<externalReference>` slot alignment so `[k]` formulas never shift.
            out.push(ExternalBook {
                index: i + 1,
                ..Default::default()
            });
            continue;
        };
        let part = join_part("xl", target);
        let Some(pxml) = read_zip_part(zip, &part) else {
            out.push(ExternalBook {
                index: i + 1,
                part,
                ..Default::default()
            });
            continue;
        };
        let parsed = parse_link_part(&pxml);
        let prels = read_zip_part(zip, &part_rels(&part))
            .map(|xml| parse_rels(&xml))
            .unwrap_or_default();
        let target = parsed
            .book_rid
            .as_ref()
            .and_then(|r| prels.get(r))
            .map(|(t, _)| t.clone())
            .unwrap_or_default();
        let abs = parsed
            .abs_rid
            .as_ref()
            .and_then(|r| prels.get(r))
            .map(|(t, _)| t.clone());
        out.push(ExternalBook {
            index: i + 1,
            part,
            target,
            abs,
            sheets: parsed.sheets,
            defined_names: parsed.defined_names,
            cache: ExternalCache::from_map(parsed.cache),
            refreshed: false,
        });
    }
    out
}

struct ParsedPart {
    sheets: Vec<String>,
    defined_names: Vec<(String, Option<usize>, String)>,
    book_rid: Option<String>,
    abs_rid: Option<String>,
    cache: BTreeMap<(usize, u32, u32), Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtCellType {
    Num,
    Str,
    Bool,
    Err,
}

impl ExtCellType {
    fn value(self, text: &str) -> Value {
        match self {
            Self::Str => Value::Text(crate::xlsx::decode_xstring(text).as_ref().into()),
            Self::Bool => Value::Bool(text.trim() == "1"),
            Self::Err => crate::formula::ErrKind::from_text(text)
                .map(Value::Error)
                .unwrap_or_else(|| Value::Text(text.into())),
            Self::Num => text.trim().parse::<f64>().map(Value::Number).unwrap_or(Value::Empty),
        }
    }
}

fn parse_link_part(xml: &str) -> ParsedPart {
    use quick_xml::{NsReader, name::ResolveResult};
    #[derive(Clone, Copy)]
    enum Scope {
        Document,
        Link,
        Book,
        Sheets,
        Names,
        Set,
        Sheet(usize),
        Row(usize),
        Cell((usize, u32, u32), ExtCellType),
    }
    let (book_rid, abs_rid) = parse_link_rids(xml);
    let mut out = ParsedPart {
        sheets: Vec::new(),
        defined_names: Vec::new(),
        book_rid,
        abs_rid,
        cache: BTreeMap::new(),
    };
    // Only descend through the native hierarchy down to cell. A vendor extension
    // can contain even same-namespace descendants with identical local names.
    let mut path = [Scope::Document; 7];
    let mut depth = 0;
    let mut main = "";
    let mut reader = NsReader::from_str(xml);
    while let Ok((ns, event)) = reader.read_resolved_event() {
        let paired = matches!(event, Event::Start(_));
        let e = match event {
            Event::Start(e) | Event::Empty(e) => e,
            Event::Eof => break,
            Event::End(_) => {
                if depth <= 1 { break; }
                depth -= 1;
                continue;
            }
            _ => continue,
        };
        let uri = match ns {
            ResolveResult::Bound(n) => Some(n.0),
            ResolveResult::Unbound => Some(""),
            ResolveResult::Unknown(_) => None,
        };
        let local = e.local_name();
        let child = if depth == 0 {
            let Some((uri, _)) = uri.and_then(link_namespaces) else { break };
            if !paired || local.as_ref() != "externalLink" { break; }
            main = uri;
            Some(Scope::Link)
        } else if uri != Some(main) {
            None
        } else {
            match (path[depth], local.as_ref()) {
                (Scope::Link, "externalBook") => Some(Scope::Book),
                (Scope::Book, "sheetNames") => Some(Scope::Sheets),
                (Scope::Book, "definedNames") => Some(Scope::Names),
                (Scope::Book, "sheetDataSet") => Some(Scope::Set),
                (Scope::Sheets, "sheetName") => {
                    if let Some(name) = with_cache_attr(&e, "val", str::to_owned) {
                        out.sheets.push(name);
                    }
                    None
                }
                (Scope::Names, "definedName") => {
                    if let Some(name) = with_cache_attr(&e, "name", str::to_owned).filter(|s| !s.is_empty()) {
                        let refers = with_cache_attr(&e, "refersTo", str::to_owned).unwrap_or_default();
                        let sheet = with_cache_attr(&e, "sheetId", |s| s.parse().ok()).flatten();
                        out.defined_names.push((name, sheet, refers));
                    }
                    None
                }
                (Scope::Set, "sheetData") => {
                    with_cache_attr(&e, "sheetId", |s| s.parse().ok()).flatten().map(Scope::Sheet)
                }
                (Scope::Sheet(id), "row") => Some(Scope::Row(id)),
                (Scope::Row(id), "cell") => {
                    let pos = with_cache_attr(&e, "r", crate::a1::parse_cell).flatten();
                    let kind = with_cache_attr(&e, "t", |s| match s {
                        "str" => ExtCellType::Str,
                        "b" => ExtCellType::Bool,
                        "e" => ExtCellType::Err,
                        _ => ExtCellType::Num,
                    }).unwrap_or(ExtCellType::Num);
                    pos.map(|(row, col)| Scope::Cell((id, row, col), kind))
                }
                (Scope::Cell(key, kind), "v") if paired => {
                    let Ok(text) = crate::xml_scope::simple_text(|| reader.read_event()) else { break };
                    out.cache.insert(key, kind.value(&text));
                    continue;
                }
                _ => None,
            }
        };
        if paired {
            if let Some(child) = child {
                depth += 1;
                path[depth] = child;
            } else if reader.read_to_end(e.name()).is_err() {
                break;
            }
        }
    }
    out
}

/// workbook.xml 里 `<externalReferences>` 的 r:id 列表（按出现顺序）
fn parse_external_ids(xml: &str) -> Vec<String> {
    if let Ok(doc)=roxmltree::Document::parse(xml) {
        let root=doc.root_element();
        return root.children().filter(|n|package::main_child(*n,root,"externalReferences"))
            .flat_map(|parent| parent.children().filter(move |n| package::main_child(*n,parent,"externalReference")))
            .filter_map(|n|n.attributes().find(|a|a.name()=="id" && a.namespace().is_some_and(|ns|ns.ends_with("/relationships"))).map(|a|a.value().to_owned()))
            .collect();
    }
    let mut r = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut inside = false;
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let n = e.name().as_ref().rsplit(':').next().unwrap_or("").to_string();
                if n == "externalReferences" {
                    inside = true;
                } else if inside && n == "externalReference" {
                    if let Some(v) = attr(&e, "id") {
                        out.push(v);
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let n = e.name().as_ref().rsplit(':').next().unwrap_or("").to_string();
                if inside && n == "externalReference" {
                    if let Some(v) = attr(&e, "id") {
                        out.push(v);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref().rsplit(':').next() == Some("externalReferences") {
                    inside = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// rels 的 id → (Target, Type)
fn parse_rels(xml: &str) -> HashMap<String, (String, String)> {
    crate::package_rels::list(xml).into_iter().map(|rel| (rel.id, (rel.target, rel.kind))).collect()
}

fn attr(e: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref().rsplit(':').next()==Some(key))
        .map(|a| crate::model::xml_unescape(&a.value.to_string()))
}

fn join_part(base: &str, target: &str) -> String {
    crate::fixups::resolve_target(&format!("{base}/_rels/"), target)
}


// ---------------------------------------------------------------- 引用区域过滤（防止整本外部表落盘膨胀与内存暴涨）

/// 单个外部链接在当前工作簿中被公式/名称实际引用的区域集合。
#[derive(Clone, Debug, Default)]
pub struct BookFilter {
    /// 表名（小写；`""` 表示未显式指定表名，默认第 0 张表）→ 闭区间矩形列表 `(r1, c1, r2, c2)`
    pub by_sheet: HashMap<String, Vec<(u32, u32, u32, u32)>>,
    /// 三维引用 `(起始表小写, 结束表小写, (r1, c1, r2, c2))`
    pub three_d: Vec<(String, String, (u32, u32, u32, u32))>,
    /// 被引用的外部定义名称 `(限定表名小写, 名称小写)`
    pub names: Vec<(Option<String>, String)>,
    /// 当前工作簿是否有任何公式引用此链接
    pub any_ref: bool,
    /// 存在无法静态解析的引用形态时的兜底标记
    pub fallback_all: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedFilter {
    pub by_slot: HashMap<usize, Vec<(u32, u32, u32, u32)>>,
    pub fallback_all: bool,
}

impl BookFilter {
    /// Sheets of the external workbook that formulas name, sorted and without duplicates.
    fn referenced_sheet_names(&self) -> Vec<String> {
        let names: std::collections::BTreeSet<&str> = self
            .by_sheet
            .keys()
            .chain(self.three_d.iter().flat_map(|(first, last, _)| [first, last]))
            .chain(self.names.iter().filter_map(|(sheet, _)| sheet.as_ref()))
            .map(String::as_str)
            .filter(|name| !name.is_empty())
            .collect();
        names.into_iter().map(str::to_owned).collect()
    }
}

fn unquote_sheet_name(raw: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if inner.contains("''") {
            std::borrow::Cow::Owned(inner.replace("''", "'"))
        } else {
            std::borrow::Cow::Borrowed(inner)
        }
    } else if trimmed.contains("''") {
        std::borrow::Cow::Owned(trimmed.replace("''", "'"))
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    }
}

fn find_sheet_slot(sheets: &[String], raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if let Some(pos) = sheets
        .iter()
        .position(|s| crate::path_norm::eq_nfc_case_insensitive(s, trimmed))
    {
        return Some(pos);
    }
    let unquoted = unquote_sheet_name(trimmed);
    if unquoted.as_ref() != trimmed {
        return sheets
            .iter()
            .position(|s| crate::path_norm::eq_nfc_case_insensitive(s, unquoted.as_ref()));
    }
    None
}

/// External names use the referenced sheet's local definition, then
/// the workbook definition. The definitions can be in any storage order.
pub(crate) fn scoped_external_name<'a>(
    definitions: impl IntoIterator<Item = &'a (String, Option<usize>, String)>,
    slot: Option<usize>,
    name: &str,
) -> Option<&'a (String, Option<usize>, String)> {
    let mut global = None;
    for entry in definitions {
        if entry.1.is_some() && entry.1 != slot {
            continue;
        }
        if !crate::path_norm::eq_nfc_case_insensitive(&entry.0, name) {
            continue;
        }
        if entry.1 == slot {
            return Some(entry);
        }
        if global.is_none() {
            global = Some(entry);
        }
    }
    global
}

fn named_slot(sheets: &[String], name: &str) -> Option<usize> {
    if sheets.is_empty() {
        Some(0)
    } else {
        find_sheet_slot(sheets, name)
    }
}

fn filtered_name<'a>(
    sheets: &[String],
    definitions: &'a [(String, Option<usize>, String)],
    sheet: Option<&str>,
    name: &str,
) -> Option<&'a (String, Option<usize>, String)> {
    let slot = match sheet {
        Some(sh) => Some(named_slot(sheets, sh)?),
        None => None,
    };
    scoped_external_name(definitions, slot, name)
}

fn clean_sheet_key(name: Option<&str>) -> String {
    match name {
        None => String::new(),
        Some(s) => {
            let unq = unquote_sheet_name(s);
            crate::path_norm::normalize_nfc(unq.as_ref()).to_lowercase()
        }
    }
}

fn push_dedup_rect(list: &mut Vec<(u32, u32, u32, u32)>, rect: (u32, u32, u32, u32)) {
    // Keep the insertion scan bounded. A missed merge is safe, adding
    // the intervening cells of disjoint ranges to the cache is not.
    for cur in list.iter_mut().rev().take(256) {
        if rect.0 >= cur.0 && rect.1 >= cur.1 && rect.2 <= cur.2 && rect.3 <= cur.3 {
            return;
        }
        if cur.0 >= rect.0 && cur.1 >= rect.1 && cur.2 <= rect.2 && cur.3 <= rect.3 {
            *cur = rect;
            return;
        }
        // 同列相邻或重叠区间直接合并，防止数千行逐行 VLOOKUP 产生数千个矩形
        if cur.1 == rect.1 && cur.3 == rect.3 && rect.0 <= cur.2.saturating_add(1) && cur.0 <= rect.2.saturating_add(1) {
            cur.0 = cur.0.min(rect.0);
            cur.2 = cur.2.max(rect.2);
            return;
        }
    }
    list.push(rect);
}

impl BookFilter {
    /// Deterministic fingerprint of all referenced sheets, rectangles, 3D spans, and names.
    /// Used by desktop open-tab / disk link watchers to re-sync whenever a workbook starts
    /// referencing additional cells or sheets of an already-linked external workbook.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.any_ref.hash(&mut h);
        self.fallback_all.hash(&mut h);
        let mut sheets: Vec<(&str, &Vec<(u32, u32, u32, u32)>)> =
            self.by_sheet.iter().map(|(k, v)| (k.as_str(), v)).collect();
        sheets.sort_unstable_by(|a, b| a.0.cmp(b.0));
        sheets.len().hash(&mut h);
        for (k, rects) in sheets {
            k.hash(&mut h);
            let mut sorted_rects = rects.clone();
            sorted_rects.sort_unstable();
            sorted_rects.hash(&mut h);
        }
        let mut three_d = self.three_d.clone();
        three_d.sort_unstable();
        three_d.hash(&mut h);
        let mut names = self.names.clone();
        names.sort_unstable();
        names.hash(&mut h);
        h.finish()
    }

    fn add_sheet_rect(&mut self, sheet: Option<&str>, rect: (u32, u32, u32, u32)) {
        self.any_ref = true;
        let key = clean_sheet_key(sheet);
        push_dedup_rect(self.by_sheet.entry(key).or_default(), rect);
    }

    fn add_three_d(&mut self, s1: &str, s2: &str, rect: (u32, u32, u32, u32)) {
        self.any_ref = true;
        let k1 = clean_sheet_key(Some(s1));
        let k2 = clean_sheet_key(Some(s2));
        if !self.three_d.iter().any(|(a, b, r)| a == &k1 && b == &k2 && *r == rect) {
            self.three_d.push((k1, k2, rect));
        }
    }

    fn merge_from(&mut self, other: &BookFilter) {
        if !other.any_ref {
            return;
        }
        self.any_ref = true;
        if other.fallback_all {
            self.fallback_all = true;
        }
        for (sh, rects) in &other.by_sheet {
            let dst = self.by_sheet.entry(sh.clone()).or_default();
            for &r in rects {
                push_dedup_rect(dst, r);
            }
        }
        for (s1, s2, rect) in &other.three_d {
            if !self
                .three_d
                .iter()
                .any(|(a, b, r)| a == s1 && b == s2 && *r == *rect)
            {
                self.three_d.push((s1.clone(), s2.clone(), *rect));
            }
        }
        for (sk, nk) in &other.names {
            if !self.names.iter().any(|(s, n)| s == sk && n == nk) {
                self.names.push((sk.clone(), nk.clone()));
            }
        }
    }

    fn add_name(&mut self, sheet: Option<&str>, name: &str) {
        self.any_ref = true;
        let sk = sheet.map(|s| clean_sheet_key(Some(s)));
        let nk = name.trim().to_lowercase();
        if !self.names.iter().any(|(s, n)| s == &sk && n == &nk) {
            self.names.push((sk, nk));
        }
    }

    pub fn resolve(
        &self,
        sheets: &[String],
        defined_names: &[(String, Option<usize>, String)],
    ) -> ResolvedFilter {
        if self.fallback_all {
            return ResolvedFilter {
                by_slot: HashMap::new(),
                fallback_all: true,
            };
        }
        let mut expanded = self.clone();
        // 展开被引用的外部定义名称。每个限定表与名称只展开一次，循环定义到此为止，
        // 名称多少和层数都不限。
        let key = |name: &str| crate::path_norm::normalize_nfc(name).to_lowercase();
        let mut definitions: HashMap<String, Vec<&(String, Option<usize>, String)>> = HashMap::new();
        if !expanded.names.is_empty() {
            for entry in defined_names {
                definitions.entry(key(&entry.0)).or_default().push(entry);
            }
        }
        let mut seen: HashSet<(Option<String>, String)> = expanded.names.iter().cloned().collect();
        let mut idx = 0usize;
        while idx < expanded.names.len() {
            let (scope_sh, nm_lower) = expanded.names[idx].clone();
            idx += 1;
            let same_name = definitions.get(&key(&nm_lower)).into_iter().flatten().copied();
            let slot = scope_sh.as_deref().map(|sh| named_slot(sheets, sh));
            let found = match slot {
                Some(None) => None,
                Some(slot) => scoped_external_name(same_name, slot, &nm_lower),
                None => scoped_external_name(same_name, None, &nm_lower),
            };
            if let Some((_, def_slot, refers)) = found {
                let body = refers.trim().trim_start_matches('=');
                if !body.is_empty() {
                    let norm = crate::formula_from_ooxml(body);
                    if let Ok(mut node) = crate::formula::parse(&norm) {
                        let default_sh = scope_sh
                            .as_deref()
                            .or_else(|| def_slot.and_then(|s| sheets.get(s).map(String::as_str)))
                            .or_else(|| sheets.first().map(String::as_str));
                        crate::formula::qualify_ext_node(&mut node, "1", default_sh);
                        let mut read = BookFilter::default();
                        collect_single_link_node(&node, &mut read);
                        for name in std::mem::take(&mut read.names) {
                            if seen.insert(name.clone()) {
                                expanded.names.push(name);
                            }
                        }
                        expanded.merge_from(&read);
                    }
                }
            }
        }
        if expanded.fallback_all {
            return ResolvedFilter {
                by_slot: HashMap::new(),
                fallback_all: true,
            };
        }

        let mut by_slot: HashMap<usize, Vec<(u32, u32, u32, u32)>> = HashMap::new();
        for (sh_lower, rects) in &expanded.by_sheet {
            let slot_opt = if sh_lower.is_empty() || sheets.is_empty() {
                Some(0)
            } else {
                find_sheet_slot(sheets, sh_lower)
            };
            if let Some(slot) = slot_opt {
                let dst = by_slot.entry(slot).or_default();
                for &r in rects {
                    push_dedup_rect(dst, r);
                }
            }
        }
        for (s1, s2, rect) in &expanded.three_d {
            let a = find_sheet_slot(sheets, s1);
            let b = find_sheet_slot(sheets, s2);
            if let (Some(ia), Some(ib)) = (a, b) {
                let (lo, hi) = if ia <= ib { (ia, ib) } else { (ib, ia) };
                for slot in lo..=hi {
                    push_dedup_rect(by_slot.entry(slot).or_default(), *rect);
                }
            }
        }
        for ranges in by_slot.values_mut().filter(|v| v.len() > 256) {
            ranges.sort_unstable();
            ranges.dedup();
        }
        ResolvedFilter {
            by_slot,
            fallback_all: false,
        }
    }
}

/// Each large group is represented by aligned row blocks with disjoint
/// column intervals. No per-cell expansion for whole-column or whole-sheet
/// references. A point query only visits the occupied block sizes.
#[derive(Default)]
struct LinkRowIndex {
    levels: BTreeMap<u32, HashMap<u32, Vec<(u32, u32)>>>,
}

impl LinkRowIndex {
    fn build(rectangles: &[LinkRect]) -> Self {
        let mut out = Self::default();
        for &(r1, c1, r2, c2) in rectangles {
            let mut lo = u64::from(r1);
            let stop = u64::from(r2) + 1;
            while lo < stop {
                let level = lo.trailing_zeros().min((stop - lo).ilog2());
                let block = (lo >> level) as u32;
                out.levels
                    .entry(level)
                    .or_default()
                    .entry(block)
                    .or_default()
                    .push((c1, c2));
                lo += 1u64 << level;
            }
        }
        for columns in out
            .levels
            .values_mut()
            .flat_map(|groups| groups.values_mut())
        {
            columns.sort_unstable();
            columns.dedup_by(|next, prev| {
                if next.0 <= prev.1.saturating_add(1) {
                    prev.1 = prev.1.max(next.1);
                    true
                } else {
                    false
                }
            });
        }
        out
    }

    fn contains(&self, row: u32, col: u32) -> bool {
        self.levels.iter().any(|(&level, groups)| {
            let block = (u64::from(row) >> level) as u32;
            groups.get(&block).is_some_and(|intervals| {
                let i = intervals.partition_point(|&(_, end)| end < col);
                intervals.get(i).is_some_and(|&(start, _)| start <= col)
            })
        })
    }
}

struct LinkCellProbe<'a> {
    filter: &'a ResolvedFilter,
    large: HashMap<usize, LinkRowIndex>,
}

impl LinkCellProbe<'_> {
    fn includes_cell(&self, sid: usize, row: u32, col: u32) -> bool {
        if let Some(index) = self.large.get(&sid) {
            index.contains(row, col)
        } else {
            self.filter.includes_cell(sid, row, col)
        }
    }
}

impl ResolvedFilter {
    fn probe(&self) -> LinkCellProbe<'_> {
        let large = self
            .by_slot
            .iter()
            .filter(|(_, rects)| !self.fallback_all && rects.len() > 256)
            .map(|(&sid, rects)| (sid, LinkRowIndex::build(rects)))
            .collect();
        LinkCellProbe {
            filter: self,
            large,
        }
    }

    #[inline]
    pub fn includes_sheet(&self, sid: usize) -> bool {
        self.fallback_all || self.by_slot.contains_key(&sid)
    }

    #[inline]
    pub fn includes_cell(&self, sid: usize, r: u32, c: u32) -> bool {
        if self.fallback_all {
            return true;
        }
        let Some(rects) = self.by_slot.get(&sid) else {
            return false;
        };
        rects
            .iter()
            .any(|&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
    }
}

fn mark_single_link_dyn_sheets(node: &crate::formula::Node, bf: &mut BookFilter) {
    use crate::formula::Node;
    match node {
        Node::Ref(re) | Node::Spill(re) => {
            if re.book.is_some() {
                if let (Some(s1), Some(s2)) = (&re.sheet, &re.sheet2) {
                    bf.add_three_d(s1, s2, (0, 0, 1_048_575, 16_383));
                } else {
                    bf.add_sheet_rect(re.sheet.as_deref(), (0, 0, 1_048_575, 16_383));
                }
            }
        }
        Node::Range(a, b) => {
            if a.book.is_some() || b.book.is_some() {
                let rep = if a.sheet2.is_some() { a } else { b };
                if let (Some(s1), Some(s2)) = (&rep.sheet, &rep.sheet2) {
                    bf.add_three_d(s1, s2, (0, 0, 1_048_575, 16_383));
                } else {
                    let sh = a.sheet.as_deref().or(b.sheet.as_deref());
                    bf.add_sheet_rect(sh, (0, 0, 1_048_575, 16_383));
                }
            }
        }
        Node::ScopedName { book: Some(_), .. } => {
            bf.any_ref = true;
            bf.fallback_all = true;
        }
        Node::Func(_, args) => {
            for a in args {
                mark_single_link_dyn_sheets(a, bf);
            }
        }
        Node::Union(items) => {
            for item in items {
                mark_single_link_dyn_sheets(item, bf);
            }
        }
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
            mark_single_link_dyn_sheets(x, bf);
        }
        Node::Binary(_, l, r) | Node::Intersect(l, r) | Node::DynRange(l, r) => {
            mark_single_link_dyn_sheets(l, bf);
            mark_single_link_dyn_sheets(r, bf);
        }
        _ => {}
    }
}

/// Project only the cells of one explicitly selected source. A draft can use
/// distinct labels for workbooks that have the same file name. It must never
/// inherit another operand's ranges, nor expand uncertain dependencies to the
/// whole source when its tab closes.
pub fn picked_reference_filter(
    formula: &str,
    label: &str,
    sheets: &[String],
    require_fixed: bool,
) -> Option<ResolvedFilter> {
    let node = crate::formula::parse(formula.strip_prefix('=').unwrap_or(formula)).ok()?;
    let mut filter = BookFilter::default();
    collect_book_references(&node, &mut filter, Some((label, require_fixed)));
    if filter.fallback_all || !filter.names.is_empty() || !filter.three_d.is_empty()
        || filter.by_sheet.is_empty() || sheets.is_empty()
        // The short-lived draft projection keeps its existing size bound.
        || filter.by_sheet.values().any(|r| r.len() >= 256)
    {
        return None;
    }
    let resolved = filter.resolve(sheets, &[]);
    (resolved.by_slot.len() == filter.by_sheet.len()).then_some(resolved)
}

fn collect_single_link_node(node: &crate::formula::Node, bf: &mut BookFilter) {
    collect_book_references(node, bf, None);
}

fn collect_book_references(
    node: &crate::formula::Node, bf: &mut BookFilter, label: Option<(&str, bool)>,
) {
    let fixed = label.is_some_and(|(_, require_fixed)| require_fixed);
    let include = |book: &str| {
        label.is_none_or(|(wanted, _)| crate::path_norm::eq_nfc_case_insensitive(wanted, book))
    };
    use crate::formula::Node;
    match node {
        // A selective close-time snapshot cannot prove computed addresses.
        Node::DynRange(..) | Node::Spill(_) if label.is_some() => bf.fallback_all = true,
        Node::Func(name, _) if label.is_some() && matches!(name.as_str(), "OFFSET" | "INDIRECT") => {
            bf.fallback_all = true;
        }
        Node::Ref(re) => {
            if re.book.as_deref().is_some_and(include) && re.row >= 0 && re.col >= 0 {
                if fixed && !(re.row_abs && re.col_abs) {
                    bf.fallback_all = true;
                    return;
                }
                let (r, c) = (re.row as u32, re.col as u32);
                if let (Some(s1), Some(s2)) = (&re.sheet, &re.sheet2) {
                    bf.add_three_d(s1, s2, (r, c, r, c));
                } else {
                    bf.add_sheet_rect(re.sheet.as_deref(), (r, c, r, c));
                }
            }
        }
        Node::Spill(re) => {
            if re.book.as_deref().is_some_and(include) && re.row >= 0 && re.col >= 0 {
                bf.add_sheet_rect(re.sheet.as_deref(), (re.row as u32, re.col as u32, 1_048_575, 16_383));
            }
        }
        Node::Range(a, b) => {
            if a.book.as_deref().is_some_and(include) || b.book.as_deref().is_some_and(include) {
                if fixed && !(a.row_abs && a.col_abs && b.row_abs && b.col_abs) {
                    bf.fallback_all = true;
                    return;
                }
                if label.is_some() && let (Some(x), Some(y)) = (&a.book, &b.book)
                    && !crate::path_norm::eq_nfc_case_insensitive(x, y)
                {
                    bf.fallback_all = true;
                    return;
                }
                let rect = (
                    a.row.min(b.row).max(0) as u32,
                    a.col.min(b.col).max(0) as u32,
                    a.row.max(b.row).max(0) as u32,
                    a.col.max(b.col).max(0) as u32,
                );
                let rep = if a.sheet2.is_some() { a } else { b };
                if let (Some(s1), Some(s2)) = (&rep.sheet, &rep.sheet2) {
                    bf.add_three_d(s1, s2, rect);
                } else {
                    let sh = a.sheet.as_deref().or(b.sheet.as_deref());
                    bf.add_sheet_rect(sh, rect);
                }
            }
        }
        Node::ScopedName { book: Some(book), sheet, name } if include(book) => {
            bf.add_name(sheet.as_deref(), name);
        }
        Node::Union(items) => {
            for item in items {
                collect_book_references(item, bf, label);
            }
        }
        Node::Intersect(a, b) => {
            collect_book_references(a, bf, label);
            collect_book_references(b, bf, label);
        }
        Node::DynRange(a, b) => {
            collect_book_references(a, bf, label);
            collect_book_references(b, bf, label);
            mark_single_link_dyn_sheets(a, bf);
            mark_single_link_dyn_sheets(b, bf);
        }
        Node::Func(name, args) => {
            let amounts = if name == "SUMIF" || name == "AVERAGEIF" {
                crate::formula::sumif_amount_range(args)
            } else {
                None
            };
            if name == "OFFSET" {
                if let Some(Node::Ref(re) | Node::Range(re, _)) = args.first() {
                    if re.book.as_deref().is_some_and(include) {
                        bf.add_sheet_rect(re.sheet.as_deref(), (0, 0, 1_048_575, 16_383));
                    }
                }
            }
            for (i, a) in args.iter().enumerate() {
                let r = if i == 2 { amounts.as_ref().unwrap_or(a) } else { a };
                collect_book_references(r, bf, label);
            }
        }
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => collect_book_references(x, bf, label),
        Node::Binary(_, l, r) => {
            collect_book_references(l, bf, label);
            collect_book_references(r, bf, label);
        }
        _ => {}
    }
}

#[inline]
fn resolve_book_tracking(wb: &Workbook, name: &str, depends_on_full_path: &mut bool) -> Option<usize> {
    let n = name.trim();
    if n.is_empty() {
        return None;
    }
    if let Ok(i) = n.parse::<usize>() {
        if i >= 1 && i <= wb.links.len() {
            return Some(i - 1);
        }
    }
    if !n.as_bytes().iter().any(|&b| b == b'/' || b == b'\\' || b == b':') {
        if let Some(pos) = wb
            .links
            .iter()
            .position(|l| link_file_name_matches_ci(l, n, n))
        {
            return Some(pos);
        }
    }
    *depends_on_full_path = true;
    resolve_book(wb, n)
}

fn mark_wb_ext_dyn_sheets(
    wb: &Workbook,
    node: &crate::formula::Node,
    filters: &mut [BookFilter],
    depends_on_full_path: &mut bool,
) {
    use crate::formula::Node;
    match node {
        Node::Ref(re) | Node::Spill(re) => {
            if let Some(bk) = re.book.as_deref()
                && let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path)
            {
                if let (Some(s1), Some(s2)) = (&re.sheet, &re.sheet2) {
                    filters[li].add_three_d(s1, s2, (0, 0, 1_048_575, 16_383));
                } else {
                    filters[li].add_sheet_rect(re.sheet.as_deref(), (0, 0, 1_048_575, 16_383));
                }
            }
        }
        Node::Range(a, b) => {
            if let Some(bk) = a.book.as_deref().or(b.book.as_deref())
                && let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path)
            {
                let rep = if a.sheet2.is_some() { a } else { b };
                if let (Some(s1), Some(s2)) = (&rep.sheet, &rep.sheet2) {
                    filters[li].add_three_d(s1, s2, (0, 0, 1_048_575, 16_383));
                } else {
                    let sh = a.sheet.as_deref().or(b.sheet.as_deref());
                    filters[li].add_sheet_rect(sh, (0, 0, 1_048_575, 16_383));
                }
            }
        }
        Node::ScopedName { book: Some(bk), .. } => {
            if let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path) {
                filters[li].any_ref = true;
                filters[li].fallback_all = true;
            }
        }
        Node::Func(_, args) => {
            for a in args {
                mark_wb_ext_dyn_sheets(wb, a, filters, depends_on_full_path);
            }
        }
        Node::Union(items) => {
            for item in items {
                mark_wb_ext_dyn_sheets(wb, item, filters, depends_on_full_path);
            }
        }
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
            mark_wb_ext_dyn_sheets(wb, x, filters, depends_on_full_path);
        }
        Node::Binary(_, l, r) | Node::Intersect(l, r) | Node::DynRange(l, r) => {
            mark_wb_ext_dyn_sheets(wb, l, filters, depends_on_full_path);
            mark_wb_ext_dyn_sheets(wb, r, filters, depends_on_full_path);
        }
        _ => {}
    }
}

fn walk_wb_ext_node(
    wb: &Workbook,
    node: &crate::formula::Node,
    filters: &mut [BookFilter],
    depends_on_full_path: &mut bool,
) {
    use crate::formula::Node;
    match node {
        Node::Ref(re) => {
            if let Some(bk) = re.book.as_deref() {
                if let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path) {
                    if re.row >= 0 && re.col >= 0 {
                        let (r, c) = (re.row as u32, re.col as u32);
                        if let (Some(s1), Some(s2)) = (&re.sheet, &re.sheet2) {
                            filters[li].add_three_d(s1, s2, (r, c, r, c));
                        } else {
                            filters[li].add_sheet_rect(re.sheet.as_deref(), (r, c, r, c));
                        }
                    }
                }
            }
        }
        Node::Spill(re) => {
            if let Some(bk) = re.book.as_deref() {
                if let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path) {
                    let r = re.row.max(0) as u32;
                    let c = re.col.max(0) as u32;
                    filters[li].add_sheet_rect(re.sheet.as_deref(), (r, c, 1_048_575, 16_383));
                }
            }
        }
        Node::Range(a, b) => {
            if let Some(bk) = a.book.as_deref().or(b.book.as_deref()) {
                if let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path) {
                    let rect = (
                        a.row.min(b.row).max(0) as u32,
                        a.col.min(b.col).max(0) as u32,
                        a.row.max(b.row).max(0) as u32,
                        a.col.max(b.col).max(0) as u32,
                    );
                    let rep = if a.sheet2.is_some() { a } else { b };
                    if let (Some(s1), Some(s2)) = (&rep.sheet, &rep.sheet2) {
                        filters[li].add_three_d(s1, s2, rect);
                    } else {
                        let sh = a.sheet.as_deref().or(b.sheet.as_deref());
                        filters[li].add_sheet_rect(sh, rect);
                    }
                }
            }
        }
        Node::ScopedName { book: Some(bk), sheet, name } => {
            if let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path) {
                filters[li].add_name(sheet.as_deref(), name);
            }
        }
        Node::Union(items) => {
            for item in items {
                walk_wb_ext_node(wb, item, filters, depends_on_full_path);
            }
        }
        Node::Intersect(a, b) => {
            walk_wb_ext_node(wb, a, filters, depends_on_full_path);
            walk_wb_ext_node(wb, b, filters, depends_on_full_path);
        }
        Node::DynRange(a, b) => {
            walk_wb_ext_node(wb, a, filters, depends_on_full_path);
            walk_wb_ext_node(wb, b, filters, depends_on_full_path);
            mark_wb_ext_dyn_sheets(wb, a, filters, depends_on_full_path);
            mark_wb_ext_dyn_sheets(wb, b, filters, depends_on_full_path);
        }
        Node::Func(name, args) => {
            let amounts = if name == "SUMIF" || name == "AVERAGEIF" {
                crate::formula::sumif_amount_range(args)
            } else {
                None
            };
            if name == "OFFSET" {
                if let Some(Node::Ref(re) | Node::Range(re, _)) = args.first() {
                    if let Some(bk) = re.book.as_deref() {
                        if let Some(li) = resolve_book_tracking(wb, bk, depends_on_full_path) {
                            filters[li].add_sheet_rect(re.sheet.as_deref(), (0, 0, 1_048_575, 16_383));
                        }
                    }
                }
            }
            for (i, a) in args.iter().enumerate() {
                let r = if i == 2 { amounts.as_ref().unwrap_or(a) } else { a };
                walk_wb_ext_node(wb, r, filters, depends_on_full_path);
            }
        }
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
            walk_wb_ext_node(wb, x, filters, depends_on_full_path)
        }
        Node::Binary(_, l, r) => {
            walk_wb_ext_node(wb, l, filters, depends_on_full_path);
            walk_wb_ext_node(wb, r, filters, depends_on_full_path);
        }
        _ => {}
    }
}

#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let nlen = needle_lower.len();
    for i in 0..=haystack.len() - nlen {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + nlen]
                .iter()
                .zip(needle_lower)
                .all(|(&a, &b)| a.to_ascii_lowercase() == b)
        {
            return true;
        }
    }
    false
}

struct LinkNameMatcher {
    lower: String,
    is_ascii: bool,
    /// Longest contiguous substring of caseless non-ASCII chars (e.g. CJK ideographs)
    /// allowing zero-allocation pre-filtering of local cross-sheet formulas.
    caseless_anchor: Option<String>,
}

impl LinkNameMatcher {
    fn new(lower: String) -> Self {
        let is_ascii = lower.is_ascii();
        let caseless_anchor = if is_ascii {
            None
        } else {
            let mut best: Option<&str> = None;
            let mut run_start: Option<usize> = None;
            for (idx, ch) in lower.char_indices() {
                // Only select code points that are strictly caseless AND invariant across
                // NFC/NFD (so decomposed Kana/Hangul formulas never false-negative the prefilter).
                if crate::path_norm::is_nfc_nfd_invariant_caseless_char(ch) {
                    run_start.get_or_insert(idx);
                } else if let Some(st) = run_start.take() {
                    let cand = &lower[st..idx];
                    if best.is_none_or(|b| cand.len() > b.len()) {
                        best = Some(cand);
                    }
                }
            }
            if let Some(st) = run_start {
                let cand = &lower[st..];
                if best.is_none_or(|b| cand.len() > b.len()) {
                    best = Some(cand);
                }
            }
            best.map(str::to_owned)
        };
        Self {
            lower,
            is_ascii,
            caseless_anchor,
        }
    }
}

fn build_link_matchers(wb: &Workbook) -> Vec<LinkNameMatcher> {
    wb.links
        .iter()
        .map(|l| l.file_name().to_lowercase())
        .filter(|s| !s.is_empty())
        .map(LinkNameMatcher::new)
        .collect()
}

#[inline]
fn formula_mentions_any_link_name(prefix: &str, matchers: &[LinkNameMatcher]) -> bool {
    if matchers.is_empty() {
        return false;
    }
    let f_bytes = prefix.as_bytes();
    let mut non_ascii_lower: Option<String> = None;
    for m in matchers {
        if m.is_ascii {
            if contains_ascii_ci(f_bytes, m.lower.as_bytes()) {
                return true;
            }
        } else {
            if let Some(anchor) = m.caseless_anchor.as_deref() {
                if !prefix.contains(anchor) {
                    continue;
                }
            }
            let lowered = non_ascii_lower
                .get_or_insert_with(|| crate::path_norm::normalize_nfc(prefix).to_lowercase());
            if lowered.contains(m.lower.as_str()) {
                return true;
            }
        }
    }
    false
}

/// Zero-allocation fast detector matching `book_tokens(f).iter().any(|t| t.bracketed)`.
fn has_bracketed_book_token(formula: &str) -> bool {
    let bytes = formula.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = crate::refs::quoted_end(bytes, i, b'"'),
            b'\'' => {
                let end = crate::refs::quoted_end(bytes, i, b'\'');
                if let Some(after_bang) =
                    crate::refs::consume_quoted_ext_qualifier(bytes, formula, i)
                {
                    if let Some(open) = formula[i..end].find('[')
                        && formula[i + open + 1..end].contains(']')
                    {
                        return true;
                    }
                    i = after_bang;
                } else if bytes.get(end) == Some(&b'!') {
                    i = end + 1;
                } else {
                    i = end;
                }
            }
            b'[' => {
                if let Some(after_bang) = crate::refs::consume_ext_qualifier(bytes, i)
                    && formula[i + 1..after_bang].contains(']')
                {
                    return true;
                }
                let mut depth = 1usize;
                i += 1;
                while i < bytes.len() && depth != 0 {
                    match bytes[i] {
                        b'\'' if i + 1 < bytes.len() => i += 1,
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    false
}

#[inline]
fn formula_may_mention_link(
    f: &str,
    matchers: &[LinkNameMatcher],
    all_matchers_have_dot: bool,
) -> bool {
    let bytes = f.as_bytes();
    let Some(last_bang) = bytes.iter().rposition(|&b| b == b'!') else {
        return false;
    };
    let prefix = &f[..last_bang];
    let has_bracket_before_bang = bytes[..last_bang].contains(&b'[');
    if !has_bracket_before_bang {
        if (all_matchers_have_dot && !bytes[..last_bang].contains(&b'.'))
            || !formula_mentions_any_link_name(prefix, matchers)
        {
            return false;
        }
    } else if !has_bracketed_book_token(f)
        && ((all_matchers_have_dot && !bytes[..last_bang].contains(&b'.'))
            || !formula_mentions_any_link_name(prefix, matchers))
    {
        return false;
    }
    true
}

fn scan_formula_for_links(
    wb: &Workbook,
    row: u32,
    col: u32,
    f: &str,
    matchers: &[LinkNameMatcher],
    all_matchers_have_dot: bool,
    filters: &mut [BookFilter],
    depends_on_full_path: &mut bool,
) {
    // All external workbook references (refs, ranges, spills, scoped names) contain `!`.
    // Rejecting formulas without `!` up front avoids scanning local formulas and Excel Table refs like `=Table1[Amount]`.
    if !formula_may_mention_link(f, matchers, all_matchers_have_dot) {
        return;
    }
    let raw = f.strip_prefix('=').unwrap_or(f);
    if crate::formula::with_compiled_node(raw, row, col, |node| {
        walk_wb_ext_node(wb, node, filters, depends_on_full_path);
    })
    .is_err()
    {
        for tok in books_in_formula(f) {
            if let Some(li) = resolve_book_tracking(wb, &tok, depends_on_full_path) {
                filters[li].any_ref = true;
                filters[li].fallback_all = true;
            }
        }
    }
}

fn links_full_signature(wb: &Workbook) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    wb.links.len().hash(&mut h);
    for l in &wb.links {
        l.target.hash(&mut h);
        l.abs.hash(&mut h);
    }
    h.finish()
}

/// Stable signature over link count and case-insensitive link filenames so resolving
/// `link.abs` against an open tab does not needlessly bust per-sheet formula filter caches
/// when no formula in that sheet depended on full target/abs paths. If duplicate link
/// filenames exist, falls back to the full `(target, abs)` signature.
fn links_signature(wb: &Workbook) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut names: Vec<String> = Vec::with_capacity(wb.links.len());
    let mut has_dup = false;
    for l in &wb.links {
        let nm = l.file_name().to_lowercase();
        if nm.is_empty() || names.iter().any(|prev| prev == &nm) {
            has_dup = true;
        }
        names.push(nm);
    }
    if has_dup {
        return links_full_signature(wb);
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    wb.links.len().hash(&mut h);
    for nm in &names {
        nm.hash(&mut h);
    }
    h.finish()
}

const SHEET_LINK_FILTER_CACHE_CAP: usize = 1024;
const AUX_LINK_FILTER_CACHE_CAP: usize = 512;

type SheetLinkFilterKey = (u64, u64, u64);

struct SheetLinkFilterEntry {
    full_sig: u64,
    depends_on_full_path: bool,
    tick: u64,
    filters: Option<Vec<BookFilter>>,
}

struct SheetLinkFilterCache {
    next_tick: u64,
    entries: HashMap<SheetLinkFilterKey, SheetLinkFilterEntry>,
}

impl SheetLinkFilterCache {
    fn new() -> Self {
        Self {
            next_tick: 1,
            entries: HashMap::with_capacity(128),
        }
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = (&SheetLinkFilterKey, &SheetLinkFilterEntry)> {
        self.entries.iter()
    }

    fn get_hit(
        &mut self,
        key: &SheetLinkFilterKey,
        full_sig: u64,
    ) -> Option<&Option<Vec<BookFilter>>> {
        let tick = self.next_tick;
        let entry = self.entries.get_mut(key)?;
        if entry.depends_on_full_path && entry.full_sig != full_sig {
            return None;
        }
        self.next_tick = tick.wrapping_add(1);
        entry.tick = tick;
        Some(&entry.filters)
    }

    fn insert(
        &mut self,
        key: SheetLinkFilterKey,
        full_sig: u64,
        depends_on_full_path: bool,
        filters: Option<Vec<BookFilter>>,
    ) {
        if !self.entries.contains_key(&key) && self.entries.len() >= SHEET_LINK_FILTER_CACHE_CAP {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.tick)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&evict_key);
            }
        }
        let tick = self.next_tick;
        self.next_tick = tick.wrapping_add(1);
        self.entries.insert(
            key,
            SheetLinkFilterEntry {
                full_sig,
                depends_on_full_path,
                tick,
                filters,
            },
        );
    }
}

fn sheet_link_filter_cache() -> &'static std::sync::Mutex<SheetLinkFilterCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<SheetLinkFilterCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(SheetLinkFilterCache::new()))
}

type AuxLinkFilterKey = (u64, u64, u64);
type AuxLinkFilterCache =
    std::collections::VecDeque<(AuxLinkFilterKey, u64, bool, Option<Vec<BookFilter>>)>;

fn aux_link_filter_cache() -> &'static std::sync::Mutex<AuxLinkFilterCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<AuxLinkFilterCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::with_capacity(64)))
}

#[cfg(test)]
static SHEET_FORMULA_SCAN_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[inline]
fn for_each_dv_cf_bang_formula<'a>(sheet: &'a crate::model::Sheet, mut visit: impl FnMut(&'a str)) {
    for dv in &sheet.dv {
        if dv.f1.as_bytes().contains(&b'!')
            && !(dv.kind == crate::dv::DvKind::List && crate::dv::inline_list_literal(&dv.f1).is_some()) {
            visit(&dv.f1);
        }
        if dv.f2.as_bytes().contains(&b'!')
            && !(dv.kind == crate::dv::DvKind::List && crate::dv::inline_list_literal(&dv.f2).is_some()) {
            visit(&dv.f2);
        }
    }
    for block in &sheet.cf.blocks {
        for rule in &block.rules {
            match &rule.kind {
                crate::cf::CfKind::CellIs { a, b, .. } => {
                    if a.as_bytes().contains(&b'!') {
                        visit(a);
                    }
                    if b.as_bytes().contains(&b'!') {
                        visit(b);
                    }
                }
                crate::cf::CfKind::Expr { formula, .. } => {
                    if formula.as_bytes().contains(&b'!') {
                        visit(formula);
                    }
                }
                crate::cf::CfKind::Scale { points } => {
                    for (c, _) in points {
                        if !c.formula.is_empty() && c.formula.as_bytes().contains(&b'!') {
                            visit(&c.formula);
                        }
                    }
                }
                crate::cf::CfKind::Bar { min, max, .. } => {
                    if !min.formula.is_empty() && min.formula.as_bytes().contains(&b'!') {
                        visit(&min.formula);
                    }
                    if !max.formula.is_empty() && max.formula.as_bytes().contains(&b'!') {
                        visit(&max.formula);
                    }
                }
                crate::cf::CfKind::IconSet { thresholds, .. } => {
                    for c in thresholds {
                        if !c.formula.is_empty() && c.formula.as_bytes().contains(&b'!') {
                            visit(&c.formula);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn aux_formula_key<'a>(lsig: u64, mut for_each: impl FnMut(&mut dyn FnMut(&'a str))) -> Option<AuxLinkFilterKey> {
    use std::hash::{Hash, Hasher};
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    0x9e37_79b9_7f4a_7c15u64.hash(&mut h2);
    let mut count = 0usize;
    for_each(&mut |s: &'a str| {
        count += 1;
        s.len().hash(&mut h1);
        s.hash(&mut h1);
        s.hash(&mut h2);
        count.hash(&mut h2);
    });
    if count == 0 {
        return None;
    }
    count.hash(&mut h1);
    Some((lsig, h1.finish(), h2.finish()))
}

fn merge_cached_aux_formulas(
    wb: &Workbook,
    key: AuxLinkFilterKey,
    full_sig: u64,
    link_matchers: &mut Option<Vec<LinkNameMatcher>>,
    filters: &mut [BookFilter],
    scan: impl FnOnce(&[LinkNameMatcher], &mut [BookFilter], &mut bool),
) {
    let cached = if let Ok(mut guard) = aux_link_filter_cache().lock() {
        if let Some(pos) = guard.iter().position(|(k, fs, dep, _)| {
            *k == key && (!*dep || *fs == full_sig)
        }) {
            let entry = guard.remove(pos).unwrap();
            let val = entry.3.clone();
            guard.push_back(entry);
            Some(val)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(cached_opt) = cached {
        if let Some(aux_filters) = cached_opt {
            for (dst, src) in filters.iter_mut().zip(&aux_filters) {
                dst.merge_from(src);
            }
        }
        return;
    }
    let matchers = link_matchers.get_or_insert_with(|| build_link_matchers(wb));
    let mut aux_filters = vec![BookFilter::default(); wb.links.len()];
    let mut depends_on_full_path = false;
    scan(matchers, &mut aux_filters, &mut depends_on_full_path);
    let any = aux_filters.iter().any(|bf| bf.any_ref);
    if any {
        for (dst, src) in filters.iter_mut().zip(&aux_filters) {
            dst.merge_from(src);
        }
    }
    if let Ok(mut guard) = aux_link_filter_cache().lock() {
        if let Some(pos) = guard.iter().position(|(k, _, _, _)| *k == key) {
            guard.remove(pos);
        }
        while guard.len() >= AUX_LINK_FILTER_CACHE_CAP {
            guard.pop_front();
        }
        guard.push_back((key, full_sig, depends_on_full_path, any.then_some(aux_filters)));
    }
}

/// 扫描工作簿内全部公式与名称，提取每个外部链接实际被引用的工作表与单元格范围。
pub fn build_book_filters(wb: &Workbook) -> Vec<BookFilter> {
    let mut filters = vec![BookFilter::default(); wb.links.len()];
    if filters.is_empty() {
        return filters;
    }
    let lsig = links_signature(wb);
    let full_sig = links_full_signature(wb);
    let mut link_matchers: Option<Vec<LinkNameMatcher>> = None;

    // 1. Batch-probe per-sheet formula cache under a single lock acquisition (O(1) hash lookup
    //    keyed by `(sheet.identity, formula_revision, links_signature)`).
    let mut missed_sheets: Vec<(usize, SheetLinkFilterKey)> = Vec::new();
    {
        let mut guard_opt = sheet_link_filter_cache().lock().ok();
        for (si, sheet) in wb.sheets.iter().enumerate() {
            if !sheet.has_formulas() {
                continue;
            }
            let cache_key = (sheet.identity, sheet.formula_revision(), lsig);
            let hit = if let Some(guard) = guard_opt.as_mut() {
                if let Some(cached_opt) = guard.get_hit(&cache_key, full_sig) {
                    if let Some(sheet_filters) = cached_opt.as_ref() {
                        for (dst, src) in filters.iter_mut().zip(sheet_filters) {
                            dst.merge_from(src);
                        }
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !hit {
                missed_sheets.push((si, cache_key));
            }
        }
    }

    // 2. Scan only missed sheets without holding the global cache lock.
    if !missed_sheets.is_empty() {
        let matchers = link_matchers.get_or_insert_with(|| build_link_matchers(wb));
        let all_matchers_have_dot =
            !matchers.is_empty() && matchers.iter().all(|m| m.lower.contains('.'));
        let mut computed: Vec<(SheetLinkFilterKey, bool, Option<Vec<BookFilter>>)> =
            Vec::with_capacity(missed_sheets.len());
        for (si, cache_key) in missed_sheets {
            let sheet = &wb.sheets[si];
            #[cfg(test)]
            SHEET_FORMULA_SCAN_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut sheet_filters = vec![BookFilter::default(); wb.links.len()];
            let mut depends_on_full_path = false;
            // Inspect each shared formula template ONCE via `master_arc()` so 100k local cross-sheet
            // shared formulas (e.g. `=VLOOKUP(A2, Sheet2!$A:$D, 3, 0)`) skip without calling `fr.as_cow()`.
            let mut shared_tmpl_may_ref: crate::formula::fxhash::FxHashMap<usize, bool> =
                Default::default();
            let mut arc_no_link: crate::formula::fxhash::FxHashSet<usize> = Default::default();
            for (cref, view) in sheet.formula_cells() {
                if let Some(fr) = view.formula_ref() {
                    if !fr.contains_bang() {
                        continue;
                    }
                    match fr {
                        crate::store::FormulaRef::Shared { template, .. } => {
                            let master = template.master_arc();
                            let ptr = std::sync::Arc::as_ptr(master) as *const () as usize;
                            let may_ref = *shared_tmpl_may_ref.entry(ptr).or_insert_with(|| {
                                formula_may_mention_link(master, matchers, all_matchers_have_dot)
                            });
                            if !may_ref {
                                continue;
                            }
                        }
                        crate::store::FormulaRef::Arc(arc) => {
                            let ptr = std::sync::Arc::as_ptr(arc) as *const () as usize;
                            if arc_no_link.contains(&ptr) {
                                continue;
                            }
                            if !formula_may_mention_link(arc, matchers, all_matchers_have_dot) {
                                arc_no_link.insert(ptr);
                                continue;
                            }
                        }
                    }
                    #[cfg(test)]
                    BUILD_FILTERS_COW_CALLS.with(|c| c.set(c.get() + 1));
                    let f = fr.as_cow();
                    scan_formula_for_links(
                        wb,
                        cref.row,
                        cref.col,
                        f.as_ref(),
                        matchers,
                        all_matchers_have_dot,
                        &mut sheet_filters,
                        &mut depends_on_full_path,
                    );
                }
            }
            let any = sheet_filters.iter().any(|bf| bf.any_ref);
            if any {
                for (dst, src) in filters.iter_mut().zip(&sheet_filters) {
                    dst.merge_from(src);
                }
            }
            computed.push((cache_key, depends_on_full_path, any.then_some(sheet_filters)));
        }
        if let Ok(mut guard) = sheet_link_filter_cache().lock() {
            for (key, depends_on_full_path, item_filters) in computed {
                guard.insert(key, full_sig, depends_on_full_path, item_filters);
            }
        }
    }

    // 3. DV / CF formulas: fast-skip sheets with no '!' in any DV/CF formula; cache bang-formula results.
    for sheet in &wb.sheets {
        if sheet.dv.is_empty() && sheet.cf.blocks.is_empty() {
            continue;
        }
        if let Some(aux_key) = aux_formula_key(lsig, |cb| for_each_dv_cf_bang_formula(sheet, cb)) {
            merge_cached_aux_formulas(
                wb,
                aux_key,
                full_sig,
                &mut link_matchers,
                &mut filters,
                |matchers, out, dep| {
                    let all_dot = !matchers.is_empty() && matchers.iter().all(|m| m.lower.contains('.'));
                    for_each_dv_cf_bang_formula(sheet, |f| {
                        scan_formula_for_links(wb, 0, 0, f, matchers, all_dot, out, dep);
                    });
                },
            );
        }
    }

    // 4. Workbook defined names: fast-skip when no name refers contains '!'; cache otherwise.
    if !wb.names.is_empty()
        && let Some(aux_key) = aux_formula_key(lsig, |cb| {
            for (_, _, refers) in &wb.names {
                if refers.as_bytes().contains(&b'!') {
                    cb(refers);
                }
            }
        })
    {
        merge_cached_aux_formulas(
            wb,
            aux_key,
            full_sig,
            &mut link_matchers,
            &mut filters,
            |matchers, out, dep| {
                let all_dot = !matchers.is_empty() && matchers.iter().all(|m| m.lower.contains('.'));
                for (_, _, refers) in &wb.names {
                    if refers.as_bytes().contains(&b'!') {
                        scan_formula_for_links(wb, 0, 0, refers, matchers, all_dot, out, dep);
                    }
                }
            },
        );
    }

    filters
}

/// 判断新读取的受限缓存与现有 `link` 在被引用区域、三维表区间及被引用名称上是否确实发生变化。
pub fn link_differs_on_filter(
    link: &ExternalBook,
    bf: &BookFilter,
    new_sheets: &[String],
    new_vals: &BTreeMap<(usize, u32, u32), Value>,
    new_dnames: &[(String, Option<usize>, String)],
) -> bool {
    // Legacy callers cannot distinguish missing metadata from an empty list.
    snapshot_differs_on_filter(
        link,
        bf,
        new_sheets,
        new_vals,
        (!new_dnames.is_empty()).then_some(new_dnames),
    )
}

/// None means that the source did not supply a name table. Some(&[]) is an
/// observed empty list, including deletion of the last referenced name.
pub fn snapshot_differs_on_filter(
    link: &ExternalBook,
    bf: &BookFilter,
    new_sheets: &[String],
    new_vals: &BTreeMap<(usize, u32, u32), Value>,
    names: Option<&[(String, Option<usize>, String)]>,
) -> bool {
    if !bf.any_ref {
        return false;
    }
    let effective_dnames = names.unwrap_or(&link.defined_names);
    for (scope, name) in &bf.names {
        let old = filtered_name(&link.sheets, &link.defined_names, scope.as_deref(), name);
        let new = filtered_name(new_sheets, effective_dnames, scope.as_deref(), name);
        if old != new {
            return true;
        }
    }
    // 三维引用需要感知首尾之间工作表增删或重排（如 SHEETS([1]First:Third!A1)）
    for (s1, s2, _) in &bf.three_d {
        let span_of = |list: &[String]| -> Option<Vec<String>> {
            let a = find_sheet_slot(list, s1)?;
            let b = find_sheet_slot(list, s2)?;
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            Some(list[lo..=hi].to_vec())
        };
        if span_of(&link.sheets) != span_of(new_sheets) {
            return true;
        }
    }
    let old_resolved = bf.resolve(&link.sheets, &link.defined_names);
    let new_resolved = bf.resolve(new_sheets, effective_dnames);
    // 若被引用的表在外部工作簿中的槽位序号变了（如前面插入了新表），需要同步重写
    if old_resolved.by_slot != new_resolved.by_slot {
        return true;
    }
    let new_resolved = new_resolved.probe();
    let old_resolved = old_resolved.probe();
    for (&k, v) in new_vals.iter() {
        if new_resolved.includes_cell(k.0, k.1, k.2) && link.cache.get(&k) != Some(v) {
            return true;
        }
    }
    for (&k, _) in link.cache.iter() {
        if old_resolved.includes_cell(k.0, k.1, k.2) && !new_vals.contains_key(&k) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------- 写缓存

/// 把刷新过的链接缓存写回 externalLink 部件（仅写入本工作簿实际引用的单元格，对标 Excel/WPS 杜绝体积暴涨）
pub fn write_cache_for_wb(path: &Path, wb: &Workbook) -> Result<usize> {
    if !wb.links.iter().any(|l| l.refreshed && !l.part.is_empty()) {
        return Ok(0);
    }
    let filters = build_book_filters(wb);
    write_cache_inner(path, &wb.links, Some(&filters))
}

/// 把刷新过的链接缓存写回 externalLink 部件（没刷新的一个字节都不动）
pub fn write_cache(path: &Path, links: &[ExternalBook]) -> Result<usize> {
    write_cache_inner(path, links, None)
}

fn write_cache_inner(
    path: &Path,
    links: &[ExternalBook],
    filters: Option<&[BookFilter]>,
) -> Result<usize> {
    let mut n = 0;
    for (i, l) in links.iter().enumerate() {
        if !l.refreshed || l.part.is_empty() {
            continue;
        }
        let Some(bytes) = crate::patch::stage_read_part(path, &l.part) else {
            continue;
        };
        let xml = crate::xlsx::sheets::decode_xml_part(bytes, &l.part)?;
        let resolved = filters
            .and_then(|fs| fs.get(i))
            .map(|bf| bf.resolve(&l.sheets, &l.defined_names));
        let new = replace_sheet_data_filtered(&xml, l, resolved.as_ref());
        if new != xml {
            crate::patch::append_entry(path, &l.part, new.as_bytes())
                .with_context(|| format!("写回 {} 失败", l.part))?;
            n += 1;
        }
    }
    Ok(n)
}

pub fn replace_sheet_data(xml: &str, link: &ExternalBook) -> String {
    replace_sheet_data_filtered(xml, link, None)
}

fn replace_sheet_data_filtered(
    xml: &str,
    link: &ExternalBook,
    filter: Option<&ResolvedFilter>,
) -> String {
    if let Some(updated)=package::update_cache(xml,link,filter){return updated;}
    let mut out_xml = xml.to_string();
    if !link.sheets.is_empty() && out_xml.contains("<sheetNames") {
        let names: String = link
            .sheets
            .iter()
            .map(|s| format!("<sheetName val=\"{}\"/>", crate::xml_text::attr_any_quote(s)))
            .collect();
        out_xml = replace_or_insert_block(
            &out_xml,
            "sheetNames",
            &format!("<sheetNames>{names}</sheetNames>"),
            &["<definedNames", "<sheetDataSet", "</externalBook>"],
        );
    }
    let dnames = defined_names_xml(link);
    if !dnames.is_empty() || out_xml.contains("<definedNames") {
        out_xml = replace_or_insert_block(
            &out_xml,
            "definedNames",
            &dnames,
            &["<sheetDataSet", "</externalBook>"],
        );
    }
    let body = sheet_data_xml_filtered(link, filter);
    replace_or_insert_block(&out_xml, "sheetDataSet", &body, &["</externalBook>"])
}

fn replace_or_insert_block(xml: &str, tag: &str, replacement: &str, anchors: &[&str]) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    if let Some(start) = xml.find(&open) {
        let after = &xml[start..];
        let end = if let Some(i) = after.find(&close) {
            Some(start + i + close.len())
        } else {
            after.find("/>").map(|i| start + i + 2)
        };
        if let Some(end) = end {
            let mut out = String::with_capacity(xml.len() + replacement.len());
            out.push_str(&xml[..start]);
            out.push_str(replacement);
            out.push_str(&xml[end..]);
            return out;
        }
    }
    if replacement.is_empty() {
        return xml.to_string();
    }
    for anc in anchors {
        if let Some(i) = xml.find(anc) {
            let mut out = String::with_capacity(xml.len() + replacement.len());
            out.push_str(&xml[..i]);
            out.push_str(replacement);
            out.push_str(&xml[i..]);
            return out;
        }
    }
    xml.to_string()
}

fn defined_names_xml(link: &ExternalBook) -> String {
    if link.defined_names.is_empty() {
        return String::new();
    }
    let mut out = String::from("<definedNames>");
    for (nm, sid, refers) in &link.defined_names {
        out.push_str("<definedName name=\"");
        out.push_str(&crate::xml_text::attr_any_quote(nm));
        out.push('"');
        if !refers.is_empty() {
            out.push_str(" refersTo=\"");
            out.push_str(&crate::xml_text::attr_any_quote(refers));
            out.push('"');
        }
        if let Some(id) = sid {
            out.push_str(&format!(" sheetId=\"{id}\""));
        }
        out.push_str("/>");
    }
    out.push_str("</definedNames>");
    out
}

fn sheet_data_xml_filtered(link: &ExternalBook, filter: Option<&ResolvedFilter>) -> String {
    // link.cache 本身已是 BTreeMap<(usize, u32, u32), Value>，天然按 (sheetId, row, col) 严格升序排列：
    // 落盘时仅输出当前工作簿实际引用的单元格，对标 Excel/WPS 行为，彻底杜绝将数万行未引用外部数据内嵌进包内。
    let est = match filter {
        Some(f) if !f.fallback_all => link.cache.len().min(512),
        _ => link.cache.len().min(4096),
    };
    let mut out = String::with_capacity(32 + est * 36);
    out.push_str("<sheetDataSet>");
    let mut cur_sid: Option<usize> = None;
    let mut cur_row: Option<u32> = None;
    let membership = filter.map(ResolvedFilter::probe);
    for (&(sid, r, c), v) in link.cache.iter() {
        if matches!(v, Value::Empty) {
            continue;
        }
        if let Some(rf) = &membership {
            if !rf.includes_cell(sid, r, c) {
                continue;
            }
        }
        if cur_sid != Some(sid) {
            if cur_row.take().is_some() {
                out.push_str("</row>");
            }
            if cur_sid.is_some() {
                out.push_str("</sheetData>");
            }
            use std::fmt::Write as _;
            let _ = write!(out, "<sheetData sheetId=\"{sid}\">");
            cur_sid = Some(sid);
        }
        if cur_row != Some(r) {
            if cur_row.is_some() {
                out.push_str("</row>");
            }
            use std::fmt::Write as _;
            let _ = write!(out, "<row r=\"{}\">", r + 1);
            cur_row = Some(r);
        }
        push_cell_xml(&mut out, r, c, v);
    }
    if cur_row.is_some() {
        out.push_str("</row>");
    }
    if cur_sid.is_none() {
        // Excel refuses the whole file when `sheetDataSet` has no child.
        return String::new();
    }
    out.push_str("</sheetData></sheetDataSet>");
    out
}

fn push_col_letters(out: &mut String, c: u32) {
    let mut buf = [0u8; 8];
    let mut idx = 8usize;
    let mut n = c + 1;
    while n > 0 {
        idx -= 1;
        buf[idx] = b'A' + ((n - 1) % 26) as u8;
        n = (n - 1) / 26;
    }
    if let Ok(s) = std::str::from_utf8(&buf[idx..]) {
        out.push_str(s);
    }
}

fn push_cell_xml(out: &mut String, r: u32, c: u32, v: &Value) {
    use std::fmt::Write as _;
    match v {
        Value::Number(n) => {
            out.push_str("<cell r=\"");
            push_col_letters(out, c);
            let _ = write!(out, "{}\"><v>{}</v></cell>", r + 1, crate::model::format_number(*n));
        }
        Value::Text(t) => {
            out.push_str("<cell r=\"");
            push_col_letters(out, c);
            let _ = write!(out, "{}\" t=\"str\"><v>", r + 1);
            crate::xml_text::push_xstring_text(out, t);
            out.push_str("</v></cell>");
        }
        Value::Bool(b) => {
            out.push_str("<cell r=\"");
            push_col_letters(out, c);
            let _ = write!(out, "{}\" t=\"b\"><v>{}</v></cell>", r + 1, if *b { 1 } else { 0 });
        }
        Value::Error(e) => {
            out.push_str("<cell r=\"");
            push_col_letters(out, c);
            let _ = write!(out, "{}\" t=\"e\"><v>{}</v></cell>", r + 1, e.text());
        }
        Value::Empty => {}
    }
}

// ---------------------------------------------------------------- 补部件

/// 按工作簿实际引用的范围补齐新建的 externalLink 部件。
pub fn ensure_parts_for_wb(path: &Path, wb: &Workbook) -> Result<usize> {
    ensure_parts_inner(path, &wb.links, Some(wb))
}

/// 让包里的 externalLink 部件与 `wb.links` 对齐（用户手输新工作簿、或界面上加了链接）。
///
/// 只补缺的：已有部件、已有关系、已有 Override 都不动；`<externalReferences>`
/// 只在条目数/顺序对不上时才整段重写。
pub fn ensure_parts(path: &Path, links: &[ExternalBook]) -> Result<usize> {
    ensure_parts_inner(path, links, None)
}

fn ensure_parts_inner(
    path: &Path,
    links: &[ExternalBook],
    wb_for_filters: Option<&Workbook>,
) -> Result<usize> {
    let Some(wb_bytes) = crate::patch::stage_read_part(path, "xl/workbook.xml") else {
        return Ok(0);
    };
    let wbxml = crate::xlsx::patch_xml_text(&wb_bytes, "xl/workbook.xml")?;
    let mut ids = Vec::with_capacity(links.len());
    let old_rels = crate::package_rels::read(path, crate::package_rels::WORKBOOK)?.unwrap_or_default();
    let mut rels = old_rels.clone();
    let mut rel_map = parse_rels(&rels);
    let ct_bytes = crate::patch::stage_read_part(path, "[Content_Types].xml").unwrap_or_default();
    let orig = crate::xlsx::patch_xml_text(&ct_bytes, "[Content_Types].xml")?;
    let mut ct = orig.to_string();
    let mut changed_parts = 0usize;
    let mut lazy_filters: Option<Vec<BookFilter>> = None;

    let previous = parse_external_ids(&wbxml);
    if links.is_empty() && previous.is_empty() && !rel_map.values().any(|(_, ty)| ty.ends_with("/externalLink")) {
        return Ok(0);
    }
    let mut existing_ct_overrides: std::collections::HashSet<String> =
        if let Ok(types) = roxmltree::Document::parse(&ct) {
            let root = types.root_element();
            root.children()
                .filter(|n| package::main_child(*n, root, "Override"))
                .filter_map(|n| n.unqualified_attr("PartName").map(str::to_owned))
                .collect()
        } else {
            std::collections::HashSet::new()
        };
    let mut reserved: std::collections::HashSet<_> = links.iter()
        .filter(|l| !l.part.is_empty()).map(|l| l.part.clone()).collect();
    for (i, link) in links.iter().enumerate() {
        let part = if link.part.is_empty() {
            // Reuse the part in this slot only when no retained link owns it.
            let mut number = i + 1;
            loop {
                let candidate = format!("xl/externalLinks/externalLink{number}.xml");
                if reserved.insert(candidate.clone()) { break candidate }
                number += 1;
            }
        } else {
            link.part.clone()
        };
        // 部件不存在就写一份（含当前被引用缓存）
        let existing_part_bytes = if link.part.is_empty() {
            None
        } else {
            crate::patch::stage_read_part(path, &part)
        };
        if existing_part_bytes.is_none() {
            let filter = wb_for_filters
                .map(|wb| lazy_filters.get_or_insert_with(|| build_book_filters(wb)))
                .and_then(|fs| fs.get(i));
            // The sheet list of a missing part is unknown. Excel refuses the file when a formula
            // names a sheet that the part does not list, so list the ones formulas use.
            let mut listed = std::borrow::Cow::Borrowed(link);
            if link.sheets.is_empty()
                && let Some(bf) = filter
            {
                let names = bf.referenced_sheet_names();
                if !names.is_empty() {
                    listed.to_mut().sheets = names;
                }
            }
            let resolved = filter.map(|bf| bf.resolve(&listed.sheets, &listed.defined_names));
            crate::patch::append_entry(path, &part, link_xml(&listed, resolved.as_ref()).as_bytes())
                .with_context(|| format!("写 {part} 失败"))?;
            let rels_name = part_rels(&part);
            crate::patch::append_entry(path, &rels_name, link_rels_xml(link).as_bytes())
                .with_context(|| format!("写 {rels_name} 失败"))?;
            changed_parts += 1;
        } else if let Some(bytes) = existing_part_bytes {
            // Preserve the rIds and unrelated relationships of imported links without parsing full sheetDataSet.
            let part_xml = crate::xlsx::sheets::decode_xml_part(bytes, &part)?;
            let (book_rid, abs_rid) = parse_link_rids(&part_xml);
            let rel_path = part_rels(&part);
            if let Some(original) = crate::patch::stage_read_part(path, &rel_path) {
                let decoded = crate::xlsx::patch_xml_text(&original, &rel_path)?;
                let xml = decoded.as_ref();
                let doc = roxmltree::Document::parse(xml)?;
                let mut result = xml.to_owned();
                let mut used_rids: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut book_rel_type: Option<String> = None;
                let root = doc.root_element();
                for node in root.children().filter(|n| n.is_element()).rev() {
                    let id = node.unqualified_attr("Id");
                    if let Some(id_val) = id {
                        used_rids.insert(id_val.to_owned());
                    }
                    if id.is_none() || (id != book_rid.as_deref() && id != abs_rid.as_deref()) {
                        continue;
                    }
                    // 沿用 package_rels::list 的兼容顺序。仅旧的无命名空间关系需要查同 Id 原生节点。
                    let native = (crate::package_rels::NS, "Relationship");
                    if !node.has_tag_name(native)
                        && (!node.has_tag_name("Relationship") || node.tag_name().namespace().is_some()
                            || root.children().any(|n| n.has_tag_name(native) && n.unqualified_attr("Id") == id))
                    {
                        continue;
                    }
                    let target = if id == book_rid.as_deref() {
                        if let Some(ty) = node.unqualified_attr("Type") {
                            book_rel_type = Some(ty.to_owned());
                        }
                        Some(normalize_ooxml_file_target(&link.target))
                    } else {
                        link.abs.as_deref().map(normalize_ooxml_file_target)
                    };
                    if let (Some(target), Some(old)) = (target, node.unqualified_attr_node("Target")) {
                        if old.value() != target.as_ref() {
                            result.replace_range(old.range_value(), &crate::xml_text::attr_any_quote(target.as_ref()));
                        }
                    }
                }
                if abs_rid.is_none()
                    && let Some(abs_raw) = link.abs.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let new_rid = (1usize..)
                        .map(|n| format!("rId{n}"))
                        .find(|cand| !used_rids.contains(cand))
                        .unwrap();
                    let rel_type = book_rel_type.as_deref().unwrap_or_else(|| {
                        if part_xml.contains("http://purl.oclc.org/ooxml/spreadsheetml/main") {
                            "http://purl.oclc.org/ooxml/officeDocument/relationships/externalLinkPath"
                        } else {
                            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath"
                        }
                    });
                    let abs_target = sanitize_new_ooxml_file_target(abs_raw);
                    let add = format!(
                        "<Relationship Id=\"{new_rid}\" Type=\"{}\" Target=\"{}\" TargetMode=\"External\"/>",
                        crate::xml_text::attr_any_quote(rel_type),
                        crate::xml_text::attr_any_quote(&abs_target)
                    );
                    package::append_package_child(&mut result, "Relationship", &add)?;
                    let updated_part = package::inject_absolute_url(&part_xml, &new_rid)?;
                    crate::patch::append_entry(path, &part, updated_part.as_bytes())?;
                }
                if result != xml { crate::patch::append_entry(path, &rel_path, result.as_bytes())?; }
            }
        }
        // workbook 级关系
        let rel_target = part.strip_prefix("xl/").unwrap_or(&part).to_string();
        let existing = rel_map
            .iter()
            .find(|(_, (t, ty))| join_part("xl", t) == part && ty.ends_with("/externalLink"))
            .map(|(id, _)| id.clone());
        let rid = match existing {
            Some(id) => id,
            None => {
                let id = crate::package_rels::next_id(rel_map.keys().map(String::as_str));
                rels = crate::package_rels::append(&rels, &[crate::package_rels::Rel::office(id.as_str(), "externalLink", rel_target.as_str())])?;
                rel_map.insert(id.clone(), (rel_target.clone(), "externalLink".into()));
                id
            }
        };
        ids.push(rid);
        // Content_Types
        let pn = format!("/{part}");
        if existing_ct_overrides.insert(pn.clone()) {
            let pn=crate::xml_text::attr_any_quote(&pn);
            let add = format!(
                "<Override PartName=\"{pn}\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml\"/>"
            );
            package::append_package_child(&mut ct,"Override",&add)?;
        }
    }

    // workbook.xml 的 <externalReferences>：数量或顺序不对才重写
    let want = ids;
    let removed: std::collections::HashSet<_> = rel_map.iter()
        .filter(|(id, (_, ty))| ty.ends_with("/externalLink") && !want.contains(id))
        .map(|(id, _)| id.as_str()).collect();
    if !removed.is_empty() {
        let dead_parts: std::collections::HashSet<_> = removed.iter()
            .map(|id| join_part("xl", &rel_map[*id].0)).filter(|p| !reserved.contains(p)).collect();
        strip_package_entries(&mut rels, "Relationship", |n| n.unqualified_attr("Id").is_some_and(|id| removed.contains(id)))?;
        strip_package_entries(&mut ct, "Override", |n| n.unqualified_attr("PartName")
            .is_some_and(|p| dead_parts.contains(p.trim_start_matches('/'))))?;
        for part in dead_parts {
            crate::patch::remove_entry(path, &part_rels(&part))?;
            crate::patch::remove_entry(path, &part)?;
        }
    }
    if previous != want {
        let new_wb = package::replace_external_refs(&wbxml,&want)?;
        crate::patch::append_entry(path, "xl/workbook.xml", new_wb.as_bytes())?;
    }
    if !rels.is_empty() {
        if rels != old_rels {
            crate::patch::append_entry(path, "xl/_rels/workbook.xml.rels", rels.as_bytes())?;
        }
    }
    if !ct.is_empty() {
        if ct != orig {
            crate::patch::append_entry(path, "[Content_Types].xml", ct.as_bytes())?;
        }
    }
    Ok(changed_parts)
}

fn link_xml(link: &ExternalBook, filter: Option<&ResolvedFilter>) -> String {
    let names: String = link
        .sheets
        .iter()
        .map(|s| format!("<sheetName val=\"{}\"/>", crate::xml_text::attr_any_quote(s)))
        .collect();
    // `sheetNames` needs at least one child. A placeholder for a missing part has none.
    let sheet_names = if names.is_empty() {
        String::new()
    } else {
        format!("<sheetNames>{names}</sheetNames>")
    };
    let dnames = defined_names_xml(link);
    let has_abs = link.abs.as_deref().is_some_and(|a| !a.trim().is_empty());
    let (ns_extra, alt_urls) = if has_abs {
        (
            " xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\" mc:Ignorable=\"xxl21\" xmlns:xxl21=\"http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021\"",
            "<xxl21:alternateUrls><xxl21:absoluteUrl r:id=\"rId2\"/></xxl21:alternateUrls>",
        )
    } else {
        ("", "")
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><externalLink xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"{ns_extra}><externalBook r:id=\"rId1\">{alt_urls}{sheet_names}{dnames}{}</externalBook></externalLink>",
        sheet_data_xml_filtered(link, filter)
    )
}

fn link_rels_xml(link: &ExternalBook) -> String {
    // The original path of a missing link part is unknown, but an empty target is invalid.
    let target = if link.target.trim().is_empty() {
        format!("missing-link-{}.xlsx", link.index).into()
    } else {
        sanitize_new_ooxml_file_target(&link.target)
    };
    use crate::package_rels::{document, Rel};
    let outside = |id, target: std::borrow::Cow<'_, str>| Rel {
        external: true,
        ..Rel::office(id, "externalLinkPath", target)
    };
    let mut links = vec![outside("rId1", target)];
    if let Some(abs) = link.abs.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        links.push(outside("rId2", sanitize_new_ooxml_file_target(abs)));
    }
    document(&links)
}

fn strip_package_entries(xml: &mut String, tag: &str, matches: impl Fn(roxmltree::Node<'_, '_>) -> bool) -> Result<()> {
    let doc = roxmltree::Document::parse(xml)?;
    let root=doc.root_element();
    let ranges: Vec<_> = root.children().filter(|n| package::main_child(*n,root,tag) && matches(*n))
        .map(|n| n.range()).collect();
    for range in ranges.into_iter().rev() { xml.replace_range(range, ""); }
    Ok(())
}

// ---------------------------------------------------------------- 刷新

pub struct RefreshReport {
    pub ok: usize,
    pub failed: Vec<(String, String)>,
}

/// 按链接里的 target 去磁盘上找文件，重读被引用表的区域填进缓存
pub fn refresh(wb: &mut Workbook) -> RefreshReport {
    let base = wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let filters = build_book_filters(wb);
    let mut rep = RefreshReport { ok: 0, failed: Vec::new() };
    for (i, link) in wb.links.iter_mut().enumerate() {
        let Some(path) = resolve_path(link, &base) else {
            rep.failed.push((label(link), "找不到文件".into()));
            continue;
        };
        let bf_opt = filters.get(i).filter(|bf| bf.any_ref);
        let mut new_sheets = link.sheets.clone();
        match load_sheet_values_filtered(&path, &mut new_sheets, bf_opt) {
            Ok((vals, dnames)) => {
                link.sheets = new_sheets;
                link.cache = ExternalCache::from_map(vals);
                if let Some(dnames) = dnames {
                    link.defined_names = dnames;
                }
                link.refreshed = true;
                rep.ok += 1;
            }
            Err(e) => rep.failed.push((label(link), format!("{e:#}"))),
        }
    }
    rep
}

/// The name assigned to a new unsaved tab cannot locate a book after it closes.
pub fn is_untitled_target(link: &ExternalBook) -> bool {
    link.abs.is_none() && matches!(link.target.trim(), "未命名" | "Untitled")
}

/// Discovery by short name is intended only for a link with no explicit path.
pub fn admits_filename_search(link: &ExternalBook) -> bool {
    let raw = link.target.trim();
    if raw.is_empty() || is_untitled_target(link) || link.abs.is_some() {
        return false;
    }
    let name = percent_decode(raw);
    !name.contains(['/', '\\', ':']) && !has_external_path_syntax(&name)
}

/// 先解析声明的相对或绝对来源。只有未限定路径的短名才允许同名查找。
pub fn resolve_link_path(wb: &Workbook, link: &ExternalBook) -> Option<PathBuf> {
    let base = wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    resolve_path(link, &base)
}

/// 带候选目录/最近文件提示的路径解析（用于桌面端全自动发现与刷新）：
/// 已有来源目录时只查明示路径。仅短名可继续匹配一级子目录、最近文件及所在目录。
pub fn resolve_link_path_with_hints(
    wb: &Workbook,
    link: &ExternalBook,
    hints: &[PathBuf],
) -> Option<PathBuf> {
    let base = wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    resolve_path_with_hints(link, &base, hints)
}

pub fn resolve_path_with_hints(
    link: &ExternalBook,
    base: &Path,
    hints: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(p) = resolve_path(link, base) {
        return Some(p);
    }
    if !admits_filename_search(link) {
        return None;
    }
    let fname = link.file_name();
    if fname.is_empty() {
        return None;
    }
    let fname_lower = fname.to_lowercase();

    // 1) 当前工作簿目录的一级子文件夹（如 `./分表/xxx.xlsx`），排除盘符根目录以防扫全盘
    if !base.as_os_str().is_empty() && base.parent().is_some() {
        if let Ok(rd) = std::fs::read_dir(base) {
            for entry in rd.flatten().take(40) {
                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    if let Some(cand) =
                        crate::path_norm::resolve_child_in_dir_nfc(&entry.path(), &fname, 256)
                    {
                        return Some(cand);
                    }
                }
            }
        }
    }

    // 2) 最近打开或同窗口已打开标签页中的精确同名文件
    for hp in hints {
        if crate::path_norm::file_name_lossy_nfc(hp)
            .is_some_and(|n| n.to_lowercase() == fname_lower)
            && hp.exists()
        {
            return Some(hp.clone());
        }
    }

    // 3) 最近打开文件所在的工作目录中存在同名源文件
    let mut seen_dirs: Vec<PathBuf> = Vec::new();
    for hp in hints {
        let Some(dir) = hp.parent() else { continue };
        if dir.parent().is_none() || seen_dirs.iter().any(|d| d == dir) {
            continue;
        }
        seen_dirs.push(dir.to_path_buf());
        if let Some(cand) = crate::path_norm::resolve_child_in_dir_nfc(dir, &fname, 256) {
            return Some(cand);
        }
    }

    None
}

/// 读取指定磁盘工作簿生成外部链接快照（供后台文件监控线程无锁调用）
pub fn load_link_snapshot(
    path: &Path,
    prev_sheets: &[String],
) -> Result<(
    Vec<String>,
    BTreeMap<(usize, u32, u32), Value>,
    Vec<(String, Option<usize>, String)>,
)> {
    load_link_snapshot_filtered(path, prev_sheets, None)
}

/// 按被引用范围读取外部链接快照：跳过未引用的工作表与单元格，大幅降低内存占用与 I/O。
pub fn load_link_snapshot_filtered(
    path: &Path,
    prev_sheets: &[String],
    filter: Option<&BookFilter>,
) -> Result<(
    Vec<String>,
    BTreeMap<(usize, u32, u32), Value>,
    Vec<(String, Option<usize>, String)>,
)> {
    let (sheets, values, names) = read_link_projection(path, prev_sheets, filter)?;
    Ok((sheets, values, names.unwrap_or_default()))
}

/// Preserve name provenance across the background worker boundary.
pub fn read_link_projection(
    path: &Path,
    prev_sheets: &[String],
    filter: Option<&BookFilter>,
) -> Result<(
    Vec<String>,
    BTreeMap<(usize, u32, u32), Value>,
    Option<Vec<(String, Option<usize>, String)>>,
)> {
    let mut sheets = prev_sheets.to_vec();
    let (vals, dnames) = load_sheet_values_filtered(path, &mut sheets, filter)?;
    Ok((sheets, vals, dnames))
}

fn strip_file_localhost(server: &str) -> Option<&str> {
    let after = server
        .as_bytes()
        .get(..9)
        .filter(|p| p.eq_ignore_ascii_case(b"localhost"))
        .map(|_| &server[9..])?;
    after.strip_prefix('/').or_else(|| after.strip_prefix('\\'))
}

/// 判断外部链接路径是否包含 UNC / 远程 URL（未经用户显式信任前不得静默探测，防 NTLM 凭据泄露与 SSRF）
pub fn is_network_or_remote_target(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with(r"\\") || t.starts_with("//") {
        return true;
    }
    let low = t.to_ascii_lowercase();
    let is_file_unc = if let Some(rest) = low.strip_prefix("file://") {
        !rest.starts_with('/')
            && !strip_file_localhost(rest).is_some_and(|local| !local.starts_with(['/', '\\']))
    } else {
        false
    };
    low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("ftp://")
        || low.starts_with("dav://")
        || low.starts_with("file:////")
        || low.starts_with(r"file:\\\\")
        || is_file_unc
}

fn has_external_path_syntax(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if is_network_or_remote_target(t) {
        return true;
    }
    let low = t.to_ascii_lowercase();
    if low.starts_with("file:") {
        return true;
    }
    let p = Path::new(t);
    if p.is_absolute() {
        return true;
    }
    let b = t.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return true;
    }
    t.starts_with('/')
        || t.starts_with('\\')
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)))
}

/// 仅在当前工作簿目录子树内安全解析本地外部链接（不触发 UNC / 远程网络访问，也不越界读取目录外文件）。
pub fn resolve_safe_local_path(link: &ExternalBook, base: &Path) -> Option<PathBuf> {
    if is_network_or_remote_target(&link.target)
        || link.abs.as_deref().is_some_and(is_network_or_remote_target)
    {
        return None;
    }
    if base.as_os_str().is_empty()
        || base.parent().is_none()
        || is_network_or_remote_target(&base.to_string_lossy())
    {
        return None;
    }
    let canon_base = std::fs::canonicalize(base).ok()?;
    let canon_base_nfc = crate::path_norm::normalize_path_nfc(&canon_base);
    let verify_inside = |cand: PathBuf| -> Option<PathBuf> {
        if is_network_or_remote_target(&cand.to_string_lossy()) || !cand.is_file() {
            return None;
        }
        let canon = std::fs::canonicalize(&cand).ok()?;
        let inside = canon.starts_with(&canon_base)
            || crate::path_norm::normalize_path_nfc(&canon).starts_with(canon_base_nfc.as_ref());
        inside.then_some(cand)
    };

    let raw_target = match link.target.trim() {
        "" => link.abs.as_deref().unwrap_or("").trim(),
        value => value,
    };
    if is_untitled_target(link) {
        return None;
    }
    // An explicit file URL in the same directory or one direct child used
    // to work via basename discovery. Keep exactly that declared file only.
    if !raw_target.is_empty() && !is_relative_link_target(raw_target) {
        let declared = target_to_path(raw_target, None)?;
        let origin = strip_verbatim_path_buf(base);
        let candidate = strip_verbatim_path_buf(&declared);
        let tail = candidate.strip_prefix(&origin).ok()?;
        if tail.components().count() > 2
            || !tail.components().all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        return verify_inside(base.join(tail));
    }
    // 1) 普通相对路径

    if !raw_target.is_empty() && !has_external_path_syntax(raw_target) {
        let decoded = percent_decode(raw_target);
        if !decoded.is_empty() && !has_external_path_syntax(&decoded) {
            let rel = crate::path_norm::normalize_nfc(&decoded.replace('\\', "/")).into_owned();
            let expected = base.join(&rel);
            if let Some(found) = verify_inside(expected.clone()) {
                return Some(found);
            }
            // A spelling variant is allowed only in the named subdirectory.
            if !admits_filename_search(link)
                && let (Some(dir), Some(file)) = (expected.parent(), expected.file_name())
                && let Some(child) = crate::path_norm::resolve_child_in_dir_nfc(
                    dir, &file.to_string_lossy(), 256,
                )
                && let Some(found) = verify_inside(child)
            {
                return Some(found);
            }
        }
    }

    if !admits_filename_search(link) {
        return None;
    }
    let fname = link.file_name();
    if fname.is_empty() || has_external_path_syntax(&fname) {
        return None;
    }
    // 2) 同目录同名（支持 NFD/NFC 目录项回退）
    if let Some(child) = crate::path_norm::resolve_child_in_dir_nfc(base, &fname, 256)
        && let Some(found) = verify_inside(child)
    {
        return Some(found);
    }
    // 3) 当前工作簿目录的一级子文件夹（如 `./分表/xxx.xlsx`）
    if let Ok(rd) = std::fs::read_dir(base) {
        for entry in rd.flatten().take(40) {
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                if let Some(child) =
                    crate::path_norm::resolve_child_in_dir_nfc(&entry.path(), &fname, 256)
                    && let Some(found) = verify_inside(child)
                {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// 工作簿是否存在需要用户显式信任才允许访问磁盘/网络的外部链接（UNC / URL / 越界路径）
pub fn has_untrusted_auto_links(wb: &Workbook) -> bool {
    if wb.links.is_empty() {
        return false;
    }
    let base = wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let mut suspect_indices = Vec::new();
    for (i, link) in wb.links.iter().enumerate() {
        let untrusted = is_network_or_remote_target(&link.target)
            || link.abs.as_deref().is_some_and(is_network_or_remote_target)
            || (resolve_safe_local_path(link, &base).is_none()
                && (has_external_path_syntax(&link.target)
                    || link.abs.as_deref().is_some_and(has_external_path_syntax)));
        if untrusted {
            suspect_indices.push(i);
        }
    }
    if suspect_indices.is_empty() {
        return false;
    }
    let filters = build_book_filters(wb);
    suspect_indices
        .into_iter()
        .any(|i| filters.get(i).is_some_and(|bf| bf.any_ref))
}

/// 打开工作簿时的安全自动刷新：仅自动读取位于当前工作簿目录子树内的本地链接，
/// 对 UNC 共享路径、远程 URL 或指向目录外的绝对/父级路径跳过静默读取（保留内嵌缓存），并返回跳过数量。
pub fn refresh_auto_safe(wb: &mut Workbook) -> (RefreshReport, Vec<String>, usize) {
    let base = wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let filters = build_book_filters(wb);
    let mut rep = RefreshReport {
        ok: 0,
        failed: Vec::new(),
    };
    let mut changed = Vec::new();
    let mut skipped_untrusted = 0usize;
    for (i, link) in wb.links.iter_mut().enumerate() {
        let Some(bf) = filters.get(i) else { continue };
        if !bf.any_ref {
            continue;
        }
        let Some(path) = resolve_safe_local_path(link, &base) else {
            if is_network_or_remote_target(&link.target)
                || link.abs.as_deref().is_some_and(is_network_or_remote_target)
                || has_external_path_syntax(&link.target)
                || link.abs.as_deref().is_some_and(has_external_path_syntax)
            {
                skipped_untrusted += 1;
            } else {
                rep.failed.push((label(link), "找不到本地文件".into()));
            }
            continue;
        };
        let mut new_sheets = link.sheets.clone();
        match load_sheet_values_filtered(&path, &mut new_sheets, Some(bf)) {
            Ok((vals, dnames)) => {
                let diff =
                    snapshot_differs_on_filter(link, bf, &new_sheets, &vals, dnames.as_deref());
                link.sheets = new_sheets;
                if diff {
                    let lbl = label(link);
                    link.cache = ExternalCache::from_map(vals);
                    if let Some(dnames) = dnames {
                        link.defined_names = dnames;
                    }
                    link.refreshed = true;
                    changed.push(lbl);
                } else {
                    if link.cache.len() > vals.len() {
                        link.cache = ExternalCache::from_map(vals);
                    }
                    if link.defined_names.is_empty()
                        && let Some(dnames) = dnames
                    {
                        link.defined_names = dnames;
                    }
                }
                rep.ok += 1;
            }
            Err(e) => rep.failed.push((label(link), format!("{e:#}"))),
        }
    }
    (rep, changed, skipped_untrusted)
}

/// 带候选提示刷新外部链接，并返回 `(报告, 实际数据发生变化的链接名列表)`。
/// 仅对比当前工作簿实际引用的单元格/表名/名称：若被引用内容与现有内嵌缓存完全一致，
/// 则不置 `refreshed = true`，避免误标脏数据或将整本外部工作簿塞进包内。
pub fn refresh_with_hints(wb: &mut Workbook, hints: &[PathBuf]) -> (RefreshReport, Vec<String>) {
    let base = wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let filters = build_book_filters(wb);
    let mut rep = RefreshReport {
        ok: 0,
        failed: Vec::new(),
    };
    let mut changed = Vec::new();
    for (i, link) in wb.links.iter_mut().enumerate() {
        let Some(bf) = filters.get(i) else { continue };
        // 当前工作簿没有任何公式引用此外部链接时，跳过扫描，绝不读取大文件占内存
        if !bf.any_ref {
            continue;
        }
        let Some(path) = resolve_path_with_hints(link, &base, hints) else {
            rep.failed.push((label(link), "找不到文件".into()));
            continue;
        };
        let mut new_sheets = link.sheets.clone();
        match load_sheet_values_filtered(&path, &mut new_sheets, Some(bf)) {
            Ok((vals, dnames)) => {
                let diff =
                    snapshot_differs_on_filter(link, bf, &new_sheets, &vals, dnames.as_deref());
                link.sheets = new_sheets;
                if diff {
                    let lbl = label(link);
                    link.cache = ExternalCache::from_map(vals);
                    if let Some(dnames) = dnames {
                        link.defined_names = dnames;
                    }
                    link.refreshed = true;
                    changed.push(lbl);
                } else {
                    // 被引用值完全一致：顺手收敛内存缓存到被引用子集，不标 refreshed
                    if link.cache.len() > vals.len() {
                        link.cache = ExternalCache::from_map(vals);
                    }
                    if link.defined_names.is_empty()
                        && let Some(dnames) = dnames
                    {
                        link.defined_names = dnames;
                    }
                }
                rep.ok += 1;
            }
            Err(e) => rep.failed.push((label(link), format!("{e:#}"))),
        }
    }
    (rep, changed)
}

/// 直接从同进程已打开的内存 `Workbook` 实时同步外部链接缓存（无需等源标签页落盘保存！）。
pub fn sync_link_from_workbook(link: &mut ExternalBook, src_wb: &Workbook) -> bool {
    sync_link_from_workbook_filtered(link, src_wb, None)
}

#[inline]
fn cell_view_is_empty(view: crate::store::CellView<'_>) -> bool {
    use crate::store::CellView;
    match view {
        CellView::Number(_) => false,
        CellView::Value(v) => v.is_empty(),
        CellView::Cell(c) => c.value.is_empty(),
        CellView::Shared { value, .. } => value.is_empty(),
    }
}

#[cfg(test)]
std::thread_local! {
    static OPEN_LINK_VALUE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[inline]
fn cell_view_eq_value(view: crate::store::CellView<'_>, cached: Option<&Value>) -> bool {
    #[cfg(test)]
    OPEN_LINK_VALUE_CHECKS.with(|checks| checks.set(checks.get() + 1));
    use crate::store::CellView;
    match (view, cached) {
        (CellView::Number(n), Some(Value::Number(m))) => n == *m,
        (CellView::Value(v), Some(c)) => v == c,
        (CellView::Cell(cell), Some(c)) => cell.value == *c,
        (CellView::Shared { value, .. }, Some(c)) => match value {
            crate::store::SharedCellValue::Empty => matches!(c, Value::Empty),
            crate::store::SharedCellValue::Number(n) => matches!(c, Value::Number(m) if n == *m),
            crate::store::SharedCellValue::Value(v) => v == c,
        },
        _ => false,
    }
}

fn rects_have_overlap(rects: &[(u32, u32, u32, u32)]) -> bool {
    if rects.len() > 256 {
        // Exact disjoint-row fast path. For less regular shapes conservatively
        // deduplicate visited cells instead of comparing every rectangle pair.
        return !rects.windows(2).all(|pair| pair[0].2 < pair[1].0);
    }
    for i in 0..rects.len() {
        let (r1, c1, r2, c2) = rects[i];
        for &(a1, b1, a2, b2) in &rects[i + 1..] {
            if r1 <= a2 && a1 <= r2 && c1 <= b2 && b1 <= c2 {
                return true;
            }
        }
    }
    false
}

/// Visit every non-empty cell in `sh` covered by `rects_opt` (`None` = whole sheet) without
/// duplicates even if rectangles overlap, using zero-allocation `iter_rect_views` / `iter_views`.
fn for_each_filtered_sheet_cell(
    sh: &crate::model::Sheet,
    rects_opt: Option<&[(u32, u32, u32, u32)]>,
    mut visit: impl FnMut(u32, u32, crate::store::CellView<'_>) -> bool,
) -> bool {
    match rects_opt {
        Some(rects) => {
            if rects.is_empty() {
                return true;
            }
            if rects.len() == 1 || !rects_have_overlap(rects) {
                for &rect in rects {
                    for (cref, view) in sh.iter_rect_views(rect) {
                        if !cell_view_is_empty(view) && !visit(cref.row, cref.col, view) {
                            return false;
                        }
                    }
                }
            } else {
                let mut seen: std::collections::HashSet<(u32, u32)> =
                    std::collections::HashSet::new();
                for &rect in rects {
                    for (cref, view) in sh.iter_rect_views(rect) {
                        if !cell_view_is_empty(view)
                            && seen.insert((cref.row, cref.col))
                            && !visit(cref.row, cref.col, view)
                        {
                            return false;
                        }
                    }
                }
            }
            true
        }
        None => {
            for (cref, view) in sh.iter_views() {
                if !cell_view_is_empty(view) && !visit(cref.row, cref.col, view) {
                    return false;
                }
            }
            true
        }
    }
}

// Keep identities, never a source workbook, a page of old cells or a second copy
// of the target cache. Arc::make_mut detaches even a sole owner from its Weak
// observers, so the address cannot be reused for a new value while we observe it.
const MAX_OPEN_LINK_SLABS: usize = 8192;
const MAX_OPEN_LINK_RECTS: usize = 4096;
const MAX_OPEN_LINK_SHEETS: usize = 256;
type LinkRect = (u32, u32, u32, u32);
type LinkSlab = (u32, u32, std::sync::Weak<crate::store::ColSlab>);

struct OpenLinkSheet {
    slot: usize,
    identity: u64,
    version: crate::store::CellVersion,
    slabs: Option<Vec<LinkSlab>>,
}

/// Validation state for one specific open source and destination relationship.
/// The caller resets this on rebinding, including to a same-named document.
pub struct OpenLinkSync {
    cache: std::sync::Weak<BTreeMap<(usize, u32, u32), Value>>,
    filter: Option<ResolvedFilter>,
    sheets: Vec<OpenLinkSheet>,
    source_had_names: bool,
}

fn open_link_slabs<'a>(
    sheet: &'a crate::model::Sheet,
    rects: &'a [LinkRect],
) -> impl Iterator<Item = (u32, u32, u32, &'a std::sync::Arc<crate::store::ColSlab>)> + 'a {
    use crate::store::PAGE_ROWS;
    rects.iter().flat_map(move |&(r1, c1, r2, c2)| {
        sheet.cells.iter_pages_in(r1 / PAGE_ROWS, r2 / PAGE_ROWS).flat_map(move |(page, data)| {
            let base = page * PAGE_ROWS;
            let start = r1.max(base);
            let end = r2.min(base + (PAGE_ROWS - 1));
            data.cols.iter_entries_in(c1, c2).map(move |(col, slab)| (start, end, col, slab))
        })
    })
}

impl OpenLinkSync {
    fn rects(filter: &ResolvedFilter, slot: usize) -> &[LinkRect] {
        if filter.fallback_all {
            &[(0, 0, u32::MAX, u32::MAX)]
        } else {
            filter.by_slot.get(&slot).map_or(&[], Vec::as_slice)
        }
    }

    fn capture(link: &ExternalBook, src: &Workbook, filter: ResolvedFilter) -> Option<Self> {
        if src.sheets.len() > MAX_OPEN_LINK_SHEETS
            || filter.by_slot.values().map(Vec::len).sum::<usize>() > MAX_OPEN_LINK_RECTS
        {
            // Name deletion must survive the opt-out of the *cell* fast path.
            return (!src.names.is_empty()).then(|| Self {
                cache: std::sync::Weak::new(),
                filter: None,
                sheets: Vec::new(),
                source_had_names: true,
            });
        }
        let mut remaining = MAX_OPEN_LINK_SLABS;
        let mut sheets = Vec::new();
        for (slot, sheet) in src.sheets.iter().enumerate() {
            let rects = Self::rects(&filter, slot);
            if rects.is_empty() { continue; }
            // Large/sparse sources still get a version check. Fall back to the full
            // comparison upon a cell change if the slab index exceeds the budget.
            let slabs = open_link_slabs(sheet, rects).map(|(row, _, col, slab)| {
                remaining = remaining.checked_sub(1)?;
                Some((row, col, std::sync::Arc::downgrade(slab)))
            }).collect::<Option<Vec<_>>>();
            sheets.push(OpenLinkSheet {
                slot, identity: sheet.identity, version: sheet.cell_version().clone(), slabs,
            });
        }
        Some(Self {
            cache: std::sync::Arc::downgrade(&link.cache.0),
            filter: Some(filter),
            sheets,
            source_had_names: !src.names.is_empty(),
        })
    }

    /// Incrementally patch `link.cache` from `src` when `filter` and sheet identities are unchanged:
    /// skips unchanged sheets in O(1) via `cell_version` and unchanged 256-row slabs via `Weak::as_ptr`,
    /// patching only modified cells/sheets instead of rebuilding an 800k-entry `BTreeMap` on UI thread.
    /// Returns `None` if structural metadata/filter changed and a full sync is needed.
    fn sync_incremental(
        &mut self,
        link: &mut ExternalBook,
        src: &Workbook,
        filter: &ResolvedFilter,
    ) -> Option<bool> {
        if self.filter.as_ref()? != filter
            || self.cache.as_ptr() != std::sync::Arc::as_ptr(&link.cache.0)
            || (!link.refreshed && link.cache.is_empty())
            || (filter.fallback_all && src.sheets.len() != self.sheets.len())
        {
            return None;
        }
        // Verify all tracked slots still exist with matching sheet identity before mutating.
        for prior in &self.sheets {
            let sheet = src.sheets.get(prior.slot)?;
            if prior.identity != sheet.identity {
                return None;
            }
        }
        let mut any_changed = false;
        let mut detached_weak = false;
        let mut remaining_slab_budget = MAX_OPEN_LINK_SLABS;
        for prior in &self.sheets {
            if let Some(ref s) = prior.slabs {
                remaining_slab_budget = remaining_slab_budget.saturating_sub(s.len());
            }
        }

        for prior in &mut self.sheets {
            let sheet = &src.sheets[prior.slot];
            if prior.version == *sheet.cell_version() {
                continue;
            }
            let rects = Self::rects(filter, prior.slot);
            let mut need_sheet_rebuild = prior.slabs.is_none();
            if let Some(slabs) = prior.slabs.as_mut() {
                let mut old_idx = 0usize;
                let mut live_iter = open_link_slabs(sheet, rects);
                let mut pending_patches: Vec<(u32, u32, Option<Value>)> = Vec::new();
                let mut updated_weaks: Vec<(usize, std::sync::Weak<crate::store::ColSlab>)> =
                    Vec::new();
                while let Some((start, end, col, live)) = live_iter.next() {
                    let Some((row, c, weak)) = slabs.get(old_idx) else {
                        need_sheet_rebuild = true;
                        break;
                    };
                    if *row != start || *c != col {
                        need_sheet_rebuild = true;
                        break;
                    }
                    if weak.as_ptr() != std::sync::Arc::as_ptr(live) {
                        for r in start..=end {
                            let cached = link.cache.get(&(prior.slot, r, col));
                            match live.get_view(r % crate::store::PAGE_ROWS) {
                                Some(view) if !cell_view_is_empty(view) => {
                                    if !cell_view_eq_value(view, cached) {
                                        pending_patches
                                            .push((r, col, Some(view.value().into_owned())));
                                    }
                                }
                                _ => {
                                    if cached.is_some() {
                                        pending_patches.push((r, col, None));
                                    }
                                }
                            }
                        }
                        updated_weaks.push((old_idx, std::sync::Arc::downgrade(live)));
                    }
                    old_idx += 1;
                }
                if !need_sheet_rebuild && old_idx != slabs.len() {
                    need_sheet_rebuild = true;
                }
                if !need_sheet_rebuild {
                    for (idx, new_weak) in updated_weaks {
                        slabs[idx].2 = new_weak;
                    }
                    if !pending_patches.is_empty() {
                        if !detached_weak {
                            // Drop our own Weak observer before `Arc::make_mut` so a sole owner
                            // mutates the `BTreeMap` in-place in O(changed_cells * log N) instead
                            // of cloning 800k entries (external observers still force CoW detach!).
                            self.cache = std::sync::Weak::new();
                            detached_weak = true;
                        }
                        link.cache.invalidate_col_index();
                        let map = std::sync::Arc::make_mut(&mut link.cache.0);
                        for (r, col, val_opt) in pending_patches {
                            match val_opt {
                                Some(v) => {
                                    map.insert((prior.slot, r, col), v);
                                }
                                None => {
                                    map.remove(&(prior.slot, r, col));
                                }
                            }
                        }
                        any_changed = true;
                    }
                }
            }

            if need_sheet_rebuild {
                let rects_opt = if filter.fallback_all { None } else { Some(rects) };
                let mut sheet_vals: BTreeMap<(u32, u32), Value> = BTreeMap::new();
                let _ = for_each_filtered_sheet_cell(sheet, rects_opt, |row, col, view| {
                    sheet_vals.insert((row, col), view.value().into_owned());
                    true
                });
                let old_count = link
                    .cache
                    .range((prior.slot, 0, 0)..=(prior.slot, u32::MAX, u32::MAX))
                    .count();
                let sheet_same = old_count == sheet_vals.len()
                    && sheet_vals
                        .iter()
                        .all(|(&(r, c), v)| link.cache.get(&(prior.slot, r, c)) == Some(v));
                if !sheet_same {
                    if !detached_weak {
                        self.cache = std::sync::Weak::new();
                        detached_weak = true;
                    }
                    link.cache.invalidate_col_index();
                    let map = std::sync::Arc::make_mut(&mut link.cache.0);
                    let old_keys: Vec<(usize, u32, u32)> = map
                        .range((prior.slot, 0, 0)..=(prior.slot, u32::MAX, u32::MAX))
                        .map(|(&k, _)| k)
                        .collect();
                    for k in old_keys {
                        map.remove(&k);
                    }
                    for ((r, c), v) in sheet_vals {
                        map.insert((prior.slot, r, c), v);
                    }
                    any_changed = true;
                }
                let prev_len = prior.slabs.as_ref().map_or(0, Vec::len);
                let mut avail = remaining_slab_budget.saturating_add(prev_len);
                let new_slabs = open_link_slabs(sheet, rects)
                    .map(|(row, _, col, slab)| {
                        avail = avail.checked_sub(1)?;
                        Some((row, col, std::sync::Arc::downgrade(slab)))
                    })
                    .collect::<Option<Vec<_>>>();
                remaining_slab_budget = avail;
                prior.slabs = new_slabs;
            }
            prior.version = sheet.cell_version().clone();
        }

        if detached_weak {
            self.cache = std::sync::Arc::downgrade(&link.cache.0);
        }
        if any_changed {
            link.refreshed = true;
        }
        Some(any_changed)
    }
}

/// Refresh a live tab without scanning every cached value for unrelated edits.
/// Values are raw, like the full sync below. Formatting alone is not a value edit.
pub fn sync_open_link(
    link: &mut ExternalBook,
    src: &Workbook,
    filter: &BookFilter,
    previous: &mut Option<OpenLinkSync>,
) -> bool {
    if !filter.any_ref || src.sheets.is_empty() {
        *previous = None;
        return false;
    }
    // Keep the historical imported-name fallback for sources that never exposed
    // names, but do not resurrect the last name explicitly removed in a live tab.
    let removed_names = src.names.is_empty() && !link.defined_names.is_empty()
        && previous.as_ref().is_some_and(|p| p.source_had_names);
    if removed_names { link.defined_names.clear(); }
    let metadata_matches = !removed_names
        && link.sheets.iter().eq(src.sheets.iter().map(|sheet| &sheet.name))
        && (src.names.is_empty() || link.defined_names == src.names);
    let resolved = metadata_matches.then(|| filter.resolve(&link.sheets, &link.defined_names));
    if let (Some(prior), Some(ranges)) = (previous.as_mut(), resolved.as_ref())
        && let Some(changed) = prior.sync_incremental(link, src, ranges)
    {
        prior.source_had_names = !src.names.is_empty();
        return changed;
    }
    let changed = sync_link_from_workbook_filtered(link, src, Some(filter));
    let ranges = resolved.unwrap_or_else(|| filter.resolve(&link.sheets, &link.defined_names));
    *previous = OpenLinkSync::capture(link, src, ranges);
    if removed_names { link.refreshed = true; }
    changed || removed_names
}

/// 按当前工作簿实际引用的范围，从同进程已打开的内存 `Workbook` 同步外部链接缓存。
pub fn sync_link_from_workbook_filtered(
    link: &mut ExternalBook,
    src_wb: &Workbook,
    filter: Option<&BookFilter>,
) -> bool {
    if src_wb.sheets.is_empty() {
        return false;
    }
    if let Some(bf) = filter {
        if !bf.any_ref {
            return false;
        }
    }
    let live_sheets: Vec<String> = src_wb.sheets.iter().map(|s| s.name.clone()).collect();
    let effective_dnames = if src_wb.names.is_empty() {
        link.defined_names.as_slice()
    } else {
        src_wb.names.as_slice()
    };
    let resolved = filter.map(|bf| bf.resolve(&live_sheets, effective_dnames));

    let rects_for_sheet = |sid: usize| -> Option<Option<&[(u32, u32, u32, u32)]>> {
        match &resolved {
            Some(rf) if rf.fallback_all => Some(None),
            Some(rf) => rf.by_slot.get(&sid).map(|v| Some(v.as_slice())),
            None => Some(None),
        }
    };

    let sheets_same = link.sheets == live_sheets;
    let dnames_diff = !src_wb.names.is_empty() && link.defined_names != src_wb.names;
    if sheets_same && !dnames_diff {
        let mut dirty_slots: Vec<usize> = Vec::new();
        for (sid, sh) in src_wb.sheets.iter().enumerate() {
            let existing_in_slot = link
                .cache
                .range((sid, 0, 0)..=(sid, u32::MAX, u32::MAX))
                .count();
            let Some(rects_opt) = rects_for_sheet(sid) else {
                if existing_in_slot > 0 {
                    dirty_slots.push(sid);
                }
                continue;
            };
            let mut non_empty = 0usize;
            let ok = for_each_filtered_sheet_cell(sh, rects_opt, |row, col, view| {
                non_empty += 1;
                cell_view_eq_value(view, link.cache.get(&(sid, row, col)))
            });
            if !ok || non_empty != existing_in_slot {
                dirty_slots.push(sid);
            }
        }
        // Check if any stale slot >= src_wb.sheets.len() exists in cache.
        let has_extra_slots = link
            .cache
            .range((src_wb.sheets.len(), 0, 0)..)
            .next()
            .is_some();
        if dirty_slots.is_empty() && !has_extra_slots {
            if !link.refreshed && link.cache.is_empty() {
                link.refreshed = true;
                return true;
            }
            return false;
        }
        // Only patch dirty sheets when a minority of sheets changed, preserving unchanged sheets.
        if !has_extra_slots && dirty_slots.len() < src_wb.sheets.len() {
            link.cache.invalidate_col_index();
            let map = std::sync::Arc::make_mut(&mut link.cache.0);
            for sid in dirty_slots {
                let old_keys: Vec<(usize, u32, u32)> = map
                    .range((sid, 0, 0)..=(sid, u32::MAX, u32::MAX))
                    .map(|(&k, _)| k)
                    .collect();
                for k in old_keys {
                    map.remove(&k);
                }
                if let Some(rects_opt) = rects_for_sheet(sid) {
                    let sh = &src_wb.sheets[sid];
                    let _ = for_each_filtered_sheet_cell(sh, rects_opt, |row, col, view| {
                        map.insert((sid, row, col), view.value().into_owned());
                        true
                    });
                }
            }
            link.refreshed = true;
            return true;
        }
    }
    let mut live_cache: BTreeMap<(usize, u32, u32), Value> = BTreeMap::new();
    for (sid, sh) in src_wb.sheets.iter().enumerate() {
        let Some(rects_opt) = rects_for_sheet(sid) else {
            continue;
        };
        let _ = for_each_filtered_sheet_cell(sh, rects_opt, |row, col, view| {
            live_cache.insert((sid, row, col), view.value().into_owned());
            true
        });
    }
    link.sheets = live_sheets;
    link.cache = ExternalCache::from_map(live_cache);
    if !src_wb.names.is_empty() {
        link.defined_names = src_wb.names.clone();
    }
    link.refreshed = true;
    true
}

fn resolve_path(link: &ExternalBook, base: &Path) -> Option<PathBuf> {
    if is_untitled_target(link) {
        return None;
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if !link.target.is_empty() {
        cands.push(path_of(&link.target, base));
    }
    if let Some(abs) = &link.abs {
        cands.push(path_of(abs, base));
    }
    if admits_filename_search(link) {
        let fname = link.file_name();
        if !fname.is_empty() {
            cands.push(base.join(&fname));
        }
    }
    for cand in &cands {
        if cand.exists() {
            return Some(cand.clone());
        }
    }
    for cand in &cands {
        if let (Some(parent), Some(name)) = (cand.parent(), cand.file_name())
            && !is_network_or_remote_target(&parent.to_string_lossy())
            && let Some(found) =
                crate::path_norm::resolve_child_in_dir_nfc(parent, &name.to_string_lossy(), 256)
        {
            return Some(found);
        }
    }
    None
}

fn uri_scheme(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    let colon = b.iter().position(|&c| c == b':')?;
    // Single-letter prefix like `C:\...` or `Z:/...` is a Windows drive, not a URI scheme.
    if colon < 2 || !b[0].is_ascii_alphabetic() {
        return None;
    }
    if b[1..colon]
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
    {
        Some(&s[..colon])
    } else {
        None
    }
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn decode_pct_byte(b: &[u8], i: usize) -> Option<u8> {
    if b.get(i) != Some(&b'%') || i + 2 >= b.len() {
        return None;
    }
    Some((decode_hex_nibble(b[i + 1])? << 4) | decode_hex_nibble(b[i + 2])?)
}

/// Convert UTF-8 percent-encoded non-ASCII bytes in an OOXML external file target
/// (`file:///...`, `file://...`, or relative path) into raw UTF-8 IRI characters (RFC 3987).
///
/// Both Microsoft Excel and WPS Spreadsheets expect raw UTF-8 characters (not `%E8%B4%A7`)
/// in `xl/externalLinks/_rels/externalLink*.xml.rels` `Target` attributes:
/// - WPS decodes `%XX` bytes as Latin-1 (`U+00XX`), turning UTF-8 Chinese paths into mojibake.
/// - Excel leaves non-ASCII `%XX` percent-escapes undecoded in formulas and fails to resolve them.
///
/// ASCII percent-escapes (`%20`, `%23`, `%25`, etc.), invalid UTF-8 byte runs, C1 controls,
/// and non-`file:` URL schemes (`http://`, `https://`, `ftp://`, `dav://`, etc.) are preserved verbatim.
pub fn normalize_ooxml_file_target(raw: &str) -> std::borrow::Cow<'_, str> {
    if !raw.as_bytes().contains(&b'%') {
        return std::borrow::Cow::Borrowed(raw);
    }
    if let Some(scheme) = uri_scheme(raw)
        && !scheme.eq_ignore_ascii_case("file")
    {
        return std::borrow::Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut out: Option<String> = None;
    let mut buf: Vec<u8> = Vec::new();
    while i < bytes.len() {
        if let Some(first) = decode_pct_byte(bytes, i)
            && first >= 0x80
        {
            let run_start = i;
            buf.clear();
            while let Some(v) = decode_pct_byte(bytes, i)
                && v >= 0x80
            {
                buf.push(v);
                i += 3;
            }
            if let Ok(decoded) = std::str::from_utf8(&buf)
                && decoded.chars().all(|ch| ch >= '\u{00A0}')
            {
                let dst = out.get_or_insert_with(|| {
                    let mut s = String::with_capacity(raw.len());
                    s.push_str(&raw[..run_start]);
                    s
                });
                dst.push_str(decoded);
            } else if let Some(dst) = out.as_mut() {
                dst.push_str(&raw[run_start..i]);
            }
            continue;
        }
        let next = if bytes[i] < 0x80 {
            i + 1
        } else {
            let ch = raw[i..].chars().next().unwrap();
            i + ch.len_utf8()
        };
        if let Some(dst) = out.as_mut() {
            dst.push_str(&raw[i..next]);
        }
        i = next;
    }
    match out {
        Some(s) => std::borrow::Cow::Owned(s),
        None => std::borrow::Cow::Borrowed(raw),
    }
}

/// Sanitize a brand-new `externalLinkPath` `Target` before writing a new `.rels` part:
/// normalize non-ASCII UTF-8 `%XX` runs into raw UTF-8 IRI characters and percent-encode
/// raw URI-illegal ASCII characters (whitespace, `#`, `?`, `^`, `` ` ``, `{`, `}`, `<`, `>`, `"`)
/// without touching existing `%XX` escapes or non-`file:` URL schemes.
fn sanitize_new_ooxml_file_target(raw: &str) -> std::borrow::Cow<'_, str> {
    let norm = normalize_ooxml_file_target(raw);
    if let Some(scheme) = uri_scheme(&norm)
        && !scheme.eq_ignore_ascii_case("file")
    {
        return norm;
    }
    let needs_escape = norm.bytes().any(|b| {
        b <= 0x20
            || b == 0x7F
            || matches!(b, b'#' | b'?' | b'"' | b'<' | b'>' | b'{' | b'}' | b'^' | b'`')
    });
    if !needs_escape {
        return norm;
    }
    let mut out = String::with_capacity(norm.len() + 8);
    for ch in norm.chars() {
        if ch.is_ascii() {
            let b = ch as u8;
            if b <= 0x20
                || b == 0x7F
                || matches!(b, b'#' | b'?' | b'"' | b'<' | b'>' | b'{' | b'}' | b'^' | b'`')
            {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            } else {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Encode a bare external workbook filename (e.g. from a user-typed formula `[预算 100%#1.xlsx]S!A1`)
/// into an OOXML-compatible relative IRI target: non-ASCII UTF-8 stays raw, while URI-unsafe ASCII
/// punctuation (`%`, space, `#`, `?`, etc.) is percent-encoded so Excel and WPS both resolve it.
pub fn encode_ooxml_relative_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii() {
            let b = ch as u8;
            let must_encode = b <= 0x20
                || b == 0x7F
                || matches!(
                    b,
                    b'%' | b'#' | b'?' | b'"' | b'<' | b'>' | b'{' | b'}' | b'|' | b'^' | b'`' | b'\\' | b'/'
                );
            if must_encode {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            } else {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Resolve an OOXML external link target (`file:///...` IRI/URI, `file://server/...` UNC,
/// WPS/Excel rooted `\Users\...`, or relative path) into a local/UNC filesystem `PathBuf`.
/// Returns `None` for empty strings, non-`file:` network URLs (`http://`, `https://`, etc.),
/// or relative paths when `base` is `None`.
pub fn target_to_path(target: &str, base: Option<&Path>) -> Option<PathBuf> {
    let t = target.trim();
    if t.is_empty() {
        return None;
    }
    let decoded = if let Some(scheme) = uri_scheme(t) {
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let rest = &t[scheme.len() + 1..];
        if let Some(unc) = rest.strip_prefix("////") {
            format!("//{}", percent_decode(unc))
        } else if let Some(local) = rest
            .strip_prefix("///")
            .or_else(|| {
                rest.strip_prefix("//")
                    .and_then(strip_file_localhost)
                    .filter(|l| !l.starts_with(['/', '\\']))
            })
        {
            let dec = percent_decode(local);
            #[cfg(not(windows))]
            {
                let b = dec.as_bytes();
                let has_win_drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
                if !has_win_drive && !dec.starts_with('/') {
                    format!("/{dec}")
                } else {
                    dec
                }
            }
            #[cfg(windows)]
            {
                dec
            }
        } else if let Some(server) = rest.strip_prefix("//") {
            format!("//{}", percent_decode(server))
        } else {
            percent_decode(rest)
        }
    } else {
        percent_decode(t)
    };
    let nfc = crate::path_norm::normalize_nfc(&decoded);
    #[cfg(windows)]
    let p = PathBuf::from(nfc.replace('/', "\\"));
    #[cfg(not(windows))]
    let p = PathBuf::from(nfc.replace('\\', "/"));
    if p.is_absolute() {
        Some(p)
    } else {
        base.map(|b| b.join(p))
    }
}

fn path_of(target: &str, base: &Path) -> PathBuf {
    target_to_path(target, Some(base)).unwrap_or_else(|| base.join(target.trim()))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
thread_local! {
    static BUILD_FILTERS_COW_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OOXML_LINK_ZIP_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parse_ooxml_sheet_names(wb_xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut r = Reader::from_str(wb_xml);
    loop {
        match r.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.local_name().as_ref() == "sheet" => {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "name" {
                        let name = crate::model::xml_unescape(a.value.as_ref());
                        if !name.is_empty() {
                            out.push(name);
                        }
                        break;
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn load_ooxml_sheet_values_filtered<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    sheets: &mut Vec<String>,
    filter: Option<&BookFilter>,
) -> Result<(BTreeMap<(usize, u32, u32), Value>, Vec<(String, Option<usize>, String)>)> {
    let wb_xml = crate::xlsx::read_zip_text(zip, "xl/workbook.xml")?;
    let rels_xml = if zip.index_for_name("xl/_rels/workbook.xml.rels").is_some() {
        Some(crate::xlsx::read_zip_text(zip, "xl/_rels/workbook.xml.rels")?)
    } else {
        None
    };
    let dnames = {
        let doc = roxmltree::Document::parse(&wb_xml).context("未能读取来源工作簿名称")?;
        anyhow::ensure!(
            doc.root_element().has_tag_name("workbook"),
            "来源工作簿缺少工作簿声明"
        );
        crate::patch::defined_names_from_document(&doc).0
    };
    let live_names = parse_ooxml_sheet_names(&wb_xml);
    if !live_names.is_empty() {
        *sheets = live_names.clone();
    }
    if let Some(bf) = filter
        && !bf.any_ref
    {
        return Ok((BTreeMap::new(), dnames));
    }
    let resolved = filter.map(|bf| bf.resolve(sheets, &dnames));
    let membership = resolved.as_ref().map(ResolvedFilter::probe);
    let targets = crate::patch::sheet_targets_xml(Some(&wb_xml), rels_xml.as_deref());
    let date_system = if crate::patch::date1904_xml(&wb_xml) { DateSystem::D1904 } else { DateSystem::D1900 };
    let mut shared_ss: Option<Vec<String>> = None;
    let mut out = BTreeMap::new();
    for (sid, want) in sheets.iter().enumerate() {
        if let Some(ref rf) = resolved
            && !rf.includes_sheet(sid)
        {
            continue;
        }
        let Some(name) = live_names
            .iter()
            .find(|n| crate::path_norm::eq_nfc_case_insensitive(n, want))
        else {
            continue;
        };
        let Some(part) = targets.get(name) else {
            anyhow::bail!("外部工作表缺少有效的 XML 关系：{name}");
        };
        let max_wanted_row = resolved.as_ref().and_then(|rf| {
            if rf.fallback_all {
                None
            } else {
                rf.by_slot
                    .get(&sid)
                    .and_then(|rects| rects.iter().map(|r| r.2).max())
            }
        });
        let include = |r, c| {
            membership
                .as_ref()
                .is_none_or(|rf| rf.includes_cell(sid, r, c))
        };
        let cells = crate::sparse::read_link_values_from_zip(
            zip,
            crate::sparse::LinkSheet { part, date_system },
            &include,
            max_wanted_row,
            &mut shared_ss,
        )?;
        for ((r, c), v) in cells {
            if !v.is_empty() {
                out.insert((sid, r, c), v);
            }
        }
    }
    Ok((out, dnames))
}

fn load_sheet_values_filtered(
    path: &Path,
    sheets: &mut Vec<String>,
    filter: Option<&BookFilter>,
) -> Result<(
    BTreeMap<(usize, u32, u32), Value>,
    Option<Vec<(String, Option<usize>, String)>>,
)> {
    // Fast single-open-ZIP streaming path for OOXML `.xlsx`/`.xlsm` workbooks:
    // avoids `calamine::open_workbook_auto` (which opened the ZIP and parsed all of sharedStrings.xml
    // upfront) plus 3+S extra ZIP opens!
    if let Ok(file) = std::fs::File::open(path)
        && let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, file))
        && zip.index_for_name("xl/workbook.xml").is_some()
    {
        #[cfg(test)]
        OOXML_LINK_ZIP_OPENS.with(|c| c.set(c.get() + 1));
        return load_ooxml_sheet_values_filtered(&mut zip, sheets, filter)
            .map(|(values, names)| (values, Some(names)));
    }

    // Non-OOXML fallback (.xls, .xlsb, .ods): preserve native calamine reader.
    use calamine::{open_workbook_auto, Reader};
    let mut book = open_workbook_auto(path)?;
    // 总是与源文件最新工作表顺序同步，保证外部三维区间 `First:Third` 能感知插入/重排的中间表。
    let live_names = book.sheet_names().to_owned();
    if !live_names.is_empty() {
        *sheets = live_names.clone();
    }
    let mut dnames = crate::patch::read_defined_names(path);
    if dnames.is_empty() {
        for (nm, formula) in book.defined_names() {
            if !nm.starts_with("_xlnm.") {
                dnames.push((nm.clone(), None, formula.clone()));
            }
        }
    }
    if let Some(bf) = filter {
        if !bf.any_ref {
            return Ok((BTreeMap::new(), (!dnames.is_empty()).then_some(dnames)));
        }
    }
    let resolved = filter.map(|bf| bf.resolve(sheets, &dnames));
    let membership = resolved.as_ref().map(ResolvedFilter::probe);
    let mut out = BTreeMap::new();
    for (sid, want) in sheets.iter().enumerate() {
        if let Some(ref rf) = resolved {
            if !rf.includes_sheet(sid) {
                continue;
            }
        }
        let Some(name) = live_names
            .iter()
            .find(|n| crate::path_norm::eq_nfc_case_insensitive(n, want))
        else {
            continue;
        };
        let range = match book.worksheet_range(name) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let (r0, c0) = range.start().unwrap_or((0, 0));
        for (row, col, data) in range.cells() {
            let rr = r0 + row as u32;
            let cc = c0 + col as u32;
            if let Some(ref rf) = membership {
                if !rf.includes_cell(sid, rr, cc) {
                    continue;
                }
            }
            // Workbooks in these formats count dates from 1900, as they do when opened.
            let v = crate::xlsx::data_to_value(data, DateSystem::D1900);
            if !v.is_empty() {
                out.insert((sid, rr, cc), v);
            }
        }
    }
    Ok((out, (!dnames.is_empty()).then_some(dnames)))
}

// ---------------------------------------------------------------- 公式里的书名

#[inline]
fn file_part_slice(s: &str) -> &str {
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

#[inline]
fn file_part(s: &str) -> String {
    file_part_slice(s).to_string()
}

#[inline]
fn link_file_name_matches_ci(link: &ExternalBook, want: &str, full_n: &str) -> bool {
    if link.target.is_empty() || want.is_empty() {
        return false;
    }
    let tail = file_part_slice(&link.target);
    if tail.is_empty() {
        return false;
    }
    if !tail.as_bytes().contains(&b'%') && tail.is_ascii() && want.is_ascii() && full_n.is_ascii() {
        tail.eq_ignore_ascii_case(want) || tail.eq_ignore_ascii_case(full_n)
    } else {
        let decoded: std::borrow::Cow<'_, str> = if tail.as_bytes().contains(&b'%') {
            std::borrow::Cow::Owned(percent_decode(tail))
        } else {
            std::borrow::Cow::Borrowed(tail)
        };
        crate::path_norm::eq_nfc_case_insensitive(&decoded, want)
            || crate::path_norm::eq_nfc_case_insensitive(&decoded, full_n)
    }
}

/// `[N]` 或 `[文件名]` → links 下标（0 基）
pub fn resolve_book(wb: &Workbook, name: &str) -> Option<usize> {
    let n = name.trim();
    if n.is_empty() {
        return None;
    }
    if let Ok(i) = n.parse::<usize>() {
        if i >= 1 && i <= wb.links.len() {
            return Some(i - 1);
        }
    }
    let want = file_part_slice(n);
    wb.links.iter().position(|l| {
        (!l.target.is_empty()
            && (crate::path_norm::eq_nfc_case_insensitive(&l.target, n)
                || link_file_name_matches_ci(l, want, n)))
            || l.abs
                .as_deref()
                .filter(|a| !a.is_empty())
                .is_some_and(|a| crate::path_norm::eq_nfc_case_insensitive(a, n))
    })
}

/// 表名 → sheetId（0 基）。没给表名或链接未带表名列表时用第 0 张；
/// 若链接已声明表名清单且找不到该表，返回 None（公式求值阶段会给 #REF!）。
pub fn sheet_slot(link: &ExternalBook, name: Option<&str>) -> Option<usize> {
    match name {
        None => Some(0),
        Some(n) => named_slot(&link.sheets, n),
    }
}

/// 给人看的公式：`[1]` → `[预算.xlsx]`
pub fn display_formula(wb: &Workbook, f: &str) -> String {
    let readable = crate::normalize_formula_impl(f, false);
    map_books(&readable, |tok| {
        if let Ok(i) = tok.parse::<usize>() {
            if let Some(l) = wb.links.get(i.saturating_sub(1)) {
                let lbl = label(l);
                // A display token must round-trip through the editor. For duplicate
                // filenames the existing slot is the only unambiguous short label.
                if i > 0 && !lbl.is_empty() && wb.links.iter().enumerate().all(|(j, other)| {
                    j == i - 1 || !crate::path_norm::eq_nfc_case_insensitive(&label(other), &lbl)
                }) {
                    return lbl;
                }
            }
        }
        tok.to_string()
    })
}

/// 存盘/求值用的公式：`[预算.xlsx]` → `[1]`
pub fn raw_formula(wb: &Workbook, f: &str) -> String {
    raw_formula_with_bindings(wb, f, |_| None)
}

/// Resolve an editor's explicit source selection before using filename lookup.
/// The callback supplies zero-based positions in this workbook's link list.
pub fn raw_formula_with_bindings(
    wb: &Workbook,
    f: &str,
    picked: impl Fn(&str) -> Option<usize>,
) -> String {
    raw_formula_with_indices(f, |tok| {
        picked(tok).filter(|i| *i < wb.links.len()).or_else(|| resolve_book(wb, tok))
    })
}

/// Apply zero-based link slots staged by a batch without changing the workbook.
/// Use the same quoting rules as the formula editor.
pub fn raw_formula_with_indices(f: &str, resolve: impl Fn(&str) -> Option<usize>) -> String {
    map_books(f, |tok| match resolve(tok) {
        Some(i) => (i + 1).to_string(),
        None => tok.to_string(),
    })
}

fn node_uses_defined_names(
    wb: &Workbook,
    sheet_idx: usize,
    node: &crate::formula::Node,
    affected: &std::collections::HashSet<(Option<usize>, String)>,
) -> bool {
    use crate::formula::Node;
    match node {
        Node::Name(nm) => {
            let low = nm.to_lowercase();
            affected.contains(&(Some(sheet_idx), low.clone())) || affected.contains(&(None, low))
        }
        Node::ScopedName { book: None, sheet, name } => {
            let low = name.to_lowercase();
            match sheet.as_deref() {
                Some(sn) => wb
                    .sheets
                    .iter()
                    .position(|s| crate::path_norm::eq_nfc_case_insensitive(&s.name, sn))
                    .is_some_and(|si| affected.contains(&(Some(si), low.clone()))),
                None => affected.contains(&(None, low)),
            }
        }
        Node::Func(_, args) => args
            .iter()
            .any(|a| node_uses_defined_names(wb, sheet_idx, a, affected)),
        Node::Union(items) => items
            .iter()
            .any(|item| node_uses_defined_names(wb, sheet_idx, item, affected)),
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
            node_uses_defined_names(wb, sheet_idx, x, affected)
        }
        Node::Binary(_, l, r) | Node::Intersect(l, r) | Node::DynRange(l, r) => {
            node_uses_defined_names(wb, sheet_idx, l, affected)
                || node_uses_defined_names(wb, sheet_idx, r, affected)
        }
        _ => false,
    }
}

/// Collect every formula cell in `wb` whose formula directly (or via a workbook defined name)
/// references any 0-based external link index in `link_indices`.
pub fn formula_cells_for_links(
    wb: &Workbook,
    link_indices: &[usize],
) -> Option<Vec<(usize, u32, u32)>> {
    if link_indices.is_empty() || wb.links.is_empty() {
        return Some(Vec::new());
    }
    let targets: std::collections::HashSet<usize> = link_indices.iter().copied().collect();
    let formula_hits_target = |f: &str| -> bool {
        if !f.as_bytes().contains(&b'!') {
            return false;
        }
        book_tokens(f).iter().any(|tok| {
            let book = tok.decoded(f);
            (tok.bracketed || !wb_has_sheet(wb, &book))
                && resolve_book(wb, &book).is_some_and(|idx| targets.contains(&idx))
        })
    };

    let mut affected_names: std::collections::HashSet<(Option<usize>, String)> =
        std::collections::HashSet::new();
    for (nm, scope, refers) in &wb.names {
        if formula_hits_target(refers) {
            affected_names.insert((*scope, nm.to_lowercase()));
        }
    }
    if !affected_names.is_empty() {
        loop {
            let before = affected_names.len();
            for (nm, scope, refers) in &wb.names {
                let key = (*scope, nm.to_lowercase());
                if affected_names.contains(&key) {
                    continue;
                }
                let raw = refers.trim().trim_start_matches('=');
                if let Ok(node) = crate::formula::parse(raw)
                    && node_uses_defined_names(wb, scope.unwrap_or(0), &node, &affected_names)
                {
                    affected_names.insert(key);
                }
            }
            if affected_names.len() == before {
                break;
            }
        }
    }
    let name_needles: Vec<String> = affected_names
        .iter()
        .map(|(_, nm)| nm.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    let mut out = Vec::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        for (pos, view) in sheet.formula_cells() {
            let Some(fr) = view.formula_ref() else {
                continue;
            };
            let f_cow = fr.as_cow();
            let f = f_cow.as_ref();
            if formula_hits_target(f) {
                out.push((si, pos.row, pos.col));
                continue;
            }
            if !name_needles.is_empty() {
                let f_bytes = f.as_bytes();
                let maybe_uses_name = name_needles.iter().any(|n| {
                    if n.is_ascii() {
                        contains_ascii_ci(f_bytes, n.as_bytes())
                    } else {
                        f.to_lowercase().contains(n.as_str())
                    }
                });
                if maybe_uses_name {
                    let raw = f.trim().trim_start_matches('=');
                    let uses = match crate::formula::parse(raw) {
                        Ok(node) => node_uses_defined_names(wb, si, &node, &affected_names),
                        Err(_) => true,
                    };
                    if uses {
                        out.push((si, pos.row, pos.col));
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// Per-sheet reversible state captured during [`break_link_with_undo`].
#[derive(Clone, Debug)]
pub struct BreakLinkSheetDelta {
    pub sheet: usize,
    pub sheet_id: u64,
    pub cell_deltas: Vec<crate::undo::CellDelta>,
    /// Sorted spill-tail coordinates detached from `sheet.spilled` on break.
    pub detached_spills: Vec<crate::model::CellRef>,
    /// Dynamic array anchor `(pos, shape)` entries removed from `sheet.spill_shapes` on break.
    pub removed_spill_shapes: Vec<(crate::model::CellRef, (u32, u32))>,
    /// Legacy CSE array `(anchor, rect)` entries removed from `sheet.arrays` on break.
    pub removed_arrays: Vec<(crate::model::CellRef, (u32, u32, u32, u32))>,
    pub cf: Option<(crate::cf::CfSheet, crate::cf::CfSheet)>,
    pub dv: Option<(Vec<crate::dv::DataValidation>, Vec<crate::dv::DataValidation>)>,
    /// `(table, column, before, after)` for calculated columns that used the link or a later one.
    /// `after` is `None` where the column read the broken link: its cells are now plain values,
    /// so new rows must not receive a formula either.
    pub calculated_columns: Vec<(String, String, String, Option<String>)>,
}

impl BreakLinkSheetDelta {
    fn column_matches(&self, sheet: &crate::model::Sheet, redo: bool) -> bool {
        self.calculated_columns.iter().all(|(table, col, before, after)| {
            let expected = if redo { Some(before) } else { after.as_ref() };
            sheet
                .tables
                .iter()
                .find(|t| t.name == *table)
                .is_some_and(|t| t.calculated_columns.get(col) == expected)
        })
    }

    fn apply_columns(&self, sheet: &mut crate::model::Sheet, redo: bool) {
        for (table, col, before, after) in &self.calculated_columns {
            let Some(t) = sheet.tables.iter_mut().find(|t| t.name == *table) else { continue };
            let next = if redo { after.as_ref() } else { Some(before) };
            match next {
                Some(formula) => t.calculated_columns.insert(col.clone(), formula.clone()),
                None => t.calculated_columns.remove(col),
            };
            sheet.tables_dirty = true;
        }
    }
}

/// Complete reversible delta for breaking an external link (`Ctrl+Z` / `Ctrl+Y`).
#[derive(Clone, Debug)]
pub struct BreakLinkUndoDelta {
    pub converted: usize,
    /// 0-based position of the broken link in `links_before`.
    pub link_idx: usize,
    pub links_before: Vec<ExternalBook>,
    pub links_after: Vec<ExternalBook>,
    pub links_removed_before: bool,
    pub links_removed_after: bool,
    pub names_before: Vec<(String, Option<usize>, String)>,
    pub names_after: Vec<(String, Option<usize>, String)>,
    pub sheets: Vec<BreakLinkSheetDelta>,
}

impl BreakLinkUndoDelta {
    pub fn is_empty(&self) -> bool {
        self.links_before == self.links_after
            && self.links_removed_before == self.links_removed_after
            && self.names_before == self.names_after
            && self.sheets.is_empty()
    }

    pub fn touched_coords(&self) -> Vec<(usize, u32, u32)> {
        let mut out = Vec::new();
        for sh in &self.sheets {
            for d in &sh.cell_deltas {
                out.push((d.sheet, d.row, d.col));
            }
        }
        out
    }

    pub fn all_cell_deltas(&self) -> Vec<crate::undo::CellDelta> {
        let mut out = Vec::new();
        for sh in &self.sheets {
            out.extend(sh.cell_deltas.iter().cloned());
        }
        out
    }

    pub fn payload_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        bytes += (self.links_before.len() + self.links_after.len())
            * (std::mem::size_of::<ExternalBook>() + 64);
        for l in self.links_before.iter().chain(&self.links_after) {
            bytes += l.cache.len() * 48 + l.sheets.len() * 24 + l.defined_names.len() * 64;
        }
        for (nm, _, f) in self.names_before.iter().chain(&self.names_after) {
            bytes += nm.len() + f.len() + 32;
        }
        for sh in &self.sheets {
            bytes += std::mem::size_of::<BreakLinkSheetDelta>()
                + sh.cell_deltas.len() * std::mem::size_of::<crate::undo::CellDelta>()
                + sh.detached_spills.len() * std::mem::size_of::<crate::model::CellRef>()
                + sh.removed_spill_shapes.len() * 24
                + sh.removed_arrays.len() * 32;
            if let Some((a, b)) = &sh.cf {
                bytes += (a.blocks.len() + b.blocks.len()) * 128;
            }
            if let Some((a, b)) = &sh.dv {
                bytes += (a.len() + b.len()) * std::mem::size_of::<crate::dv::DataValidation>();
            }
            for (table, col, before, after) in &sh.calculated_columns {
                bytes += table.len()
                    + col.len()
                    + before.len()
                    + after.as_ref().map_or(0, String::len)
                    + 96;
            }
        }
        bytes
    }

    /// Whether the edit also rewrote formulas that rooms do not exchange with cell edits.
    pub fn changes_names_or_rules(&self) -> bool {
        self.names_before != self.names_after
            || self.sheets.iter().any(|sh| {
                sh.cf.is_some() || sh.dv.is_some() || !sh.calculated_columns.is_empty()
            })
    }

    /// The link list after replaying this edit on `live`, or `None` when `live` no longer
    /// lists the same workbooks. Links may have been refreshed since, so only their order
    /// and identity have to agree, and their current contents are kept.
    fn replayed_links(&self, wb: &Workbook, redo: bool) -> Option<Vec<ExternalBook>> {
        let expected = if redo { &self.links_before } else { &self.links_after };
        let live = &wb.links;
        let same_book = |a: &ExternalBook, b: &ExternalBook| {
            (!a.part.is_empty() && a.part == b.part)
                || a.target.eq_ignore_ascii_case(&b.target)
                || a.target.is_empty()
                || b.target.is_empty()
        };
        if live.len() < expected.len() || !live.iter().zip(expected).all(|(a, b)| same_book(a, b)) {
            return None;
        }
        // A link added later can only be renumbered while nothing refers to it by number.
        if live.len() > expected.len()
            && build_book_filters(wb)[expected.len()..].iter().any(|bf| bf.any_ref)
        {
            return None;
        }
        let mut next = live.clone();
        if redo {
            next.remove(self.link_idx);
        } else {
            next.insert(self.link_idx, self.links_before.get(self.link_idx)?.clone());
        }
        for (k, link) in next.iter_mut().enumerate() {
            link.index = k + 1;
        }
        Some(next)
    }

    /// Verify CAS preconditions and per-cell collaboration guards before mutating `wb`.
    pub fn matches_and_guards(
        &self,
        wb: &Workbook,
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &crate::Cell) -> bool,
    ) -> bool {
        let exp_names = if redo { &self.names_before } else { &self.names_after };
        if wb.names != *exp_names || self.replayed_links(wb, redo).is_none() {
            return false;
        }
        let blank = crate::Cell::default();
        for sh in &self.sheets {
            let Some(sheet) = wb.sheets.get(sh.sheet) else {
                return false;
            };
            if sheet.identity != sh.sheet_id {
                return false;
            }
            if let Some((b, a)) = &sh.cf {
                let exp_cf = if redo { b } else { a };
                if sheet.cf != *exp_cf {
                    return false;
                }
            }
            if let Some((b, a)) = &sh.dv {
                let exp_dv = if redo { b } else { a };
                if sheet.dv != *exp_dv {
                    return false;
                }
            }
            if !sh.column_matches(sheet, redo) {
                return false;
            }
            for d in &sh.cell_deltas {
                let key = crate::model::CellRef::new(d.row, d.col);
                let is_detached = sh.detached_spills.binary_search(&key).is_ok();
                let state = sheet.input_state(d.row, d.col);
                if is_detached && redo {
                    let live_blank_uncovered = !state.is_spill_tail()
                        && state.input.as_deref().is_none_or(crate::Cell::is_blank);
                    if !(state.is_spill_tail() || live_blank_uncovered)
                        || sheet.rich.contains_key(&(d.row, d.col))
                        || sheet.formula_of(d.row, d.col).is_some()
                        || !guard(sh.sheet, d.row, d.col, &blank)
                    {
                        return false;
                    }
                    continue;
                }
                if is_detached && !redo && state.is_spill_tail() {
                    return false;
                }
                let expected = if redo { &d.before } else { &d.after };
                let cur = state.input.as_deref().unwrap_or(&blank);
                if !cur.same_input(expected)
                    || d.dynamic.is_none_or(|(before_dyn, after_dyn)| {
                        state.declared_dynamic == if redo { before_dyn } else { after_dyn }
                    }) == false
                    || !guard(sh.sheet, d.row, d.col, cur)
                {
                    return false;
                }
            }
        }
        true
    }

    /// Apply this break-link delta in `redo` (forward) or Undo (`!redo`) direction.
    /// Caller must have verified [`Self::matches_and_guards`] first.
    pub fn apply(&self, wb: &mut Workbook, redo: bool) -> Vec<(usize, u32, u32)> {
        let Some(links) = self.replayed_links(wb, redo) else {
            return Vec::new();
        };
        wb.links = links;
        wb.links_removed = if redo { self.links_removed_after } else { self.links_removed_before };
        if self.names_before != self.names_after {
            wb.names = if redo {
                self.names_after.clone()
            } else {
                self.names_before.clone()
            };
            wb.names_dirty = true;
        }
        let mut touched = Vec::new();
        for sh in &self.sheets {
            let Some(sheet) = wb.sheets.get_mut(sh.sheet) else {
                continue;
            };
            if redo {
                for &(pos, _) in &sh.removed_spill_shapes {
                    sheet.spill_shapes.remove(&pos);
                }
                for &(anchor, rect) in &sh.removed_arrays {
                    sheet.arrays.retain(|&(a, r)| !(a == anchor && r == rect));
                }
                for d in &sh.cell_deltas {
                    let key = crate::model::CellRef::new(d.row, d.col);
                    let is_detached = sh.detached_spills.binary_search(&key).is_ok();
                    sheet.restore_cell_from_history(
                        d.row,
                        d.col,
                        Some(d.after.clone()),
                        is_detached.then_some(false),
                    );
                    if let Some((_, after_dyn)) = d.dynamic {
                        sheet.set_dynamic_formula_declaration(d.row, d.col, after_dyn);
                    }
                    touched.push((sh.sheet, d.row, d.col));
                }
            } else {
                for d in &sh.cell_deltas {
                    let key = crate::model::CellRef::new(d.row, d.col);
                    let is_detached = sh.detached_spills.binary_search(&key).is_ok();
                    sheet.restore_cell_from_history(
                        d.row,
                        d.col,
                        Some(d.before.clone()),
                        is_detached.then_some(true),
                    );
                    if let Some((before_dyn, _)) = d.dynamic {
                        sheet.set_dynamic_formula_declaration(d.row, d.col, before_dyn);
                    }
                    touched.push((sh.sheet, d.row, d.col));
                }
                for &(pos, shape) in &sh.removed_spill_shapes {
                    sheet.spill_shapes.insert(pos, shape);
                }
                for &(anchor, rect) in &sh.removed_arrays {
                    if !sheet.arrays.iter().any(|&(a, r)| a == anchor && r == rect) {
                        sheet.arrays.push((anchor, rect));
                    }
                }
            }
            if let Some((b, a)) = &sh.cf {
                sheet.cf = if redo { a.clone() } else { b.clone() };
                sheet.cf_dirty = true;
            }
            if let Some((b, a)) = &sh.dv {
                sheet.dv = if redo { a.clone() } else { b.clone() };
                sheet.dv_dirty = true;
            }
            sh.apply_columns(sheet, redo);
        }
        wb.dirty = true;
        touched
    }
}

/// Preview all `(sheet_idx, coords)` cells that [`break_link_with_undo`] will mutate
/// (including spilled tail cells of dynamic arrays referencing `link_idx`), for preflight checks.
pub fn break_link_affected_cells(wb: &Workbook, link_idx: usize) -> Vec<(usize, Vec<(u32, u32)>)> {
    link_cells(wb, link_idx, true)
}

/// Cells whose results come from `link_idx`. Changing its source keeps every link number, so
/// cells that use other links are not affected.
pub fn link_source_affected_cells(wb: &Workbook, link_idx: usize) -> Vec<(usize, Vec<(u32, u32)>)> {
    link_cells(wb, link_idx, false)
}

fn link_cells(wb: &Workbook, link_idx: usize, renumbers: bool) -> Vec<(usize, Vec<(u32, u32)>)> {
    if link_idx >= wb.links.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        let mut coords: std::collections::BTreeSet<(u32, u32)> = std::collections::BTreeSet::new();
        for (pos, view) in sheet.formula_cells() {
            let Some(fr) = view.formula_ref() else {
                continue;
            };
            if !fr.contains_bang() {
                continue;
            }
            let f_cow = fr.as_cow();
            let f = f_cow.as_ref();
            let mut hits_target = false;
            let mut hits_higher = false;
            for tok in book_tokens(f) {
                let book = tok.decoded(f);
                if !tok.bracketed && wb_has_sheet(wb, &book) {
                    continue;
                }
                let Some(idx) = resolve_book(wb, &book) else {
                    continue;
                };
                if idx == link_idx {
                    hits_target = true;
                } else if renumbers && idx > link_idx && book.parse::<usize>().is_ok() {
                    hits_higher = true;
                }
            }
            if hits_target || hits_higher {
                coords.insert((pos.row, pos.col));
            }
            if hits_target {
                if let Some(&(rows, cols)) = sheet.spill_shapes.get(&pos)
                    && rows > 0
                    && cols > 0
                {
                    let r2 = pos.row.saturating_add(rows - 1);
                    let c2 = pos.col.saturating_add(cols - 1);
                    for tail in spilled_inside(sheet, (pos.row, pos.col, r2, c2)) {
                        if tail != pos {
                            coords.insert((tail.row, tail.col));
                        }
                    }
                }
                for &(anchor, (r1, c1, r2, c2)) in &sheet.arrays {
                    if anchor == pos {
                        for tail in spilled_inside(sheet, (r1, c1, r2, c2)) {
                            if tail != pos {
                                coords.insert((tail.row, tail.col));
                            }
                        }
                    }
                }
            }
        }
        if !coords.is_empty() {
            out.push((si, coords.into_iter().collect()));
        }
    }
    out
}

pub(crate) fn uses_removed_sources(lookup: &Workbook, projected: &Workbook) -> bool {
    let retained = projected.links.len();
    let affected = |f: &str| {
        f.contains('!') && book_tokens(f).iter().any(|tok| {
            let book = tok.decoded(f);
            (tok.bracketed || !wb_has_sheet(projected, &book))
                && resolve_book(lookup, &book).is_some_and(|idx| idx >= retained)
        })
    };
    projected.names.iter().any(|(_, _, f)| affected(f))
        || projected.sheets.iter().any(|sh| {
            let mut found = false;
            for rule in sh.cf.blocks.iter().flat_map(|b| &b.rules) {
                rule.kind.visit_formulas(|_, f| found |= affected(f));
                if found { return true; }
            }
            sh.dv.iter().any(|dv| affected(&dv.f1) || affected(&dv.f2))
                || sh.tables.iter().flat_map(|t| t.calculated_columns.values()).any(|f| affected(f))
                || sh.charts.iter().any(|ch| crate::charts::ChartFormula::fields(ch)
                    .into_iter().any(|field| field.get(ch).is_some_and(|f| affected(f))))
                || sh.formula_cells().any(|(_, v)| v.formula_ref()
                    .is_some_and(|f| f.contains_bang() && affected(f.as_cow().as_ref())))
        })
}

/// Breaking or restoring a link renumbers the links from `position` on. True when a formula that
/// uses one of those numbers has the same text in `after`, so it would read another workbook.
pub(crate) fn leaves_stale_link_number(
    before: &Workbook,
    after: &Workbook,
    position: usize,
    breaking: bool,
) -> bool {
    let affected = |f: &str| {
        f.contains('!')
            && book_tokens(f).iter().any(|tok| {
                let book = tok.decoded(f);
                (tok.bracketed || !wb_has_sheet(before, &book))
                    && resolve_book(before, &book).is_some_and(|i| {
                        (breaking && i == position) || (i >= position && book.parse::<usize>().is_ok())
                    })
            })
    };
    before.names.iter().any(|name| affected(&name.2) && after.names.contains(name))
        || before.sheets.iter().zip(&after.sheets).any(|(old, new)| {
            let mut hit = false;
            if old.cf == new.cf {
                for rule in old.cf.blocks.iter().flat_map(|b| &b.rules) {
                    rule.kind.visit_formulas(|_, f| hit |= affected(f));
                }
            }
            hit || (old.dv == new.dv && old.dv.iter().any(|d| affected(&d.f1) || affected(&d.f2)))
                || old.tables.iter().any(|t| {
                    let same = new.tables.iter().find(|n| n.name == t.name);
                    t.calculated_columns.iter().any(|(col, f)| {
                        affected(f)
                            && same.is_some_and(|n| n.calculated_columns.get(col) == Some(f))
                    })
                })
                || old.formula_cells().any(|(at, view)| {
                    view.formula_ref().is_some_and(|formula| {
                        formula.contains_bang() && {
                            let text = formula.as_cow();
                            affected(&text)
                                && new
                                    .formula_ref_of(at.row, at.col)
                                    .is_some_and(|f| f.as_cow() == text)
                        }
                    })
                })
        })
}

/// True when breaking `link_idx` rewrites a defined name, conditional format, data validation or
/// table column formula: one that reads the link itself, or a later link that is renumbered.
pub fn break_link_changes_names_or_rules(wb: &Workbook, link_idx: usize) -> bool {
    let affected = |f: &str| {
        f.contains('!')
            && book_tokens(f).iter().any(|tok| {
                let book = tok.decoded(f);
                (tok.bracketed || !wb_has_sheet(wb, &book))
                    && resolve_book(wb, &book).is_some_and(|i| {
                        i == link_idx || (i > link_idx && book.parse::<usize>().is_ok())
                    })
            })
    };
    wb.names.iter().any(|(_, _, f)| affected(f))
        || wb.sheets.iter().any(|sheet| {
            let mut hit = false;
            for rule in sheet.cf.blocks.iter().flat_map(|b| &b.rules) {
                rule.kind.visit_formulas(|_, f| hit |= affected(f));
            }
            hit || sheet.dv.iter().any(|dv| affected(&dv.f1) || affected(&dv.f2))
                || sheet.tables.iter().flat_map(|t| t.calculated_columns.values()).any(|f| affected(f))
        })
}

/// Generated spill cells of `sheet` inside `rect`, sorted.
fn spilled_inside(
    sheet: &crate::model::Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> Vec<crate::model::CellRef> {
    let area = (u64::from(r2.saturating_sub(r1)) + 1) * (u64::from(c2.saturating_sub(c1)) + 1);
    let mut out: Vec<_> = if area <= sheet.spilled.len() as u64 {
        (r1..=r2)
            .flat_map(|r| (c1..=c2).map(move |c| crate::model::CellRef::new(r, c)))
            .filter(|k| sheet.spilled.contains(k))
            .collect()
    } else {
        sheet
            .spilled
            .iter()
            .copied()
            .filter(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            .collect()
    };
    out.sort_unstable();
    out
}

/// 断开第 `link_idx`（0 基）个外部链接，并返回完整可逆撤销增量（供 `Ctrl+Z` / `Ctrl+Y` 精确回放）。
pub fn break_link_with_undo(wb: &mut Workbook, link_idx: usize) -> Option<BreakLinkUndoDelta> {
    if link_idx >= wb.links.len() {
        return None;
    }
    let links_before = wb.links.clone();
    let links_removed_before = wb.links_removed;
    let names_before = wb.names.clone();
    // Read every frozen operand against the original link ordering, before changing
    // any formula or name that another expression might reference.
    let base = wb.clone();
    let rewrite = |f: &str, si: usize, freeze_cell: bool| -> Option<String> {
        let mut edits = Vec::new();
        let mut tokens = book_tokens(f).into_iter().peekable();
        while let Some(token) = tokens.next() {
            let book = token.decoded(f);
            if !token.bracketed && wb_has_sheet(&base, &book) {
                continue;
            }
            let Some(index) = resolve_book(&base, &book) else {
                continue;
            };
            if index == link_idx {
                if freeze_cell {
                    return None;
                }
                let mut end = reference_end(f, token.after_bang);
                // [1]Data!A1:[1]Data!A3 is one range. Evaluate it once,
                // before reindexing unrelated operands in the same expression.
                if let Some(rhs) = tokens.peek()
                    && rhs.start >= end
                    && f[end..rhs.start].trim() == if f[..end].ends_with(':') { "" } else { ":" }
                    && resolve_book(&base, &rhs.decoded(f)) == Some(index)
                {
                    end = reference_end(f, rhs.after_bang);
                    tokens.next();
                }
                let operand = &f[token.start..end];
                let value = crate::formula::eval_formula(&base, si, operand);
                edits.push((token.start..end, formula_constant(&value)));
            } else if index > link_idx && book.parse::<usize>().is_ok() {
                edits.push((token.book, index.to_string()));
            }
        }
        let mut out = f.to_owned();
        for (range, replacement) in edits.into_iter().rev() {
            out.replace_range(range, &replacement);
        }
        Some(out)
    };

    let mut converted = 0usize;
    let mut sheet_deltas = Vec::new();
    for (si, sheet) in wb.sheets.iter_mut().enumerate() {
        let sheet_id = sheet.identity;
        let formulas: Vec<_> = sheet
            .formula_cells()
            .filter_map(|(pos, view)| {
                let fr = view.formula_ref()?;
                if !fr.contains_bang() {
                    return None;
                }
                let f_cow = fr.as_cow();
                let f = f_cow.as_ref();
                let has_link_ref = book_tokens(f).iter().any(|tok| {
                    let book = tok.decoded(f);
                    (tok.bracketed || !wb_has_sheet(&base, &book))
                        && resolve_book(&base, &book).is_some_and(|idx| idx >= link_idx)
                });
                has_link_ref.then(|| (pos, fr.to_arc()))
            })
            .collect();

        let mut cell_deltas: Vec<crate::undo::CellDelta> = Vec::new();
        let mut detached_spills: Vec<crate::model::CellRef> = Vec::new();
        let mut removed_spill_shapes: Vec<(crate::model::CellRef, (u32, u32))> = Vec::new();
        let mut removed_arrays: Vec<(crate::model::CellRef, (u32, u32, u32, u32))> = Vec::new();
        let mut recorded_coords: std::collections::HashSet<(u32, u32)> =
            std::collections::HashSet::new();

        for (pos, f) in formulas {
            match rewrite(&f, si, true) {
                None => {
                    let before_cell = sheet
                        .get(pos.row, pos.col)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    let before_style = sheet.style_of(pos.row, pos.col);
                    let before_dyn = sheet.is_declared_dynamic_formula(pos.row, pos.col);
                    let shape = sheet.spill_shapes.remove(&pos);
                    if let Some(sh) = shape {
                        removed_spill_shapes.push((pos, sh));
                    }
                    let mut anchor_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
                    if let Some((rows, cols)) = shape
                        && rows > 0
                        && cols > 0
                    {
                        anchor_rects.push((
                            pos.row,
                            pos.col,
                            pos.row.saturating_add(rows - 1),
                            pos.col.saturating_add(cols - 1),
                        ));
                    }
                    let mut i_arr = 0usize;
                    while i_arr < sheet.arrays.len() {
                        if sheet.arrays[i_arr].0 == pos {
                            let (_, rect) = sheet.arrays.remove(i_arr);
                            removed_arrays.push((pos, rect));
                            anchor_rects.push(rect);
                        } else {
                            i_arr += 1;
                        }
                    }

                    let value = sheet.value(pos.row, pos.col);
                    let after_cell = crate::Cell {
                        value,
                        formula: None,
                    };
                    sheet.set(pos.row, pos.col, after_cell.clone());
                    sheet.set_dynamic_formula_declaration(pos.row, pos.col, false);
                    let after_style = sheet.style_of(pos.row, pos.col);
                    if recorded_coords.insert((pos.row, pos.col)) {
                        cell_deltas.push(crate::undo::CellDelta {
                            dynamic: before_dyn.then_some((true, false)),
                            sheet: si,
                            row: pos.row,
                            col: pos.col,
                            before: before_cell,
                            after: after_cell,
                            before_style,
                            after_style,
                        });
                    }
                    converted += 1;

                    // Convert spilled tail cells of the frozen dynamic/CSE array into ordinary
                    // static non-spilled values so subsequent recalculation never wipes them.
                    if !anchor_rects.is_empty() && !sheet.spilled.is_empty() {
                        let mut tails: Vec<crate::model::CellRef> = anchor_rects
                            .iter()
                            .flat_map(|&rect| spilled_inside(sheet, rect))
                            .filter(|&tail| tail != pos)
                            .collect();
                        tails.sort_unstable();
                        tails.dedup();
                        for tail in tails {
                            let before_tail = sheet
                                .get(tail.row, tail.col)
                                .map(|c| c.into_owned())
                                .unwrap_or_default();
                            let tail_style = sheet.style_of(tail.row, tail.col);
                            let after_tail = crate::Cell {
                                value: before_tail.value.clone(),
                                formula: None,
                            };
                            sheet.set(tail.row, tail.col, after_tail.clone());
                            detached_spills.push(tail);
                            if recorded_coords.insert((tail.row, tail.col)) {
                                cell_deltas.push(crate::undo::CellDelta {
                                    dynamic: None,
                                    sheet: si,
                                    row: tail.row,
                                    col: tail.col,
                                    before: before_tail,
                                    after: after_tail,
                                    before_style: tail_style,
                                    after_style: sheet.style_of(tail.row, tail.col),
                                });
                            }
                        }
                    }
                }
                Some(next) if next != f.as_ref() => {
                    let before_cell = sheet
                        .get(pos.row, pos.col)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    let style = sheet.style_of(pos.row, pos.col);
                    sheet.set_formula_in_place(pos.row, pos.col, next.into());
                    let after_cell = sheet
                        .get(pos.row, pos.col)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    if recorded_coords.insert((pos.row, pos.col)) {
                        cell_deltas.push(crate::undo::CellDelta {
                            dynamic: None,
                            sheet: si,
                            row: pos.row,
                            col: pos.col,
                            before: before_cell,
                            after: after_cell,
                            before_style: style,
                            after_style: style,
                        });
                    }
                }
                _ => {}
            }
        }

        let cf_before = (!sheet.cf.blocks.is_empty()).then(|| sheet.cf.clone());
        let mut cf_changed = false;
        for block in &mut sheet.cf.blocks {
            for rule in &mut block.rules {
                if rule
                    .kind
                    .rewrite_formulas(|f| rewrite(f, si, false).unwrap())
                {
                    sheet.cf_dirty = true;
                    cf_changed = true;
                }
            }
        }
        let cf = if cf_changed {
            cf_before.map(|b| (b, sheet.cf.clone()))
        } else {
            None
        };

        let dv_before = (!sheet.dv.is_empty()).then(|| sheet.dv.clone());
        let mut dv_changed = false;
        for dv in &mut sheet.dv {
            for f in [&mut dv.f1, &mut dv.f2] {
                let next = rewrite(f, si, false).unwrap();
                if next != *f {
                    *f = next;
                    sheet.dv_dirty = true;
                    dv_changed = true;
                }
            }
        }
        let dv = if dv_changed {
            dv_before.map(|b| (b, sheet.dv.clone()))
        } else {
            None
        };

        let mut calculated_columns = Vec::new();
        for table in &mut sheet.tables {
            table.calculated_columns.retain(|col, formula| {
                let next = rewrite(formula, si, true);
                if next.as_ref() == Some(formula) {
                    return true;
                }
                calculated_columns.push((
                    table.name.clone(),
                    col.clone(),
                    formula.clone(),
                    next.clone(),
                ));
                sheet.tables_dirty = true;
                next.is_some_and(|text| {
                    *formula = text;
                    true
                })
            });
        }

        detached_spills.sort_unstable();
        detached_spills.dedup();
        if !cell_deltas.is_empty()
            || !detached_spills.is_empty()
            || !removed_spill_shapes.is_empty()
            || !removed_arrays.is_empty()
            || cf.is_some()
            || dv.is_some()
            || !calculated_columns.is_empty()
        {
            sheet_deltas.push(BreakLinkSheetDelta {
                sheet: si,
                sheet_id,
                cell_deltas,
                detached_spills,
                removed_spill_shapes,
                removed_arrays,
                cf,
                dv,
                calculated_columns,
            });
        }
    }
    for (_, scope, formula) in &mut wb.names {
        let next = rewrite(formula, scope.unwrap_or(0), false).unwrap();
        if next != *formula {
            *formula = next;
            wb.names_dirty = true;
        }
    }
    wb.links.remove(link_idx);
    wb.links_removed = true;
    wb.dirty = true;
    for (k, l) in wb.links.iter_mut().enumerate() {
        l.index = k + 1;
    }
    let links_after = wb.links.clone();
    let links_removed_after = wb.links_removed;
    let names_after = wb.names.clone();
    Some(BreakLinkUndoDelta {
        converted,
        link_idx,
        links_before,
        links_after,
        links_removed_before,
        links_removed_after,
        names_before,
        names_after,
        sheets: sheet_deltas,
    })
}

/// 断开第 `link_idx`（0 基）个外部链接：
/// 把本簿内所有引用该外部工作簿的公式静态化为当前缓存值（保留 `cell.value`、清除 `formula`），
/// 同时把后续链接序号 `[k]`（k > link_idx + 1）重排为 `[k - 1]`，并移除链接条目。
/// 返回转换为静态数值的单元格数量。
pub fn break_link(wb: &mut Workbook, link_idx: usize) -> usize {
    break_link_with_undo(wb, link_idx).map_or(0, |d| d.converted)
}

struct BookToken {
    start: usize,
    book: std::ops::Range<usize>,
    after_bang: usize,
    bracketed: bool,
}

impl BookToken {
    fn decoded<'a>(&self, f: &'a str) -> std::borrow::Cow<'a, str> {
        let name = &f[self.book.clone()];
        if f.as_bytes()[self.start] == b'\'' && name.contains("''") {
            name.replace("''", "'").into()
        } else {
            name.into()
        }
    }
}

/// Recognize workbook qualifiers with a terminating bang. Brackets alone are
/// also used by structured references, including numeric year column headers.
fn book_tokens(formula: &str) -> Vec<BookToken> {
    let bytes = formula.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            b'"' => i = crate::refs::quoted_end(bytes, i, b'"'),
            b'\'' => {
                let end = crate::refs::quoted_end(bytes, i, b'\'');
                if let Some(after_bang) =
                    crate::refs::consume_quoted_ext_qualifier(bytes, formula, i)
                {
                    if end > i + 1
                        && let Some((open, close)) =
                            crate::refs::find_book_brackets(&formula[i + 1..end - 1])
                    {
                        let inner_start = i + 1;
                        tokens.push(BookToken {
                            start,
                            book: inner_start + open + 1..inner_start + close,
                            after_bang,
                            bracketed: true,
                        });
                    }
                    i = after_bang;
                } else if bytes.get(end) == Some(&b'!') {
                    tokens.push(BookToken {
                        start,
                        book: i + 1..end - 1,
                        after_bang: end + 1,
                        bracketed: false,
                    });
                    i = end + 1;
                } else {
                    i = end;
                }
            }
            b'[' => {
                if let Some(after_bang) = crate::refs::consume_ext_qualifier(bytes, i) {
                    let mut j = i;
                    let mut depth = 0usize;
                    while j < after_bang {
                        if bytes[j] == b'[' {
                            depth += 1;
                        } else if bytes[j] == b']' {
                            depth -= 1;
                        }
                        j += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    if depth == 0 && j > i + 1 {
                        tokens.push(BookToken {
                            start,
                            book: i + 1..j - 1,
                            after_bang,
                            bracketed: true,
                        });
                    }
                    i = after_bang;
                } else {
                    // Skip a complete (possibly nested) structured selector.
                    let mut depth = 1usize;
                    i += 1;
                    while i < bytes.len() && depth != 0 {
                        match bytes[i] {
                            b'\'' if i + 1 < bytes.len() => i += 1,
                            b'[' => depth += 1,
                            b']' => depth -= 1,
                            _ => {}
                        }
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }
    tokens
}

fn wb_has_sheet(wb: &Workbook, name: &str) -> bool {
    let trimmed = name.trim();
    if wb
        .sheets
        .iter()
        .any(|s| crate::path_norm::eq_nfc_case_insensitive(&s.name, trimmed))
    {
        return true;
    }
    let unquoted = unquote_sheet_name(trimmed);
    unquoted.as_ref() != trimmed
        && wb
            .sheets
            .iter()
            .any(|s| crate::path_norm::eq_nfc_case_insensitive(&s.name, unquoted.as_ref()))
}

fn reference_end(f: &str, start: usize) -> usize {
    let chars = f[start..].char_indices();
    for (i, ch) in chars {
        if !(ch.is_alphanumeric()
            || matches!(ch, '$' | '_' | '.' | ':' | '\\' | '#')
            || !ch.is_ascii() && !ch.is_whitespace())
        {
            return start + i;
        }
    }
    f.len()
}

fn formula_constant(value: &crate::formula::FValue) -> String {
    use crate::formula::FValue;
    match value {
        FValue::Empty => "0".into(),
        FValue::Number(n) => n.to_string(),
        FValue::Text(s) => format!("\"{}\"", s.replace('"', "\"\"")),
        FValue::Bool(v) => if *v { "TRUE" } else { "FALSE" }.into(),
        FValue::Error(e) => e.text().into(),
        FValue::Array(a) if a.rows > 0 && a.cols > 0 => format!(
            "{{{}}}",
            a.data
                .chunks(a.cols)
                .map(|row| row
                    .iter()
                    .map(formula_constant)
                    .collect::<Vec<_>>()
                    .join(","))
                .collect::<Vec<_>>()
                .join(";")
        ),
        _ => "#REF!".into(),
    }
}

fn book_needs_quotes(book: &str) -> bool {
    book.is_empty()
        || book.chars().any(|c| {
            c.is_whitespace() || !(c.is_alphanumeric() || matches!(c, '_' | '.'))
        })
}

fn sheet_part_valid_unquoted(sheet_part_raw: &str) -> bool {
    if sheet_part_raw.is_empty() {
        return true;
    }
    if sheet_part_raw.contains('\'') {
        return false;
    }
    if let Some((a, b)) = sheet_part_raw.split_once(':') {
        crate::refs::is_unquoted_local_sheet(a) && crate::refs::is_unquoted_local_sheet(b)
    } else {
        crate::refs::is_unquoted_local_sheet(sheet_part_raw)
    }
}

fn map_books<F: Fn(&str) -> String>(f: &str, map: F) -> String {
    let mut out = f.to_owned();
    for token in book_tokens(f).into_iter().rev().filter(|t| t.bracketed) {
        let old_decoded = token.decoded(f);
        let replacement = map(&old_decoded);
        if f.as_bytes()[token.start] == b'\'' {
            let escaped = replacement.replace('\'', "''");
            out.replace_range(token.book, &escaped);
        } else {
            let sheet_part_raw = &f[token.book.end + 1..token.after_bang - 1];
            let needs_quote = book_needs_quotes(&replacement)
                || (replacement != old_decoded.as_ref()
                    && !sheet_part_valid_unquoted(sheet_part_raw));
            if needs_quote {
                let unquoted_sheet = crate::refs::split_unquoted_ext_sheet_part(sheet_part_raw);
                let wrapped = format!(
                    "'[{}]{}'!",
                    replacement.replace('\'', "''"),
                    unquoted_sheet.replace('\'', "''")
                );
                out.replace_range(token.start..token.after_bang, &wrapped);
            } else {
                out.replace_range(token.book, &replacement);
            }
        }
    }
    out
}

/// 公式里出现没登记的工作簿时自动建链接，并尝试从磁盘读到表名和缓存。
///
/// 返回新增的链接数。Excel 里手输 `=[预算.xlsx]Sheet1!A1` 就是这个语义。
pub fn absorb_formula(wb: &mut Workbook, formula: &str) -> usize {
    let mut added = 0;
    for name in books_in_formula(formula) {
        if name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if resolve_book(wb, &name).is_some() {
            continue;
        }
        let fname = file_part(&name);
        if fname.is_empty() || fname.eq_ignore_ascii_case("") {
            continue;
        }
        wb.links.push(ExternalBook {
            index: wb.links.len() + 1,
            target: encode_ooxml_relative_segment(&fname),
            ..Default::default()
        });
        added += 1;
    }
    if added > 0 {
        refresh(wb);
    }
    added
}

/// 这条公式是否引用了外部工作簿
pub fn is_external_formula(f: &str) -> bool {
    !books_in_formula(f).is_empty()
}

/// 公式里引用了哪些外部工作簿（用于"用户手输公式后自动建链接"）
pub fn books_in_formula(f: &str) -> Vec<String> {
    let mut books: Vec<String> = Vec::new();
    for token in book_tokens(f).into_iter().filter(|t| t.bracketed) {
        let name = crate::path_norm::normalize_nfc_owned(&token.decoded(f));
        if !books
            .iter()
            .any(|old| crate::path_norm::eq_nfc_case_insensitive(old, &name))
        {
            books.push(name);
        }
    }
    books
}

// ---------------------------------------------------------------- 跨工作簿引用自动跟随（打开的源工作簿结构变更同步）

fn normalize_path_lexical_core(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match out.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    out.pop();
                }
                Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            std::path::Component::Normal(seg) => {
                out.push(&*crate::path_norm::normalize_os_str_nfc(seg));
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn strip_verbatim_path_buf(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.len() >= 8 && s.as_bytes()[..8].eq_ignore_ascii_case(br"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", &s[8..]))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// `path` without `.`, `..` and the `\\?\` prefix, without looking at the disk.
pub(crate) fn normalize_link_path(path: &Path) -> PathBuf {
    normalize_path_lexical_core(&strip_verbatim_path_buf(path))
}

pub(crate) fn abs_parent_dir(wb_path: &Path) -> Option<PathBuf> {
    let stripped = strip_verbatim_path_buf(wb_path);
    let abs = if stripped.is_absolute() {
        stripped
    } else if let Ok(cwd) = std::env::current_dir() {
        strip_verbatim_path_buf(&cwd).join(stripped)
    } else {
        stripped
    };
    let parent = abs.parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    Some(normalize_path_lexical_core(parent))
}

fn paths_equal_platform(a: &Path, b: &Path) -> bool {
    let sa = crate::path_norm::normalize_nfc(&a.to_string_lossy()).replace('/', "\\");
    let sb = crate::path_norm::normalize_nfc(&b.to_string_lossy()).replace('/', "\\");
    #[cfg(windows)]
    {
        sa.eq_ignore_ascii_case(&sb) || sa.to_lowercase() == sb.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        sa == sb
    }
}

fn is_relative_link_target(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if uri_scheme(t).is_some() {
        return false;
    }
    if t.starts_with('/') || t.starts_with('\\') {
        return false;
    }
    let b = t.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return false;
    }
    true
}

/// `\folder\Book.xls`: complete except for the drive, which is that of the workbook itself.
/// This is how Excel and WPS record a source of the same drive in an `.xls`.
pub(crate) fn is_drive_rooted_link_target(raw: &str) -> bool {
    let t = raw.trim();
    cfg!(windows) && t.starts_with(['/', '\\']) && !t[1..].starts_with(['/', '\\'])
}

/// Whether `target` names another file once its workbook moves from `old` to `new`.
fn link_follows_folder(target: &str, old: &Path, new: &Path) -> bool {
    let root = |p: &Path| p.components().next().map(|c| c.as_os_str().to_ascii_lowercase());
    is_relative_link_target(target) || is_drive_rooted_link_target(target) && root(old) != root(new)
}

/// Convert a local or UNC filesystem path into an OOXML-compatible `file:///` (or `file://server/...`)
/// raw-UTF-8 IRI (ASCII URI-unsafe punctuation percent-encoded, non-ASCII UTF-8 preserved raw).
pub fn path_to_file_url(path: &Path) -> String {
    let norm = normalize_path_lexical_core(&strip_verbatim_path_buf(path));
    let raw = crate::path_norm::normalize_nfc(&norm.to_string_lossy()).replace('\\', "/");
    let encode_segments = |s: &str, preserve_first_drive: bool| -> String {
        s.split('/')
            .enumerate()
            .map(|(i, seg)| {
                if preserve_first_drive
                    && i == 0
                    && seg.len() == 2
                    && seg.as_bytes()[0].is_ascii_alphabetic()
                    && seg.as_bytes()[1] == b':'
                {
                    seg.to_owned()
                } else {
                    encode_ooxml_relative_segment(seg)
                }
            })
            .collect::<Vec<_>>()
            .join("/")
    };
    if let Some(unc_rest) = raw.strip_prefix("//") {
        format!("file://{}", encode_segments(unc_rest, false))
    } else if let Some(unix_rest) = raw.strip_prefix('/') {
        format!("file:///{}", encode_segments(unix_rest, false))
    } else {
        format!("file:///{}", encode_segments(&raw, true))
    }
}

fn relative_ooxml_target(from_dir: &Path, to_file: &Path) -> Option<String> {
    use std::path::Component;
    let from_norm = normalize_path_lexical_core(&strip_verbatim_path_buf(from_dir));
    let to_norm = normalize_path_lexical_core(&strip_verbatim_path_buf(to_file));
    let from_comps: Vec<Component<'_>> = from_norm.components().collect();
    let to_comps: Vec<Component<'_>> = to_norm.components().collect();
    let comp_eq = |a: &Component<'_>, b: &Component<'_>| -> bool {
        match (a, b) {
            (Component::Prefix(pa), Component::Prefix(pb)) => {
                pa.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy())
            }
            (Component::RootDir, Component::RootDir) => true,
            (Component::Normal(na), Component::Normal(nb)) => {
                let sa = na.to_string_lossy();
                let sb = nb.to_string_lossy();
                #[cfg(windows)]
                {
                    crate::path_norm::eq_nfc_case_insensitive(&sa, &sb)
                }
                #[cfg(not(windows))]
                {
                    crate::path_norm::eq_nfc(&sa, &sb)
                }
            }
            _ => false,
        }
    };
    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && comp_eq(&from_comps[common], &to_comps[common])
    {
        common += 1;
    }
    // Must share the same root / drive / UNC share prefix to form a relative path.
    if common == 0 {
        return None;
    }
    if matches!(from_comps.first(), Some(Component::Prefix(_)))
        && matches!(from_comps.get(1), Some(Component::RootDir))
        && common < 2
    {
        return None;
    }
    let mut segs: Vec<String> = Vec::new();
    for comp in &from_comps[common..] {
        match comp {
            Component::Normal(_) => segs.push("..".to_owned()),
            _ => return None,
        }
    }
    for comp in &to_comps[common..] {
        match comp {
            Component::Normal(os) => {
                let raw_seg = os.to_string_lossy();
                let nfc = crate::path_norm::normalize_nfc(&raw_seg);
                segs.push(encode_ooxml_relative_segment(&nfc));
            }
            _ => return None,
        }
    }
    (!segs.is_empty()).then(|| segs.join("/"))
}

/// Fast check whether Save As from `old_wb_path` to `new_wb_path` requires rebasing any relative external link.
pub fn needs_rebase_for_paths(links: &[ExternalBook], old_wb_path: &Path, new_wb_path: &Path) -> bool {
    if links.is_empty() {
        return false;
    }
    let (Some(old_parent), Some(new_parent)) =
        (abs_parent_dir(old_wb_path), abs_parent_dir(new_wb_path))
    else {
        return false;
    };
    if paths_equal_platform(&old_parent, &new_parent) {
        return false;
    }
    links.iter().any(|l| link_follows_folder(&l.target, &old_parent, &new_parent))
}

/// Rebase relative `links[*].target` entries when a workbook is saved to a different directory
/// (Save As), preserving or backfilling `link.abs` cleanly so external links keep pointing
/// to the original target workbook instead of breaking or binding to the wrong directory.
pub fn rebase_links_between_paths(
    links: &mut [ExternalBook],
    old_wb_path: &Path,
    new_wb_path: &Path,
) -> bool {
    let (Some(old_parent), Some(new_parent)) =
        (abs_parent_dir(old_wb_path), abs_parent_dir(new_wb_path))
    else {
        return false;
    };
    if paths_equal_platform(&old_parent, &new_parent) {
        return false;
    }
    let mut changed = false;
    for link in links.iter_mut() {
        if !link_follows_folder(&link.target, &old_parent, &new_parent) {
            continue;
        }
        let rel_from_old = target_to_path(&link.target, Some(&old_parent))
            .map(|p| normalize_path_lexical_core(&strip_verbatim_path_buf(&p)));
        let abs_from_link = link
            .abs
            .as_deref()
            .and_then(|a| target_to_path(a, None))
            .map(|p| normalize_path_lexical_core(&strip_verbatim_path_buf(&p)));

        let abs_is_non_file_uri = link
            .abs
            .as_deref()
            .map(str::trim)
            .and_then(uri_scheme)
            .is_some_and(|scheme| !scheme.eq_ignore_ascii_case("file"));

        let resolved = if let Some(rel_p) = rel_from_old.as_ref().filter(|p| p.exists()) {
            let sync_abs = !abs_is_non_file_uri
                && (link.abs.is_none()
                    || abs_from_link
                        .as_ref()
                        .is_none_or(|a| !paths_equal_platform(a, rel_p) && !a.exists()));
            if sync_abs {
                link.abs = Some(path_to_file_url(rel_p));
                changed = true;
            }
            rel_p.clone()
        } else if let Some(abs_p) = abs_from_link.as_ref().filter(|p| p.exists()) {
            abs_p.clone()
        } else if let Some(rel_p) = rel_from_old {
            if link.abs.is_none() {
                link.abs = Some(path_to_file_url(&rel_p));
                changed = true;
            }
            rel_p
        } else {
            continue;
        };

        let new_target = relative_ooxml_target(&new_parent, &resolved)
            .unwrap_or_else(|| path_to_file_url(&resolved));
        if link.target != new_target {
            link.target = new_target;
            changed = true;
        }
    }
    changed
}

/// 把相对链接改成绝对链接，供脱离原路径的副本使用。副本没有路径，另存时无从换算相对目标。
/// 相对目标存在时以它为准，否则采用文件里记录的绝对地址。
pub(crate) fn detach_links_from_path(links: &mut [ExternalBook], wb_path: &Path) {
    let Some(parent) = abs_parent_dir(wb_path) else { return };
    let depends_on_path = |t: &str| is_relative_link_target(t) || is_drive_rooted_link_target(t);
    for link in links.iter_mut().filter(|l| depends_on_path(&l.target)) {
        let local = target_to_path(&link.target, Some(&parent))
            .map(|p| normalize_path_lexical_core(&strip_verbatim_path_buf(&p)));
        let recorded = link.abs.as_deref().map(str::trim).filter(|a| !a.is_empty());
        let target = match (&local, recorded) {
            (Some(p), Some(abs)) if !p.exists() => abs.to_owned(),
            (Some(p), _) => path_to_file_url(p),
            (None, Some(abs)) => abs.to_owned(),
            (None, None) => continue,
        };
        link.target = target;
    }
}

/// 纯词法解析外部链接的目标路径（不访问磁盘），正确对相对/绝对目标进行百分号解码与 NFC 归一化。
pub fn resolve_link_target_lexical(link: &ExternalBook, wb_path: Option<&Path>) -> Option<PathBuf> {
    let base = wb_path.and_then(Path::parent);
    if let Some(abs) = link.abs.as_deref()
        && let Some(p) = target_to_path(abs, None)
    {
        return Some(normalize_path_lexical_core(&p));
    }
    target_to_path(&link.target, base).map(|p| normalize_path_lexical_core(&p))
}

/// 根据目标工作簿命中的外部链接位置构造 `ExternalBookMatcher`。
pub fn matcher_for_links(
    links: &[ExternalBook],
    positions: &[usize],
    wb_path: Option<&Path>,
) -> crate::refs::ExternalBookMatcher {
    let mut m = crate::refs::ExternalBookMatcher::default();
    let push_unique = |vec: &mut Vec<String>, val: String| {
        if !val.is_empty()
            && !vec
                .iter()
                .any(|old| crate::path_norm::eq_nfc_case_insensitive(old, &val))
        {
            vec.push(val);
        }
    };
    for &pos in positions {
        let Some(link) = links.get(pos) else {
            continue;
        };
        if !m.indices.contains(&link.index) {
            m.indices.push(link.index);
        }
        push_unique(&mut m.targets, link.target.clone());
        push_unique(&mut m.targets, percent_decode(&link.target));
        push_unique(&mut m.file_names, link.file_name());
        if let Some(abs) = &link.abs {
            push_unique(&mut m.abs_urls, abs.clone());
            push_unique(&mut m.abs_urls, percent_decode(abs));
        }
        if let Some(lex) = resolve_link_target_lexical(link, wb_path) {
            push_unique(&mut m.abs_urls, lex.to_string_lossy().into_owned());
        }
    }
    m
}

/// 源工作簿发生会影响外部引用坐标/表名的结构性变更描述（用于自动传播到同窗口打开的下游工作簿）。
#[derive(Clone, Debug, PartialEq)]
pub enum ExternalRefChange {
    Transform {
        target_sheet: String,
        transform: crate::transform::CoordTransform,
    },
    DeleteRowIntervals {
        target_sheet: String,
        intervals: Vec<(u32, u32)>,
        col_band: Option<(u32, u32)>,
    },
    DeleteColIntervals {
        target_sheet: String,
        intervals: Vec<(u32, u32)>,
    },
    RenameSheet {
        old_name: String,
        new_name: String,
    },
    DeleteSheet {
        old_name: String,
        three_d_order: Vec<String>,
    },
    MoveRange {
        src_sheet: String,
        src_rect: (u32, u32, u32, u32),
        dst_sheet: String,
        dr: i64,
        dc: i64,
        rows: Option<Vec<u32>>,
        dest_rows: Option<Vec<u32>>,
    },
}

impl ExternalRefChange {
    pub fn from_structural(target_sheet: String, sheet_idx: usize, op: &crate::structural::Structural) -> Self {
        let transform = crate::transform::CoordTransform::from_structural(sheet_idx, op);
        Self::Transform {
            target_sheet,
            transform,
        }
    }

    pub fn from_axis_structural_patch(
        patch: &crate::axis_structural_sync::AxisStructuralPatch,
        forward: bool,
    ) -> Option<Self> {
        let target_sheet = patch
            .sheet_names
            .iter()
            .find(|(idx, _)| *idx == patch.sheet)
            .map(|(_, name)| name.clone())?;
        let op = if forward {
            patch.op.clone()
        } else {
            match patch.op {
                crate::structural::Structural::InsertRows { at, n } => {
                    crate::structural::Structural::DeleteRows { at, n }
                }
                crate::structural::Structural::DeleteRows { at, n } => {
                    crate::structural::Structural::InsertRows { at, n }
                }
                crate::structural::Structural::InsertCols { at, n } => {
                    crate::structural::Structural::DeleteCols { at, n }
                }
                crate::structural::Structural::DeleteCols { at, n } => {
                    crate::structural::Structural::InsertCols { at, n }
                }
            }
        };
        Some(Self::from_structural(target_sheet, patch.sheet, &op))
    }

    pub fn from_sheet_tab_patch(
        patch: &crate::room_tx::SheetTabPatch,
        forward: bool,
    ) -> Vec<Self> {
        use crate::room_tx::SheetTabOp;
        let mut out = Vec::new();
        if forward {
            let mut order = patch.base_sheets.clone();
            for op in &patch.ops {
                match op {
                    SheetTabOp::Insert { index, sheet } => {
                        let idx = (*index).min(order.len());
                        order.insert(idx, sheet.name.clone());
                    }
                    SheetTabOp::Duplicate { to, new_name, .. } => {
                        let idx = (*to).min(order.len());
                        order.insert(idx, new_name.clone());
                    }
                    SheetTabOp::Rename { index, old_name, new_name } => {
                        if let Some(slot) = order.get_mut(*index) {
                            *slot = new_name.clone();
                        }
                        out.push(Self::RenameSheet {
                            old_name: old_name.clone(),
                            new_name: new_name.clone(),
                        });
                    }
                    SheetTabOp::Delete { index, name } => {
                        out.push(Self::DeleteSheet {
                            old_name: name.clone(),
                            three_d_order: order.clone(),
                        });
                        if *index < order.len() {
                            order.remove(*index);
                        }
                    }
                    SheetTabOp::Move { from, to } => {
                        if *from < order.len() && *to < order.len() {
                            let s = order.remove(*from);
                            order.insert(*to, s);
                        }
                    }
                    SheetTabOp::Visibility { .. } => {}
                }
            }
        } else {
            for op in patch.ops.iter().rev() {
                if let SheetTabOp::Rename { old_name, new_name, .. } = op {
                    out.push(Self::RenameSheet {
                        old_name: new_name.clone(),
                        new_name: old_name.clone(),
                    });
                }
            }
        }
        out
    }

    pub fn from_delete_row_intervals_patch(
        patch: &crate::room_tx::DeleteRowIntervalsPatch,
    ) -> Option<Self> {
        let target_sheet = patch
            .sheet_names
            .iter()
            .find(|(idx, _)| *idx == patch.sheet)
            .map(|(_, name)| name.clone())?;
        if patch.delete_row_intervals.is_empty() {
            return None;
        }
        Some(Self::DeleteRowIntervals {
            target_sheet,
            intervals: patch.delete_row_intervals.clone(),
            col_band: None,
        })
    }

    pub fn from_delete_band_rows_patch(
        patch: &crate::band_delete_sync::DeleteBandRowsPatch,
        forward: bool,
    ) -> Vec<Self> {
        let Some(target_sheet) = patch
            .sheet_names
            .iter()
            .find(|(idx, _)| *idx == patch.sheet)
            .map(|(_, name)| name.clone())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if forward {
            for band in &patch.bands {
                if !band.rows.is_empty() {
                    out.push(Self::DeleteRowIntervals {
                        target_sheet: target_sheet.clone(),
                        intervals: band.rows.clone(),
                        col_band: Some(band.cols),
                    });
                }
            }
        } else {
            for band in patch.bands.iter().rev() {
                for &(lo, hi) in &band.rows {
                    out.push(Self::Transform {
                        target_sheet: target_sheet.clone(),
                        transform: crate::transform::CoordTransform::AxisShift {
                            sheet_idx: patch.sheet,
                            axis: crate::refs::Axis::Row,
                            at: lo,
                            n: hi.saturating_sub(lo).saturating_add(1),
                            delete: false,
                            band: Some(band.cols),
                        },
                    });
                }
            }
        }
        out
    }

    pub fn from_subtotal_patch(
        patch: &crate::axis_structural_sync::SubtotalPatch,
        forward: bool,
    ) -> Vec<Self> {
        let Some(target_sheet) = patch
            .sheet_names
            .iter()
            .find(|(idx, _)| *idx == patch.sheet)
            .map(|(_, name)| name.clone())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if forward {
            if !patch.delete_intervals.is_empty() {
                out.push(Self::DeleteRowIntervals {
                    target_sheet: target_sheet.clone(),
                    intervals: patch.delete_intervals.clone(),
                    col_band: None,
                });
            }
            if !patch.insert_positions.is_empty() {
                out.push(Self::Transform {
                    target_sheet,
                    transform: crate::transform::CoordTransform::from_multi_insert(
                        patch.sheet,
                        crate::refs::Axis::Row,
                        patch.insert_positions.clone(),
                    ),
                });
            }
        } else {
            if !patch.insert_positions.is_empty() {
                let mut del_intervals: Vec<(u32, u32)> = Vec::new();
                for (idx, &pos) in patch.insert_positions.iter().enumerate() {
                    let row = pos.saturating_add(idx as u32);
                    if let Some(last) = del_intervals.last_mut()
                        && row == last.1.saturating_add(1)
                    {
                        last.1 = row;
                    } else {
                        del_intervals.push((row, row));
                    }
                }
                out.push(Self::DeleteRowIntervals {
                    target_sheet: target_sheet.clone(),
                    intervals: del_intervals,
                    col_band: None,
                });
            }
            for &(lo, hi) in &patch.delete_intervals {
                out.push(Self::Transform {
                    target_sheet: target_sheet.clone(),
                    transform: crate::transform::CoordTransform::AxisShift {
                        sheet_idx: patch.sheet,
                        axis: crate::refs::Axis::Row,
                        at: lo,
                        n: hi.saturating_sub(lo).saturating_add(1),
                        delete: false,
                        band: None,
                    },
                });
            }
        }
        out
    }

    pub fn from_cell_shift_patch(
        patch: &crate::cell_shift_patch::CellShiftPatch,
        forward: bool,
    ) -> Option<Self> {
        let target_sheet = patch.target_sheet_name()?.to_owned();
        let mut op = patch.operation();
        if !forward {
            op.insert = !op.insert;
        }
        let transform = crate::transform::CoordTransform::from_cell_shift(patch.target_sheet(), &op);
        Some(Self::Transform {
            target_sheet,
            transform,
        })
    }

    pub fn from_axis_permute_patch(
        patch: &crate::room_tx::AxisPermutePatch,
        forward: bool,
    ) -> Option<Self> {
        let target_sheet = patch
            .sheet_names
            .iter()
            .find(|(idx, _)| *idx == patch.sheet)
            .map(|(_, name)| name.clone())?;
        let axis = if patch.horizontal {
            crate::refs::Axis::Col
        } else {
            crate::refs::Axis::Row
        };
        let (from, at) = if forward {
            (patch.from, patch.at)
        } else {
            (patch.at, patch.from)
        };
        let transform = crate::transform::CoordTransform::from_axis_permute(
            patch.sheet,
            axis,
            from,
            patch.n,
            at,
        )?;
        Some(Self::Transform {
            target_sheet,
            transform,
        })
    }

    pub fn from_conditional_paste_patch(
        patch: &crate::cell_shift_patch::ConditionalPastePatch,
        forward: bool,
    ) -> Option<Self> {
        patch.external_ref_change(forward)
    }
}

/// 单个受影响工作表的外部引用传播可逆快照（采用 Store CoW 共享与版本 CAS 保护）。
#[derive(Clone, Debug)]
pub struct ExternalRefSheetRollback {
    pub sheet_identity: u64,
    pub before_cells: crate::store::Store,
    pub after_cells: crate::store::Store,
    pub before_version: crate::store::CellVersion,
    pub after_version: crate::store::CellVersion,
    pub before_cf: Option<crate::cf::CfSheet>,
    pub after_cf: Option<crate::cf::CfSheet>,
    pub before_dv: Option<Vec<crate::dv::DataValidation>>,
    pub after_dv: Option<Vec<crate::dv::DataValidation>>,
    pub before_calc_cols: Option<Vec<BTreeMap<String, String>>>,
    pub after_calc_cols: Option<Vec<BTreeMap<String, String>>>,
}

/// 单次跨工作簿外部引用自动改写的可逆记录（支持源工作簿撤销/重做时精确还原，含 `#REF!` 破坏性删除还原，且绝不覆盖用户期间在下游工作簿做出的独立编辑）。
#[derive(Clone, Debug)]
pub struct ExternalRefRollback {
    pub sheets: Vec<ExternalRefSheetRollback>,
    pub before_names: Option<Vec<(String, Option<usize>, String)>>,
    pub after_names: Option<Vec<(String, Option<usize>, String)>>,
    pub link_sheets: Vec<(usize, Vec<String>, Vec<String>)>,
}

/// `Workbook::apply_external_ref_changes` 与 `replay_external_ref_rollback_detailed` 的返回结果。
#[derive(Debug, Default)]
pub struct ExternalRefApplyResult {
    pub changed: bool,
    pub changed_cells: Vec<(usize, u32, u32)>,
    pub changed_cf_sheets: Vec<usize>,
    pub changed_cf_ranges: Vec<(usize, (u32, u32, u32, u32))>,
    pub changed_dv_sheets: Vec<usize>,
    pub changed_table_sheets: Vec<usize>,
    pub names_changed: bool,
    pub links_changed: bool,
    pub rollback: Option<ExternalRefRollback>,
}

fn rewrite_formula_for_external_change(
    formula: &str,
    change: &ExternalRefChange,
    ext: &crate::refs::ExternalBookMatcher,
) -> String {
    if !formula.as_bytes().contains(&b'[') || ext.is_empty() {
        return formula.to_owned();
    }
    match change {
        ExternalRefChange::Transform { target_sheet, transform } => match transform {
            crate::transform::CoordTransform::AxisShift {
                axis,
                at,
                n,
                delete,
                band,
                ..
            } => {
                if *n == 0 {
                    return formula.to_owned();
                }
                let sh = crate::refs::Shift {
                    axis: *axis,
                    at: *at,
                    n: *n,
                    delete: *delete,
                    target_sheet: target_sheet.clone(),
                    own_sheet: String::new(),
                    translate: None,
                    row_filter: if *axis == crate::refs::Axis::Col { *band } else { None },
                    col_filter: if *axis == crate::refs::Axis::Row { *band } else { None },
                };
                crate::refs::rewrite_external(formula, &sh, ext)
            }
            crate::transform::CoordTransform::AxisPermute { axis, from, n, at, .. } => {
                crate::refs::rewrite_external_permute(formula, *axis, *from, *n, *at, target_sheet, ext)
            }
            crate::transform::CoordTransform::MultiInsert { axis, positions, .. } => {
                if positions.is_empty() {
                    return formula.to_owned();
                }
                let sh = crate::refs::Shift {
                    axis: *axis,
                    at: positions[0],
                    n: positions.len() as u32,
                    delete: false,
                    target_sheet: target_sheet.clone(),
                    own_sheet: String::new(),
                    ..Default::default()
                };
                let ms = crate::refs::MappedShift {
                    shift: &sh,
                    insertions: positions,
                };
                crate::refs::rewrite_external_mapped(formula, &ms, ext)
            }
        },
        ExternalRefChange::DeleteRowIntervals {
            target_sheet,
            intervals,
            col_band,
        } => {
            let mut cur = formula.to_owned();
            for &(lo, hi) in intervals.iter().rev() {
                let sh = crate::refs::Shift {
                    axis: crate::refs::Axis::Row,
                    at: lo,
                    n: hi.saturating_sub(lo).saturating_add(1),
                    delete: true,
                    target_sheet: target_sheet.clone(),
                    own_sheet: String::new(),
                    col_filter: *col_band,
                    ..Default::default()
                };
                cur = crate::refs::rewrite_external(&cur, &sh, ext);
            }
            cur
        }
        ExternalRefChange::DeleteColIntervals {
            target_sheet,
            intervals,
        } => {
            let mut cur = formula.to_owned();
            for &(lo, hi) in intervals.iter().rev() {
                let sh = crate::refs::Shift {
                    axis: crate::refs::Axis::Col,
                    at: lo,
                    n: hi.saturating_sub(lo).saturating_add(1),
                    delete: true,
                    target_sheet: target_sheet.clone(),
                    own_sheet: String::new(),
                    ..Default::default()
                };
                cur = crate::refs::rewrite_external(&cur, &sh, ext);
            }
            cur
        }
        ExternalRefChange::RenameSheet { old_name, new_name } => {
            crate::refs::rewrite_external_sheet(formula, old_name, Some(new_name), None, ext)
        }
        ExternalRefChange::DeleteSheet {
            old_name,
            three_d_order,
        } => crate::refs::rewrite_external_sheet(
            formula,
            old_name,
            None,
            Some(three_d_order),
            ext,
        ),
        ExternalRefChange::MoveRange {
            src_sheet,
            src_rect,
            dst_sheet,
            dr,
            dc,
            rows,
            dest_rows,
        } => crate::refs::relocate_external_moved_range(
            formula,
            src_sheet,
            *src_rect,
            dst_sheet,
            *dr,
            *dc,
            rows.as_deref(),
            dest_rows.as_deref(),
            ext,
        ),
    }
}

impl Workbook {
    /// 将同窗口已打开源工作簿上发生的一组结构/表名/移动变更自动传播到本工作簿指向该源工作簿的所有外部引用
    /// （单元格公式、共享公式模板、定义名称、隐藏名称、条件格式、数据验证、表格计算列与 `link.sheets`）。
    pub fn apply_external_ref_changes(
        &mut self,
        matching_link_positions: &[usize],
        changes: &[ExternalRefChange],
        collect_cells: bool,
        capture_rollback: bool,
    ) -> ExternalRefApplyResult {
        let mut res = ExternalRefApplyResult::default();
        if matching_link_positions.is_empty() || changes.is_empty() || self.links.is_empty() {
            return res;
        }
        let ext = matcher_for_links(&self.links, matching_link_positions, self.path.as_deref());
        if ext.is_empty() {
            return res;
        }

        let sheet_count = self.sheets.len();
        let pre_cells: Vec<Option<(crate::store::Store, crate::store::CellVersion)>> =
            if capture_rollback {
                self.sheets
                    .iter()
                    .map(|sh| Some((sh.cells.clone(), sh.cells.version.clone())))
                    .collect()
            } else {
                vec![None; sheet_count]
            };
        let pre_cf: Vec<Option<crate::cf::CfSheet>> = if capture_rollback {
            self.sheets
                .iter()
                .map(|sh| (!sh.cf.blocks.is_empty()).then(|| sh.cf.clone()))
                .collect()
        } else {
            vec![None; sheet_count]
        };
        let pre_dv: Vec<Option<Vec<crate::dv::DataValidation>>> = if capture_rollback {
            self.sheets
                .iter()
                .map(|sh| (!sh.dv.is_empty()).then(|| sh.dv.clone()))
                .collect()
        } else {
            vec![None; sheet_count]
        };
        let pre_calc_cols: Vec<Option<Vec<BTreeMap<String, String>>>> = if capture_rollback {
            self.sheets
                .iter()
                .map(|sh| {
                    sh.tables
                        .iter()
                        .any(|t| !t.calculated_columns.is_empty())
                        .then(|| {
                            sh.tables
                                .iter()
                                .map(|t| t.calculated_columns.clone())
                                .collect()
                        })
                })
                .collect()
        } else {
            vec![None; sheet_count]
        };
        let pre_names = (capture_rollback && !self.names.is_empty()).then(|| self.names.clone());
        let pre_link_sheets: Vec<(usize, Vec<String>)> = if capture_rollback {
            matching_link_positions
                .iter()
                .filter_map(|&pos| self.links.get(pos).map(|l| (pos, l.sheets.clone())))
                .collect()
        } else {
            Vec::new()
        };

        let mut sheet_cells_changed = vec![false; sheet_count];
        let mut sheet_cf_changed = vec![false; sheet_count];
        let mut sheet_dv_changed = vec![false; sheet_count];
        let mut sheet_calc_cols_changed = vec![false; sheet_count];
        let mut names_changed = false;
        let mut links_changed = false;

        for change in changes {
            // 1. Workbook defined names (includes hidden names)
            for (_, _, refers) in &mut self.names {
                let next = rewrite_formula_for_external_change(refers, change, &ext);
                if next != *refers {
                    *refers = next;
                    names_changed = true;
                }
            }

            // 2. Per-sheet cell formulas, CF, DV, table calculated columns
            for (si, sh) in self.sheets.iter_mut().enumerate() {
                let (c_changed, coords) = match change {
                    ExternalRefChange::Transform { target_sheet, transform } => match transform {
                        crate::transform::CoordTransform::AxisShift {
                            axis,
                            at,
                            n,
                            delete,
                            band,
                            ..
                        } => {
                            if *n == 0 {
                                (false, Vec::new())
                            } else {
                                let shift = crate::refs::Shift {
                                    axis: *axis,
                                    at: *at,
                                    n: *n,
                                    delete: *delete,
                                    target_sheet: target_sheet.clone(),
                                    own_sheet: String::new(),
                                    translate: None,
                                    row_filter: if *axis == crate::refs::Axis::Col { *band } else { None },
                                    col_filter: if *axis == crate::refs::Axis::Row { *band } else { None },
                                };
                                let ms = crate::refs::MappedShift {
                                    shift: &shift,
                                    insertions: &[],
                                };
                                sh.cells.rewrite_formulas_external_mapped_shift(
                                    target_sheet,
                                    &ms,
                                    &ext,
                                    collect_cells,
                                )
                            }
                        }
                        crate::transform::CoordTransform::AxisPermute { axis, from, n, at, .. } => {
                            sh.cells.rewrite_formulas_external_permute(
                                target_sheet,
                                *axis,
                                *from,
                                *n,
                                *at,
                                &ext,
                                collect_cells,
                            )
                        }
                        crate::transform::CoordTransform::MultiInsert { axis, positions, .. } => {
                            if positions.is_empty() {
                                (false, Vec::new())
                            } else {
                                let shift = crate::refs::Shift {
                                    axis: *axis,
                                    at: positions[0],
                                    n: positions.len() as u32,
                                    delete: false,
                                    target_sheet: target_sheet.clone(),
                                    own_sheet: String::new(),
                                    ..Default::default()
                                };
                                let ms = crate::refs::MappedShift {
                                    shift: &shift,
                                    insertions: positions,
                                };
                                sh.cells.rewrite_formulas_external_mapped_shift(
                                    target_sheet,
                                    &ms,
                                    &ext,
                                    collect_cells,
                                )
                            }
                        }
                    },
                    ExternalRefChange::DeleteRowIntervals {
                        target_sheet,
                        intervals,
                        col_band,
                    } => {
                        if intervals.is_empty() {
                            (false, Vec::new())
                        } else {
                            let mut prefix_deleted = Vec::with_capacity(intervals.len() + 1);
                            let mut acc = 0u32;
                            prefix_deleted.push(0);
                            for &(lo, hi) in intervals {
                                acc = acc.saturating_add(hi.saturating_sub(lo).saturating_add(1));
                                prefix_deleted.push(acc);
                            }
                            sh.cells.rewrite_formulas_external_delete_row_intervals(
                                target_sheet,
                                intervals,
                                &prefix_deleted,
                                *col_band,
                                &ext,
                                collect_cells,
                                |old| {
                                    let next = rewrite_formula_for_external_change(old, change, &ext);
                                    (next != old).then(|| std::sync::Arc::<str>::from(next))
                                },
                            )
                        }
                    }
                    ExternalRefChange::DeleteColIntervals {
                        target_sheet,
                        intervals,
                    } => {
                        let mut any_col_chg = false;
                        let mut all_col_coords = Vec::new();
                        for &(lo, hi) in intervals.iter().rev() {
                            let shift = crate::refs::Shift {
                                axis: crate::refs::Axis::Col,
                                at: lo,
                                n: hi.saturating_sub(lo).saturating_add(1),
                                delete: true,
                                target_sheet: target_sheet.clone(),
                                own_sheet: String::new(),
                                ..Default::default()
                            };
                            let ms = crate::refs::MappedShift {
                                shift: &shift,
                                insertions: &[],
                            };
                            let (step_chg, step_coords) =
                                sh.cells.rewrite_formulas_external_mapped_shift(
                                    target_sheet,
                                    &ms,
                                    &ext,
                                    collect_cells,
                                );
                            any_col_chg |= step_chg;
                            all_col_coords.extend(step_coords);
                        }
                        (any_col_chg, all_col_coords)
                    }
                    ExternalRefChange::RenameSheet { old_name, new_name } => {
                        sh.cells.rewrite_formulas_external_sheet(
                            old_name,
                            Some(new_name),
                            None,
                            &ext,
                            collect_cells,
                        )
                    }
                    ExternalRefChange::DeleteSheet {
                        old_name,
                        three_d_order,
                    } => sh.cells.rewrite_formulas_external_sheet(
                        old_name,
                        None,
                        Some(three_d_order),
                        &ext,
                        collect_cells,
                    ),
                    ExternalRefChange::MoveRange {
                        src_sheet,
                        src_rect,
                        dst_sheet,
                        dr,
                        dc,
                        rows,
                        dest_rows,
                    } => sh.cells.rewrite_formulas_external_move_range(
                        src_sheet,
                        *src_rect,
                        dst_sheet,
                        *dr,
                        *dc,
                        rows.as_deref(),
                        dest_rows.as_deref(),
                        &ext,
                        collect_cells,
                    ),
                };
                if c_changed {
                    sheet_cells_changed[si] = true;
                    if collect_cells {
                        for cref in coords {
                            res.changed_cells.push((si, cref.row, cref.col));
                        }
                    }
                }
                for blk in &mut sh.cf.blocks {
                    let mut blk_changed = false;
                    for rule in &mut blk.rules {
                        if rule.kind.rewrite_formulas(|f| {
                            rewrite_formula_for_external_change(f, change, &ext)
                        }) {
                            blk_changed = true;
                            sh.cf_dirty = true;
                            sheet_cf_changed[si] = true;
                        }
                    }
                    if blk_changed {
                        for &rect in &blk.ranges {
                            res.changed_cf_ranges.push((si, rect));
                        }
                    }
                }
                for dv in &mut sh.dv {
                    let f1 = rewrite_formula_for_external_change(&dv.f1, change, &ext);
                    let f2 = rewrite_formula_for_external_change(&dv.f2, change, &ext);
                    if dv.f1 != f1 || dv.f2 != f2 {
                        dv.f1 = f1;
                        dv.f2 = f2;
                        sh.dv_dirty = true;
                        sheet_dv_changed[si] = true;
                    }
                }
                for table in &mut sh.tables {
                    for formula in table.calculated_columns.values_mut() {
                        let next = rewrite_formula_for_external_change(formula, change, &ext);
                        if next != *formula {
                            *formula = next;
                            sh.tables_dirty = true;
                            sheet_calc_cols_changed[si] = true;
                        }
                    }
                }
            }

            // 3. Keep `wb.links[pos].sheets` aligned on RenameSheet
            if let ExternalRefChange::RenameSheet { old_name, new_name } = change {
                for &pos in matching_link_positions {
                    if let Some(link) = self.links.get_mut(pos) {
                        for s in &mut link.sheets {
                            if crate::path_norm::eq_nfc_case_insensitive(s, old_name) {
                                *s = new_name.clone();
                                link.refreshed = true;
                                links_changed = true;
                            }
                        }
                    }
                }
            }
        }

        let mut any_sheet_changed = false;
        for (si, sh) in self.sheets.iter_mut().enumerate() {
            if sheet_cells_changed[si] {
                sh.bump_formula_revision();
                sh.edited = true;
                any_sheet_changed = true;
            }
            if sheet_cf_changed[si] {
                res.changed_cf_sheets.push(si);
                any_sheet_changed = true;
            }
            if sheet_dv_changed[si] {
                res.changed_dv_sheets.push(si);
                any_sheet_changed = true;
            }
            if sheet_calc_cols_changed[si] {
                res.changed_table_sheets.push(si);
                any_sheet_changed = true;
            }
        }
        if names_changed {
            self.names_dirty = true;
        }
        res.names_changed = names_changed;
        res.links_changed = links_changed;
        if res.changed_cf_ranges.len() > 1 {
            res.changed_cf_ranges.sort_unstable();
            res.changed_cf_ranges.dedup();
        }
        let any_changed = any_sheet_changed || names_changed || links_changed;
        if !any_changed {
            return res;
        }

        if collect_cells && res.changed_cells.len() > 1 {
            res.changed_cells.sort_unstable();
            res.changed_cells.dedup();
        }
        self.dirty = true;
        self.bump_coord_epoch();
        res.changed = true;

        if capture_rollback {
            let mut sheet_rollbacks = Vec::new();
            for (si, sh) in self.sheets.iter().enumerate() {
                if !sheet_cells_changed[si]
                    && !sheet_cf_changed[si]
                    && !sheet_dv_changed[si]
                    && !sheet_calc_cols_changed[si]
                {
                    continue;
                }
                let (before_cells, before_version) = pre_cells[si]
                    .clone()
                    .unwrap_or_else(|| (sh.cells.clone(), sh.cells.version.clone()));
                sheet_rollbacks.push(ExternalRefSheetRollback {
                    sheet_identity: sh.identity,
                    before_cells,
                    after_cells: sh.cells.clone(),
                    before_version,
                    after_version: sh.cells.version.clone(),
                    before_cf: sheet_cf_changed[si].then(|| pre_cf[si].clone().unwrap_or_default()),
                    after_cf: sheet_cf_changed[si].then(|| sh.cf.clone()),
                    before_dv: sheet_dv_changed[si].then(|| pre_dv[si].clone().unwrap_or_default()),
                    after_dv: sheet_dv_changed[si].then(|| sh.dv.clone()),
                    before_calc_cols: sheet_calc_cols_changed[si]
                        .then(|| pre_calc_cols[si].clone().unwrap_or_default()),
                    after_calc_cols: sheet_calc_cols_changed[si].then(|| {
                        sh.tables
                            .iter()
                            .map(|t| t.calculated_columns.clone())
                            .collect()
                    }),
                });
            }
            let link_sheets = if links_changed {
                pre_link_sheets
                    .into_iter()
                    .filter_map(|(pos, before)| {
                        let after = self.links.get(pos)?.sheets.clone();
                        (before != after).then_some((pos, before, after))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            res.rollback = Some(ExternalRefRollback {
                sheets: sheet_rollbacks,
                before_names: names_changed.then(|| pre_names.unwrap_or_default()),
                after_names: names_changed.then(|| self.names.clone()),
                link_sheets,
            });
        }
        res
    }

    /// 撤销（`forward = false`）或重做（`forward = true`）一次跨工作簿外部引用自动传播记录。
    /// 若工作表在此期间未被独立修改，走 O(1) Store 切换；若期间已有独立编辑，则自动降级为
    /// 逐格公式 CAS 还原，绝不覆盖用户独立编辑的内容。
    pub fn replay_external_ref_rollback(
        &mut self,
        rb: &mut ExternalRefRollback,
        forward: bool,
        collect_cells: bool,
    ) -> (bool, Vec<(usize, u32, u32)>) {
        let res = self.replay_external_ref_rollback_detailed(rb, forward, collect_cells);
        (res.changed, res.changed_cells)
    }

    /// 完整版外部引用传播撤销/重做回放，同时报告受影响的单元格、条件格式、数据验证、表格计算列、定义名称与外部链接。
    pub fn replay_external_ref_rollback_detailed(
        &mut self,
        rb: &mut ExternalRefRollback,
        forward: bool,
        collect_cells: bool,
    ) -> ExternalRefApplyResult {
        let mut res = ExternalRefApplyResult::default();
        let mut any_changed = false;

        for sr in &mut rb.sheets {
            let Some(si) = self
                .sheets
                .iter()
                .position(|sh| sh.identity == sr.sheet_identity)
            else {
                continue;
            };
            let sh = &mut self.sheets[si];
            let (target_cells, expected_cells, expected_ver) = if forward {
                (&sr.after_cells, &sr.before_cells, &sr.before_version)
            } else {
                (&sr.before_cells, &sr.after_cells, &sr.after_version)
            };
            let mut cells_changed = false;
            if sh.cells.version == *expected_ver {
                if collect_cells {
                    let mut journal = crate::CellJournal::default();
                    expected_cells.diff_into_journal(target_cells, &mut journal);
                    for cref in journal.iter() {
                        res.changed_cells.push((si, cref.row, cref.col));
                    }
                }
                sh.cells = target_cells.clone();
                sh.cells.bump_input_and_version();
                if forward {
                    sr.after_version = sh.cells.version.clone();
                } else {
                    sr.before_version = sh.cells.version.clone();
                }
                cells_changed = true;
            } else {
                let mut journal = crate::CellJournal::default();
                expected_cells.diff_into_journal(target_cells, &mut journal);
                for cref in journal.iter() {
                    let exp_f = expected_cells
                        .get(cref.row, cref.col)
                        .and_then(|c| c.formula.clone());
                    let cur_cell = sh.cells.get(cref.row, cref.col).map(|c| c.into_owned());
                    let cur_f = cur_cell.as_ref().and_then(|c| c.formula.clone());
                    if cur_f != exp_f {
                        continue;
                    }
                    let tgt_f = target_cells
                        .get(cref.row, cref.col)
                        .and_then(|c| c.formula.clone());
                    if cur_f != tgt_f {
                        let mut updated = cur_cell.unwrap_or_default();
                        updated.formula = tgt_f;
                        sh.cells.set(cref.row, cref.col, updated);
                        cells_changed = true;
                        if collect_cells {
                            res.changed_cells.push((si, cref.row, cref.col));
                        }
                    }
                }
            }
            if cells_changed {
                sh.bump_formula_revision();
                sh.edited = true;
                any_changed = true;
            }
            if let (Some(b_cf), Some(a_cf)) = (&sr.before_cf, &sr.after_cf) {
                let (tgt, exp) = if forward { (a_cf, b_cf) } else { (b_cf, a_cf) };
                if sh.cf == *exp {
                    for i in 0..exp.blocks.len().max(tgt.blocks.len()) {
                        let eb = exp.blocks.get(i);
                        let tb = tgt.blocks.get(i);
                        if eb != tb {
                            for &rect in eb
                                .into_iter()
                                .chain(tb)
                                .flat_map(|b| b.ranges.iter())
                            {
                                res.changed_cf_ranges.push((si, rect));
                            }
                        }
                    }
                    sh.cf = tgt.clone();
                    sh.cf_dirty = true;
                    res.changed_cf_sheets.push(si);
                    any_changed = true;
                }
            }
            if let (Some(b_dv), Some(a_dv)) = (&sr.before_dv, &sr.after_dv) {
                let (tgt, exp) = if forward { (a_dv, b_dv) } else { (b_dv, a_dv) };
                if sh.dv == *exp {
                    sh.dv = tgt.clone();
                    sh.dv_dirty = true;
                    res.changed_dv_sheets.push(si);
                    any_changed = true;
                }
            }
            if let (Some(b_cc), Some(a_cc)) = (&sr.before_calc_cols, &sr.after_calc_cols)
                && sh.tables.len() == b_cc.len()
                && sh.tables.len() == a_cc.len()
            {
                let (tgt, exp) = if forward { (a_cc, b_cc) } else { (b_cc, a_cc) };
                let matches_exp = sh
                    .tables
                    .iter()
                    .zip(exp.iter())
                    .all(|(t, e)| t.calculated_columns == *e);
                if matches_exp {
                    for (t, new_cc) in sh.tables.iter_mut().zip(tgt.iter()) {
                        t.calculated_columns = new_cc.clone();
                    }
                    sh.tables_dirty = true;
                    res.changed_table_sheets.push(si);
                    any_changed = true;
                }
            }
        }

        if let (Some(b_names), Some(a_names)) = (&rb.before_names, &rb.after_names) {
            let (tgt, exp) = if forward { (a_names, b_names) } else { (b_names, a_names) };
            if self.names == *exp {
                self.names = tgt.clone();
                self.names_dirty = true;
                res.names_changed = true;
                any_changed = true;
            }
        }
        for (pos, before, after) in &rb.link_sheets {
            if let Some(link) = self.links.get_mut(*pos) {
                let (tgt, exp) = if forward { (after, before) } else { (before, after) };
                if link.sheets == *exp {
                    link.sheets = tgt.clone();
                    link.refreshed = true;
                    res.links_changed = true;
                    any_changed = true;
                }
            }
        }

        if any_changed {
            if collect_cells && res.changed_cells.len() > 1 {
                res.changed_cells.sort_unstable();
                res.changed_cells.dedup();
            }
            if res.changed_cf_ranges.len() > 1 {
                res.changed_cf_ranges.sort_unstable();
                res.changed_cf_ranges.dedup();
            }
            self.dirty = true;
            self.bump_coord_epoch();
            res.changed = true;
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_amount_path_keeps_exact_local_resolution_without_basename_substitution() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("copies");
        let nested = base.join("prices");
        let original = dir.path().join("original");
        for d in [&nested, &original] {
            std::fs::create_dir_all(d).unwrap();
        }
        let amount = "rate.xlsx";
        let file = original.join(amount);
        let direct = base.join(amount);
        let child = nested.join(amount);
        for (path, n) in [(&file, 418.), (&direct, 926.), (&child, 731.)] {
            let mut w = Workbook::new_blank();
            w.sheets[0].set(0, 0, linked_number(n));
            crate::xlsx::save_atomic(path, &w).unwrap();
        }
        let absolute = |path: &Path| ExternalBook {
            index: 1,
            target: path_to_file_url(path),
            ..Default::default()
        };
        for path in [&direct, &child] {
            let abs_only = ExternalBook {
                index: 1,
                abs: Some(path_to_file_url(path)),
                ..Default::default()
            };
            for declaration in [absolute(path), abs_only] {
                let resolved = resolve_safe_local_path(&declaration, &base).unwrap();
                assert_eq!(resolved.canonicalize().unwrap(), path.canonicalize().unwrap());
            }
        }
        let remote = absolute(&file);
        assert_eq!(resolve_safe_local_path(&remote, &base), None);
        assert_eq!(resolve_path_with_hints(&remote, &base, &[]).unwrap().canonicalize().unwrap(),
            file.canonicalize().unwrap());

        let bare = ExternalBook { index: 1, target: amount.into(), ..Default::default() };
        assert_eq!(resolve_safe_local_path(&bare, &base), Some(direct.clone()));
        std::fs::remove_file(&direct).unwrap();
        assert_eq!(resolve_safe_local_path(&bare, &base), Some(child));
    }

    // A list of suggestions is not user approval to replace a missing named source.
    #[test]
    fn a_missing_explicit_source_does_not_promote_a_filename_hint_to_live_amounts() {
        use crate::{formula::recalc_all_force, model::Cell, xlsx};
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("copies");
        let hints = dir.path().join("recent");
        let child = folder.join("actual");
        for p in [&folder,&hints,&child] { std::fs::create_dir_all(p).unwrap(); }
        let mut summary = Workbook::new_blank();
        summary.path = Some(folder.join("invoice.xlsx"));
        summary.sheets[0].set(0,0,Cell { value:Value::Number(418.), formula:Some("=[1]Data!A1".into()) });
        let mut link = ExternalBook {
            index:1, target:"actual/prices.xlsx".into(), sheets:vec!["Data".into()], ..Default::default()
        };
        link.cache.insert((0,0,0),Value::Number(418.));
        summary.links.push(link);
        let save = |target:&std::path::Path, n:f64| {
            let mut b = Workbook::new_blank();
            b.sheets[0].name = "Data".into();
            b.sheets[0].set(0,0,linked_number(n));
            xlsx::save_atomic(target, &b).unwrap();
        };
        let recent = hints.join("prices.xlsx");
        save(&recent,926.);
        for nearby in [false, true] {
            if nearby { save(&folder.join("prices.xlsx"),852.); }
            let mut automatic = summary.clone();
            let mut manual = summary.clone();
            let (r1, d1, skip) = refresh_auto_safe(&mut automatic);
            let (r2, d2) = refresh_with_hints(&mut manual, std::slice::from_ref(&recent));
            eprintln!("nearby={nearby} auto={} dirty={d1:?} manual={} dirty={d2:?}",r1.ok,r2.ok);
            assert_eq!((r1.ok, d1.len(), skip, r1.failed.len()), (0,0,0,1));
            assert_eq!((r2.ok, d2.len(), r2.failed.len()), (0,0,1));
            for mut b in [automatic,manual] {
                assert_eq!(b.links, summary.links);
                recalc_all_force(&mut b);
                assert_eq!(b.sheet(0).value(0,0),Value::Number(418.));
            }
        }
        save(&child.join("prices.xlsx"),731.);
        let mut automatic = summary.clone();
        let (r1,d1,skip) = refresh_auto_safe(&mut automatic);
        let (r2,d2) = refresh_with_hints(&mut summary,std::slice::from_ref(&recent));
        assert_eq!((r1.ok,d1.len(),skip),(1,1,0));
        assert_eq!((r2.ok,d2.len(),r2.failed.len()),(1,1,0));
        for mut b in [automatic,summary] {
            recalc_all_force(&mut b);
            assert_eq!(b.sheet(0).value(0,0),Value::Number(731.));
        }
    }


    fn linked_number(value: f64) -> crate::model::Cell {
        crate::model::Cell { value: Value::Number(value), formula: None }
    }

    #[test]
    fn open_link_unrelated_edits_avoid_scanning_large_ranges_without_pinning_data() {
        let mut src = Workbook::new_blank();
        for r in 0..60_000 {
            src.sheets[0].set(r, 0, linked_number(r as f64));
        }
        let mut filter = BookFilter::default();
        filter.add_sheet_rect(None, (0, 0, 59_999, 0));
        let mut link = ExternalBook::default();
        let mut state = None;
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache.len(), 60_000);
        assert_eq!(std::sync::Arc::strong_count(&link.cache.0), 1);
        let original = state.as_ref().unwrap().sheets[0].slabs.as_ref().unwrap()[0].2.clone();
        assert_eq!(original.strong_count(), 1, "must not retain a source snapshot");

        src.sheets[0].set(1, 1, linked_number(-1.0));
        OPEN_LINK_VALUE_CHECKS.with(|n| n.set(0));
        assert!(!sync_link_from_workbook_filtered(&mut link, &src, Some(&filter)));
        let baseline = OPEN_LINK_VALUE_CHECKS.with(|n| n.replace(0));
        assert_eq!(baseline, 60_000);
        assert!(!sync_open_link(&mut link, &src, &filter, &mut state));
        let outside = OPEN_LINK_VALUE_CHECKS.with(|n| n.replace(0));
        assert_eq!(outside, 0);

        // 60,000 and 59,999 share a slab, but only the latter belongs to the range.
        src.sheets[0].set(60_000, 0, linked_number(-2.0));
        assert!(!sync_open_link(&mut link, &src, &filter, &mut state));
        let adjacent = OPEN_LINK_VALUE_CHECKS.with(|n| n.replace(0));
        assert_eq!(adjacent, 60_000 % crate::store::PAGE_ROWS as usize);
        eprintln!("open-link value checks: baseline={baseline}, unrelated column={outside}, adjacent row={adjacent}");
        src.sheets[0].set_style(1, 0, 1);
        assert!(!sync_open_link(&mut link, &src, &filter, &mut state));
        src.sheets[0].remove(0, 0);
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert!(!link.cache.contains_key(&(0, 0, 0)));
        assert!(original.upgrade().is_none());
    }

    #[test]
    fn open_link_validates_target_formula_result_filter_and_sparse_deletion() {
        let mut src = Workbook::new_blank();
        src.sheets[0].set(0, 0, crate::model::Cell {
            value: Value::Number(1.0), formula: Some("1+1".into()),
        });
        let mut filter = BookFilter::default();
        filter.add_sheet_rect(None, (0, 0, 0, 0));
        let mut link = ExternalBook::default();
        let mut state = None;
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        src.sheets[0].set_formula_cache(0, 0, Value::Number(2.0));
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache[&(0, 0, 0)], Value::Number(2.0));
        link.cache.insert((0, 0, 0), Value::Number(88.0));
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache[&(0, 0, 0)], Value::Number(2.0));
        src.sheets[0].set(850_000, 10, linked_number(7.0));
        assert!(!sync_open_link(&mut link, &src, &filter, &mut state));
        filter.add_sheet_rect(None, (850_000, 10, 850_000, 10));
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache[&(0, 850_000, 10)], Value::Number(7.0));
        src.sheets[0].remove(850_000, 10);
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache.len(), 1);
        src.sheets[0].remove(0, 0);
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        link.refreshed = false;
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert!(link.refreshed && link.cache.is_empty());
    }

    #[test]
    fn open_link_rechecks_name_changes_renames_and_replaced_sheets() {
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "Data".to_owned();
        src.sheets[0].set(0, 0, linked_number(10.0));
        src.sheets[0].set(1, 0, linked_number(20.0));
        src.names.push(("Amount".into(), None, "Data!A1".into()));
        let mut filter = BookFilter::default();
        filter.add_name(None, "Amount");
        let mut link = ExternalBook::default();
        let mut state = None;
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache[&(0, 0, 0)], Value::Number(10.0));
        src.names[0].2 = "Data!A2".into();
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache[&(0, 1, 0)], Value::Number(20.0));
        src.names.clear();
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert!(link.defined_names.is_empty());
        filter.fallback_all = true;
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        src.sheets[0].name = "Other".to_owned();
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.sheets, ["Other"]);
        src.sheets[0] = crate::model::Sheet::new("Other");
        src.sheets[0].set(0, 0, linked_number(30.0));
        assert!(sync_open_link(&mut link, &src, &filter, &mut state));
        assert_eq!(link.cache[&(0, 0, 0)], Value::Number(30.0));
    }

    #[test]
    fn external_ids_in_order() {
        let xml = r#"<workbook><sheets/><externalReferences><externalReference r:id="rId2"/><externalReference r:id="rId5"/></externalReferences></workbook>"#;
        assert_eq!(parse_external_ids(xml), vec!["rId2", "rId5"]);
    }

    #[test]
    fn parses_sheet_names_and_cache() {
        let xml = r#"<externalLink><externalBook r:id="rId1"><sheetNames><sheetName val="预算"/><sheetName val="明细"/></sheetNames><sheetDataSet><sheetData sheetId="0"><row r="1"><cell r="A1"><v>10</v></cell><cell r="B1" t="str"><v>预算</v></cell></row><row r="2"><cell r="A2"><v>20.5</v></cell></row></sheetData><sheetData sheetId="1"><row r="3"><cell r="C3" t="b"><v>1</v></cell></row></sheetData></sheetDataSet></externalBook></externalLink>"#;
        let p = parse_link_part(xml);
        assert_eq!(p.sheets, vec!["预算", "明细"]);
        assert!(matches!(p.cache.get(&(0, 0, 0)), Some(Value::Number(n)) if *n == 10.0));
        assert!(matches!(p.cache.get(&(0, 0, 1)), Some(Value::Text(t)) if t.as_ref() == "预算"));
        assert!(matches!(p.cache.get(&(1, 2, 2)), Some(Value::Bool(true))));
    }

    #[test]
    fn offline_cache_266_decodes_each_native_scalar_once() {
        let xml = r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <externalBook><sheetNames><sheetName val="Sheet1"/></sheetNames>
          <sheetDataSet><sheetData sheetId="0"><row r="1">
            <cell r="A1"><v><![CDATA[72]]></v></cell>
            <cell r="B1"><v>7<!--skip--><?next x?><![CDATA[.]]>&#50;</v></cell>
            <cell r="C1" t="str"><v>East &amp; <![CDATA[&amp;<]]>_x0041_</v></cell>
            <cell r="D1" t="b"><v><![CDATA[1]]></v></cell>
            <cell r="E1" t="e"><v><![CDATA[#REF!]]></v></cell>
            <cell r="F1"/><cell r="G1"><v>19</v></cell>
          </row></sheetData></sheetDataSet></externalBook></externalLink>"#;
        let p = parse_link_part(xml);
        assert_eq!(p.cache.get(&(0, 0, 0)), Some(&Value::Number(72.)));
        assert_eq!(p.cache.get(&(0, 0, 1)), Some(&Value::Number(7.2)));
        assert_eq!(p.cache.get(&(0, 0, 2)), Some(&Value::text("East & &amp;<A")));
        assert_eq!(p.cache.get(&(0, 0, 3)), Some(&Value::Bool(true)));
        assert_eq!(p.cache.get(&(0, 0, 4)), Some(&Value::Error(crate::formula::ErrKind::Ref)));
        assert_eq!(p.cache.get(&(0, 0, 6)), Some(&Value::Number(19.)));
        assert_eq!(p.cache.len(), 6);
    }

    #[test]
    fn offline_cache_266_ignores_extension_cells_and_same_uri_descendants() {
        let xml = r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:v="urn:vendor">
          <externalBook><sheetNames><sheetName val="Sheet1"/></sheetNames>
            <sheetDataSet><sheetData sheetId="0"><row r="1">
              <cell r="A1"><v>72</v></cell>
            </row></sheetData></sheetDataSet>
          </externalBook>
          <extLst><ext uri="urn:other">
            <v:sheetData sheetId="0"><v:cell r="A1"><v:v>999</v:v></v:cell></v:sheetData>
            <v:container><sheetNames><sheetName val="ghost"/></sheetNames>
              <definedNames><definedName name="ghost" refersTo="1"/></definedNames>
              <sheetDataSet><sheetData sheetId="0"><row r="1"><cell r="B1"><v>999</v></cell></row></sheetData></sheetDataSet>
            </v:container>
          </ext></extLst>
        </externalLink>"#;
        let p = parse_link_part(xml);
        assert_eq!(p.cache.get(&(0, 0, 0)), Some(&Value::Number(72.)));
        assert_eq!(p.cache.len(), 1);
        assert_eq!(p.sheets, ["Sheet1"]);
        assert!(p.defined_names.is_empty());
    }

    #[test]
    fn offline_cache_266_matches_scoped_tags_and_unqualified_fields_for_both_dialects() {
        for (main, rel) in [
            ("http://schemas.openxmlformats.org/spreadsheetml/2006/main", crate::xml_scope::OFFICE_RELS),
            ("http://purl.oclc.org/ooxml/spreadsheetml/main", crate::xml_scope::STRICT_RELS),
        ] {
            let xml = format!(r#"<s:externalLink xmlns:s="{main}" xmlns:x="{main}" xmlns:q="{rel}" xmlns:z="urn:vendor">
              <x:externalBook q:id="rId5"><s:sheetNames>
                <x:sheetName z:val="Fake" val="One"></x:sheetName><s:sheetName val="Two"/>
              </s:sheetNames><s:definedNames>
                <x:definedName z:name="Other" name="Rate" z:refersTo="42" refersTo="Two!A1" z:sheetId="0" sheetId="1"/>
              </s:definedNames><s:sheetDataSet>
                <s:sheetData z:sheetId="0" sheetId="1"><x:row r="1">
                  <x:cell z:r="B1" r="A1" z:t="str"><s:v>72</s:v><z:v>999</z:v></x:cell>
                  <x:cell r="A1" xmlns:x="urn:vendor"><s:v>987</s:v></x:cell>
                  <x:cell r="C1"><s:v>18</s:v></x:cell>
                </x:row></s:sheetData>
                <s:sheetData sheetId="0"><x:row r="1"><s:cell r="A1"><x:v>28</x:v></s:cell></x:row></s:sheetData>
              </s:sheetDataSet></x:externalBook></s:externalLink>"#);
            let p = parse_link_part(&xml);
            assert_eq!(p.book_rid.as_deref(), Some("rId5"));
            assert_eq!(p.sheets, ["One", "Two"]);
            assert_eq!(p.defined_names, [("Rate".to_owned(), Some(1), "Two!A1".to_owned())]);
            assert_eq!(p.cache.len(), 3);
            assert_eq!(p.cache.get(&(1, 0, 0)), Some(&Value::Number(72.)));
            assert_eq!(p.cache.get(&(1, 0, 2)), Some(&Value::Number(18.)));
            assert_eq!(p.cache.get(&(0, 0, 0)), Some(&Value::Number(28.)));
        }
    }

    #[test]
    fn offline_cache_266_legacy_fragments_keep_split_text_and_reject_rebound_children() {
        let raw = r#"<externalLink><externalBook r:id="rId1">
          <sheetNames><sheetName val="A&amp;B"/></sheetNames>
          <sheetDataSet><sheetData sheetId="0"><row r="1">
            <cell r="A1"><v>0<![CDATA[7]]><![CDATA[2]]>.0</v></cell>
            <cell r="B1" t="str"><v>A<![CDATA[&]]>B&amp;C<![CDATA[D]]>E</v></cell>
            <cell r="A1" xmlns="urn:vendor"><v>999</v></cell>
            <cell r="C1"><v>18</v></cell>
          </row></sheetData></sheetDataSet>
        </externalBook></externalLink>"#;
        let p = parse_link_part(raw);
        assert_eq!(p.book_rid.as_deref(), Some("rId1"));
        assert_eq!(p.sheets, ["A&B"]);
        assert_eq!(p.cache.len(), 3);
        assert_eq!(p.cache.get(&(0, 0, 0)), Some(&Value::Number(72.)));
        assert_eq!(p.cache.get(&(0, 0, 1)), Some(&Value::text("A&B&CDE")));
        assert_eq!(p.cache.get(&(0, 0, 2)), Some(&Value::Number(18.)));
    }

    #[test]
    fn rewrites_sheet_data_only() {
        let xml = r#"<externalLink><externalBook r:id="rId1"><sheetNames><sheetName val="预算"/></sheetNames><sheetDataSet><sheetData sheetId="0" refreshError="1"/></sheetDataSet></externalBook></externalLink>"#;
        let mut link = ExternalBook { sheets: vec!["预算".into()], ..Default::default() };
        link.cache.insert((0, 0, 0), Value::Number(42.0));
        link.cache.insert((0, 0, 1), Value::Text("好".into()));
        let out = replace_sheet_data(xml, &link);
        assert!(out.contains("<cell r=\"A1\"><v>42</v></cell>"));
        assert!(out.contains("<cell r=\"B1\" t=\"str\"><v>好</v></cell>"));
        assert!(!out.contains("refreshError"), "旧缓存应被整段替换：{out}");
        assert_eq!(out.matches("<sheetDataSet").count(), 1);
        assert!(out.contains("<sheetName val=\"预算\"/>"), "表名要留着");
    }

    #[test]
    fn book_name_mapping() {
        let mut wb = Workbook::new_blank();
        wb.links.push(ExternalBook {
            index: 1,
            target: "预算.xlsx".into(),
            ..Default::default()
        });
        assert_eq!(display_formula(&wb, "=[1]Sheet1!A1"), "=[预算.xlsx]Sheet1!A1");
        assert_eq!(raw_formula(&wb, "=[预算.xlsx]Sheet1!A1"), "=[1]Sheet1!A1");
        // 结构化引用不动
        assert_eq!(display_formula(&wb, "=SUM(表[列])"), "=SUM(表[列])");
        assert_eq!(resolve_book(&wb, "预算.xlsx"), Some(0));
        assert_eq!(resolve_book(&wb, "1"), Some(0));
        assert_eq!(resolve_book(&wb, "别的.xlsx"), None);
    }

    #[test]
    fn finds_books_in_typed_formula() {
        assert_eq!(
            books_in_formula("=SUM([预算.xlsx]Sheet1!A1:A3)+[2]X!B2"),
            vec!["预算.xlsx", "2"]
        );
        assert!(books_in_formula("=SUM(表[列])").is_empty());
        assert_eq!(books_in_formula("=[预算.xlsx]明细!A1"), vec!["预算.xlsx"]);
    }

    #[test]
    fn broken_link_sheet_never_replaces_a_valid_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("src.xlsx");
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "Sheet1".into();
        src.sheets[0].set(0, 0, crate::Cell { formula: None, value: Value::Number(23.0) });
        crate::xlsx::save_atomic(&path, &src).unwrap();
        let mut wb = Workbook::new_blank();
        wb.path = Some(dir.path().join("dest.xlsx"));
        wb.links.push(ExternalBook {
            index: 1, target: "src.xlsx".into(), sheets: vec!["Sheet1".into()], ..Default::default()
        });
        wb.sheets[0].set(0, 0, crate::Cell {
            value: Value::Empty, formula: Some("=[1]Sheet1!A1".into()),
        });
        assert_eq!(refresh_with_hints(&mut wb, &[]).0.ok, 1);
        crate::patch::rewrite_zip(&path, |part, bytes| {
            if part == "xl/worksheets/sheet1.xml" {
                b"<worksheet><sheetData><row>".to_vec()
            } else { bytes }
        }).unwrap();
        let (report, changed) = refresh_with_hints(&mut wb, &[]);
        assert_eq!(report.failed.len(), 1);
        assert!(changed.is_empty());
        assert_eq!(wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(23.0)));
    }

    #[test]
    fn joins_package_paths() {
        assert_eq!(join_part("xl", "externalLinks/externalLink1.xml"), "xl/externalLinks/externalLink1.xml");
        assert_eq!(join_part("xl", "../xl/externalLinks/e.xml"), "xl/externalLinks/e.xml");
        assert_eq!(part_rels("xl/externalLinks/externalLink1.xml"), "xl/externalLinks/_rels/externalLink1.xml.rels");
    }

    #[test]
    fn build_book_filters_caches_and_invalidates_on_edit_while_skipping_tables() {
        let mut wb = Workbook::new_blank();
        wb.links.push(ExternalBook {
            index: 1,
            target: "预算.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        // Table structured ref has '[' but no '!' — must be skipped fast.
        wb.sheets[0].set(0, 0, crate::model::Cell { value: Value::Empty, formula: Some("=SUM(Table1[Amount])".into()) });
        wb.sheets[0].set(1, 0, crate::model::Cell { value: Value::Empty, formula: Some("=[1]Sheet1!B2:C5".into()) });

        let f1 = build_book_filters(&wb);
        assert_eq!(f1.len(), 1);
        assert!(!f1[0].by_sheet.is_empty());
        // Second call uses per-sheet cache
        let f2 = build_book_filters(&wb);
        assert_eq!(f2.len(), 1);
        assert!(!f2[0].by_sheet.is_empty());

        // Mutate the external ref away -> cache must invalidate via formula_revision
        wb.sheets[0].set(1, 0, crate::model::Cell { value: Value::Number(10.0), formula: None });
        let f3 = build_book_filters(&wb);
        assert_eq!(f3.len(), 1);
        assert!(f3[0].by_sheet.is_empty() && f3[0].names.is_empty() && f3[0].three_d.is_empty());
    }

    #[test]
    fn build_book_filters_plain_cell_edits_hit_cache_without_rescan() {
        let mut wb = Workbook::new_blank();
        wb.links.push(ExternalBook {
            index: 1,
            target: "预算.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!B2:C5".into()),
            },
        );
        let f0 = build_book_filters(&wb);
        assert!(f0[0].any_ref);

        let rev_before = wb.sheets[0].formula_revision();
        let lsig = links_signature(&wb);
        let expected_key = (wb.sheets[0].identity, rev_before, lsig);
        assert!(
            sheet_link_filter_cache()
                .lock()
                .unwrap()
                .iter()
                .any(|(k, _)| *k == expected_key),
            "initial build_book_filters must populate sheet cache"
        );

        // Plain-cell writes, plain-cell removal, and formula cache updates MUST NOT bump formula_revision.
        wb.sheets[0].set(1, 0, crate::model::Cell { value: Value::Number(42.0), formula: None });
        wb.sheets[0].set(2, 0, crate::model::Cell { value: Value::Text("hello".into()), formula: None });
        wb.sheets[0].set_formula_cache(0, 0, Value::Number(99.0));
        wb.sheets[0].remove(2, 0);
        assert_eq!(
            wb.sheets[0].formula_revision(),
            rev_before,
            "plain edits and formula cache updates must keep formula_revision stable"
        );

        let f1 = build_book_filters(&wb);
        assert_eq!(f1[0].fingerprint(), f0[0].fingerprint());
        assert!(
            sheet_link_filter_cache()
                .lock()
                .unwrap()
                .iter()
                .any(|(k, _)| *k == expected_key),
            "cache entry keyed by formula_revision must remain valid after plain edits"
        );

        // Editing a formula cell MUST bump formula_revision and update filters.
        wb.sheets[0].set(
            3,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!D10".into()),
            },
        );
        assert_ne!(wb.sheets[0].formula_revision(), rev_before);
        let f2 = build_book_filters(&wb);
        assert_ne!(f2[0].fingerprint(), f0[0].fingerprint());

        // DV and workbook defined names with external refs must also reflect mutations accurately.
        wb.names.push(("ExtRate".into(), None, "=[1]Sheet1!$E$1".into()));
        let f3 = build_book_filters(&wb);
        assert_ne!(f3[0].fingerprint(), f2[0].fingerprint());
        wb.names.clear();
        let f4 = build_book_filters(&wb);
        assert_eq!(f4[0].fingerprint(), f2[0].fingerprint());
    }

    #[test]
    fn build_book_filters_survives_abs_resolution_and_invalidates_on_full_path_dependency() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(crate::model::Sheet::new("Sheet2"));
        wb.links.push(ExternalBook {
            index: 1,
            target: "预算表.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        // Sheet 0 references the link by numeric index and unique filename (plus local/table formulas).
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!A1:B5+SUM(Table1[Amount])".into()),
            },
        );
        wb.sheets[0].set(
            1,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("=[预算表.xlsx]Sheet1!C3".into()),
            },
        );
        // Sheet 1 references a full-path external book token that is initially unresolved until `abs` is set.
        wb.sheets[1].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("='[C:\\finance\\alias_budget.xlsx]Sheet1'!D4".into()),
            },
        );

        let f_before = build_book_filters(&wb);
        assert!(f_before[0].any_ref);
        assert!(
            !f_before[0]
                .by_sheet
                .get("sheet1")
                .is_some_and(|rects| rects.iter().any(|&(r1, c1, r2, c2)| (r1..=r2).contains(&3) && (c1..=c2).contains(&3))),
            "D4 should not be resolved before link.abs matches the full-path token"
        );
        let sig_before = links_signature(&wb);
        let full_before = links_full_signature(&wb);
        let k0 = (wb.sheets[0].identity, wb.sheets[0].formula_revision(), sig_before);
        let k1 = (wb.sheets[1].identity, wb.sheets[1].formula_revision(), sig_before);
        let (dep0, dep1) = {
            let guard = sheet_link_filter_cache().lock().unwrap();
            (
                guard.entries.get(&k0).map(|e| e.depends_on_full_path),
                guard.entries.get(&k1).map(|e| e.depends_on_full_path),
            )
        };
        assert_eq!(
            dep0,
            Some(false),
            "index/unique-filename refs must not depend on full abs path"
        );
        assert_eq!(
            dep1,
            Some(true),
            "full-path/unresolved external book refs must track full_sig dependency"
        );

        // Resolving `link.abs` against an open tab keeps `links_signature` stable while advancing `full_sig`.
        wb.links[0].abs = Some(r"C:\finance\alias_budget.xlsx".into());
        assert_eq!(links_signature(&wb), sig_before);
        let full_after = links_full_signature(&wb);
        assert_ne!(full_after, full_before);

        let f_after = build_book_filters(&wb);
        assert!(f_after[0].any_ref);
        let (full0_after, full1_after) = {
            let guard = sheet_link_filter_cache().lock().unwrap();
            (
                guard.entries.get(&k0).map(|e| e.full_sig),
                guard.entries.get(&k1).map(|e| e.full_sig),
            )
        };
        assert_eq!(
            full0_after,
            Some(full_before),
            "sheet 0 must hit cache without rescanning when link.abs is populated"
        );
        assert_eq!(
            full1_after,
            Some(full_after),
            "sheet 1 with full-path token must rescan when link.abs changes"
        );
        // D4 (row 3, col 3) must now be present in the filter rects after resolving `abs`.
        let rects = f_after[0].by_sheet.get("sheet1").expect("Sheet1 rects");
        assert!(
            rects.iter().any(|&(r1, c1, r2, c2)| (r1..=r2).contains(&3) && (c1..=c2).contains(&3)),
            "resolving link.abs must include D4 from sheet 1"
        );

        // Duplicate link filenames must fall back to full signature so path disambiguation never aliases.
        wb.links.push(ExternalBook {
            index: 2,
            target: "预算表.xlsx".into(),
            abs: Some(r"D:\other\预算表.xlsx".into()),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        assert_eq!(links_signature(&wb), links_full_signature(&wb));
    }

    #[test]
    fn sync_link_from_workbook_filtered_uses_rect_views_and_skips_noop_refreshed_on_matching_cache() {
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "Data".into();
        // Populate a large sheet (60k rows) to ensure filtered rect iteration stays exact & sparse.
        for r in 0..60_000u32 {
            src.sheets[0].set(
                r,
                0,
                crate::model::Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        src.sheets[0].set(
            5,
            1,
            crate::model::Cell {
                value: Value::Text("overlap".into()),
                formula: None,
            },
        );

        let mut filter = BookFilter {
            any_ref: true,
            ..Default::default()
        };
        // Overlapping rects on rows 0..=5 and 3..=8 plus a distant tail cell at row 59_999.
        filter.add_sheet_rect(Some("Data"), (0, 0, 5, 1));
        filter.add_sheet_rect(Some("Data"), (3, 0, 8, 1));
        filter.add_sheet_rect(Some("Data"), (59_999, 0, 59_999, 0));

        let mut link = ExternalBook {
            index: 1,
            target: "source.xlsx".into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        };

        // 1. Initial sync into empty link populates only referenced cells (deduped) and sets refreshed=true.
        assert!(sync_link_from_workbook_filtered(&mut link, &src, Some(&filter)));
        assert!(link.refreshed);
        assert_eq!(link.cache.len(), 11, "9 rows in col 0 (0..=8) + (5,1) + (59999,0)");
        assert_eq!(link.cache.get(&(0, 0, 0)), Some(&Value::Number(0.0)));
        assert_eq!(link.cache.get(&(0, 5, 1)), Some(&Value::Text("overlap".into())));
        assert_eq!(link.cache.get(&(0, 59_999, 0)), Some(&Value::Number(59_999.0)));
        assert!(!link.cache.contains_key(&(0, 100, 0)));

        // 2. Simulating post-open loaded OOXML cache (`refreshed = false`, non-empty matching cache):
        //    no-op sync must return `false` and NOT flip `refreshed` (avoids spurious recalc).
        link.refreshed = false;
        assert!(
            !sync_link_from_workbook_filtered(&mut link, &src, Some(&filter)),
            "matching non-empty link cache must not trigger spurious recalc"
        );
        assert!(!link.refreshed);

        // 3. Mutating a referenced cell in the source workbook MUST return `true` and update cache.
        src.sheets[0].set(
            59_999,
            0,
            crate::model::Cell {
                value: Value::Number(777.0),
                formula: None,
            },
        );
        assert!(sync_link_from_workbook_filtered(&mut link, &src, Some(&filter)));
        assert!(link.refreshed);
        assert_eq!(link.cache.get(&(0, 59_999, 0)), Some(&Value::Number(777.0)));

        // 4. Empty source sheet with an empty unrefreshed link MUST still flip `refreshed = true`
        //    so formula evaluation distinguishes an empty live source from an unloaded `#REF!`.
        let mut empty_src = Workbook::new_blank();
        empty_src.sheets[0].name = "Data".into();
        let mut empty_link = ExternalBook {
            index: 1,
            target: "empty.xlsx".into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        };
        assert!(sync_link_from_workbook_filtered(&mut empty_link, &empty_src, Some(&filter)));
        assert!(empty_link.refreshed);
        assert!(empty_link.cache.is_empty());
    }

    #[test]
    fn cross_workbook_vlookup_external_links_sync_evaluate_and_roundtrip() {
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "明细".into();
        src.sheets[0].set(10, 7, crate::model::Cell { value: Value::Text("苹果".into()), formula: None });
        src.sheets[0].set(10, 8, crate::model::Cell { value: Value::Number(88.0), formula: None });
        let mut prices = crate::model::Sheet::new("价格表");
        prices.set(0, 0, crate::model::Cell { value: Value::Text("品名".into()), formula: None });
        prices.set(0, 1, crate::model::Cell { value: Value::Text("单价".into()), formula: None });
        prices.set(1, 0, crate::model::Cell { value: Value::Text("苹果".into()), formula: None });
        prices.set(1, 1, crate::model::Cell { value: Value::Number(12.5), formula: None });
        let mut spaced = crate::model::Sheet::new("价格 表");
        spaced.set(1, 0, crate::model::Cell { value: Value::Text("苹果".into()), formula: None });
        spaced.set(1, 1, crate::model::Cell { value: Value::Number(19.0), formula: None });
        src.sheets.push(prices);
        src.sheets.push(spaced);

        let mut dst = Workbook::new_blank();
        dst.links.push(ExternalBook {
            index: 1,
            target: "2026 报价单.xlsx".into(),
            sheets: src.sheets.iter().map(|s| s.name.clone()).collect(),
            ..Default::default()
        });
        dst.sheets[0].set(1, 0, crate::model::Cell { value: Value::Text("苹果".into()), formula: None });
        dst.sheets[0].set(1, 1, crate::model::Cell {
            value: Value::Empty,
            formula: Some("=VLOOKUP(A2,'[1]价格表'!$A$1:$B$100,2,0)".into()),
        });
        dst.sheets[0].set(1, 2, crate::model::Cell {
            value: Value::Empty,
            formula: Some("=VLOOKUP(A2,'[1]价格表'!A:B,2,0)".into()),
        });
        dst.sheets[0].set(1, 3, crate::model::Cell {
            value: Value::Empty,
            formula: Some("=VLOOKUP(A2,'[1]价格 表'!$A$1:$B$100,2,0)".into()),
        });
        dst.sheets[0].set(1, 4, crate::model::Cell {
            value: Value::Empty,
            formula: Some("=VLOOKUP(A2,'[1]明细'!$H$1:$I$100,2,0)".into()),
        });

        let filters = build_book_filters(&dst);
        assert_eq!(filters.len(), 1);
        assert!(filters[0].any_ref);
        let mut sync_state = None;
        assert!(sync_open_link(&mut dst.links[0], &src, &filters[0], &mut sync_state));
        crate::formula::recalc_all(&mut dst);

        assert_eq!(dst.sheets[0].value(1, 1), Value::Number(12.5));
        assert_eq!(dst.sheets[0].value(1, 2), Value::Number(12.5));
        assert_eq!(dst.sheets[0].value(1, 3), Value::Number(19.0));
        assert_eq!(dst.sheets[0].value(1, 4), Value::Number(88.0));

        let shown = display_formula(&dst, "=VLOOKUP(A2,'[1]价格表'!$A$1:$B$100,2,0)");
        assert_eq!(shown, "=VLOOKUP(A2,'[2026 报价单.xlsx]价格表'!$A$1:$B$100,2,0)");
        assert_eq!(raw_formula(&dst, &shown), "=VLOOKUP(A2,'[1]价格表'!$A$1:$B$100,2,0)");
    }

    #[test]
    fn pf_track2_build_filters_zero_cow_incremental_sync_and_single_zip_stream() {
        use crate::model::{Cell, Sheet, Value, Workbook};

        // Part A: `build_book_filters` skips shared local cross-sheet formulas without `fr.as_cow()`
        let mut wb_local = Workbook::new_blank();
        wb_local.sheets.push(Sheet::new("Data"));
        wb_local.links.push(ExternalBook {
            index: 1,
            target: "ext.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        {
            let sh = wb_local.sheet_mut(0);
            let tmpl = std::sync::Arc::new(crate::refs::SharedFormulaTemplate::compile_normalized(
                "=VLOOKUP(A2,Data!$A$1:$D$3000,3,0)",
            ));
            for r in 1..3_000u32 {
                sh.load_shared_formula_template(r, 1, tmpl.clone(), (r - 1) as i32, 0);
            }
            sh.set(0, 2, Cell { value: Value::Empty, formula: Some("='[1]Sheet1'!A1".into()) });
        }
        BUILD_FILTERS_COW_CALLS.with(|c| c.set(0));
        let filters = build_book_filters(&wb_local);
        let cow_calls = BUILD_FILTERS_COW_CALLS.with(|c| c.get());
        assert_eq!(filters.len(), 1);
        assert!(filters[0].any_ref);
        assert!(
            cow_calls <= 1,
            "shared local cross-sheet formulas must not materialize via as_cow(): cow_calls={cow_calls}"
        );

        // Part B: `sync_open_link` incremental patch skips unchanged sheets & updates dirty cells
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "S1".into();
        let mut s2 = Sheet::new("S2");
        for r in 0..1_000u32 {
            src.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            s2.set(r, 0, Cell { value: Value::Number((r * 10) as f64), formula: None });
        }
        src.sheets.push(s2);

        let mut dst = Workbook::new_blank();
        dst.links.push(ExternalBook {
            index: 1,
            target: "src.xlsx".into(),
            sheets: vec!["S1".into(), "S2".into()],
            ..Default::default()
        });
        dst.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SUM('[1]S1'!A1:A1000)".into()) });
        dst.sheets[0].set(1, 0, Cell { value: Value::Empty, formula: Some("=SUM('[1]S2'!A1:A1000)".into()) });

        let bf = &build_book_filters(&dst)[0];
        let mut state = None;
        assert!(sync_open_link(&mut dst.links[0], &src, bf, &mut state));
        // No-op re-sync must return false immediately
        assert!(!sync_open_link(&mut dst.links[0], &src, bf, &mut state));
        crate::formula::recalc_all_force(&mut dst);
        let sum_s1: f64 = (0..1_000).map(|r| r as f64).sum();
        let sum_s2: f64 = (0..1_000).map(|r| (r * 10) as f64).sum();
        assert_eq!(dst.sheets[0].value(0, 0), Value::Number(sum_s1));
        assert_eq!(dst.sheets[0].value(1, 0), Value::Number(sum_s2));

        // Mutate 1 cell on S1 only; S2 untouched -> incremental patch updates in-place (preserving
        // Arc pointer even after `col_index()` installed a Weak) & invalidates ExtColIndex
        let _ = dst.links[0].cache.col_index();
        let cache_ptr_before = std::sync::Arc::as_ptr(&dst.links[0].cache.0);
        src.sheets[0].set(5, 0, Cell { value: Value::Number(500.0), formula: None });
        assert!(sync_open_link(&mut dst.links[0], &src, bf, &mut state));
        assert_eq!(
            std::sync::Arc::as_ptr(&dst.links[0].cache.0),
            cache_ptr_before,
            "incremental open-link sync must mutate BTreeMap in-place without CoW deep clone after col_index()"
        );
        assert!(!sync_open_link(&mut dst.links[0], &src, bf, &mut state));
        crate::formula::recalc_all_force(&mut dst);
        assert_eq!(dst.sheets[0].value(0, 0), Value::Number(sum_s1 - 5.0 + 500.0));
        assert_eq!(dst.sheets[0].value(1, 0), Value::Number(sum_s2));

        // Part C: `load_sheet_values_filtered` single-ZIP streaming, lazy SST, and early row stop
        let mut disk_wb = Workbook::new_blank();
        disk_wb.sheets[0].name = "Data".into();
        for r in 0..1_500u32 {
            disk_wb.sheets[0].set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            disk_wb.sheets[0].set(r, 1, Cell { value: Value::Text(format!("A&B-{r}").into()), formula: None });
            disk_wb.sheets[0].set(r, 2, Cell { value: Value::Bool(r % 2 == 0), formula: None });
        }
        disk_wb.sheets[0].set(3, 2, Cell { value: Value::Error(crate::formula::ErrKind::Div0), formula: None });
        let tmp = tempfile::tempdir().expect("tempdir");
        let xlsx_path = tmp.path().join("ext_stream_test.xlsx");
        crate::xlsx::save(&xlsx_path, &disk_wb).expect("save xlsx");

        // C1: Wanted range is purely numeric (`A1:A10`) -> 1 ZIP open, 0 SST loads, early row stop!
        let mut ref_wb_num = Workbook::new_blank();
        ref_wb_num.links.push(ExternalBook {
            index: 1,
            target: "ext_stream_test.xlsx".into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        });
        ref_wb_num.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SUM('[1]Data'!A1:A10)".into()) });
        let bf_num = &build_book_filters(&ref_wb_num)[0];
        let mut sheets_num = vec!["Data".to_string()];

        OOXML_LINK_ZIP_OPENS.with(|c| c.set(0));
        crate::sparse::STREAM_SST_LOADS.with(|c| c.set(0));
        crate::sparse::STREAM_ROWS_SCANNED.with(|c| c.set(0));
        let (vals_num, _) = load_sheet_values_filtered(&xlsx_path, &mut sheets_num, Some(bf_num))
            .expect("load filtered num");
        assert_eq!(OOXML_LINK_ZIP_OPENS.with(|c| c.get()), 1, "must open ZIP exactly once");
        assert_eq!(
            crate::sparse::STREAM_SST_LOADS.with(|c| c.get()),
            0,
            "must NOT parse sharedStrings.xml when wanted cells contain no t=\"s\""
        );
        let rows_scanned = crate::sparse::STREAM_ROWS_SCANNED.with(|c| c.get());
        assert!(
            rows_scanned < 50,
            "must stop streaming early once row > max_wanted_row: scanned={rows_scanned} of 1500"
        );
        assert_eq!(vals_num.len(), 10);
        assert_eq!(vals_num.get(&(0, 0, 0)), Some(&Value::Number(1.0)));
        assert_eq!(vals_num.get(&(0, 9, 0)), Some(&Value::Number(10.0)));

        // C2: Wanted range includes strings with `&`, bools, and errors (`A1:C10`)
        let mut ref_wb_mix = Workbook::new_blank();
        ref_wb_mix.links.push(ExternalBook {
            index: 1,
            target: "ext_stream_test.xlsx".into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        });
        ref_wb_mix.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=COUNTA('[1]Data'!A1:C10)".into()) });
        let bf_mix = &build_book_filters(&ref_wb_mix)[0];
        let mut sheets_mix = vec!["Data".to_string()];

        OOXML_LINK_ZIP_OPENS.with(|c| c.set(0));
        crate::sparse::STREAM_SST_LOADS.with(|c| c.set(0));
        let (vals_mix, _) = load_sheet_values_filtered(&xlsx_path, &mut sheets_mix, Some(bf_mix))
            .expect("load filtered mix");
        assert_eq!(OOXML_LINK_ZIP_OPENS.with(|c| c.get()), 1);
        assert_eq!(crate::sparse::STREAM_SST_LOADS.with(|c| c.get()), 1);
        assert_eq!(vals_mix.get(&(0, 0, 1)), Some(&Value::Text("A&B-0".into())));
        assert_eq!(vals_mix.get(&(0, 9, 1)), Some(&Value::Text("A&B-9".into())));
        assert_eq!(vals_mix.get(&(0, 0, 2)), Some(&Value::Bool(true)));
        assert_eq!(vals_mix.get(&(0, 1, 2)), Some(&Value::Bool(false)));
        assert_eq!(vals_mix.get(&(0, 3, 2)), Some(&Value::Error(crate::formula::ErrKind::Div0)));
    }

    #[test]
    fn xlink_matching_and_formula_prefilter_unify_nfc_and_nfd_book_names() {
        let mut wb = Workbook::new_blank();
        wb.links.push(ExternalBook {
            index: 1,
            target: "sub/レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx".into(),
            ..Default::default()
        });
        assert_eq!(wb.links[0].file_name(), "レポート_が_Café.xlsx");
        assert_eq!(resolve_book(&wb, "レポート_が_Café.xlsx"), Some(0));
        assert_eq!(resolve_book(&wb, "レホ\u{309A}ート_か\u{3099}_CAFE\u{0301}.XLSX"), Some(0));

        let matchers = build_link_matchers(&wb);
        assert!(formula_mentions_any_link_name(
            "'[レポート_が_Café.xlsx]Sheet1'!A1",
            &matchers
        ));
        assert!(formula_mentions_any_link_name(
            "'[レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx]Sheet1'!A1",
            &matchers
        ));

        let deduped = books_in_formula(
            "='[レポート_が_Café.xlsx]S'!A1+'[レホ\u{309A}ート_か\u{3099}_CAFE\u{0301}.xlsx]S'!A2",
        );
        assert_eq!(deduped, vec!["レポート_が_Café.xlsx".to_string()]);
    }

    #[test]
    fn ooxml_file_target_iri_normalization_healing_and_safe_resolution() {
        // 1. Non-ASCII UTF-8 %XX runs decode to RFC 3987 raw UTF-8 IRI while ASCII escapes stay intact.
        let legacy_pct = "file:///Z:/%E5%B1%85%E5%AE%B6/%E7%9B%B4%E9%94%80%E8%B4%A7%E6%9F%9C/%E8%B4%A7%E6%9F%9C%E8%B7%9F%E8%B8%AA%E8%A1%A8.xlsx";
        assert_eq!(
            normalize_ooxml_file_target(legacy_pct),
            "file:///Z:/居家/直销货柜/货柜跟踪表.xlsx"
        );
        assert_eq!(
            normalize_ooxml_file_target("%E9%A2%84%E7%AE%97%20100%2520%231.xlsx"),
            "预算%20100%2520%231.xlsx"
        );
        // Literal "%E8%B4%A7" encoded as "%25E8%25B4%25A7" must never double-decode.
        assert!(matches!(
            normalize_ooxml_file_target("file:///Z:/%25E8%25B4%25A7.xlsx"),
            std::borrow::Cow::Borrowed("file:///Z:/%25E8%25B4%25A7.xlsx")
        ));
        // Non-file URL schemes, C1 controls, and non-UTF-8 byte runs stay untouched.
        assert!(matches!(
            normalize_ooxml_file_target("https://sharepoint.example.com/%E8%B4%A2%E5%8A%A1/a.xlsx"),
            std::borrow::Cow::Borrowed("https://sharepoint.example.com/%E8%B4%A2%E5%8A%A1/a.xlsx")
        ));
        assert!(matches!(
            normalize_ooxml_file_target("file:///Z:/%C2%85.xlsx"),
            std::borrow::Cow::Borrowed("file:///Z:/%C2%85.xlsx")
        ));
        assert!(matches!(
            normalize_ooxml_file_target("file:///Z:/%BB%F5.xlsx"),
            std::borrow::Cow::Borrowed("file:///Z:/%BB%F5.xlsx")
        ));
        assert_eq!(
            normalize_ooxml_file_target("file://filesrv/%E5%85%B1%E4%BA%AB/%E8%B4%A7%E6%9F%9C%20%231.xlsx"),
            "file://filesrv/共享/货柜%20%231.xlsx"
        );
        assert_eq!(
            normalize_ooxml_file_target("file:///C:/dir/%E6%97%A5%E6%9C%AC%E8%AA%9E_%F0%9F%93%8A.xlsx"),
            "file:///C:/dir/日本語_📊.xlsx"
        );
        assert!(matches!(
            normalize_ooxml_file_target("../居家%20空格/货柜%20跟踪%23表.xlsx"),
            std::borrow::Cow::Borrowed("../居家%20空格/货柜%20跟踪%23表.xlsx")
        ));

        // 2. Brand-new link from typed formula encodes URI-unsafe ASCII but keeps Chinese raw UTF-8.
        let mut typed_wb = Workbook::new_blank();
        assert_eq!(absorb_formula(&mut typed_wb, "='[预算 100%#1.xlsx]Sheet1'!A1"), 1);
        assert_eq!(typed_wb.links[0].target, "预算%20100%25%231.xlsx");
        assert_eq!(typed_wb.links[0].file_name(), "预算 100%#1.xlsx");

        // 3. Save auto-heals legacy percent-encoded UTF-8 .rels while preserving valid WPS IRI byte-for-byte.
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("legacy_corrupted.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                formula: Some("=XLOOKUP(A4,'[1]货柜跟踪表'!$A:$A,'[1]货柜跟踪表'!$BO:$BO)".into()),
                value: Value::Number(70344.0),
            },
        );
        wb.links.push(ExternalBook {
            index: 1,
            target: legacy_pct.into(),
            sheets: vec!["货柜跟踪表".into()],
            ..Default::default()
        });
        crate::xlsx::save_atomic(&legacy_path, &wb).unwrap();
        let rels_after_new = String::from_utf8(
            crate::xlsx::read_part(&legacy_path, "xl/externalLinks/_rels/externalLink1.xml.rels")
                .unwrap(),
        )
        .unwrap();
        assert!(
            rels_after_new.contains("Target=\"file:///Z:/居家/直销货柜/货柜跟踪表.xlsx\""),
            "new externalLink rels must write raw UTF-8 IRI: {rels_after_new}"
        );
        assert!(!rels_after_new.contains("%E5%B1%85"));

        // Inject a pre-existing corrupted .rels (as saved by older CELLAN), reload, and re-save -> healed!
        let bad_rels = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath\" Target=\"{legacy_pct}\" TargetMode=\"External\"/></Relationships>"
        );
        crate::patch::append_entry(
            &legacy_path,
            "xl/externalLinks/_rels/externalLink1.xml.rels",
            bad_rels.as_bytes(),
        )
        .unwrap();
        let mut loaded_bad = crate::xlsx::load(&legacy_path).unwrap();
        assert_eq!(loaded_bad.links[0].file_name(), "货柜跟踪表.xlsx");
        loaded_bad.dirty = true;
        crate::xlsx::save_atomic(&legacy_path, &loaded_bad).unwrap();
        let healed_rels = String::from_utf8(
            crate::xlsx::read_part(&legacy_path, "xl/externalLinks/_rels/externalLink1.xml.rels")
                .unwrap(),
        )
        .unwrap();
        assert!(
            healed_rels.contains("Target=\"file:///Z:/居家/直销货柜/货柜跟踪表.xlsx\""),
            "resaving legacy percent-encoded externalLink must heal rels: {healed_rels}"
        );

        // Pre-existing WPS backslash IRI stays byte-for-byte untouched on save.
        let wps_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath\" Target=\"file:///Z:\\居家\\直销货柜\\货柜跟踪表.xlsx\" TargetMode=\"External\"/></Relationships>";
        crate::patch::append_entry(
            &legacy_path,
            "xl/externalLinks/_rels/externalLink1.xml.rels",
            wps_rels.as_bytes(),
        )
        .unwrap();
        let mut loaded_wps = crate::xlsx::load(&legacy_path).unwrap();
        loaded_wps.dirty = true;
        crate::xlsx::save_atomic(&legacy_path, &loaded_wps).unwrap();
        let kept_rels = String::from_utf8(
            crate::xlsx::read_part(&legacy_path, "xl/externalLinks/_rels/externalLink1.xml.rels")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(kept_rels, wps_rels, "valid WPS IRI rels must remain byte-for-byte untouched");

        // 4. resolve_safe_local_path decodes relative %20/%23/%25 safely and still blocks %2e%2e traversal.
        let sub = dir.path().join("子目录");
        std::fs::create_dir_all(&sub).unwrap();
        let nested_src = sub.join("预算 100%20#1.xlsx");
        crate::xlsx::save_atomic(&nested_src, &Workbook::new_blank()).unwrap();
        let safe_link = ExternalBook {
            index: 1,
            target: "子目录/预算%20100%2520%231.xlsx".into(),
            ..Default::default()
        };
        assert_eq!(resolve_safe_local_path(&safe_link, dir.path()), Some(nested_src));

        let outside = dir.path().join("secret.xlsx");
        crate::xlsx::save_atomic(&outside, &Workbook::new_blank()).unwrap();
        let traversal = ExternalBook {
            index: 1,
            target: "%2e%2e/secret.xlsx".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_safe_local_path(&traversal, &sub),
            None,
            "percent-encoded parent directory traversal must stay blocked"
        );
    }

    #[test]
    fn resolve_link_target_lexical_decodes_percent_encoded_chinese_targets() {
        let base_wb = Path::new(r"D:\work\报表.xlsx");
        let link = ExternalBook {
            index: 1,
            target: "%E8%B4%A7%E6%9F%9C%E8%BF%BD%E8%B8%AA_20261218_2217.xlsx".into(),
            abs: None,
            ..Default::default()
        };
        let resolved = resolve_link_target_lexical(&link, Some(base_wb)).expect("lexical target");
        assert_eq!(
            resolved,
            PathBuf::from(r"D:\work\货柜追踪_20261218_2217.xlsx")
        );

        let sub_link = ExternalBook {
            index: 2,
            target: "../sub/%E8%B4%A7%E6%9F%9C.xlsx".into(),
            abs: None,
            ..Default::default()
        };
        let resolved_sub =
            resolve_link_target_lexical(&sub_link, Some(Path::new(r"D:\work\reports\a.xlsx")))
                .expect("lexical relative parent target");
        assert_eq!(resolved_sub, PathBuf::from(r"D:\work\sub\货柜.xlsx"));
    }

    #[test]
    fn workbook_apply_and_replay_external_ref_changes_covers_shared_metadata_destructive_undo_and_cas() {
        use crate::cf::{CfBlock, CfKind, CfRule};
        use crate::dv::{DataValidation, DvKind, DvOp, DvStyle};
        use crate::model::Cell;
        use crate::structural::Structural;
        use crate::table::Table;

        let mut wb = Workbook::new_blank();
        wb.path = Some(PathBuf::from(r"D:\work\报表.xlsx"));
        wb.links.push(ExternalBook {
            index: 1,
            target: "%E8%B4%A7%E6%9F%9C%E8%BF%BD%E8%B8%AA_20261218_2217.xlsx".into(),
            sheets: vec!["货柜追踪".into()],
            ..Default::default()
        });
        // Plain cell + dragged SharedFormulaTemplate run (120 rows) + DefinedName + CF + DV + Table calculated column
        wb.sheets[0].set(
            3,
            3,
            Cell {
                value: Value::Empty,
                formula: Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)".into()),
            },
        );
        let tpl = std::sync::Arc::new(crate::refs::SharedFormulaTemplate::compile_normalized(
            "=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)",
        ));
        for r in 4..124u32 {
            wb.sheets[0].load_shared_formula_template(r, 3, tpl.clone(), (r - 4) as i32, 0);
        }
        wb.names.push(("ContainerCol".into(), None, "=[1]货柜追踪!$T:$T".into()));
        wb.sheets[0].cf.blocks.push(CfBlock {
            ranges: vec![(3, 3, 9, 3)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::Expr {
                    formula: "=[1]货柜追踪!$T$2>0".into(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
        wb.sheets[0].dv.push(DataValidation {
            ranges: vec![(3, 4, 9, 4)],
            kind: DvKind::List,
            op: DvOp::Between,
            f1: "=[1]货柜追踪!$T$2:$T$10".into(),
            f2: String::new(),
            allow_blank: true,
            show_dropdown: true,
            multi_select: false,
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
            error_style: DvStyle::Stop,
            show_error: true,
            show_prompt: false,
            error_title: String::new(),
            error_msg: String::new(),
            prompt_title: String::new(),
            prompt_msg: String::new(),
        });
        let mut calculated_columns = BTreeMap::new();
        calculated_columns.insert(
            "货柜号".into(),
            "=XLOOKUP([@单号],[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)".into(),
        );
        wb.sheets[0].tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 5, 1),
            columns: vec!["单号".into(), "货柜号".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: vec!["none".into(), "none".into()],
            calculated_columns,
            filter: None,
        });

        let rev0 = wb.sheets[0].formula_revision();
        let ep0 = wb.coord_epoch();

        // 1. Insert 1 col at col F (index 5) in source sheet `货柜追踪` -> `$T:$T` shifts to `$U:$U` everywhere.
        let chg_ins = ExternalRefChange::from_structural(
            "货柜追踪".into(),
            0,
            &Structural::InsertCols { at: 5, n: 1 },
        );
        let res1 = wb.apply_external_ref_changes(&[0], &[chg_ins], true, true);
        assert!(res1.changed);
        assert!(wb.dirty);
        assert!(wb.sheets[0].formula_revision() > rev0);
        assert!(wb.coord_epoch() > ep0);
        assert_eq!(res1.changed_cells.len(), 121);
        assert_eq!(
            wb.sheets[0].formula_of(3, 3).as_deref(),
            Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
        );
        assert_eq!(
            wb.sheets[0].formula_of(123, 3).as_deref(),
            Some("=XLOOKUP(C124,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
        );
        assert_eq!(wb.names[0].2, "=[1]货柜追踪!$U:$U");
        assert_eq!(wb.sheets[0].dv[0].f1, "=[1]货柜追踪!$U$2:$U$10");
        assert_eq!(
            wb.sheets[0].tables[0].calculated_columns.get("货柜号").map(String::as_str),
            Some("=XLOOKUP([@单号],[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
        );
        match &wb.sheets[0].cf.blocks[0].rules[0].kind {
            CfKind::Expr { formula, .. } => assert_eq!(formula, "=[1]货柜追踪!$U$2>0"),
            other => panic!("unexpected CF rule {other:?}"),
        }

        // 2. Clean O(1) Undo & Redo via `replay_external_ref_rollback`
        let mut rb1 = res1.rollback.expect("rollback captured");
        let (undone, undone_cells) = wb.replay_external_ref_rollback(&mut rb1, false, true);
        assert!(undone);
        assert_eq!(undone_cells.len(), 121);
        assert_eq!(
            wb.sheets[0].formula_of(3, 3).as_deref(),
            Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
        );
        assert_eq!(wb.names[0].2, "=[1]货柜追踪!$T:$T");
        let (redone, _) = wb.replay_external_ref_rollback(&mut rb1, true, false);
        assert!(redone);
        assert_eq!(
            wb.sheets[0].formula_of(3, 3).as_deref(),
            Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
        );

        // 3. Destructive DeleteCols on col U (20) -> `#REF!`, then Undo restores `$U:$U` cleanly!
        let chg_del = ExternalRefChange::from_structural(
            "货柜追踪".into(),
            0,
            &Structural::DeleteCols { at: 20, n: 1 },
        );
        let res_del = wb.apply_external_ref_changes(&[0], &[chg_del], false, true);
        assert!(res_del.changed);
        assert_eq!(
            wb.sheets[0].formula_of(3, 3).as_deref(),
            Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!#REF!)")
        );
        let mut rb_del = res_del.rollback.expect("destructive rollback");
        assert!(wb.replay_external_ref_rollback(&mut rb_del, false, false).0);
        assert_eq!(
            wb.sheets[0].formula_of(3, 3).as_deref(),
            Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
        );

        // 4. CAS preservation: user independently edits unrelated cell A1 and manually edits D4
        //    in dependent workbook between shift and Undo -> Undo MUST preserve A1 and edited D4
        //    while still reverting untouched dragged formulas (D5..D124)!
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        wb.sheets[0].set(
            3,
            3,
            Cell {
                value: Value::Empty,
                formula: Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$Z:$Z)".into()),
            },
        );
        let (cas_undone, _) = wb.replay_external_ref_rollback(&mut rb1, false, false);
        assert!(cas_undone);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(999.0), "unrelated edit must survive CAS undo");
        assert_eq!(
            wb.sheets[0].formula_of(3, 3).as_deref(),
            Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$Z:$Z)"),
            "manually modified formula cell must not be clobbered by CAS undo"
        );
        assert_eq!(
            wb.sheets[0].formula_of(4, 3).as_deref(),
            Some("=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)"),
            "untouched shifted shared formula must still revert under CAS undo"
        );

        // 5. Sheet rename updates `wb.links[0].sheets` as well as formulas, and Undo restores it.
        let chg_ren = ExternalRefChange::RenameSheet {
            old_name: "货柜追踪".into(),
            new_name: "货柜 明细".into(),
        };
        let res_ren = wb.apply_external_ref_changes(&[0], &[chg_ren], false, true);
        assert!(res_ren.changed);
        assert_eq!(wb.links[0].sheets, vec!["货柜 明细".to_string()]);
        assert_eq!(
            wb.sheets[0].formula_of(4, 3).as_deref(),
            Some("=XLOOKUP(C5,'[1]货柜 明细'!$C:$C,'[1]货柜 明细'!$T:$T)")
        );
        let mut rb_ren = res_ren.rollback.expect("rename rollback");
        assert!(wb.replay_external_ref_rollback(&mut rb_ren, false, false).0);
        assert_eq!(wb.links[0].sheets, vec!["货柜追踪".to_string()]);
        assert_eq!(
            wb.sheets[0].formula_of(4, 3).as_deref(),
            Some("=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
        );
    }

    #[test]
    fn external_sheet_slot_unescapes_apostrophes_and_matches_nfc_unicode_case() {
        let link = ExternalBook {
            index: 1,
            target: "src.xlsx".into(),
            sheets: vec![
                "Q1's Sales".into(),
                "Café".into(),
                "Übersicht".into(),
                "月次が".into(),
                "a''b".into(),
                "'Quoted'".into(),
            ],
            ..Default::default()
        };
        assert_eq!(sheet_slot(&link, Some("Q1's Sales")), Some(0));
        assert_eq!(sheet_slot(&link, Some("'Q1''s Sales'")), Some(0));
        assert_eq!(sheet_slot(&link, Some("Q1''s Sales")), Some(0));
        assert_eq!(sheet_slot(&link, Some("q1's sales")), Some(0));
        assert_eq!(sheet_slot(&link, Some("CAFE\u{0301}")), Some(1));
        assert_eq!(sheet_slot(&link, Some("'Cafe\u{0301}'")), Some(1));
        assert_eq!(sheet_slot(&link, Some("übersicht")), Some(2));
        assert_eq!(sheet_slot(&link, Some("月次か\u{3099}")), Some(3));
        assert_eq!(sheet_slot(&link, Some("a''b")), Some(4));
        assert_eq!(sheet_slot(&link, Some("'Quoted'")), Some(5));
        assert_eq!(sheet_slot(&link, Some("'''Quoted'''")), Some(5));
        assert_eq!(sheet_slot(&link, Some("Missing")), None);

        // Formula evaluation and disk refresh with apostrophe / NFD / Unicode-case external sheets.
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src_sheets.xlsx");
        let mut src_wb = Workbook::new_blank();
        src_wb.sheets[0].name = "Q1's Sales".into();
        src_wb.sheets[0].set(0, 0, crate::model::Cell { value: Value::Number(42.5), formula: None });
        let mut s_cafe = crate::model::Sheet::new("Café");
        s_cafe.set(1, 1, crate::model::Cell { value: Value::Number(88.0), formula: None });
        let mut s_ueber = crate::model::Sheet::new("Übersicht");
        s_ueber.set(0, 0, crate::model::Cell { value: Value::Number(17.0), formula: None });
        src_wb.sheets.push(s_cafe);
        src_wb.sheets.push(s_ueber);
        crate::xlsx::save_atomic(&src_path, &src_wb).unwrap();

        let mut dst = Workbook::new_blank();
        dst.path = Some(dir.path().join("main.xlsx"));
        dst.sheets[0].name = "Café".into();
        dst.links.push(ExternalBook {
            index: 1,
            target: "src_sheets.xlsx".into(),
            sheets: vec!["Q1's Sales".into(), "Café".into(), "Übersicht".into()],
            ..Default::default()
        });
        dst.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("='[1]Q1''s Sales'!A1".into()),
            },
        );
        dst.sheets[0].set(
            1,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("='[1]CAFE\u{0301}'!B2".into()),
            },
        );
        dst.sheets[0].set(
            2,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("='[1]übersicht'!A1".into()),
            },
        );
        let rep = refresh(&mut dst);
        assert_eq!(rep.ok, 1, "{:?}", rep.failed);
        assert_eq!(
            crate::formula::eval_formula(&dst, 0, "='[1]Q1''s Sales'!A1"),
            crate::formula::FValue::Number(42.5)
        );
        assert_eq!(
            crate::formula::eval_formula(&dst, 0, "='[1]CAFE\u{0301}'!B2"),
            crate::formula::FValue::Number(88.0)
        );
        assert_eq!(
            crate::formula::eval_formula(&dst, 0, "='[1]übersicht'!A1"),
            crate::formula::FValue::Number(17.0)
        );
        assert!(wb_has_sheet(&dst, "CAFE\u{0301}"));
        assert!(!wb_has_sheet(&dst, "NotASheet"));
    }

    #[test]
    fn bracketed_and_special_external_book_names_parse_display_raw_and_eval() {
        let mut wb = Workbook::new_blank();
        let mut cache1 = BTreeMap::new();
        cache1.insert((0, 0, 0), Value::Number(111.0));
        let mut cache2 = BTreeMap::new();
        cache2.insert((0, 0, 0), Value::Number(222.0));
        let mut cache3 = BTreeMap::new();
        cache3.insert((0, 0, 0), Value::Number(333.0));
        let mut cache4 = BTreeMap::new();
        cache4.insert((0, 0, 0), Value::Number(444.0));
        wb.links = vec![
            ExternalBook {
                index: 1,
                target: "报表[终稿].xlsx".into(),
                sheets: vec!["Sheet1".into(), "Q1's Sales".into()],
                cache: ExternalCache::from_map(cache1),
                ..Default::default()
            },
            ExternalBook {
                index: 2,
                target: "[2026]预算.xlsx".into(),
                sheets: vec!["Sheet1".into()],
                cache: ExternalCache::from_map(cache2),
                ..Default::default()
            },
            ExternalBook {
                index: 3,
                target: "预算%202026.xlsx".into(),
                sheets: vec!["Sheet1".into()],
                cache: ExternalCache::from_map(cache3),
                ..Default::default()
            },
            ExternalBook {
                index: 4,
                target: "Q1's%20预算%231.xlsx".into(),
                sheets: vec!["Sheet1".into()],
                cache: ExternalCache::from_map(cache4),
                ..Default::default()
            },
        ];

        // 1. book_tokens / books_in_formula do not truncate at inner `[` or `]`.
        assert_eq!(
            books_in_formula("='[报表[终稿].xlsx]Sheet1'!A1+='[[2026]预算.xlsx]Sheet1'!A1"),
            vec!["报表[终稿].xlsx".to_string(), "[2026]预算.xlsx".to_string()]
        );
        assert_eq!(
            books_in_formula("=[报表[终稿].xlsx]Sheet1!A1+[[2026]预算.xlsx]Sheet1!A1"),
            vec!["报表[终稿].xlsx".to_string(), "[2026]预算.xlsx".to_string()]
        );
        assert_eq!(
            books_in_formula(r"='C:\[2026]财务\[报表[终稿].xlsx]Q1''s Sales'!A1"),
            vec!["报表[终稿].xlsx".to_string()]
        );

        // 2. formula::lex + split_book_sheet + eval_formula handle both quoted and unquoted bracketed names.
        for (expr, want) in [
            ("='[报表[终稿].xlsx]Sheet1'!A1", 111.0),
            ("=[报表[终稿].xlsx]Sheet1!A1", 111.0),
            ("='[[2026]预算.xlsx]Sheet1'!A1", 222.0),
            ("=[[2026]预算.xlsx]Sheet1!A1", 222.0),
            ("='[预算 2026.xlsx]Sheet1'!A1", 333.0),
            ("='[Q1''s 预算#1.xlsx]Sheet1'!A1", 444.0),
        ] {
            assert_eq!(
                crate::formula::eval_formula(&wb, 0, expr),
                crate::formula::FValue::Number(want),
                "expr={expr}"
            );
        }

        // 3. display_formula properly single-quotes expanded qualifiers with brackets/spaces/special chars,
        //    and raw_formula round-trips them back cleanly.
        assert_eq!(
            display_formula(&wb, "=[1]Sheet1!A1"),
            "='[报表[终稿].xlsx]Sheet1'!A1"
        );
        assert_eq!(
            raw_formula(&wb, "='[报表[终稿].xlsx]Sheet1'!A1"),
            "='[1]Sheet1'!A1"
        );
        assert_eq!(
            display_formula(&wb, "=[2]Sheet1!A1"),
            "='[[2026]预算.xlsx]Sheet1'!A1"
        );
        assert_eq!(
            raw_formula(&wb, "='[[2026]预算.xlsx]Sheet1'!A1"),
            "='[2]Sheet1'!A1"
        );
        assert_eq!(
            display_formula(&wb, "=[3]Sheet1!A1"),
            "='[预算 2026.xlsx]Sheet1'!A1"
        );
        assert_eq!(
            display_formula(&wb, "=[3]!TaxRate"),
            "='[预算 2026.xlsx]'!TaxRate"
        );
        assert_eq!(
            raw_formula(&wb, "='[预算 2026.xlsx]'!TaxRate"),
            "='[3]'!TaxRate"
        );
        assert_eq!(
            display_formula(&wb, "=[4]Sheet1!A1"),
            "='[Q1''s 预算#1.xlsx]Sheet1'!A1"
        );
        assert_eq!(
            raw_formula(&wb, "='[Q1''s 预算#1.xlsx]Sheet1'!A1"),
            "='[4]Sheet1'!A1"
        );
        assert_eq!(
            display_formula(&wb, "=[1]'Q1''s Sales'!A1"),
            "='[报表[终稿].xlsx]Q1''s Sales'!A1"
        );
        assert_eq!(
            raw_formula(&wb, "='[报表[终稿].xlsx]Q1''s Sales'!A1"),
            "='[1]Q1''s Sales'!A1"
        );

        // 4. Cross-workbook qualifier rewrite also preserves bracketed filenames.
        let rewritten = crate::refs::rewrite_cross_workbook_qualifiers(
            "='[报表[终稿].xlsx]Sheet1'!A1",
            &["Sheet1".into()],
            |book| {
                assert_eq!(book, Some("报表[终稿].xlsx"));
                crate::refs::CrossBookQualifierTarget::ExternalIndex(1)
            },
            |_| false,
        );
        assert_eq!(rewritten, "='[1]Sheet1'!A1");
    }

    #[test]
    fn target_to_path_handles_rfc8089_file_localhost_without_unc_misparsing() {
        #[cfg(windows)]
        {
            assert_eq!(
                target_to_path("file://localhost/D:/foo.xlsx", None),
                Some(PathBuf::from(r"D:\foo.xlsx"))
            );
            assert_eq!(
                target_to_path("file://LOCALHOST/D:/财务/预算%202026.xlsx", None),
                Some(PathBuf::from(r"D:\财务\预算 2026.xlsx"))
            );
            assert_eq!(
                target_to_path("file://localhost/D:/Cafe%CC%81.xlsx", None),
                Some(PathBuf::from("D:\\Café.xlsx"))
            );
            assert_eq!(
                target_to_path("file://fileserver/share/report.xlsx", None),
                Some(PathBuf::from(r"\\fileserver\share\report.xlsx"))
            );
            assert_eq!(
                target_to_path("file://localhost2/share/report.xlsx", None),
                Some(PathBuf::from(r"\\localhost2\share\report.xlsx"))
            );
        }
        assert!(!is_network_or_remote_target("file://localhost/D:/foo.xlsx"));
        assert!(!is_network_or_remote_target("file://LOCALHOST/D:/foo.xlsx"));
        assert!(is_network_or_remote_target("file://fileserver/share/report.xlsx"));
        assert!(is_network_or_remote_target("file://localhost2/share/report.xlsx"));
        assert!(is_network_or_remote_target("file://localhost//fileserver/share/report.xlsx"));
    }

    #[test]
    fn save_as_backfills_only_the_scoped_external_book_url() {
        const PART: &str = "xl/externalLinks/externalLink1.xml";
        const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        const URL: &str = "http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021";
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("prices.xlsx");
        let main = dir.path().join("main.xlsx");
        crate::xlsx::save_atomic(&source, &Workbook::new_blank()).unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell {
            value: Value::Empty,
            formula: Some("=[1]Sheet1!A1".into()),
        });
        wb.links.push(ExternalBook {
            index: 1, target: "prices.xlsx".into(), sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        crate::xlsx::save_atomic(&main, &wb).unwrap();
        // 异 URI 的同名元素、嵌套的原生元素、抢在 q:id 前面的 v:id 均不属于工作簿链接。
        let extra = "<v:absoluteUrl v:id='tracking'/><v:extra><e:alternateUrls><e:absoluteUrl q:id='tracking'/></e:alternateUrls></v:extra>";
        let xml = format!(r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
            xmlns:mc="{}" xmlns:v="urn:extra" xmlns:e="{URL}" mc:Ignorable="v e">
            <externalBook xmlns:q="{REL}" v:id="tracking" q:id="rId1">{extra}<sheetNames><sheetName val="Sheet1"/></sheetNames></externalBook>
            </externalLink>"#, crate::xml_scope::MC);
        crate::patch::append_entry(&main, PART, xml.as_bytes()).unwrap();
        let rels = part_rels(PART);
        let old = crate::package_rels::require(&main, &rels).unwrap();
        let marker = concat!(
            r#"<Relationship Id="tracking" Type="urn:other" Target="keep.xlsx" TargetMode="External"/>"#,
            r#"<v:Relationship xmlns:v="urn:other" Id="rId1" Target="untouched"/>"#,
        );
        let old = old.replace("</Relationships>", &format!("{marker}</Relationships>"));
        crate::patch::append_entry(&main, &rels, old.as_bytes()).unwrap();
        let mut loaded = crate::xlsx::load(&main).unwrap();
        assert_eq!(loaded.links[0].target, "prices.xlsx");
        assert_eq!(loaded.links[0].abs, None);
        for (folder, relative) in [("next", "../prices.xlsx"), ("next/again", "../../prices.xlsx")] {
            let folder = dir.path().join(folder);
            std::fs::create_dir(&folder).unwrap();
            let path = folder.join("moved.xlsx");
            crate::xlsx::save_atomic(&path, &loaded).unwrap();
            let xml = String::from_utf8(crate::xlsx::read_part(&path, PART).unwrap()).unwrap();
            assert!(xml.contains(extra));
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let book = crate::xml_scope::child(doc.root_element(), "externalBook").unwrap();
            let mut lists = book.children().filter(|n| n.has_tag_name((URL, "alternateUrls")));
            let list = lists.next().unwrap();
            assert!(lists.next().is_none());
            let abs = crate::xml_scope::child(list, "absoluteUrl").unwrap();
            let id = abs.attribute((REL, "id")).unwrap();
            let saved = crate::package_rels::require(&path, &rels).unwrap();
            assert!(saved.contains(marker));
            let target = path_to_file_url(&source);
            assert_eq!(parse_rels(&saved)[id].0, target);
            loaded = crate::xlsx::load(&path).unwrap();
            assert_eq!(loaded.links[0].target, relative);
            assert_eq!(loaded.links[0].abs.as_deref(), Some(target.as_str()));
        }
    }

    /// `.xls` files of Excel and WPS leave out the drive of a source on the workbook's own drive.
    #[cfg(windows)]
    #[test]
    fn m3x164_a_link_without_its_drive_keeps_the_drive_it_was_opened_from() {
        let home = Path::new(r"Q:\books\Total.xls");
        let link = ExternalBook { target: r"\rates\Rates.xls".into(), ..Default::default() };
        let source = |link: &ExternalBook, at: &str| resolve_link_target_lexical(link, Some(Path::new(at)));
        assert_eq!(source(&link, r"Q:\books\Total.xls").unwrap(), Path::new(r"Q:\rates\Rates.xls"));

        let mut same_drive = [link.clone()];
        assert!(!rebase_links_between_paths(&mut same_drive, home, Path::new(r"Q:\other\Total.xls")));
        assert_eq!(same_drive[0].target, link.target);

        for away in [r"R:\other\Total.xls", r"\\server\share\Total.xls"] {
            let mut moved = [link.clone()];
            assert!(needs_rebase_for_paths(&moved, home, Path::new(away)));
            assert!(rebase_links_between_paths(&mut moved, home, Path::new(away)));
            moved[0].abs = None;
            assert_eq!(source(&moved[0], away).unwrap(), Path::new(r"Q:\rates\Rates.xls"), "{away}");
        }
        let mut detached = [link];
        detach_links_from_path(&mut detached, home);
        assert_eq!(target_to_path(&detached[0].target, None).unwrap(), Path::new(r"Q:\rates\Rates.xls"));
    }

    #[test]
    fn save_as_different_directory_rebases_relative_links_and_backfills_abs() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = dir.path().join("v1");
        let v2 = dir.path().join("v2");
        let deep = v1.join("sub");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::create_dir_all(&deep).unwrap();

        let real_src = v1.join("价格表 [终稿].xlsx");
        let mut src_wb = Workbook::new_blank();
        src_wb.sheets[0].set(0, 0, crate::model::Cell { value: Value::Number(123.0), formula: None });
        crate::xlsx::save_atomic(&real_src, &src_wb).unwrap();

        // Decoy file with identical name in v2: must NOT be bound after Save As to v2!
        let decoy_src = v2.join("价格表 [终稿].xlsx");
        let mut decoy_wb = Workbook::new_blank();
        decoy_wb.sheets[0].set(0, 0, crate::model::Cell { value: Value::Number(999.0), formula: None });
        crate::xlsx::save_atomic(&decoy_src, &decoy_wb).unwrap();

        let main_v1 = v1.join("main.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!A1".into()),
            },
        );
        wb.links = vec![
            ExternalBook {
                index: 1,
                target: "价格表%20[终稿].xlsx".into(),
                abs: None,
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            },
            ExternalBook {
                index: 2,
                target: "file:///E:/fixed/absolute.xlsx".into(),
                abs: None,
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            },
            ExternalBook {
                index: 3,
                target: "https://sharepoint.example.com/team/ref.xlsx".into(),
                abs: None,
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            },
        ];
        crate::xlsx::save_atomic(&main_v1, &wb).unwrap();

        // 1. Same-directory Save As leaves relative target untouched.
        let loaded_same = crate::xlsx::load(&main_v1).unwrap();
        let same_copy = v1.join("same_copy.xlsx");
        crate::xlsx::save_atomic(&same_copy, &loaded_same).unwrap();
        let reopened_same = crate::xlsx::load(&same_copy).unwrap();
        assert_eq!(reopened_same.links[0].target, "价格表%20[终稿].xlsx");

        // 2. Different-directory Save As (v1 -> v2) rebases relative target to ../v1/... and backfills abs.
        let mut loaded = crate::xlsx::load(&main_v1).unwrap();
        let moved_v2 = v2.join("moved.xlsx");
        let receipt = crate::xlsx::save_atomic_with_receipt(&moved_v2, &loaded).unwrap();
        receipt.adopt_document(&mut loaded, &moved_v2, true);
        assert_eq!(loaded.links[0].target, "../v1/价格表%20[终稿].xlsx");
        assert_eq!(loaded.links[0].abs.as_deref(), Some(path_to_file_url(&real_src).as_str()));
        assert_eq!(loaded.links[1].target, "file:///E:/fixed/absolute.xlsx");
        assert_eq!(loaded.links[2].target, "https://sharepoint.example.com/team/ref.xlsx");

        let mut reopened_v2 = crate::xlsx::load(&moved_v2).unwrap();
        assert_eq!(reopened_v2.links[0].target, "../v1/价格表%20[终稿].xlsx");
        assert_eq!(
            reopened_v2.links[0].abs.as_deref(),
            Some(path_to_file_url(&real_src).as_str())
        );
        // Verify generated OOXML schema matches [MS-XLSX] 2.4.98:
        // <xxl21:alternateUrls><xxl21:absoluteUrl r:id="..."/></xxl21:alternateUrls> is the first
        // child INSIDE <externalBook>, with xmlns:mc / xmlns:xxl21 / mc:Ignorable on <externalLink>,
        // and standard externalLinkPath relationship type in .rels.
        let ext_xml = String::from_utf8(
            crate::xlsx::read_part(&moved_v2, "xl/externalLinks/externalLink1.xml").unwrap(),
        )
        .unwrap();
        let ext_doc = roxmltree::Document::parse(&ext_xml).unwrap();
        let ext_root = ext_doc.root_element();
        assert_eq!(
            ext_root.attribute(("http://schemas.openxmlformats.org/markup-compatibility/2006", "Ignorable")),
            Some("xxl21"),
            "externalLink must declare mc:Ignorable=\"xxl21\": {ext_xml}"
        );
        let ext_book = ext_root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "externalBook")
            .expect("externalBook child");
        let first_book_child = ext_book
            .children()
            .find(|n| n.is_element())
            .expect("first child of externalBook");
        assert_eq!(first_book_child.tag_name().name(), "alternateUrls");
        assert_eq!(
            first_book_child.tag_name().namespace(),
            Some("http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021")
        );
        let abs_el = first_book_child
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "absoluteUrl")
            .expect("xxl21:absoluteUrl inside xxl21:alternateUrls");
        let abs_rid = abs_el
            .attribute((
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships",
                "id",
            ))
            .expect("r:id on xxl21:absoluteUrl");
        let ext_rels = String::from_utf8(
            crate::xlsx::read_part(&moved_v2, "xl/externalLinks/_rels/externalLink1.xml.rels")
                .unwrap(),
        )
        .unwrap();
        let rels_doc = roxmltree::Document::parse(&ext_rels).unwrap();
        let abs_rel_node = rels_doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.attribute("Id") == Some(abs_rid))
            .expect("abs relationship in .rels");
        assert_eq!(
            abs_rel_node.attribute("Type"),
            Some("http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath"),
            "abs relationship must use standard externalLinkPath type: {ext_rels}"
        );
        assert_eq!(abs_rel_node.attribute("TargetMode"), Some("External"));

        // Also verify inject_absolute_url merges existing mc:Ignorable and handles self-closing externalBook & Strict OOXML.
        let with_x14 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="x14" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><externalBook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rId1"/></externalLink>"#;
        let merged_xml = package::inject_absolute_url(with_x14, "rId2").unwrap();
        let merged_doc = roxmltree::Document::parse(&merged_xml).unwrap();
        assert_eq!(
            merged_doc.root_element().attribute((
                "http://schemas.openxmlformats.org/markup-compatibility/2006",
                "Ignorable"
            )),
            Some("x14 xxl21"),
            "must append xxl21 to existing mc:Ignorable without duplicating attributes: {merged_xml}"
        );
        assert!(merged_xml.contains("<xxl21:alternateUrls><xxl21:absoluteUrl r:id=\"rId2\"/></xxl21:alternateUrls></externalBook>"));

        let rep = refresh(&mut reopened_v2);
        assert_eq!(rep.ok, 1, "{:?}", rep.failed);
        assert_eq!(
            crate::formula::eval_formula(&reopened_v2, 0, "=[1]Sheet1!A1"),
            crate::formula::FValue::Number(123.0),
            "rebased link must resolve original v1 target (123), not v2 decoy (999)"
        );

        // 3. Save As from v2 -> v1/sub rebases again to ../价格表%20[终稿].xlsx.
        let deep_copy = deep.join("deep.xlsx");
        crate::xlsx::save_atomic(&deep_copy, &reopened_v2).unwrap();
        let reopened_deep = crate::xlsx::load(&deep_copy).unwrap();
        assert_eq!(reopened_deep.links[0].target, "../价格表%20[终稿].xlsx");
        assert_eq!(
            reopened_deep.links[0].abs.as_deref(),
            Some(path_to_file_url(&real_src).as_str())
        );

        // 4. Preserve non-file: cloud abs URLs (SharePoint/HTTPS) even when local relative target exists.
        let mut cloud_links = vec![ExternalBook {
            index: 1,
            target: "价格表%20[终稿].xlsx".into(),
            abs: Some("https://contoso.sharepoint.com/sites/fin/price.xlsx".into()),
            ..Default::default()
        }];
        assert!(rebase_links_between_paths(&mut cloud_links, &main_v1, &moved_v2));
        assert_eq!(cloud_links[0].target, "../v1/价格表%20[终稿].xlsx");
        assert_eq!(
            cloud_links[0].abs.as_deref(),
            Some("https://contoso.sharepoint.com/sites/fin/price.xlsx"),
            "cloud https:// abs URL must not be overwritten with local file:///"
        );

        // 5. Unsigned copy of a signed workbook (`save_unsigned_working_copy`, where `copy.path`
        //    lives in an isolated temp dir) must never double-rebase or leak `%TEMP%` paths on
        //    either same-directory or different-directory Save As.
        let signed_v1 = v1.join("signed_book.xlsx");
        let mut signed_seed = Workbook::new_blank();
        signed_seed.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!A1+[2]Sheet1!A1".into()),
            },
        );
        signed_seed.links = vec![
            ExternalBook {
                index: 1,
                target: "价格表%20[终稿].xlsx".into(),
                abs: None,
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            },
            ExternalBook {
                index: 2,
                target: "offline_missing.xlsx".into(),
                abs: None,
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            },
        ];
        crate::xlsx::save_atomic(&signed_v1, &signed_seed).unwrap();
        // Mirror `document_sign::with_unsigned_snapshot`: working copy sits in a separate temp dir.
        let isolated_tmp = tempfile::tempdir().unwrap();
        let clean_in_tmp = isolated_tmp.path().join("unsigned.xlsx");
        std::fs::copy(&signed_v1, &clean_in_tmp).unwrap();
        let make_unsigned_copy = || -> Workbook {
            let mut copy = crate::xlsx::load(&signed_v1).unwrap();
            copy.path = Some(clean_in_tmp.clone());
            copy.document_signature_source = None;
            copy.base_package = None;
            copy
        };

        // 5a. Same-directory unsigned copy keeps relative targets untouched and abs = None (no %TEMP% leak).
        let unsigned_same = v1.join("unsigned_same.xlsx");
        let target_same = crate::xlsx::SaveTarget::capture(&unsigned_same).unwrap();
        crate::xlsx::save_unsigned_working_copy(Some(&signed_v1), &target_same, make_unsigned_copy())
            .unwrap();
        let reopened_unsigned_same = crate::xlsx::load(&unsigned_same).unwrap();
        assert_eq!(reopened_unsigned_same.links[0].target, "价格表%20[终稿].xlsx");
        assert_eq!(reopened_unsigned_same.links[0].abs, None);
        assert_eq!(reopened_unsigned_same.links[1].target, "offline_missing.xlsx");
        assert_eq!(reopened_unsigned_same.links[1].abs, None);

        // 5b. Different-directory unsigned copy rebases ONCE from v1 -> v2 (no %TEMP% leak, no double-rebase).
        let unsigned_moved = v2.join("unsigned_moved.xlsx");
        let target_moved = crate::xlsx::SaveTarget::capture(&unsigned_moved).unwrap();
        crate::xlsx::save_unsigned_working_copy(Some(&signed_v1), &target_moved, make_unsigned_copy())
            .unwrap();
        let reopened_unsigned_moved = crate::xlsx::load(&unsigned_moved).unwrap();
        assert_eq!(reopened_unsigned_moved.links[0].target, "../v1/价格表%20[终稿].xlsx");
        assert_eq!(
            reopened_unsigned_moved.links[0].abs.as_deref(),
            Some(path_to_file_url(&real_src).as_str())
        );
        assert_eq!(reopened_unsigned_moved.links[1].target, "../v1/offline_missing.xlsx");
        assert_eq!(
            reopened_unsigned_moved.links[1].abs.as_deref(),
            Some(path_to_file_url(&v1.join("offline_missing.xlsx")).as_str())
        );

        // 6. Cross-drive Save As falls back to absolute file:/// IRI and backfills abs.
        #[cfg(windows)]
        {
            let mut cross = vec![ExternalBook {
                index: 1,
                target: "sub/预算 2026.xlsx".into(),
                abs: None,
                ..Default::default()
            }];
            assert!(rebase_links_between_paths(
                &mut cross,
                Path::new(r"D:\proj\v1\main.xlsx"),
                Path::new(r"E:\archive\main.xlsx"),
            ));
            assert_eq!(cross[0].target, "file:///D:/proj/v1/sub/预算%202026.xlsx");
            assert_eq!(
                cross[0].abs.as_deref(),
                Some("file:///D:/proj/v1/sub/预算%202026.xlsx")
            );
        }
    }

    #[test]
    fn h13_missing_external_reference_preserves_slot_indices_across_load_eval_and_resave() {
        for missing_mode in ["missing_part", "missing_rel"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("h13_{missing_mode}.xlsx"));
            let resaved = dir.path().join(format!("h13_{missing_mode}_resaved.xlsx"));

            let mut wb = Workbook::new_blank();
            let mut link1 = ExternalBook {
                index: 1,
                target: "A.xlsx".into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link1.cache.insert((0, 0, 0), Value::Number(111.0));
            let mut link2 = ExternalBook {
                index: 2,
                target: "B.xlsx".into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link2.cache.insert((0, 0, 0), Value::Number(777.0));
            wb.links = vec![link1, link2];
            wb.sheet_mut(0).set(
                0,
                0,
                crate::Cell {
                    value: Value::Empty,
                    formula: Some("=[1]Sheet1!A1".into()),
                },
            );
            wb.sheet_mut(0).set(
                0,
                1,
                crate::Cell {
                    value: Value::Empty,
                    formula: Some("=[2]Sheet1!A1".into()),
                },
            );
            crate::formula::recalc_all_force(&mut wb);
            crate::xlsx::save_atomic(&path, &wb).unwrap();

            // Corrupt slot 1: either delete externalLink1.xml or remove its workbook.xml.rels target.
            crate::patch::remove_entry(&path, "xl/externalLinks/externalLink1.xml").unwrap();
            crate::patch::remove_entry(&path, "xl/externalLinks/_rels/externalLink1.xml.rels")
                .unwrap();
            if missing_mode == "missing_rel" {
                let rels = String::from_utf8(
                    crate::xlsx::read_part(&path, "xl/_rels/workbook.xml.rels").unwrap(),
                )
                .unwrap();
                let mut mutated = rels.clone();
                strip_package_entries(&mut mutated, "Relationship", |n| {
                    n.attribute("Target")
                        .is_some_and(|t| t.contains("externalLink1.xml"))
                })
                .unwrap();
                assert_ne!(mutated, rels);
                crate::patch::append_entry(
                    &path,
                    "xl/_rels/workbook.xml.rels",
                    mutated.as_bytes(),
                )
                .unwrap();
            }

            let mut loaded = crate::xlsx::load(&path).unwrap();
            assert_eq!(
                loaded.links.len(),
                2,
                "{missing_mode}: placeholder must preserve 2 link slots"
            );
            assert_eq!(loaded.links[0].index, 1);
            assert_eq!(loaded.links[1].index, 2);
            assert_eq!(loaded.links[1].file_name(), "B.xlsx");
            assert_eq!(loaded.links[1].cache.get(&(0, 0, 0)), Some(&Value::Number(777.0)));
            assert_eq!(display_formula(&loaded, "=[1]Sheet1!A1"), "=[1]Sheet1!A1");
            assert_eq!(display_formula(&loaded, "=[2]Sheet1!A1"), "=[B.xlsx]Sheet1!A1");

            crate::formula::recalc_all_force(&mut loaded);
            assert_eq!(
                loaded.sheet(0).value(0, 0),
                Value::Error(crate::formula::ErrKind::Ref),
                "{missing_mode}: [1] must evaluate to #REF!"
            );
            assert_eq!(
                loaded.sheet(0).value(0, 1),
                Value::Number(777.0),
                "{missing_mode}: [2] must remain bound to B.xlsx (777)"
            );

            // Save to a fresh path, reload, and verify [2] alignment survives round-trip!
            loaded.dirty = true;
            crate::xlsx::save_atomic(&resaved, &loaded).unwrap();
            let mut reopened = crate::xlsx::load(&resaved).unwrap();
            assert_eq!(reopened.links.len(), 2);
            assert_eq!(reopened.links[0].index, 1);
            assert_eq!(reopened.links[1].index, 2);
            assert_eq!(reopened.links[1].file_name(), "B.xlsx");
            crate::formula::recalc_all_force(&mut reopened);
            assert_eq!(
                reopened.sheet(0).value(0, 0),
                Value::Error(crate::formula::ErrKind::Ref)
            );
            assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(777.0));
        }
    }

    #[test]
    fn placeholder_link_parts_are_schema_valid() {
        let xml = link_xml(&ExternalBook { index: 1, ..Default::default() }, None);
        assert!(!xml.contains("sheetNames"), "{xml}");
        let rels = link_rels_xml(&ExternalBook { index: 1, ..Default::default() });
        assert!(rels.contains("Target=\"missing-link-1.xlsx\""), "{rels}");
    }

    /// Excel refuses to open a file whose formula names a sheet missing from the link part.
    #[test]
    fn placeholder_link_part_lists_the_sheets_its_formulas_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("placeholder.xlsx");
        let mut wb = Workbook::new_blank();
        wb.links = vec![ExternalBook { index: 1, ..Default::default() }];
        for (r, f) in ["=[1]Rates!A1", "=SUM([1]Costs!A1:B2)", "=[1]Rates!B2"].into_iter().enumerate() {
            let cell = crate::Cell { value: Value::Empty, formula: Some(f.into()) };
            wb.sheet_mut(0).set(r as u32, 0, cell);
        }
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let bytes = crate::patch::stage_read_part(&path, "xl/externalLinks/externalLink1.xml").unwrap();
        let xml = String::from_utf8(bytes).unwrap().to_lowercase();
        assert_eq!(xml.matches("<sheetname ").count(), 2, "{xml}");
        assert!(xml.contains("val=\"costs\"") && xml.contains("val=\"rates\""), "{xml}");
        assert!(!xml.contains("<sheetdataset"), "an empty data set makes Excel refuse the file: {xml}");
    }

    #[test]
    fn picked_filter_keeps_only_explicit_operands_and_rejects_unresolved_ranges() {
        let sheets = ["Jan".to_owned(), "Feb".to_owned()];
        let label = "预算.xlsx (2)";
        let sum = "=SUM('[预算.xlsx]Feb'!$B$2,'[预算.xlsx (2)]Jan'!$A$1:$A$2)";
        let f = picked_reference_filter(sum, label, &sheets, true).expect("only the second file");
        assert_eq!(f.by_slot, HashMap::from([(0, vec![(0, 0, 1, 0)])]));
        let first = picked_reference_filter(sum, "预算.xlsx", &sheets, true).unwrap();
        assert_eq!(first.by_slot, HashMap::from([(1, vec![(1, 1, 1, 1)])]));
        let relative = sum.replace("$A$2", "$A2");
        assert!(picked_reference_filter(&relative, label, &sheets, false).is_some());
        assert!(picked_reference_filter(&relative, label, &sheets, true).is_none());
        for bad in [
            "='[预算.xlsx]Jan'!A1",
            "='[预算.xlsx (2)]Mar'!A1+'[预算.xlsx (2)]Jan'!A1",
            "=OFFSET('[预算.xlsx (2)]Jan'!A1,1,0)",
            "='[预算.xlsx (2)]Jan'!A1#",
        ] {
            assert!(picked_reference_filter(bad, label, &sheets, false).is_none(), "{bad}");
        }
    }

    #[test]
    fn h14_book_filters_and_cache_preserve_union_intersect_and_dynrange_external_refs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h14_union_intersect.xlsx");

        let mut wb = Workbook::new_blank();
        let mut link = ExternalBook {
            index: 1,
            target: "source_offline.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        for r in 0..3u32 {
            link.cache.insert((0, r, 0), Value::Number((r + 1) as f64)); // A1:A3 = 1,2,3
            link.cache.insert((0, r, 1), Value::Number(((r + 1) * 10) as f64)); // B1:B3 = 10,20,30
            link.cache.insert((0, r, 2), Value::Number(((r + 1) * 100) as f64)); // C1:C3 = 100,200,300
            link.cache.insert((0, r, 3), Value::Number(((r + 1) * 1000) as f64)); // D1:D3 = 1000..3000
        }
        link.cache.insert((0, 99, 25), Value::Number(9999.0)); // Z100 unreferenced
        wb.links.push(link);

        wb.sheet_mut(0).set(
            0,
            0,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=SUM(([1]Sheet1!A1:A3,[1]Sheet1!C1:C3))".into()),
            },
        );
        wb.sheet_mut(0).set(
            1,
            0,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=SUM([1]Sheet1!A1:C3 [1]Sheet1!B1:D3)".into()),
            },
        );

        let filters = build_book_filters(&wb);
        let resolved = filters[0].resolve(&wb.links[0].sheets, &wb.links[0].defined_names);
        assert!(resolved.includes_cell(0, 0, 0), "Union A1 must be included");
        assert!(resolved.includes_cell(0, 2, 2), "Union C3 must be included");
        assert!(resolved.includes_cell(0, 1, 1), "Intersect B2 must be included");
        assert!(resolved.includes_cell(0, 2, 3), "Intersect D3 must be included");
        assert!(!resolved.includes_cell(0, 99, 25), "Unreferenced Z100 must be excluded");

        // Also verify collect_single_link_node parity via filter_for_single_link_formula.
        let mut single_bf = BookFilter::default();
        collect_single_link_node(
            &crate::formula::parse("SUM(([1]Sheet1!A1:A3,[1]Sheet1!C1:C3))").unwrap(),
            &mut single_bf,
        );
        collect_single_link_node(
            &crate::formula::parse("SUM([1]Sheet1!A1:C3 [1]Sheet1!B1:D3)").unwrap(),
            &mut single_bf,
        );
        let single_res = single_bf.resolve(&wb.links[0].sheets, &wb.links[0].defined_names);
        assert!(single_res.includes_cell(0, 2, 0));
        assert!(single_res.includes_cell(0, 2, 2));
        assert!(single_res.includes_cell(0, 1, 1));
        assert!(single_res.includes_cell(0, 2, 3));

        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(606.0));

        // Save + reload: cached cells for BOTH Union and Intersect survive write_cache/ensure_parts,
        // while unreferenced Z100 is pruned.
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let mut loaded = crate::xlsx::load(&path).unwrap();
        for r in 0..3u32 {
            assert_eq!(loaded.links[0].cache.get(&(0, r, 0)), Some(&Value::Number((r + 1) as f64)));
            assert_eq!(loaded.links[0].cache.get(&(0, r, 1)), Some(&Value::Number(((r + 1) * 10) as f64)));
            assert_eq!(loaded.links[0].cache.get(&(0, r, 2)), Some(&Value::Number(((r + 1) * 100) as f64)));
            assert_eq!(loaded.links[0].cache.get(&(0, r, 3)), Some(&Value::Number(((r + 1) * 1000) as f64)));
        }
        assert_eq!(loaded.links[0].cache.get(&(0, 99, 25)), None);
        crate::formula::recalc_all_force(&mut loaded);
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Number(606.0));

        // Verify DynRange conservatively preserves full-sheet rect for referenced external sheet
        // across both filter builders and save/reload.
        loaded.links[0].cache.insert((0, 4, 4), Value::Number(555.0)); // E5
        loaded.links[0].refreshed = true;
        loaded.sheet_mut(0).set(
            2,
            0,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=SUM([1]Sheet1!A1:INDEX([1]Sheet1!A1:E5,5,5))".into()),
            },
        );
        let dyn_filters = build_book_filters(&loaded);
        let dyn_res = dyn_filters[0].resolve(&loaded.links[0].sheets, &loaded.links[0].defined_names);
        assert!(dyn_res.includes_cell(0, 4, 4), "DynRange must cover E5 on Sheet1");
        let mut dyn_single = BookFilter::default();
        collect_single_link_node(
            &crate::formula::parse("SUM([1]Sheet1!A1:INDEX([1]Sheet1!A1:E5,5,5))").unwrap(),
            &mut dyn_single,
        );
        let dyn_single_res = dyn_single.resolve(&loaded.links[0].sheets, &loaded.links[0].defined_names);
        assert!(dyn_single_res.includes_cell(0, 4, 4));
        let path2 = dir.path().join("h14_dynrange.xlsx");
        crate::xlsx::save_atomic(&path2, &loaded).unwrap();
        let reopened_dyn = crate::xlsx::load(&path2).unwrap();
        assert_eq!(reopened_dyn.links[0].cache.get(&(0, 4, 4)), Some(&Value::Number(555.0)));
    }

    #[test]
    fn c8_break_link_detaches_spilled_tails_and_is_fully_reversible_via_undo_redo() {
        let mut wb = Workbook::new_blank();
        let mut link_a = ExternalBook {
            index: 1,
            target: "A.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link_a.cache.insert((0, 0, 0), Value::Number(100.0));
        link_a.cache.insert((0, 1, 0), Value::Number(101.0));
        link_a.cache.insert((0, 2, 0), Value::Number(102.0));
        let mut link_b = ExternalBook {
            index: 2,
            target: "B.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link_b.cache.insert((0, 0, 0), Value::Number(200.0));
        wb.links = vec![link_a, link_b];
        wb.names = vec![("RefA".into(), None, "=[1]Sheet1!A1".into())];
        wb.sheet_mut(0).dv.push(crate::dv::DataValidation {
            ranges: vec![(5, 0, 5, 0)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Greater,
            f1: "=[2]Sheet1!A1".into(),
            f2: String::new(),
            ..Default::default()
        });
        wb.sheet_mut(0).set(
            0,
            0,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!A1".into()),
            },
        );
        wb.sheet_mut(0).set(
            0,
            1,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=[2]Sheet1!A1".into()),
            },
        );
        wb.sheet_mut(0).set(
            0,
            2,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=[1]Sheet1!A1:A3".into()),
            },
        );
        wb.sheet_mut(0).set(
            0,
            3,
            crate::Cell {
                value: Value::Empty,
                formula: Some("=RefA".into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(101.0));
        assert_eq!(wb.sheet(0).value(2, 2), Value::Number(102.0));
        assert!(wb.sheet(0).spilled.contains(&crate::CellRef::new(1, 2)));
        assert!(wb.sheet(0).spilled.contains(&crate::CellRef::new(2, 2)));
        assert_eq!(
            wb.sheet(0).spill_shapes.get(&crate::CellRef::new(0, 2)),
            Some(&(3, 1))
        );

        let mut undo = crate::undo::UndoStack::new();
        let commit = crate::tx::WorkbookTx::execute(
            &mut wb,
            crate::tx::TxIntent::BreakLink { link_idx: 0 },
            (0, 0, 0),
        )
        .unwrap();
        assert!(
            commit.collab_sync.cells.contains(&(0, 1, 2))
                && commit.collab_sync.cells.contains(&(0, 2, 2)),
            "detached spilled tails C2/C3 must be included in collab_sync.cells: {:?}",
            commit.collab_sync.cells
        );
        undo.push_tx(commit);

        // Frozen dynamic spill tails must be ordinary static cells and survive recalc.
        assert_eq!(wb.links.len(), 1);
        assert_eq!(wb.links[0].target, "B.xlsx");
        assert!(wb.links_removed);
        assert_eq!(wb.sheet(0).dv[0].f1, "=[1]Sheet1!A1");
        assert!(!wb.sheet(0).spilled.contains(&crate::CellRef::new(1, 2)));
        assert!(!wb.sheet(0).spilled.contains(&crate::CellRef::new(2, 2)));
        assert!(!wb.sheet(0).spill_shapes.contains_key(&crate::CellRef::new(0, 2)));
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(200.0));
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(101.0));
        assert_eq!(wb.sheet(0).value(2, 2), Value::Number(102.0));
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(100.0));

        // Undo must restore links [1]/[2], formulas, spill metadata, defined name, DV, and emit ExternalLinks sync.
        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo break_link");
        assert!(undone.skipped == 0);
        assert!(undo.take_needs_recalc());
        assert!(undo.take_external_links_changed());
        let meta_sync = undo.take_meta_sync();
        assert!(
            meta_sync
                .iter()
                .any(|(_, k)| matches!(k, crate::sync::SheetMetaKind::ExternalLinks { after, .. } if after.len() == 2))
        );
        assert_eq!(wb.links.len(), 2);
        assert_eq!(wb.links[0].target, "A.xlsx");
        assert_eq!(wb.links[1].target, "B.xlsx");
        assert!(!wb.links_removed);
        assert_eq!(wb.names, vec![("RefA".into(), None, "=[1]Sheet1!A1".into())]);
        assert_eq!(wb.sheet(0).dv[0].f1, "=[2]Sheet1!A1");
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(200.0));
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(101.0));
        assert_eq!(wb.sheet(0).value(2, 2), Value::Number(102.0));
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(100.0));
        assert!(wb.sheet(0).spilled.contains(&crate::CellRef::new(1, 2)));

        // Redo must re-break [1] cleanly and preserve frozen tails across recalc.
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo break_link");
        assert!(redone.skipped == 0);
        assert!(undo.take_external_links_changed());
        assert_eq!(wb.links.len(), 1);
        assert_eq!(wb.links[0].target, "B.xlsx");
        assert!(wb.links_removed);
        assert_eq!(wb.sheet(0).dv[0].f1, "=[1]Sheet1!A1");
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(200.0));
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(101.0));
        assert_eq!(wb.sheet(0).value(2, 2), Value::Number(102.0));
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(100.0));
    }

    #[test]
    fn ocr_e2e_h14_external_defined_name_union_intersect_dynrange_filter_save_and_eval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h14_e2e_ext_names.xlsx");

        let mut wb = Workbook::new_blank();
        // Local Sheet1 decoy values: reading local sheet would produce wrong totals!
        for r in 0..3u32 {
            for c in 0..4u32 {
                wb.sheet_mut(0).set(r, c, crate::Cell { value: Value::Number(1.0), formula: None });
            }
        }
        let mut ext_cache = ExternalCache::default();
        // A1:A3 = 10,20,30; C1:C3 = 40,50,60; B1:B3 = 100,777,200; D1:D3 = 1,2,3; Z100 unreferenced
        ext_cache.insert((0, 0, 0), Value::Number(10.0));
        ext_cache.insert((0, 1, 0), Value::Number(20.0));
        ext_cache.insert((0, 2, 0), Value::Number(30.0));
        ext_cache.insert((0, 0, 1), Value::Number(100.0));
        ext_cache.insert((0, 1, 1), Value::Number(777.0));
        ext_cache.insert((0, 2, 1), Value::Number(200.0));
        ext_cache.insert((0, 0, 2), Value::Number(40.0));
        ext_cache.insert((0, 1, 2), Value::Number(50.0));
        ext_cache.insert((0, 2, 2), Value::Number(60.0));
        ext_cache.insert((0, 0, 3), Value::Number(1.0));
        ext_cache.insert((0, 1, 3), Value::Number(2.0));
        ext_cache.insert((0, 2, 3), Value::Number(3.0));
        ext_cache.insert((0, 99, 25), Value::Number(9999.0));
        wb.links.push(ExternalBook {
            index: 1,
            target: "ext_h14_e2e.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            defined_names: vec![
                ("Multi".into(), None, "(Sheet1!$A$1:$A$3, Sheet1!$C$1:$C$3)".into()),
                ("Cross".into(), None, "Sheet1!$A$2:$C$2 Sheet1!$B$1:$B$3".into()),
                ("Dyn".into(), None, "Sheet1!$A$1:INDEX(Sheet1!$A$1:$A$3,3)".into()),
            ],
            cache: ext_cache,
            refreshed: true,
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set(5, 0, crate::Cell { value: Value::Empty, formula: Some("=SUM([1]!Multi)".into()) });
            sh.set(5, 1, crate::Cell { value: Value::Empty, formula: Some("=SUM([1]!Cross)".into()) });
            sh.set(5, 2, crate::Cell { value: Value::Empty, formula: Some("=SUM([1]!Dyn)".into()) });
            sh.set(
                5,
                3,
                crate::Cell {
                    value: Value::Empty,
                    formula: Some("=SUM([1]Sheet1!A1:C3 [1]Sheet1!B1:D3)".into()),
                },
            );
        }

        // Verify filter preserves all referenced external cells across defined-name Union/Intersect/DynRange.
        let filters = build_book_filters(&wb);
        let res = filters[0].resolve(&wb.links[0].sheets, &wb.links[0].defined_names);
        assert!(res.includes_cell(0, 0, 0));
        assert!(res.includes_cell(0, 2, 2));
        assert!(res.includes_cell(0, 1, 1));

        // Save -> reload -> offline recalc_all_force: proves H14-xlinks + H14-formula work end-to-end!
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(5, 0), Value::Number(210.0));
        assert_eq!(wb.sheet(0).value(5, 1), Value::Number(777.0));
        assert_eq!(wb.sheet(0).value(5, 2), Value::Number(60.0));
        // B1:C3 = 100+777+200 + 40+50+60 = 1227
        assert_eq!(wb.sheet(0).value(5, 3), Value::Number(1227.0));

        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let mut loaded = crate::xlsx::load(&path).unwrap();
        crate::formula::recalc_all_force(&mut loaded);
        assert_eq!(loaded.sheet(0).value(5, 0), Value::Number(210.0));
        assert_eq!(loaded.sheet(0).value(5, 1), Value::Number(777.0));
        assert_eq!(loaded.sheet(0).value(5, 2), Value::Number(60.0));
        assert_eq!(loaded.sheet(0).value(5, 3), Value::Number(1227.0));
    }

    #[test]
    fn h3_xlinks_escapes_xml_illegal_control_chars_and_roundtrips_xstring() {
        let nasty = "头\x00\x08\x0B\x0C\x1F\r\n\t\u{FFFE}\u{FFFF}_x000B_尾&<>\"";
        let mut cell_xml = String::new();
        push_cell_xml(&mut cell_xml, 0, 0, &Value::Text(nasty.into()));
        assert!(cell_xml.contains("_x0000_"), "{cell_xml}");
        assert!(cell_xml.contains("_x000B_"), "{cell_xml}");
        assert!(cell_xml.contains("_x000C_"), "{cell_xml}");
        assert!(cell_xml.contains("_x000D_"), "{cell_xml}");
        assert!(cell_xml.contains("_xFFFE_"), "{cell_xml}");
        assert!(cell_xml.contains("_xFFFF_"), "{cell_xml}");
        assert!(cell_xml.contains("_x005F_x000B_"), "{cell_xml}");
        let doc_xml = format!(
            r#"<externalLink><externalBook><sheetNames><sheetName val="{}"/></sheetNames><sheetDataSet><sheetData sheetId="0"><row r="1">{}</row></sheetData></sheetDataSet></externalBook></externalLink>"#,
            crate::xml_text::attr_any_quote("表\x0B名\x0C\u{FFFE}&\"'"),
            cell_xml
        );
        roxmltree::Document::parse(&doc_xml).expect("sanitized externalLink XML must be valid XML 1.0");
        let parsed = parse_link_part(&doc_xml);
        assert_eq!(parsed.sheets, vec!["表名&\"'"]);
        assert_eq!(
            parsed.cache.get(&(0, 0, 0)),
            Some(&Value::Text(nasty.into()))
        );
    }
}

#[cfg(test)]
mod external_name_edges {
    use super::{ExternalBook, build_book_filters, refresh, refresh_auto_safe, sync_open_link};
    use crate::{
        Cell, Sheet, Value, Workbook,
        formula::{ErrKind, recalc_all_force},
        xlsx,
    };

    fn input(v: f64) -> Cell {
        Cell {
            value: Value::Number(v),
            formula: None,
        }
    }

    fn expr(s: &str) -> Cell {
        Cell {
            value: Value::Empty,
            formula: Some(s.into()),
        }
    }

    #[test]
    fn refreshed_name_respects_sheet_scope_global_fallback_and_explicit_empty_source() {
        for mode in ["south", "south_first", "fallback", "delete"] {
            check_external_name(mode);
        }
    }

    #[test]
    fn deleting_the_last_external_name_is_an_observation_even_if_the_direct_cell_is_unchanged() {
        for mode in ["last", "direct_changed"] {
            check_external_name(mode);
        }
    }

    fn check_external_name(mode: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prices.xlsx");
        let other = dir.path().join("report.xlsx");
        let last = matches!(mode, "last" | "direct_changed");
        let mut source = Workbook::new_blank();
        source.sheet_mut(0).name = "North".into();
        source.sheets.push(Sheet::new("South"));
        for sheet in &mut source.sheets {
            sheet.set(0, 0, input(10.));
        }
        if last {
            source.names.push(("Rate".into(), None, "70".into()));
        } else {
            source.names.push(("Rate".into(), Some(0), "40".into()));
            source.names.push(("Rate".into(), Some(1), "70".into()));
            if mode == "south_first" {
                source.names.reverse();
            }
            if mode == "fallback" {
                source.names.push(("Rate".into(), None, "10".into()));
            }
        }
        source.names_dirty = true;
        xlsx::save_atomic(&path, &source).unwrap();
        let mut target = Workbook::new_blank();
        target.path = Some(other.clone());
        let mut link = ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "prices.xlsx".into(),
            sheets: vec!["North".into(), "South".into()],
            defined_names: source.names.clone(),
            refreshed: true,
            ..Default::default()
        };
        link.cache.insert((1, 0, 0), Value::Number(10.));
        target.links.push(link);
        target.sheet_mut(0).set(
            0,
            0,
            expr(if last {
                "=[1]!Rate*10"
            } else {
                "=[1]South!Rate*10"
            }),
        );
        target.sheet_mut(0).set(0, 1, expr("=[1]South!A1"));
        recalc_all_force(&mut target);
        assert_eq!(target.sheet(0).value(0, 0), Value::Number(700.));
        assert_eq!(target.sheet(0).value(0, 1), Value::Number(10.));
        if last {
            source.names.clear();
            if mode == "direct_changed" {
                source.sheet_mut(1).set(0, 0, input(27.));
            }
        } else if matches!(mode, "fallback" | "delete") {
            source.names.retain(|(_, scope, _)| *scope != Some(1));
        } else {
            source
                .names
                .iter_mut()
                .find(|(_, scope, _)| *scope == Some(1))
                .unwrap()
                .2 = "95".into();
        }
        source.names_dirty = true;
        xlsx::save_atomic(&path, &source).unwrap();
        assert_eq!(xlsx::load(&path).unwrap().names, source.names);
        let expected = match mode {
            "south" | "south_first" => Value::Number(950.),
            "fallback" => Value::Number(100.),
            _ => Value::Error(ErrKind::Name),
        };
        for auto in [true, false] {
            let mut w = target.clone();
            if auto {
                let (r, diff, skipped) = refresh_auto_safe(&mut w);
                assert_eq!((r.ok, skipped), (1, 0));
                assert_eq!(diff.len(), 1, "未识别来源定义变化 {mode}");
                assert!(refresh_auto_safe(&mut w).1.is_empty(), "重复刷新应无变化");
            } else {
                assert_eq!(refresh(&mut w).ok, 1);
            }
            recalc_all_force(&mut w);
            let check = |x: &Workbook| {
                assert_eq!(x.sheet(0).value(0, 0), expected, "{mode} auto={auto}");
                assert_eq!(
                    x.sheet(0).value(0, 1),
                    Value::Number(if mode == "direct_changed" { 27. } else { 10. })
                );
                if last {
                    assert!(x.links[0].defined_names.is_empty());
                }
            };
            check(&w);
            xlsx::save_atomic(&other, &w).unwrap();
            let mut read = xlsx::load(&other).unwrap();
            check(&read);
            recalc_all_force(&mut read);
            check(&read);
        }
    }

    #[test]
    fn dropping_last_live_name_survives_snapshot_cutoff_without_breaking_imported_fallback() {
        for n in [1, 256, 257] {
            let mut src = Workbook::new_blank();
            for i in 1..n {
                src.sheets.push(Sheet::new(&format!("Page{i}")));
            }
            let mut w = Workbook::new_blank();
            w.links.push(ExternalBook {
                index: 1,
                target: "prices.xlsx".into(),
                defined_names: vec![("Rate".into(), None, "0.2".into())],
                ..Default::default()
            });
            w.sheet_mut(0).set(0, 0, expr("=[1]!Rate*100"));
            let mut prev = None;
            let sync = |w: &mut Workbook, s: &Workbook, prior: &mut Option<super::OpenLinkSync>| {
                let filter = build_book_filters(w);
                let changed = sync_open_link(&mut w.links[0], s, &filter[0], prior);
                recalc_all_force(w);
                changed
            };
            let _ = sync(&mut w, &src, &mut prev);
            assert_eq!(
                w.sheet(0).value(0, 0),
                Value::Number(20.),
                "未知来源保留旧定义"
            );
            src.names.push(("Rate".into(), None, "0.3".into()));
            assert!(sync(&mut w, &src, &mut prev));
            assert_eq!(w.sheet(0).value(0, 0), Value::Number(30.));
            src.names.clear();
            assert!(sync(&mut w, &src, &mut prev), "{n}");
            assert_eq!(w.sheet(0).value(0, 0), Value::Error(ErrKind::Name));
            assert!(w.links[0].defined_names.is_empty());
            assert!(!sync(&mut w, &src, &mut prev), "{n}");
            assert_eq!(w.sheet(0).value(0, 0), Value::Error(ErrKind::Name));
        }
    }

    #[test]
    fn observed_definition_scope_ignores_unread_sheets_and_distinguishes_absence() {
        let names = |north: &str, south: &str| {
            vec![
                ("Rate".to_owned(), Some(0usize), north.to_owned()),
                ("Rate".to_owned(), Some(1usize), south.to_owned()),
            ]
        };
        let source = ExternalBook {
            sheets: vec!["North".into(), "South".into()],
            defined_names: names("4", "7"),
            refreshed: true,
            ..Default::default()
        };
        let filter = super::BookFilter {
            names: vec![(Some("south".into()), "rate".into())],
            any_ref: true,
            ..Default::default()
        };
        let values = std::collections::BTreeMap::new();
        let changed = |next: Option<&[(String, Option<usize>, String)]>| {
            super::snapshot_differs_on_filter(&source, &filter, &source.sheets, &values, next)
        };
        assert!(!changed(None), "a legacy reader supplied no name table");
        assert!(
            changed(Some(&[])),
            "a successful read explicitly cleared every name"
        );
        assert!(
            !changed(Some(&names("40", "7"))),
            "North is outside the read set"
        );
        assert!(
            changed(Some(&names("4", "70"))),
            "South is the actual reader"
        );
        let mut reordered = names("4", "7");
        reordered.reverse();
        assert!(!changed(Some(&reordered)));
    }
}

#[cfg(test)]
mod filter_rules {
    use super::*;
    use crate::cf::{CfBlock,CfRule,CfKind,CfOp};
    use crate::dv::{DataValidation,DvKind,DvOp,DvStyle};
    #[test]
    fn refresh_filter_keeps_validation_and_cell_is_bounds_without_leading_equals() {
        for eq in ["","="] {
            let mut w=Workbook::new_blank();
            w.links.push(ExternalBook {
                target:"Prices.xlsx".into(),index:1,sheets:vec!["Prices".into()],..Default::default()
            });
            let sh=&mut w.sheets[0];
            sh.set(0,0,crate::Cell { formula:Some("=[1]Prices!$A$1".into()),value:Value::Empty });
            sh.dv.push(DataValidation {
        ranges: vec![(1, 1, 3, 1)],
        kind: DvKind::List,
        op: DvOp::Between,
        f1: format!("{eq}[1]Prices!$B$1:$B$2"),
        f2: String::new(),
        allow_blank: true,
        show_dropdown: true,
        multi_select: false,
        pill_style: false,
        option_colors: Vec::new(),
        cascade_clear: false,
        error_style: DvStyle::Stop,
        show_error: true,
        show_prompt: false,
        error_title: String::new(),
        error_msg: String::new(),
        prompt_title: String::new(),
        prompt_msg: String::new(),
    });
            sh.cf.blocks.push(CfBlock { ranges:vec![(1,2,1,2)],pivot:false,rules:vec![CfRule {
                priority:1,stop:false,kind:CfKind::CellIs { op:CfOp::Between,a:format!("{eq}[1]Prices!$C$1"),b:format!("{eq}[1]Prices!$D$2"),dxf:0 },
            }]});
            let fs=build_book_filters(&w);
            let resolved=fs[0].resolve(&w.links[0].sheets,&[]);
            for (r,c) in [(0,0),(0,1),(1,1),(0,2),(1,3)] {
                assert!(resolved.includes_cell(0,r,c),"missing {r},{c} for {eq:?}");
            }
            assert!(!resolved.includes_cell(0,40,500));
            w.sheets[0].dv[0].f1 = r#""[1]Prices!$E$1,ok""#.into();
            let fs=build_book_filters(&w);
            let resolved=fs[0].resolve(&w.links[0].sheets,&[]);
            assert!(!resolved.includes_cell(0,0,1));
            assert!(!resolved.includes_cell(0,0,4));
        }
    }
}

#[cfg(test)]
mod m5p2d_exact_links;
