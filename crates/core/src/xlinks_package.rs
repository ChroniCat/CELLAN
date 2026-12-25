use super::{ExternalBook, ResolvedFilter, defined_names_xml, sheet_data_xml_filtered};
use crate::patch::append_to_node;
use anyhow::Result;
use roxmltree::{Document, Node};

pub(super) fn main_child(n: Node<'_, '_>, p: Node<'_, '_>, name: &str) -> bool {
    n.is_element()
        && n.tag_name().name() == name
        && n.tag_name().namespace() == p.tag_name().namespace()
}

fn tag_namespace(parent: Node<'_, '_>, tag: &str, markup: &str) -> String {
    let mut result = markup.to_owned();
    if !markup.is_empty()
        && let Some(ns) = parent.tag_name().namespace()
        && parent.default_namespace() != Some(ns)
    {
        result.insert_str(tag.len() + 1, &format!(r#" xmlns="{}""#, crate::xml_text::attr_any_quote(ns)));
    }
    result
}

pub(super) fn append_package_child(xml: &mut String, tag: &str, markup: &str) -> Result<()> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    *xml = append_to_node(xml, root, &tag_namespace(root, tag, markup))?;
    Ok(())
}

pub(super) fn replace_external_refs(xml: &str, ids: &[String]) -> Result<String> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let ns = if root.tag_name().namespace() == Some("http://purl.oclc.org/ooxml/spreadsheetml/main")
    {
        "http://purl.oclc.org/ooxml/officeDocument/relationships"
    } else {
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    };
    let markup = if ids.is_empty() {
        String::new()
    } else {
        let items: String = ids
            .iter()
            .map(|id| format!(r#"<externalReference r:id="{}"/>"#, crate::xml_text::attr_any_quote(id)))
            .collect();
        let binding = if root.lookup_namespace_uri(Some("r")) == Some(ns) {
            String::new()
        } else {
            format!(r#" xmlns:r="{ns}""#)
        };
        tag_namespace(
            root,
            "externalReferences",
            &format!("<externalReferences{binding}>{items}</externalReferences>"),
        )
    };
    let mut out = xml.to_owned();
    if let Some(existing) = root
        .children()
        .find(|n| main_child(*n, root, "externalReferences"))
    {
        out.replace_range(existing.range(), &markup);
    } else if !markup.is_empty() {
        if let Some(next) = root.children().find(|n| {
            n.is_element()
                && n.tag_name().namespace() == root.tag_name().namespace()
                && matches!(
                    n.tag_name().name(),
                    "definedNames"
                        | "calcPr"
                        | "oleSize"
                        | "customWorkbookViews"
                        | "pivotCaches"
                        | "smartTagPr"
                        | "smartTagTypes"
                        | "webPublishing"
                        | "fileRecoveryPr"
                        | "webPublishObjects"
                        | "extLst"
                )
        }) {
            out.insert_str(next.range().start, &markup);
        } else {
            return append_to_node(xml, root, &markup);
        }
    }
    Ok(out)
}

/// Preserve foreign children and relationship IDs of an imported externalBook.
pub(super) fn update_cache(
    xml: &str,
    link: &ExternalBook,
    filter: Option<&ResolvedFilter>,
) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    let root = doc.root_element();
    let Some(book) = root
        .children()
        .find(|n| main_child(*n, root, "externalBook"))
    else {
        return Some(xml.to_owned());
    };
    let sheet_names = link
        .sheets
        .iter()
        .map(|s| format!(r#"<sheetName val="{}"/>"#, crate::xml_text::attr_any_quote(s)))
        .collect::<String>();
    let blocks = [
        (
            "sheetNames",
            if sheet_names.is_empty() {
                String::new()
            } else {
                format!("<sheetNames>{sheet_names}</sheetNames>")
            },
        ),
        ("definedNames", defined_names_xml(link)),
        ("sheetDataSet", sheet_data_xml_filtered(link, filter)),
    ];
    let mut edits = Vec::new();
    let mut at_end = String::new();
    for (i, (tag, body)) in blocks.iter().enumerate() {
        if *tag == "sheetNames" && link.sheets.is_empty() {
            continue;
        }
        let markup = tag_namespace(book, tag, body);
        if let Some(n) = book.children().find(|n| main_child(*n, book, tag)) {
            edits.push((n.range(), markup));
        } else if !markup.is_empty() {
            let next = book.children().find(|n| {
                blocks[i + 1..].iter().any(|(t, _)| main_child(*n, book, t))
                    || main_child(*n, book, "extLst")
            });
            if let Some(n) = next {
                edits.push((n.range().start..n.range().start, markup));
            } else {
                at_end.push_str(&markup);
            }
        }
    }
    let mut out = if at_end.is_empty() {
        xml.to_owned()
    } else {
        append_to_node(xml, book, &at_end).ok()?
    };
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    for (range, markup) in edits.into_iter().rev() {
        out.replace_range(range, &markup);
    }
    Some(out)
}

fn open_tag_end(xml: &str, start: usize) -> Result<usize> {
    let bytes = xml.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Ok(i),
            None => {}
        }
        i += 1;
    }
    anyhow::bail!("XML 开始标签未闭合")
}

/// Inject `<xxl21:alternateUrls><xxl21:absoluteUrl r:id="{rid}"/></xxl21:alternateUrls>`
/// as the first child of `<externalBook>` inside an existing `externalLinkN.xml`, adding
/// `xmlns:mc`, `xmlns:xxl21`, and `mc:Ignorable` (merging with any existing `mc:Ignorable`)
/// on `<externalLink>` per `[MS-XLSX] 2.4.98`.
pub(super) fn inject_absolute_url(xml: &str, rid: &str) -> Result<String> {
    const MC_NS: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
    const XXL21_NS: &str = "http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021";

    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let Some(book) = root
        .children()
        .find(|n| main_child(*n, root, "externalBook"))
    else {
        anyhow::bail!("externalLink 缺少 externalBook 节点");
    };
    let rel_ns = if root.tag_name().namespace() == Some("http://purl.oclc.org/ooxml/spreadsheetml/main")
    {
        "http://purl.oclc.org/ooxml/officeDocument/relationships"
    } else {
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    };

    let existing_mc = root
        .namespaces()
        .find(|ns| ns.uri() == MC_NS)
        .and_then(|ns| ns.name());
    let mc_prefix = existing_mc.unwrap_or("mc");

    let existing_xxl21 = root
        .namespaces()
        .find(|ns| ns.uri() == XXL21_NS)
        .and_then(|ns| ns.name());
    let xxl21_prefix = existing_xxl21.unwrap_or("xxl21");

    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut root_extra_attrs = String::new();
    if existing_mc.is_none() {
        root_extra_attrs.push_str(&format!(r#" xmlns:{mc_prefix}="{MC_NS}""#));
    }
    if existing_xxl21.is_none() {
        root_extra_attrs.push_str(&format!(r#" xmlns:{xxl21_prefix}="{XXL21_NS}""#));
    }
    if let Some(ignorable) = root.attribute_node((MC_NS, "Ignorable")) {
        let cur = ignorable.value();
        if !cur.split_whitespace().any(|tok| tok == xxl21_prefix) {
            let merged = if cur.trim().is_empty() {
                xxl21_prefix.to_owned()
            } else {
                format!("{} {xxl21_prefix}", cur.trim())
            };
            edits.push((ignorable.range_value(), crate::xml_text::attr_any_quote(&merged)));
        }
    } else {
        root_extra_attrs.push_str(&format!(r#" {mc_prefix}:Ignorable="{xxl21_prefix}""#));
    }
    if !root_extra_attrs.is_empty() {
        let root_gt = open_tag_end(xml, root.range().start)?;
        let insert_at = if xml.as_bytes().get(root_gt.saturating_sub(1)) == Some(&b'/') {
            root_gt - 1
        } else {
            root_gt
        };
        edits.push((insert_at..insert_at, root_extra_attrs));
    }

    let r_binding = if book.lookup_namespace_uri(Some("r")) == Some(rel_ns) {
        String::new()
    } else {
        format!(r#" xmlns:r="{rel_ns}""#)
    };
    let alt_markup = format!(
        r#"<{xxl21_prefix}:alternateUrls><{xxl21_prefix}:absoluteUrl{r_binding} r:id="{}"/></{xxl21_prefix}:alternateUrls>"#,
        crate::xml_text::attr_any_quote(rid)
    );

    let book_start = book.range().start;
    let book_gt = open_tag_end(xml, book_start)?;
    if xml.as_bytes().get(book_gt.saturating_sub(1)) == Some(&b'/') {
        let qname = xml[book_start + 1..book_gt - 1]
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("externalBook");
        edits.push((book_gt - 1..book_gt + 1, format!(">{alt_markup}</{qname}>")));
    } else {
        edits.push((book_gt + 1..book_gt + 1, alt_markup));
    }

    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = xml.to_owned();
    for (range, replacement) in edits.into_iter().rev() {
        out.replace_range(range, &replacement);
    }
    Ok(out)
}
