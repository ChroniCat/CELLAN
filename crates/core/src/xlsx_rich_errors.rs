//! Modern SpreadsheetML errors store a legacy fallback plus a value-metadata index.
//! Append to existing tables: their indexes also belong to images and linked data.
#[path = "xlsx_native_projection.rs"]
mod native;
pub(crate) use native::{NativeImage, NativeProjection, transient as transient_native_handle};
use crate::formula::ErrKind;
use crate::xml_scope::UnqualifiedAttrs;
use anyhow::{Context, Result, ensure};
use roxmltree::{Document, Node};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek};
use std::path::Path;

const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const RICH: &str = "http://schemas.microsoft.com/office/spreadsheetml/2017/richdata";
const PKG: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const META_REL: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata";
const VALUE_REL: &str = "http://schemas.microsoft.com/office/2017/06/relationships/rdRichValue";
const STRUCT_REL: &str =
    "http://schemas.microsoft.com/office/2017/06/relationships/rdRichValueStructure";
const TYPES_REL: &str =
    "http://schemas.microsoft.com/office/2017/06/relationships/rdRichValueTypes";
const EXT: &str = "{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}";
const RELS: &str = super::dynamic::RELS;
const TYPES: &str = super::dynamic::TYPES;
const PARTS: [(&str, &str, &str); 4] = [
    (
        META_REL,
        "xl/metadata.xml",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml",
    ),
    (
        VALUE_REL,
        "xl/richData/rdrichvalue.xml",
        "application/vnd.ms-excel.rdrichvalue+xml",
    ),
    (
        STRUCT_REL,
        "xl/richData/rdrichvaluestructure.xml",
        "application/vnd.ms-excel.rdrichvaluestructure+xml",
    ),
    (
        TYPES_REL,
        "xl/richData/rdRichValueTypes.xml",
        "application/vnd.ms-excel.rdrichvaluetypes+xml",
    ),
];

fn part_paths(rels: &str) -> Result<[Option<String>; 4]> {
    let doc = Document::parse(rels)?;
    let items: Vec<_> = doc.root_element().children()
        .filter(|n| n.has_tag_name((PKG, "Relationship")))
        .map(crate::package_rels::Rel::read)
        .collect();
    Ok(resolved_parts(&items))
}

fn resolved_parts(rels: &[crate::package_rels::Rel]) -> [Option<String>; 4] {
    PARTS.map(|(kind, _, _)| {
        rels.iter().find(|rel| !rel.external && rel.kind == kind)?.part(RELS)
    })
}

fn part<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Result<String> {
    let mut entry = zip.by_name(name)?;
    let bytes =
        crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES)
            .with_context(|| format!("读取富值部件 {name}"))?;
    super::sheets::decode_xml_part(bytes, name)
}

fn integer(n: Node<'_, '_>, attr: &str) -> Option<usize> {
    n.unqualified_attr(attr)?.parse().ok()
}
fn children<'a>(
    node: Node<'a, 'a>,
    ns: &'a str,
    tag: &'a str,
) -> impl Iterator<Item = Node<'a, 'a>> + Clone {
    node.children().filter(move |n| n.has_tag_name((ns, tag)))
}

#[derive(Default)]
struct Indices {
    known: HashMap<u32, ErrKind>,
    projected: HashMap<u32, u32>,
    generic: HashMap<ErrKind, u32>,
}

fn decode(meta: &str, values: &str, structures: &str) -> Result<Indices> {
    let (m, v, s) = (
        Document::parse(meta)?,
        Document::parse(values)?,
        Document::parse(structures)?,
    );
    let root = m.root_element();
    let mut out = Indices::default();
    let Some(types) = children(root, MAIN, "metadataTypes").next() else {
        return Ok(out);
    };
    let Some(t) = children(types, MAIN, "metadataType").position(|n| {
        n.unqualified_attr("name") == Some("XLRICHVALUE") && n.unqualified_attr("cellMeta") != Some("1")
    }) else {
        return Ok(out);
    };
    let Some(future) =
        children(root, MAIN, "futureMetadata").find(|n| n.unqualified_attr("name") == Some("XLRICHVALUE"))
    else {
        return Ok(out);
    };
    let Some(blocks) = children(root, MAIN, "valueMetadata").next() else {
        return Ok(out);
    };
    let futures: Vec<_> = children(future, MAIN, "bk").collect();
    let vals: Vec<_> = children(v.root_element(), RICH, "rv").collect();
    let structs: Vec<_> = children(s.root_element(), RICH, "s").collect();
    for (offset, block) in children(blocks, MAIN, "bk").enumerate() {
        let mut records = children(block, MAIN, "rc").filter(|n| integer(*n, "t") == Some(t + 1));
        let Some(record) = records.next() else {
            continue;
        };
        if records.next().is_some() {
            continue;
        }
        let Some(f) = integer(record, "v").and_then(|i| futures.get(i)) else {
            continue;
        };
        let Some(pointer) = f.descendants().find(|n| {
            n.has_tag_name((RICH, "rvb"))
                && n.parent_element().is_some_and(|p| {
                    p.has_tag_name((MAIN, "ext"))
                        && p.unqualified_attr("uri")
                            .is_some_and(|v| v.eq_ignore_ascii_case(EXT))
                })
        }) else {
            continue;
        };
        let Some(rv) = integer(pointer, "i").and_then(|i| vals.get(i)) else {
            continue;
        };
        let Some(structure) = integer(*rv, "s").and_then(|i| structs.get(i)) else {
            continue;
        };
        if structure.unqualified_attr("t") != Some("_error") {
            continue;
        }
        let keys = children(*structure, RICH, "k");
        let values = children(*rv, RICH, "v");
        if keys.clone().count() != values.clone().count() {
            continue;
        }
        let mut fields = HashMap::new();
        let mut unique = true;
        for (k, v) in keys.zip(values) {
            unique &= fields
                .insert(
                    k.unqualified_attr("n").unwrap_or(""),
                    (k.unqualified_attr("t").unwrap_or("d"), v.text().unwrap_or("")),
                )
                .is_none();
        }
        if !unique {
            continue;
        }
        let kind = match fields.get("errorType") {
            Some(&("i", "13")) => ErrKind::Calc,
            Some(&("i", "8"))
                if ["colOffset", "rwOffset"].iter().all(|k| {
                    fields
                        .get(k)
                        .is_some_and(|(t, v)| *t == "i" && v.parse::<u32>().is_ok())
                }) =>
            {
                ErrKind::Spill
            }
            Some(&("i", "12")) if fields.get("field").is_some_and(|(t, _)| *t == "s") => {
                ErrKind::Field
            }
            _ => continue,
        };
        let index = u32::try_from(offset + 1)?;
        out.known.insert(index, kind);
        // An unrelated additional metadata record, subtype, field name or spill extent
        // belongs to its original cell. Do not reuse it for a newly computed error.
        if children(block, MAIN, "rc").count() == 1
            && match kind {
                ErrKind::Calc => fields.len() == 1,
                ErrKind::Spill => {
                    fields.len() == 3 && fields["colOffset"].1 == "0" && fields["rwOffset"].1 == "0"
                }
                ErrKind::Field => fields.len() == 2 && fields["field"].1.is_empty(),
                _ => false,
            }
        {
            out.generic.entry(kind).or_insert(index);
        }
    }
    Ok(out)
}

