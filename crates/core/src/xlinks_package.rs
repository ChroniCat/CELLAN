use super::{ExternalBook, ResolvedFilter, defined_names_xml, sheet_data_xml_filtered};
use crate::patch::append_to_node;
use crate::xml_scope::{open_tag_end, prefix_for, tag_qname};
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

/// Inject `<xxl21:alternateUrls><xxl21:absoluteUrl r:id="{rid}"/></xxl21:alternateUrls>`
/// as the first child of `<externalBook>` inside an existing `externalLinkN.xml`, adding
/// `xmlns:mc`, `xmlns:xxl21`, and `mc:Ignorable` (merging with any existing `mc:Ignorable`)
/// on `<externalLink>` per `[MS-XLSX] 2.4.98`.
pub(super) fn inject_absolute_url(xml: &str, rid: &str) -> Result<String> {
    use crate::xml_scope::MC as MC_NS;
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

    let urls = book.children().find(|n| n.has_tag_name((XXL21_NS, "alternateUrls")));
    let parent = urls.unwrap_or(book);
    if let Some(absolute) = urls.and_then(|n| {
        n.children().find(|child| child.has_tag_name((XXL21_NS, "absoluteUrl")))
    }) {
        let Some(id) = absolute.attribute_node((rel_ns, "id")) else {
            anyhow::bail!("absoluteUrl 缺少关系标识");
        };
        let mut out = xml.to_owned();
        if id.value() != rid {
            out.replace_range(id.range_value(), &crate::xml_text::attr_any_quote(rid));
        }
        return Ok(out);
    }
    // Ignorable is on the root, but its token also names the new element
    // below externalBook. A local declaration can shadow a perfectly good root alias.
    let (mc_prefix, add_mc) = prefix_for(root, root, MC_NS, "mc");
    let (xxl21_prefix, add_xxl21) = prefix_for(root, parent, XXL21_NS, "xxl21");

    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut root_extra_attrs = String::new();
    if add_mc {
        root_extra_attrs.push_str(&format!(r#" xmlns:{mc_prefix}="{MC_NS}""#));
    }
    if add_xxl21 {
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

    let (rel_prefix, add_rel) = prefix_for(parent, parent, rel_ns, "r");
    let r_binding = if add_rel {
        format!(r#" xmlns:{rel_prefix}="{rel_ns}""#)
    } else {
        String::new()
    };
    let absolute = format!(
        r#"<{xxl21_prefix}:absoluteUrl{r_binding} {rel_prefix}:id="{}"/>"#,
        crate::xml_text::attr_any_quote(rid)
    );
    let alt_markup = if urls.is_some() {
        absolute
    } else {
        format!("<{xxl21_prefix}:alternateUrls>{absolute}</{xxl21_prefix}:alternateUrls>")
    };

    let gt = open_tag_end(xml, parent.range().start)?;
    if xml.as_bytes().get(gt.saturating_sub(1)) == Some(&b'/') {
        let qname = tag_qname(&xml[parent.range()]);
        edits.push((gt - 1..gt + 1, format!(">{alt_markup}</{qname}>")));
    } else {
        edits.push((gt + 1..gt + 1, alt_markup));
    }

    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = xml.to_owned();
    for (range, replacement) in edits.into_iter().rev() {
        out.replace_range(range, &replacement);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_url_uses_bindings_visible_at_the_insertion_point_and_round_trips() {
        const MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
        const EXT: &str = "http://schemas.microsoft.com/office/spreadsheetml/2021/extlinks2021";
        const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        for (decl, child) in [
            (r#"xmlns:mc="urn:other" xmlns:xxl21="urn:other""#.to_string(), String::new()),
            (format!(r#"xmlns:k="{MC}" k:Ignorable='keep old' xmlns:keep="urn:keep" xmlns:old="{EXT}""#),
             r#"xmlns:old="urn:local" xmlns:xxl21="urn:other" xmlns:r="urn:other""#.to_string()),
            (format!(r#"xmlns:r="{EXT}" xmlns:mc="{MC}" mc:Ignorable="r""#), String::new()),
        ] {
            let input = format!(r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" {decl}><externalBook xmlns:link="{REL}" link:id="rId1" note=">" {child}/></externalLink>"#);
            let saved = inject_absolute_url(&input, "rId2").unwrap();
            let doc = Document::parse(&saved).unwrap();
            let root = doc.root_element();
            let book = root.first_element_child().unwrap();
            let urls = book.first_element_child().unwrap();
            assert!(urls.has_tag_name((EXT, "alternateUrls")));
            let url = urls.first_element_child().unwrap();
            assert!(url.has_tag_name((EXT, "absoluteUrl")));
            assert_eq!(url.attribute((REL, "id")), Some("rId2"));
            assert_eq!(book.attribute((REL, "id")), Some("rId1"));
            let tokens = root.attribute((MC, "Ignorable")).unwrap();
            let prefix = tag_qname(&saved[urls.range()]).split_once(':').unwrap().0;
            assert_eq!(root.lookup_namespace_uri(Some(prefix)), Some(EXT));
            assert_eq!(tokens.split_whitespace().filter(|&t| t == prefix).count(), 1);
            if decl.contains("keep old") {
                assert!(tokens.starts_with("keep old "));
                assert_eq!(book.lookup_namespace_uri(Some("old")), Some("urn:local"));
            }
            assert_eq!(super::super::parse_link_rids(&saved), (Some("rId1".into()), Some("rId2".into())));
            assert_eq!(inject_absolute_url(&saved, "rId2").unwrap(), saved);
            let next = inject_absolute_url(&saved, "rId3").unwrap();
            assert_eq!(super::super::parse_link_rids(&next).1.as_deref(), Some("rId3"));
            assert_eq!(next.matches(":absoluteUrl ").count(), 1);
        }
        let input = format!(r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="{REL}" xmlns:ext="{EXT}"><externalBook r:id="rId1"><alt:alternateUrls xmlns:alt="{EXT}" xmlns:ext="urn:local" xmlns:r="urn:other"/></externalBook></externalLink>"#);
        let saved = inject_absolute_url(&input, "rId2").unwrap();
        let doc = Document::parse(&saved).unwrap();
        assert_eq!(doc.descendants().filter(|n| n.has_tag_name((EXT, "alternateUrls"))).count(), 1);
        let url = doc.descendants().find(|n| n.has_tag_name((EXT, "absoluteUrl"))).unwrap();
        assert_eq!(url.attribute((REL, "id")), Some("rId2"));
        assert_eq!(inject_absolute_url(&saved, "rId2").unwrap(), saved);
    }
}
