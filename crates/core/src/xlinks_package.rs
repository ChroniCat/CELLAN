use super::{ExternalBook, ResolvedFilter, defined_names_xml, sheet_data_xml_filtered, xml_escape};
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
        result.insert_str(tag.len() + 1, &format!(r#" xmlns="{}""#, xml_escape(ns)));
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
            .map(|id| format!(r#"<externalReference r:id="{}"/>"#, xml_escape(id)))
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
        .map(|s| format!(r#"<sheetName val="{}"/>"#, xml_escape(s)))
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

/// Inject `<mc:AlternateContent>...<xxl21:absoluteUrl r:id="{rid}"/>...</mc:AlternateContent>`
/// right before `<externalBook>` inside an existing `externalLinkN.xml`.
pub(super) fn inject_absolute_url(xml: &str, rid: &str) -> Result<String> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let rel_ns = if root.tag_name().namespace() == Some("http://purl.oclc.org/ooxml/spreadsheetml/main")
    {
        "http://purl.oclc.org/ooxml/officeDocument/relationships"
    } else {
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    };
    let r_binding = if root.lookup_namespace_uri(Some("r")) == Some(rel_ns) {
        String::new()
    } else {
        format!(r#" xmlns:r="{rel_ns}""#)
    };
    let markup = format!(
        r#"<mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><mc:Choice xmlns:xxl21="http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021" Requires="xxl21"><xxl21:absoluteUrl{r_binding} r:id="{}"/></mc:Choice></mc:AlternateContent>"#,
        xml_escape(rid)
    );
    if let Some(book) = root
        .children()
        .find(|n| main_child(*n, root, "externalBook"))
    {
        let mut out = xml.to_owned();
        out.insert_str(book.range().start, &markup);
        return Ok(out);
    }
    append_to_node(xml, root, &markup)
}