pub(super) fn read_indices<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    rels: &[crate::package_rels::Rel],
) -> Result<HashMap<u32, ErrKind>> {
    let [Some(meta), Some(rv), Some(s), _] = resolved_parts(rels) else {
        return Ok(HashMap::new());
    };
    Ok(decode(&part(zip, &meta)?, &part(zip, &rv)?, &part(zip, &s)?)?.known)
}

type Edit = (std::ops::Range<usize>, String);

fn apply_to_new(xml: &str, edits: Vec<Edit>) -> String {
    if edits.is_empty() {
        return xml.to_owned();
    }
    let mut indexed: Vec<(usize, Edit)> = edits.into_iter().enumerate().collect();
    indexed.sort_by_key(|(idx, (r, _))| (r.start, r.end, std::cmp::Reverse(*idx)));
    let mut final_len = xml.len();
    for (_, (range, text)) in &indexed {
        final_len = final_len
            .saturating_sub(range.len())
            .saturating_add(text.len());
    }
    let mut out = String::with_capacity(final_len);
    let mut cursor = 0usize;
    for (_, (range, text)) in indexed {
        debug_assert!(range.start >= cursor && range.end <= xml.len());
        if range.start > cursor {
            out.push_str(&xml[cursor..range.start]);
        }
        out.push_str(&text);
        cursor = range.end;
    }
    if cursor < xml.len() {
        out.push_str(&xml[cursor..]);
    }
    #[cfg(test)]
    crate::capacity::expansion_cost::add("rich_errors.apply_bytes", out.len());
    out
}

fn apply(xml: &mut String, edits: Vec<Edit>) {
    if edits.is_empty() {
        return;
    }
    *xml = apply_to_new(xml, edits);
}

/// Insert an element without serializing its siblings (extension namespaces and
/// unknown records are kept verbatim). Self-closing table elements are legal.
fn insert(
    xml: &str,
    node: Node<'_, '_>,
    before: Option<usize>,
    fragment: String,
    count: Option<usize>,
) -> Vec<Edit> {
    let range = node.range();
    let raw = &xml[range.clone()];
    let name = &raw[1..raw.find([' ', '\t', '\r', '\n', '/', '>']).unwrap()];
    let mut edits = Vec::new();
    if raw.ends_with("/>") {
        edits.push((range.end - 2..range.end, format!(">{fragment}</{name}>")));
    } else {
        let at = before.unwrap_or_else(|| range.start + raw.rfind("</").unwrap());
        edits.push((at..at, fragment));
    }
    if let Some(count) = count {
        if let Some(a) = node.unqualified_attr_node("count") {
            edits.push((a.range_value(), count.to_string()));
        } else {
            let at = range.start + 1 + name.len();
            edits.push((at..at, format!(" count=\"{count}\"")));
        }
    }
    edits
}

/// Append to a counted table, creating a Metadata child in schema order if needed.
fn append_record(
    xml: &mut String,
    ns: &str,
    container: &str,
    group: Option<&str>,
    entry: &str,
    fragment: String,
) -> Result<usize> {
    append_records(xml, ns, container, group, entry, fragment, 1)
}

fn append_records(
    xml: &mut String,
    ns: &str,
    container: &str,
    group: Option<&str>,
    entry: &str,
    fragment: String,
    added: usize,
) -> Result<usize> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let node = if root.has_tag_name((ns, container)) {
        Some(root)
    } else {
        root.children().find(|n| {
            n.has_tag_name((ns, container)) && group.is_none_or(|g| n.unqualified_attr("name") == Some(g))
        })
    };
    let (index, edits) = if let Some(node) = node {
        let len = node
            .children()
            .filter(|n| n.has_tag_name((ns, entry)))
            .count();
        let before = node
            .children()
            .find(|n| n.has_tag_name((ns, "extLst")))
            .map(|n| n.range().start);
        (len, insert(xml, node, before, fragment, Some(len + added)))
    } else {
        ensure!(
            root.has_tag_name((MAIN, "metadata")),
            "缺少富值容器 {container}"
        );
        let order = [
            "metadataTypes",
            "metadataStrings",
            "mdxMetadata",
            "futureMetadata",
            "cellMetadata",
            "valueMetadata",
            "extLst",
        ];
        let rank = |n: &str| order.iter().position(|&t| t == n).unwrap_or(order.len());
        let before = root
            .children()
            .filter(|n| n.is_element())
            .find(|n| rank(n.tag_name().name()) > rank(container))
            .map(|n| n.range().start);
        let name = group.map(|g| format!(" name=\"{g}\"")).unwrap_or_default();
        let fragment =
            format!("<{container} xmlns=\"{ns}\"{name} count=\"{added}\">{fragment}</{container}>");
        (0, insert(xml, root, before, fragment, None))
    };
    apply(xml, edits);
    Ok(index)
}

