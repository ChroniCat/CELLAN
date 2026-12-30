//! Reading and writing `.rels` parts.
//!
//! A relationship part may use a namespace prefix, single quotes, UTF-16, a byte order mark or a
//! root without children. All of that is handled here, so no other module searches the text for
//! `</Relationships>` or an `Id="rId` prefix.
use crate::xml_scope::UnqualifiedAttrs;
use anyhow::{ensure, Context, Result};
use roxmltree::{Document, Node};
use std::collections::HashMap;
use std::path::Path;

pub(crate) const NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
/// Relationships of `xl/workbook.xml`.
pub(crate) const WORKBOOK: &str = "xl/_rels/workbook.xml.rels";
/// Relationships of the package itself.
pub(crate) const ROOT: &str = "_rels/.rels";

/// One `<Relationship>`, with character references decoded. A missing attribute reads as empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rel {
    pub id: String,
    pub kind: String,
    pub target: String,
    pub external: bool,
}

impl Rel {
    /// An internal relationship of a standard Office type, such as `"drawing"`.
    pub fn office(id: impl Into<String>, name: &str, target: impl Into<String>) -> Self {
        Self::new(id, format!("{OFFICE}/{name}"), target)
    }

    pub fn new(id: impl Into<String>, kind: impl Into<String>, target: impl Into<String>) -> Self {
        Self { id: id.into(), kind: kind.into(), target: target.into(), external: false }
    }

    /// Whether this names a part of the package and its type ends in `/name`.
    pub fn is(&self, name: &str) -> bool {
        !self.external && self.has_type(name)
    }

    /// Match an internal, standard Office relationship without claiming
    /// vendor roles that merely have the same final component.
    pub fn is_office(&self, name: &str) -> bool {
        !self.external
            && self.kind.rsplit_once('/').is_some_and(|(uri, local)| {
                crate::xml_scope::is_office_rels_ns(uri) && local == name
            })
    }

    /// Whether the type ends in `/name`, wherever the target lives.
    pub fn has_type(&self, name: &str) -> bool {
        self.kind.trim_end_matches('/').rsplit_once('/').is_some_and(|(_, last)| last.eq_ignore_ascii_case(name))
    }

    /// The part this names, or `None` for a target outside the package.
    pub fn part(&self, rels_part: &str) -> Option<String> {
        let target = self.target.split('#').next().unwrap_or_default().replace('\\', "/");
        (!self.external && !target.is_empty()).then(|| crate::fixups::resolve_target(rels_part, &target))
    }

    pub fn read(node: Node<'_, '_>) -> Self {
        let get = |name| node.unqualified_attr(name).unwrap_or_default().to_owned();
        Self {
            id: get("Id"),
            kind: get("Type"),
            target: get("Target"),
            external: node.unqualified_attr("TargetMode").is_some_and(|mode| mode.trim().eq_ignore_ascii_case("External")),
        }
    }

    fn write(&self, prefix: &str, out: &mut String) {
        use crate::xml_text::attr;
        out.push_str(&format!(
            "<{prefix}Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{}/>",
            attr(&self.id),
            attr(&self.kind),
            attr(&self.target),
            if self.external { " TargetMode=\"External\"" } else { "" }
        ));
    }
}

/// Only packages without an explicit workbook link use the conventional
/// filename. Never let an orphan at that path shadow a linked dictionary.
pub(crate) const SST_PART: &str = "xl/sharedStrings.xml";

/// Resolve the relationship even if the ZIP member is absent. The worksheet
/// loader needs the declared path so a missing index can surface as a fatal
/// diagnostic while still opening the readable sheets (C14).
pub(crate) fn shared_strings_target(links: &[Rel]) -> Result<Option<String>> {
    let mut native = links.iter().filter(|r| matches!(r.kind.as_str(),
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships/sharedStrings"
    ));
    let Some(link) = native.next() else {
        return Ok(None);
    };
    ensure!(
        native.next().is_none() && !link.id.is_empty()
            && links.iter().filter(|r| r.id == link.id).count() == 1,
        "工作簿的共享字符串关系不唯一"
    );
    let part = link.part(WORKBOOK).context("共享字符串必须指向工作簿内部的部件")?;
    Ok(Some(part))
}

pub(crate) fn shared_strings<R: std::io::Read + std::io::Seek>(
    zip: &zip::ZipArchive<R>,
    links: &[Rel],
) -> Result<std::sync::Arc<str>> {
    let Some(part) = shared_strings_target(links)? else {
        return Ok(SST_PART.into());
    };
    ensure!(zip.index_for_name(&part).is_some(), "缺少工作簿指定的共享字符串部件 {part}");
    Ok(part.into())
}