struct Tables {
    meta: String,
    values: String,
    structures: String,
    indices: Indices,
}
impl Tables {
    fn rich_type(&mut self) -> Result<usize> {
        let document = Document::parse(&self.meta)?;
        let existing_type = document
            .root_element()
            .children()
            .find(|n| n.has_tag_name((MAIN, "metadataTypes")))
            .and_then(|n| {
                n.children()
                    .filter(|c| c.has_tag_name((MAIN, "metadataType")))
                    .position(|n| n.unqualified_attr("name") == Some("XLRICHVALUE"))
            });
        let t = match existing_type {
            Some(i) => i + 1,
            None => {
                append_record(
                    &mut self.meta,
                    MAIN,
                    "metadataTypes",
                    None,
                    "metadataType",
                    format!(
                        r#"<metadataType xmlns="{MAIN}" name="XLRICHVALUE" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1"/>"#
                    ),
                )? + 1
            }
        };
        Ok(t)
    }

    fn vm(&mut self, kind: ErrKind) -> Result<u32> {
        if let Some(&vm) = self.indices.generic.get(&kind) {
            return Ok(vm);
        }
        let (code, fields): (&str, &[(&str, &str, &str)]) = match kind {
            ErrKind::Calc => ("13", &[]),
            ErrKind::Spill => ("8", &[("colOffset", "i", "0"), ("rwOffset", "i", "0")]),
            ErrKind::Field => ("12", &[("field", "s", "")]),
            _ => anyhow::bail!("普通错误不需要富值记录"),
        };
        let t = self.rich_type()?;
        let keys: Vec<_> = std::iter::once(("errorType", "i"))
            .chain(fields.iter().map(|(k, t, _)| (*k, *t)))
            .collect();
        let structures = Document::parse(&self.structures)?;
        let existing = children(structures.root_element(), RICH, "s").position(|n| {
            n.unqualified_attr("t") == Some("_error")
                && children(n, RICH, "k")
                    .map(|k| {
                        (
                            k.unqualified_attr("n").unwrap_or(""),
                            k.unqualified_attr("t").unwrap_or("d"),
                        )
                    })
                    .eq(keys.iter().copied())
        });
        let s = match existing {
            Some(i) => i,
            None => {
                let entries = keys
                    .iter()
                    .map(|(k, t)| format!(r#"<k n="{k}" t="{t}"/>"#))
                    .collect::<String>();
                append_record(
                    &mut self.structures,
                    RICH,
                    "rvStructures",
                    None,
                    "s",
                    format!(r#"<s xmlns="{RICH}" t="_error">{entries}</s>"#),
                )?
            }
        };
        let fields = fields
            .iter()
            .map(|(_, _, value)| format!("<v>{value}</v>"))
            .collect::<String>();
        let i = append_record(
            &mut self.values,
            RICH,
            "rvData",
            None,
            "rv",
            format!(r#"<rv xmlns="{RICH}" s="{s}"><v>{code}</v>{fields}</rv>"#),
        )?;
        let f = append_record(
            &mut self.meta,
            MAIN,
            "futureMetadata",
            Some("XLRICHVALUE"),
            "bk",
            format!(
                r#"<bk xmlns="{MAIN}"><extLst><ext uri="{EXT}"><rvb xmlns="{RICH}" i="{i}"/></ext></extLst></bk>"#
            ),
        )?;
        let vm = u32::try_from(
            append_record(
                &mut self.meta,
                MAIN,
                "valueMetadata",
                None,
                "bk",
                format!(r#"<bk xmlns="{MAIN}"><rc t="{t}" v="{f}"/></bk>"#),
            )? + 1,
        )?;
        self.indices.generic.insert(kind, vm);
        self.indices.known.insert(vm, kind);
        Ok(vm)
    }
}

fn register(
    rels: &mut String,
    types: &mut String,
    existing: &[Option<String>; 4],
    paths: &[String; 4],
) -> Result<()> {
    for (i, (rel, _, ct)) in PARTS.iter().enumerate() {
        let path = &paths[i];
        let quoted = quick_xml::escape::escape(path);
        if existing[i].is_none() {
            let doc = Document::parse(rels)?;
            let root = doc.root_element();
            let id = (1..)
                .map(|i| format!("rId{i}"))
                .find(|id| !root.children().any(|r| r.unqualified_attr("Id") == Some(id)))
                .unwrap();
            let edits = insert(
                rels,
                root,
                None,
                format!(
                    r#"<Relationship xmlns="{PKG}" Id="{id}" Type="{rel}" Target="/{quoted}"/>"#
                ),
                None,
            );
            apply(rels, edits);
        }
        let doc = Document::parse(types)?;
        let root = doc.root_element();
        if let Some(old) = children(root, CONTENT, "Override").find(|n| {
            n.unqualified_attr("PartName")
                .is_some_and(|n| n.strip_prefix('/') == Some(path))
        }) {
            ensure!(
                old.unqualified_attr("ContentType") == Some(*ct),
                "富值内容类型冲突 {path}"
            );
        } else {
            let edits = insert(
                types,
                root,
                None,
                format!(r#"<Override xmlns="{CONTENT}" PartName="/{quoted}" ContentType="{ct}"/>"#),
                None,
            );
            apply(types, edits);
        }
    }
    Ok(())
}

fn modern(kind: ErrKind) -> bool {
    matches!(kind, ErrKind::Calc | ErrKind::Spill | ErrKind::Field)
}

fn worksheet_cells<'a>(doc: &'a Document<'a>) -> impl Iterator<Item = Node<'a, 'a>> {
    children(doc.root_element(), MAIN, "sheetData")
        .flat_map(|data| children(data, MAIN, "row"))
        .flat_map(|row| children(row, MAIN, "c"))
}

fn rich_cells(xml: &str) -> Result<HashMap<crate::CellRef, u32>> {
    if !xml.contains("vm") {
        return Ok(HashMap::new());
    }
    let doc = Document::parse(xml)?;
    Ok(worksheet_cells(&doc)
        .filter_map(|n| {
            let vm = n.unqualified_attr("vm")?.parse().ok()?;
            let (r, c) = crate::sparse::parse_ref(n.unqualified_attr("r")?)?;
            Some((crate::CellRef::new(r, c), vm))
        })
        .collect())
}

fn patch_cells(
    xml: &str,
    sheet: &crate::Sheet,
    tables: &mut Tables,
    preserve_non_error_vm: bool,
) -> Result<Option<String>> {
    let doc = Document::parse(xml)?;
    let mut edits = Vec::new();
    let mut remaining = if sheet.native_images.is_empty() { 0 } else {
        sheet.rich_vm.values().filter(|id| sheet.native_images.contains_key(*id)).count()
    };
    for cell in worksheet_cells(&doc) {
        let Some((r, c)) = cell.unqualified_attr("r").and_then(crate::sparse::parse_ref) else {
            continue;
        };
        let key = crate::CellRef::new(r, c);
        if sheet.spilled.contains(&key)
            && cell.unqualified_attr("t").is_none()
            && children(cell, MAIN, "v").next().is_none()
        {
            if let Some(a) = cell.unqualified_attr_node("vm") {
                edits.push((a.range(), String::new()));
            }
            continue;
        }
        let current = sheet.get_view(r, c);
        let desired = current.and_then(|v| match v.value().as_ref() {
            crate::Value::Error(k) if modern(*k) => Some(*k),
            _ => None,
        });
        let attr = cell.unqualified_attr_node("vm");
        let present = attr.and_then(|a| a.value().parse::<u32>().ok());
        // Equal error text cannot establish ownership of a picture.
        let tracked = sheet.rich_vm.get(&key).copied();
        let vm = match desired {
            Some(kind) => {
                let preserved = tracked.filter(|i| tables.indices.known.get(i) == Some(&kind));
                Some(match preserved {
                    Some(i) => i,
                    None => tables.vm(kind)?,
                })
            }
            None if tracked.is_some_and(native::transient) => {
                ensure!(
                    cell.unqualified_attr("t") == Some("e")
                        && children(cell, MAIN, "v").next().and_then(|n| n.text())
                            == Some("#VALUE!"),
                    "目标工作表没有相符的图片占位单元格"
                );
                ensure!(
                    sheet.native_images.contains_key(&tracked.unwrap()),
                    "格内图片原件与引用不匹配"
                );
                remaining = remaining.checked_sub(1).context("图片格重复")?;
                let id = tracked.unwrap();
                Some(
                    *tables
                        .indices
                        .projected
                        .get(&id)
                        .context("格内图片未写入目标包")?,
                )
            }
            None => preserve_non_error_vm
                .then(|| tracked.filter(|i| !tables.indices.known.contains_key(i)))
                .flatten(),
        };
        if vm != present {
            if let Some(a) = attr {
                edits.push(match vm {
                    Some(i) => (a.range_value(), i.to_string()),
                    None => (a.range(), String::new()),
                });
            } else if let Some(i) = vm {
                let at = cell.unqualified_attr_node("r").unwrap().range().end;
                edits.push((at..at, format!(" vm=\"{i}\"")));
            }
        }
        if desired.is_some() {
            // Legacy readers may only consume a member of ST_Error. Modern Excel
            // takes the logical error from vm (including when no formula is present).
            let t = cell.unqualified_attr_node("t").context("现代错误单元格缺少类型")?;
            if t.value() != "e" {
                edits.push((t.range_value(), "e".into()));
            }
            let v = children(cell, MAIN, "v")
                .next()
                .context("现代错误单元格缺少缓存")?;
            if v.text() != Some("#VALUE!") {
                let range = v.first_child().context("现代错误缓存为空")?.range();
                edits.push((range, "#VALUE!".into()));
            }
        }
    }
    ensure!(remaining == 0, "有格内图片未落到目标单元格");
    if edits.is_empty() {
        return Ok(None);
    }
    Ok(Some(apply_to_new(xml, edits)))
}

fn optional_part<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Result<Option<String>> {
    if zip.index_for_name(name).is_some() {
        Ok(Some(part(zip, name)?))
    } else {
        Ok(None)
    }
}

fn signature<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Option<(u64, u32)> {
    let entry = zip.by_name(name).ok()?;
    Some((entry.size(), entry.crc32()))
}

pub(super) fn sheet_has_modern_errors(s: &crate::Sheet) -> bool {
    // Numeric slabs cannot contain errors. In a large numeric workbook
    // the ordinary save path only inspects one tag per allocated slab.
    s.cells.iter_pages().any(|(_, page)| {
        page.cols.iter_entries().any(|(_, slab)| {
            !matches!(slab.as_ref(), crate::store::ColSlab::Numbers(_))
                && (0..slab.len()).any(|i| {
                    slab.get_view(i as u32)
                        .is_some_and(|v| matches!(v.value().as_ref(), crate::Value::Error(k) if modern(*k)))
                })
        })
    })
}

pub(super) fn workbook_has_modern_errors(wb: &crate::Workbook) -> bool {
    wb.sheets.iter().any(sheet_has_modern_errors)
}

pub(super) fn sync(
    path: &Path,
    wb: &crate::Workbook,
    source: Option<&Path>,
) -> Result<Vec<String>> {
    let has_modern: Vec<bool> = wb.sheets.iter().map(sheet_has_modern_errors).collect();
    let mut base = source
        .filter(|p| *p != path)
        .and_then(|p| std::fs::File::open(p).ok())
        .and_then(|f| zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, f)).ok());
    let mut src_parts = [None, None, None, None];
    if let Some(b) = base.as_mut()
        && b.index_for_name(RELS).is_some()
    {
        src_parts = part_paths(&part(b, RELS)?)?;
    }
    let has_base_rich = src_parts[1].is_some();
    let has_sheet_rich_vm = wb.sheets.iter().any(|s| !s.rich_vm.is_empty());
    if !has_base_rich && !has_modern.iter().any(|v| *v) && !has_sheet_rich_vm {
        return Ok(Vec::new());
    }
    let mut zip = zip::ZipArchive::new(std::io::BufReader::with_capacity(
        64 * 1024,
        std::fs::File::open(path)?,
    ))?;
    let original_rels = part(&mut zip, RELS)?;
    let mut rels = original_rels.clone();
    let existing = part_paths(&rels)?;
    let images = native::pending(wb)?;
    let has_rich_package = has_base_rich || existing[1].is_some();
    if !has_rich_package && images.is_empty() && !has_modern.iter().any(|v| *v) {
        return Ok(Vec::new());
    }
    let preserve_non_error_vm = has_rich_package || existing[0].is_some();
    let paths: [String; 4] = std::array::from_fn(|i| {
        existing[i]
            .clone()
            .or_else(|| src_parts[i].clone())
            .unwrap_or_else(|| PARTS[i].1.into())
    });
    let mut files = Vec::new();
    for (i, name) in paths.iter().enumerate() {
        let output = optional_part(&mut zip, name)?;
        let mut value = output.clone();
        if has_base_rich
            && (value.is_none() || (i == 0 && !value.as_deref().unwrap().contains("XLRICHVALUE")))
            && let (Some(src), Some(part_name)) = (&mut base, &src_parts[i])
        {
            value = Some(part(src, part_name)?);
        }
        let default=match i {
            0=>format!(r#"<metadata xmlns="{MAIN}"/>"#),
            1=>format!(r#"<rvData xmlns="{RICH}" count="0"/>"#),
            2=>format!(r#"<rvStructures xmlns="{RICH}" count="0"/>"#),
            _=>r#"<rvTypesInfo xmlns="http://schemas.microsoft.com/office/spreadsheetml/2017/richdata2"/>"#.to_owned()
        };
        files.push((output, value.unwrap_or(default)));
    }
    let mut tables = Tables {
        indices: decode(&files[0].1, &files[1].1, &files[2].1)?,
        meta: std::mem::take(&mut files[0].1),
        values: std::mem::take(&mut files[1].1),
        structures: std::mem::take(&mut files[2].1),
    };
    let targets =
        crate::patch::sheet_targets_xml(Some(&part(&mut zip, "xl/workbook.xml")?), Some(&rels));
    let output_has_base_rich = has_base_rich
        && files[0]
            .0
            .as_deref()
            .is_some_and(|s| s.contains("XLRICHVALUE"))
        && files[1].0.is_some();
    let mut changes = BTreeMap::new();
    let original_types = part(&mut zip, TYPES)?;
    let mut types = original_types.clone();
    if !images.is_empty() {
        native::validate_incoming(wb, &tables.meta)?;
    }
    let assigned = native::assign(
        &mut zip,
        &images,
        &mut tables,
        &mut rels,
        &mut types,
        &mut changes,
    )?;
    tables.indices.projected = assigned;
    for (sheet, has_modern) in wb.sheets.iter().zip(has_modern) {
        if !has_modern && !preserve_non_error_vm && sheet.native_images.is_empty() {
            continue;
        }
        let name = targets.get(&sheet.name).context("无法定位富值工作表")?;
        let rich_vm_unchanged = sheet
            .source_cells
            .as_ref()
            .map_or(sheet.rich_vm.is_empty(), |s| s.rich_vm == sheet.rich_vm);
        let can_skip_unchanged = sheet.native_images.is_empty() && rich_vm_unchanged
            && (!has_modern || (output_has_base_rich && !sheet.cell_data_needs_save()));
        if can_skip_unchanged
            && let (Some(src), Some(p)) = (&mut base, &sheet.source_part)
            && let Some(before) = signature(src, p)
            && Some(before) == signature(&mut zip, name)
        {
            continue;
        }
        let previous = if has_base_rich
            && let (Some(src), Some(p)) = (&mut base, sheet.source_part.as_ref())
            && src.index_for_name(p).is_some()
        {
            rich_cells(&super::read_zip_text(src, p)?)?
        } else {
            HashMap::new()
        };
        if !has_modern && previous.is_empty() && sheet.rich_vm.is_empty() {
            continue;
        }
        let xml = super::read_zip_text(&mut zip, name)?;
        if let Some(patched) =
            patch_cells(&xml, sheet, &mut tables, preserve_non_error_vm)?
        {
            changes.insert(name.clone(), patched.into_bytes());
        }
    }
    register(&mut rels, &mut types, &existing, &paths)?;
    files[0].1 = tables.meta;
    files[1].1 = tables.values;
    files[2].1 = tables.structures;
    for (p, (old, new)) in paths.into_iter().zip(files) {
        if old.as_ref() != Some(&new) {
            changes.insert(p, new.into_bytes());
        }
    }
    if original_rels != rels {
        changes.insert(RELS.into(), rels.into_bytes());
    }
    if original_types != types {
        changes.insert(TYPES.into(), types.into_bytes());
    }
    drop(zip);
    let keys = changes.keys().cloned().collect();
    if !changes.is_empty() {
        crate::fixups::write_parts(path, &changes.into_iter().collect::<Vec<_>>())?;
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value, Workbook};

    fn set(book: &mut Workbook, col: u32, value: Value, f: Option<&str>) {
        book.sheet_mut(0).set(
            0,
            col,
            Cell {
                value,
                formula: f.map(Into::into),
            },
        );
    }

    #[test]
    fn incremental_cache_change_to_and_from_calc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delta.xlsx");
        let next = dir.path().join("changed.xlsx");
        let last = dir.path().join("again.xlsx");
        let mut book = Workbook::new_blank();
        set(&mut book, 0, Value::Number(1.0), Some("=A2"));
        super::super::save_atomic(&path, &book).unwrap();
        let mut book = super::super::load(&path).unwrap();
        book.sheet_mut(0)
            .set_formula_cache(0, 0, Value::Error(ErrKind::Calc));
        let saved = super::super::save_atomic_with_receipt(&next, &book).unwrap();
        assert!(saved.used_cell_delta);
        let mut book = super::super::load(&next).unwrap();
        assert_eq!(book.sheet(0).value(0, 0), Value::Error(ErrKind::Calc));
        book.sheet_mut(0)
            .set_formula_cache(0, 0, Value::Error(ErrKind::Value));
        let saved = super::super::save_atomic_with_receipt(&last, &book).unwrap();
        assert!(saved.used_cell_delta);
        let xml = String::from_utf8(
            crate::fixups::read_part_file(&last, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        assert!(rich_cells(&xml).unwrap().is_empty());
        assert_eq!(
            super::super::load(&last).unwrap().sheet(0).value(0, 0),
            Value::Error(ErrKind::Value)
        );
    }

    #[test]
    fn fresh_and_edited_modern_errors_have_legacy_fallback_and_typed_caches() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("fresh.xlsx");
        let b = dir.path().join("edited.xlsx");
        let mut book = Workbook::new_blank();
        set(
            &mut book,
            0,
            Value::Error(ErrKind::Calc),
            Some("=FILTER({1;2},{FALSE;FALSE})"),
        );
        set(&mut book, 1, Value::Error(ErrKind::Div0), Some("=1/0"));
        set(&mut book, 2, Value::Error(ErrKind::Field), None);
        set(&mut book, 3, Value::Error(ErrKind::Spill), None);
        set(&mut book, 4, Value::Text("#CALC!".into()), None);
        super::super::save_atomic(&a, &book).unwrap();
        let mut reopened = super::super::load(&a).unwrap();
        for col in 0..5 {
            assert_eq!(reopened.sheet(0).value(0, col), book.sheet(0).value(0, col));
        }
        let xml = crate::fixups::read_part_file(&a, "xl/worksheets/sheet1.xml").unwrap();
        let doc = Document::parse(std::str::from_utf8(&xml).unwrap()).unwrap();
        for addr in ["A1", "C1", "D1"] {
            let cell = doc
                .descendants()
                .find(|n| n.attribute("r") == Some(addr))
                .unwrap();
            assert!(cell.attribute("vm").is_some());
            assert_eq!(
                children(cell, MAIN, "v").next().unwrap().text(),
                Some("#VALUE!")
            );
        }
        assert!(
            doc.descendants()
                .find(|n| n.attribute("r") == Some("B1"))
                .unwrap()
                .attribute("vm")
                .is_none()
        );
        set(&mut reopened, 0, Value::Number(2.0), Some("=1+1"));
        set(
            &mut reopened,
            1,
            Value::Error(ErrKind::Calc),
            Some("=FILTER(1,FALSE)"),
        );
        super::super::save_atomic(&b, &reopened).unwrap();
        let reread = super::super::load(&b).unwrap();
        assert_eq!(reread.sheet(0).value(0, 0), Value::Number(2.0));
        assert_eq!(reread.sheet(0).value(0, 1), Value::Error(ErrKind::Calc));
        let xml = crate::fixups::read_part_file(&b, "xl/worksheets/sheet1.xml").unwrap();
        let doc = Document::parse(std::str::from_utf8(&xml).unwrap()).unwrap();
        assert!(
            doc.descendants()
                .find(|n| n.attribute("r") == Some("A1"))
                .unwrap()
                .attribute("vm")
                .is_none()
        );
    }

    #[test]
    fn native_filter_error_and_unknown_rich_types_survive_unrelated_edits() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("excel.xlsx");
        let copy = dir.path().join("edited.xlsx");
        std::fs::write(
            &source,
            include_bytes!("../tests/fixtures/excel2021_filter_empty.xlsx"),
        )
        .unwrap();
        let mut book = super::super::load(&source).unwrap();
        assert_eq!(book.sheet(0).value(0, 0), Value::Error(ErrKind::Calc));
        assert_eq!(book.sheet(0).value(0, 1), Value::Number(14.0));
        set(&mut book, 5, Value::Number(7.0), None);
        super::super::save_atomic(&copy, &book).unwrap();
        assert_eq!(
            crate::fixups::read_part_file(&source, PARTS[1].1),
            crate::fixups::read_part_file(&copy, PARTS[1].1)
        );
        assert_eq!(
            super::super::load(&copy).unwrap().sheet(0).value(0, 0),
            Value::Error(ErrKind::Calc)
        );
        let unknown = dir.path().join("unknown.xlsx");
        std::fs::copy(&source, &unknown).unwrap();
        let rich = String::from_utf8(crate::fixups::read_part_file(&unknown, PARTS[1].1).unwrap())
            .unwrap()
            .replace("<v>13</v>", "<v>81</v>");
        crate::fixups::write_parts(&unknown, &[(PARTS[1].1.into(), rich.as_bytes().to_vec())])
            .unwrap();
        let mut book = super::super::load(&unknown).unwrap();
        assert_eq!(book.sheet(0).value(0, 0), Value::Error(ErrKind::Value));
        set(&mut book, 5, Value::Error(ErrKind::Calc), None);
        let mixed = dir.path().join("mixed.xlsx");
        super::super::save_atomic(&mixed, &book).unwrap();
        let xml =
            String::from_utf8(crate::fixups::read_part_file(&mixed, PARTS[1].1).unwrap()).unwrap();
        assert!(xml.contains("<v>81</v>"));
        let sheet = String::from_utf8(
            crate::fixups::read_part_file(&mixed, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        assert_eq!(rich_cells(&sheet).unwrap()[&crate::CellRef::new(0, 0)], 1);
        let mixed = super::super::load(&mixed).unwrap();
        assert_eq!(mixed.sheet(0).value(0, 0), Value::Error(ErrKind::Value));
        assert_eq!(mixed.sheet(0).value(0, 5), Value::Error(ErrKind::Calc));
    }

    #[test]
    fn utf16_rich_data_and_whitespace_around_vm_preserve_native_subtype() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("utf16.xlsx");
        std::fs::write(
            &source,
            include_bytes!("../tests/fixtures/excel2021_filter_empty.xlsx"),
        )
        .unwrap();
        let worksheet = "xl/worksheets/sheet1.xml";
        let xml =
            String::from_utf8(crate::fixups::read_part_file(&source, worksheet).unwrap()).unwrap();
        let mut parts = vec![(
            worksheet.to_owned(),
            xml.replace("vm=\"1\"", "vm = \"1\"").into_bytes(),
        )];
        for key in [PARTS[0].1, PARTS[1].1, PARTS[2].1] {
            let xml =
                String::from_utf8(crate::fixups::read_part_file(&source, key).unwrap()).unwrap();
            let mut bytes = vec![0xff, 0xfe];
            bytes.extend(
                xml.replace("encoding=\"UTF-8\"", "encoding=\"UTF-16\"")
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            );
            parts.push((key.to_owned(), bytes));
        }
        crate::fixups::write_parts(&source, &parts).unwrap();
        let mut book = super::super::load(&source).unwrap();
        assert_eq!(book.sheet(0).value(0, 0), Value::Error(ErrKind::Calc));
        set(&mut book, 5, Value::Error(ErrKind::Calc), None);
        let output = dir.path().join("export.xlsx");
        super::super::save_atomic(&output, &book).unwrap();
        let xml =
            String::from_utf8(crate::fixups::read_part_file(&output, worksheet).unwrap()).unwrap();
        assert_eq!(rich_cells(&xml).unwrap()[&crate::CellRef::new(0, 0)], 1);
        assert_ne!(rich_cells(&xml).unwrap()[&crate::CellRef::new(0, 5)], 1);
        assert_eq!(
            super::super::load(&output).unwrap().sheet(0).value(0, 5),
            Value::Error(ErrKind::Calc)
        );
    }

    #[test]
    fn h3a_patch_cells_skips_blank_styled_omitted_spill_placeholder() {
        let mut sheet = crate::Sheet::new("S");
        sheet.set(
            0,
            0,
            Cell {
                value: Value::Error(ErrKind::Calc),
                formula: None,
            },
        );
        sheet.set(
            1,
            1,
            Cell {
                value: Value::Error(ErrKind::Calc),
                formula: None,
            },
        );
        sheet.spilled.insert(crate::CellRef::new(1, 1));
        let mut tables = Tables {
            indices: Indices::default(),
            meta: format!(r#"<metadata xmlns="{MAIN}"/>"#),
            values: format!(r#"<rvData xmlns="{RICH}" count="0"/>"#),
            structures: format!(r#"<rvStructures xmlns="{RICH}" count="0"/>"#),
        };
        let xml = format!(
            concat!(
                r#"<worksheet xmlns="{MAIN}"><sheetData>"#,
                r#"<row r="1"><c r="A1" t="e"><v>#CALC!</v></c></row>"#,
                r#"<row r="2"><c r="B2" s="2"/></row>"#,
                r#"</sheetData></worksheet>"#
            ),
            MAIN = MAIN
        );
        let patched = patch_cells(&xml, &sheet, &mut tables, true)
            .expect("omitted blank styled spill cell must not fail with missing type")
            .expect("A1 must be patched");
        assert!(
            patched.contains(r#"<c r="A1" vm="1" t="e"><v>#VALUE!</v></c>"#),
            "{patched}"
        );
        assert!(
            patched.contains(r#"<c r="B2" s="2"/>"#),
            "blank styled omitted spill placeholder must remain untouched: {patched}"
        );

        let xml_stale = format!(
            r#"<worksheet xmlns="{MAIN}"><sheetData><row r="2"><c r="B2" s="2" vm="1"/></row></sheetData></worksheet>"#,
            MAIN = MAIN
        );
        let patched_stale = patch_cells(&xml_stale, &sheet, &mut tables, true)
            .expect("stale vm on blank omitted spill must not fail")
            .expect("stale vm should be removed");
        assert!(!patched_stale.contains("vm="), "{patched_stale}");
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::{Edit, Indices, MAIN, RICH, Tables, apply, patch_cells, rich_cells};
    use crate::formula::ErrKind;
    use crate::model::{Cell, Value, Workbook};
    use std::fmt::Write as _;

    // #187: Verify apply() preserves same-start edits, untouched fragments, linear O(N) work,
    // and batch rich-error save/reload roundtrips.
    #[test]
    fn m5p3b_187_rich_error_apply_same_start_and_batch_save_roundtrip() {
        // 1. Empty edit list is a no-op with zero bytes copied.
        let mut noop = String::from("<metadata/>");
        let (_, noop_readings) = crate::capacity::expansion_cost::observe(None, || {
            apply(&mut noop, Vec::new());
        });
        assert_eq!(noop, "<metadata/>");
        assert_eq!(noop_readings.get("rich_errors.apply_bytes"), 0);

        // 2. Same-start replacement + zero-length insertion (as emitted by insert() on self-closing tags).
        let mut self_closing = String::from("<metadataTypes/>");
        let edits: Vec<Edit> = vec![
            (14..16, ">child</metadataTypes>".to_owned()),
            (14..14, r#" count="1""#.to_owned()),
        ];
        apply(&mut self_closing, edits);
        assert_eq!(
            self_closing,
            r#"<metadataTypes count="1">child</metadataTypes>"#
        );

        // 3. Two zero-length insertions at identical offset preserve deterministic order.
        let mut same_point = String::from("<tag/>");
        apply(
            &mut same_point,
            vec![(4..4, r#" b="2""#.to_owned()), (4..4, r#" a="1""#.to_owned())],
        );
        assert_eq!(same_point, r#"<tag a="1" b="2"/>"#);

        // 4. Multiple disjoint edits keep untouched prefix, gaps, and suffix intact in one linear pass.
        let mut disjoint = String::from(r#"<row><c r="A1"><v>#CALC!</v></c><c r="A2"><v>#SPILL!</v></c></row>"#);
        let a1_r_end = disjoint.find(r#"r="A1""#).unwrap() + r#"r="A1""#.len();
        let a1_v_start = disjoint.find("#CALC!").unwrap();
        let a2_r_end = disjoint.find(r#"r="A2""#).unwrap() + r#"r="A2""#.len();
        let a2_v_start = disjoint.find("#SPILL!").unwrap();
        let (_, disjoint_readings) = crate::capacity::expansion_cost::observe(None, || {
            apply(
                &mut disjoint,
                vec![
                    (a1_r_end..a1_r_end, r#" vm="1""#.to_owned()),
                    (a1_v_start..a1_v_start + "#CALC!".len(), "#VALUE!".to_owned()),
                    (a2_r_end..a2_r_end, r#" vm="2""#.to_owned()),
                    (a2_v_start..a2_v_start + "#SPILL!".len(), "#VALUE!".to_owned()),
                ],
            );
        });
        assert_eq!(
            disjoint,
            r#"<row><c r="A1" vm="1"><v>#VALUE!</v></c><c r="A2" vm="2"><v>#VALUE!</v></c></row>"#
        );
        assert_eq!(
            disjoint_readings.get("rich_errors.apply_bytes"),
            disjoint.len()
        );

        // 5. Direct patch_cells on 64 #CALC! cells must copy XML in O(N) (1x output length, not O(N^2)).
        let mut sheet64 = crate::Sheet::new("S");
        let mut raw_xml = format!(r#"<worksheet xmlns="{MAIN}"><sheetData>"#);
        for r in 0..64u32 {
            sheet64.set(
                r,
                0,
                Cell {
                    value: Value::Error(ErrKind::Calc),
                    formula: None,
                },
            );
            let row_1 = r + 1;
            write!(
                raw_xml,
                r#"<row r="{row_1}"><c r="A{row_1}" t="e"><v>#CALC!</v></c></row>"#
            )
            .unwrap();
        }
        raw_xml.push_str("</sheetData></worksheet>");
        let mut tables = Tables {
            indices: Indices::default(),
            meta: format!(r#"<metadata xmlns="{MAIN}"/>"#),
            values: format!(r#"<rvData xmlns="{RICH}" count="0"/>"#),
            structures: format!(r#"<rvStructures xmlns="{RICH}" count="0"/>"#),
        };
        // Pre-allocate vm(Calc) so we isolate worksheet XML patching bytes cleanly.
        let _ = tables.vm(ErrKind::Calc).unwrap();
        let (patched_res, patch_readings) = crate::capacity::expansion_cost::observe(None, || {
            patch_cells(&raw_xml, &sheet64, &mut tables, true)
        });
        let patched_xml = patched_res.unwrap().expect("64 #CALC! cells must be patched");
        let copied_bytes = patch_readings.get("rich_errors.apply_bytes");
        assert_eq!(
            copied_bytes,
            patched_xml.len(),
            "patch_cells must copy worksheet XML once (O(N)): copied={copied_bytes}, out_len={}",
            patched_xml.len()
        );
        assert_eq!(rich_cells(&patched_xml).unwrap().len(), 64);

        // 6. Batch save + reload roundtrip for modern rich errors vs legacy #DIV/0!.
        let dir = tempfile::tempdir().unwrap();
        for kind in [ErrKind::Calc, ErrKind::Spill, ErrKind::Field, ErrKind::Div0] {
            let mut wb = Workbook::new_blank();
            for r in 0..64u32 {
                wb.sheets[0].set(
                    r,
                    0,
                    Cell {
                        value: Value::Error(kind),
                        formula: None,
                    },
                );
                wb.sheets[0].set(
                    r,
                    1,
                    Cell {
                        value: Value::Number((r + 1) as f64),
                        formula: None,
                    },
                );
            }
            let path = dir.path().join(format!("m5p3b_187_{kind:?}.xlsx"));
            let (save_res, save_readings) = crate::capacity::expansion_cost::observe(None, || {
                crate::xlsx::save_atomic(&path, &wb)
            });
            save_res.unwrap();
            let sheet_xml = String::from_utf8(
                crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap(),
            )
            .unwrap();
            let vms = rich_cells(&sheet_xml).unwrap();
            if matches!(kind, ErrKind::Div0) {
                assert!(vms.is_empty(), "legacy #DIV/0! must not add vm attributes");
                assert_eq!(save_readings.get("rich_errors.apply_bytes"), 0);
            } else {
                assert_eq!(vms.len(), 64, "{kind:?} must assign vm to all 64 cells");
                let total_bytes = save_readings.get("rich_errors.apply_bytes");
                assert!(
                    total_bytes > 0 && total_bytes <= sheet_xml.len() * 8,
                    "{kind:?} save apply_bytes {total_bytes} exceeded linear bound for sheet len {}",
                    sheet_xml.len()
                );
            }
            let reopened = crate::xlsx::load(&path).unwrap();
            for r in 0..64u32 {
                assert_eq!(reopened.sheets[0].value(r, 0), Value::Error(kind));
                assert_eq!(reopened.sheets[0].value(r, 1), Value::Number((r + 1) as f64));
            }
        }
    }
}