/// Use this only if the caller has not already read the workbook relationships.
pub(crate) fn shared_strings_part<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<std::sync::Arc<str>> {
    if zip.index_for_name(WORKBOOK).is_none() {
        return Ok(SST_PART.into());
    }
    let xml = crate::xlsx::read_zip_text(zip, WORKBOOK)?;
    shared_strings(zip, &list(&xml))
}

/// Lookup a singleton role. Include external entries in matching so an external
/// target cannot be silently replaced by a conventional default name.
pub(crate) fn sole_internal<'a>(
    rels_part: &str,
    links: &'a [Rel],
    native: impl Fn(&str) -> bool,
    role: &str,
) -> Result<Option<(&'a Rel, String)>> {
    let mut matching = links.iter().filter(|link| native(&link.kind));
    let Some(link) = matching.next() else {
        return Ok(None);
    };
    ensure!(
        matching.next().is_none()
            && !link.id.is_empty()
            && links.iter().filter(|r| r.id == link.id).count() == 1,
        "{role}的部件关系不唯一"
    );
    let part = link
        .part(rels_part)
        .with_context(|| format!("{role}缺少包内目标"))?;
    ensure!(!part.is_empty(), "{role}的部件名称为空");
    Ok(Some((link, part)))
}

/// The `<Relationship>` elements of a parsed part.
pub(crate) fn elements<'a, 'i>(doc: &'a Document<'i>) -> Result<impl DoubleEndedIterator<Item = Node<'a, 'i>>> {
    let root = doc.root_element();
    ensure!(root.has_tag_name((NS, "Relationships")), "关系部件缺少包命名空间的 Relationships 根元素");
    Ok(root.children().filter(|n| n.has_tag_name((NS, "Relationship"))))
}

pub(crate) fn parse(xml: &str) -> Result<Vec<Rel>> {
    Ok(elements(&Document::parse(xml)?)?.map(Rel::read).collect())
}

/// Legacy hyperlinks can have a literal query separator in their Target.
/// A byte-length-preserving view locates candidate attributes. Edit only the
/// original native hyperlink and require the result to parse without recovery.
pub(crate) fn repair_external_queries(xml: &str) -> Result<Option<String>> {
    if !xml.contains('&') || !xml.contains('?') || Document::parse(xml).is_ok() {
        return Ok(None);
    }
    let masked = xml.replace('&', "_");
    let Ok(view) = Document::parse(&masked) else {
        return Ok(None);
    };
    let mut edits = Vec::new();
    for node in elements(&view)? {
        if !node.unqualified_attr("TargetMode").is_some_and(|m| m.eq_ignore_ascii_case("External"))
            || !node.unqualified_attr("Type").and_then(|s| s.rsplit_once('/'))
                .is_some_and(|(ns, kind)| crate::xml_scope::is_office_rels_ns(ns) && kind == "hyperlink")
        {
            continue;
        }
        let Some(attr) = node.unqualified_attr_node("Target") else { continue };
        let range = attr.range_value();
        let target = &xml[range.clone()];
        let Some((base, query)) = target.split_once('?') else { continue };
        if !base.starts_with("http://") && !base.starts_with("https://") {
            continue;
        }
        let mut pos = range.start + base.len() + 1;
        for (index, field) in query.split_inclusive('&').enumerate() {
            if index > 0
                && let Some((key, _)) = field.split_once('=')
                && !key.is_empty()
                && key.bytes().all(|ch| ch.is_ascii_alphanumeric() || b"_-~.%".contains(&ch))
            {
                edits.push((pos - 1..pos, "&amp;".to_owned()));
            }
            pos += field.len();
        }
    }
    if edits.is_empty() {
        return Ok(None);
    }
    let out = crate::xml_scope::edited_fragment(xml, 0..xml.len(), edits)?;
    Document::parse(&out).context("关系部件中还有其他无法识别的 XML，未覆盖原件")?;
    Ok(Some(out))
}

/// Like [`parse`], for readers. From a damaged part it takes what is still legible, so a bare `&`
/// in one web address does not hide the comments and pictures of the sheet.
pub(crate) fn list(xml: &str) -> Vec<Rel> {
    let Ok(doc) = Document::parse(xml) else { return scan(xml) };
    let root = doc.root_element();
    if !root.has_tag_name("Relationships") || root.tag_name().namespace().is_some_and(|uri| uri != NS) {
        return Vec::new();
    }
    // 旧版本在带前缀的父节点下曾生成无命名空间的子节点。只在读取时兼容，
    // 同一 Id 以包命名空间中的关系为准，不能回退到按工作表序号猜路径。
    let mut native = Vec::new();
    let mut legacy = Vec::new();
    for node in root.children().filter(|n| n.has_tag_name("Relationship")) {
        match node.tag_name().namespace() {
            Some(NS) => native.push(Rel::read(node)),
            None => legacy.push(Rel::read(node)),
            _ => {}
        }
    }
    if !legacy.is_empty() {
        let ids: std::collections::HashSet<_> = native.iter().map(|rel| rel.id.as_str()).collect();
        legacy.retain(|rel| !ids.contains(rel.id.as_str()));
        native.extend(legacy);
    }
    native
}

fn scan(xml: &str) -> Vec<Rel> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut found = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(tag) | Event::Empty(tag)) if tag.local_name().as_ref() == "Relationship" => {
                let mut rel = Rel::default();
                for attr in tag.attributes().flatten() {
                    let value = crate::xml_text::unescape(&attr.value);
                    match attr.key.as_ref() {
                        "Id" => rel.id = value,
                        "Type" => rel.kind = value,
                        "Target" => rel.target = value,
                        "TargetMode" => rel.external = value.trim().eq_ignore_ascii_case("External"),
                        _ => {}
                    }
                }
                found.push(rel);
            }
            Ok(Event::Eof) | Err(_) => return found,
            _ => {}
        }
    }
}

/// The text of a relationship part, staged changes included. `None` when the part is absent.
pub(crate) fn read(path: &Path, part: &str) -> Result<Option<String>> {
    crate::patch::stage_read_part(path, part)
        .map(|bytes| Ok(crate::xlsx::patch_xml_text(&bytes, part)?.into_owned()))
        .transpose()
}

/// Name of the part that holds the relationships of `part`.
pub(crate) fn part_for(part: &str) -> String {
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// An unused `rId<n>`, above every number already taken.
pub(crate) fn next_id<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    let taken: std::collections::HashSet<&str> = ids.into_iter().collect();
    let last = taken.iter().filter_map(|id| id.strip_prefix("rId")?.parse::<u32>().ok()).max().unwrap_or(0);
    (u64::from(last) + 1..).map(|n| format!("rId{n}")).find(|id| !taken.contains(id.as_str())).unwrap()
}

/// [`next_id`] for the relationships of `xml`.
pub(crate) fn next_id_in(xml: &str) -> String {
    next_id(list(xml).iter().map(|rel| rel.id.as_str()))
}

/// A whole relationship part.
pub(crate) fn document(rels: &[Rel]) -> String {
    let mut out = format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"{NS}\">");
    for rel in rels {
        rel.write("", &mut out);
    }
    out + "</Relationships>"
}

/// Adds relationships and leaves the rest of the text as it is. One that is already there is
/// skipped. An id in use for something else is an error.
pub(crate) fn append(xml: &str, rels: &[Rel]) -> Result<String> {
    let doc = Document::parse(xml)?;
    let mut known: HashMap<String, Rel> = elements(&doc)?.map(Rel::read).map(|rel| (rel.id.clone(), rel)).collect();
    #[cfg(test)]
    if rels
        .first()
        .is_some_and(|r| r.is_office("image") && r.target.starts_with("media/cellan_"))
    {
        crate::capacity::expansion_cost::add("gallery.old_links", known.len());
    }
    let root = doc.root_element();
    // 兼容读取的旧关系仍占用 Id，不能以同 Id 的新关系遮盖。没有明确归属时也不改写旧节点。
    for node in root.children().filter(|n| n.has_tag_name("Relationship") && n.tag_name().namespace().is_none()) {
        let rel = Rel::read(node);
        known.entry(rel.id.clone()).or_insert(rel);
    }
    let prefix = crate::xml_scope::tag_prefix(&xml[root.range()]);
    let mut added = String::new();
    for rel in rels {
        if let Some(old) = known.get(&rel.id) {
            ensure!(old == rel, "关系标识 {} 已被使用", rel.id);
            continue;
        }
        rel.write(prefix, &mut added);
        known.insert(rel.id.clone(), rel.clone());
    }
    if added.is_empty() { Ok(xml.to_owned()) } else { crate::patch::append_to_node(xml, root, &added) }
}

/// Drops the relationships that `unwanted` selects. `None` when there are none.
pub(crate) fn remove(xml: &str, mut unwanted: impl FnMut(&Rel) -> bool) -> Result<Option<String>> {
    let doc = Document::parse(xml)?;
    let mut out = String::with_capacity(xml.len());
    let mut kept = 0;
    for node in elements(&doc)?.filter(|node| unwanted(&Rel::read(*node))) {
        let range = node.range();
        out.push_str(&xml[kept..range.start]);
        kept = range.end;
    }
    if kept == 0 {
        return Ok(None);
    }
    out.push_str(&xml[kept..]);
    Ok(Some(out))
}

/// Adds `rel` to `part` under a fresh id, unless a relationship of that type is already there.
/// Returns the new text, or `None` when nothing changes.
pub(crate) fn ensure_type(xml: &str, name: &str, rel: impl FnOnce(String) -> Rel) -> Result<Option<String>> {
    let known = parse(xml)?;
    if known.iter().any(|old| old.has_type(name)) {
        return Ok(None);
    }
    let id = next_id(known.iter().map(|old| old.id.as_str()));
    append(xml, &[rel(id)]).map(Some)
}

/// Links `docProps/custom.xml` from the package relationships. `None` when it already is, or when
/// the part is damaged: that file loads and saves regardless, so the properties must not block it.
pub(crate) fn link_custom_props(xml: &str) -> Result<Option<String>> {
    if Document::parse(xml).is_err() {
        return Ok(None);
    }
    ensure_type(xml, "custom-properties", |id| Rel::office(id, "custom-properties", "docProps/custom.xml"))
}

/// [`read`] for a part the package cannot do without.
pub(crate) fn require(path: &Path, part: &str) -> Result<String> {
    read(path, part)?.with_context(|| format!("缺少关系部件 {part}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = r#"<Relationship Id="rId7" Type="t/hyperlink" Target="http://a/?b=1&amp;c=2" TargetMode="External"/>"#;

    #[test]
    fn append_accepts_every_legal_root() {
        let new = [Rel::office("rId8", "image", "../media/a&b.png")];
        for xml in [
            format!(r#"<Relationships xmlns="{NS}">{LINK}</Relationships>"#),
            format!("\u{feff}<?xml version='1.0'?>\r\n<Relationships xmlns='{NS}' >{LINK}</Relationships \r\n>"),
            format!(r#"<p:Relationships xmlns:p="{NS}"><!-- </Relationships> -->{}</p:Relationships>"#, LINK.replace("<R", "<p:R")),
            format!(r#"<Relationships xmlns="{NS}"/>"#),
            format!(r#"<p:Relationships xmlns:p="{NS}" />"#),
        ] {
            let before = parse(&xml).unwrap();
            let out = append(&xml, &new).unwrap();
            assert_eq!(parse(&out).unwrap(), [before.as_slice(), &new].concat(), "{out}");
            let doc = Document::parse(&out).unwrap();
            assert!(elements(&doc).unwrap().all(|n| n.tag_name().namespace() == Some(NS)), "{out}");
            assert_eq!(append(&out, &new).unwrap(), out, "already there");
            assert!(append(&out, &[Rel::office("rId8", "image", "other.png")]).is_err(), "id in use");
            assert_eq!(remove(&out, |rel| rel.id == "rId8").unwrap().map(|xml| parse(&xml).unwrap()), Some(before));
            assert_eq!(remove(&out, |rel| rel.id == "none").unwrap(), None);
        }
        assert_eq!(parse(&document(&new)).unwrap(), new);
        assert!(append("<Types/>", &new).is_err() && parse("<Relationships>").is_err());
        assert!(list("<Relationships>").is_empty());
    }

    #[test]
    fn ids_are_never_reused() {
        assert_eq!(next_id([]), "rId1");
        assert_eq!(next_id(["rId2", "rId10", "rIdHk3", "x"]), "rId11");
        assert_eq!(next_id(["rId4294967295"]), "rId4294967296");
        assert_eq!(next_id(["rId03", "rId4"]), "rId5");
    }

    #[test]
    fn types_and_parts_are_matched_exactly() {
        let rel = Rel::office("rId1", "vmlDrawing", "../drawings/a.vml");
        assert!(rel.is("vmlDrawing") && rel.is("VMLDRAWING") && !rel.is("drawing"));
        assert_eq!(rel.part("xl/worksheets/_rels/sheet1.xml.rels").as_deref(), Some("xl/drawings/a.vml"));
        let outside = Rel { external: true, ..rel };
        assert!(!outside.is("vmlDrawing") && outside.has_type("vmlDrawing") && outside.part(WORKBOOK).is_none());
        assert_eq!(part_for("xl/worksheets/sheet1.xml"), "xl/worksheets/_rels/sheet1.xml.rels");
        assert_eq!(part_for("a.xml"), "_rels/a.xml.rels");
    }

    /// Searching for one spelling of the closing tag is how macros, shared strings and the audit
    /// log lost their links in files that use another.
    #[test]
    fn no_other_module_edits_relationship_text() {
        // Writes new packages as a stream and never touches an existing part.
        const NEW_PACKAGES: &str = "xlsx_fresh.rs";
        fn visit(dir: &Path, root: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, root, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    let source = std::fs::read_to_string(&path).unwrap();
                    let production = source.lines().take_while(|l| !l.starts_with("#[cfg(test)]") && !l.starts_with("#![cfg(test)]"));
                    if name != "package_rels.rs"
                        && name != NEW_PACKAGES
                        && !name.ends_with("_tests.rs")
                        && production.into_iter().any(|l| l.contains("</Relationships>"))
                    {
                        found.push(name);
                    }
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        visit(&root, &root, &mut found);
        assert!(found.is_empty(), "use crate::package_rels instead of editing .rels text: {found:?}");
    }
}
