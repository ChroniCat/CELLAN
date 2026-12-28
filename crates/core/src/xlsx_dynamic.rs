//! SpreadsheetML cell metadata distinguishes modern spills from fixed CSE arrays.
use crate::xml_scope::UnqualifiedAttrs;
use anyhow::{Context, Result, ensure};
use roxmltree::Document;
use std::collections::HashSet;
#[cfg(test)]
use std::fs::File;

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const XDA: &str = "http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray";
const REL: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata";
const TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml";
pub(super) const PART: &str = "xl/metadata.xml";
pub(super) const RELS: &str = "xl/_rels/workbook.xml.rels";
pub(super) const TYPES: &str = "[Content_Types].xml";
pub(super) const METADATA: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xda="http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray"><metadataTypes count="1"><metadataType name="XLDAPR" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1" cellMeta="1"/></metadataTypes><futureMetadata name="XLDAPR" count="1"><bk><extLst><ext uri="{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}"><xda:dynamicArrayProperties fDynamic="1" fCollapsed="0"/></ext></extLst></bk></futureMetadata><cellMetadata count="1"><bk><rc t="1" v="0"/></bk></cellMetadata></metadata>"#;

/// Resolve the package path of `xl/metadata.xml` (or custom target) from `workbook.xml.rels`.
pub(super) fn part_path_from_rels(rels: &str) -> Option<String> {
    linked_part(&crate::package_rels::list(rels))
}

fn linked_part(rels: &[crate::package_rels::Rel]) -> Option<String> {
    rels.iter().find(|rel| rel.kind == REL && !rel.external)?.part(RELS)
}

/// Use the same indices on initial load and on save. The latter additionally
/// requires a standalone record before reusing one for a different cell.
pub(super) fn load_indices<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    rels: &[crate::package_rels::Rel],
) -> Result<HashSet<u32>> {
    let Some(part) = linked_part(rels) else { return Ok(HashSet::new()) };
    read_indices_from_xml(&super::read_zip_text(zip, &part)?, false)
}

/// Reuse an existing cell metadata record only when it carries dynamic-array
/// metadata alone. Formatting and unrelated future metadata may vary by producer.
pub(super) fn editable<R: std::io::Read + std::io::Seek>(zip: &mut zip::ZipArchive<R>) -> Option<u32> {
    let rels = super::read_zip_text(zip,RELS).ok()?;
    read_indices(zip,rels.as_bytes(),true).ok()?.into_iter().min()
}

type Edit = (std::ops::Range<usize>, String);

fn apply_edits(xml: &mut String, mut edits: Vec<Edit>) {
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    for (range, text) in edits {
        xml.replace_range(range, &text);
    }
}

fn insert_child(
    xml: &str,
    node: roxmltree::Node<'_, '_>,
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

/// Append an entry to a counted `<metadata>` child container, creating the container
/// in ECMA-376 CT_Metadata schema order when missing, without re-serializing siblings.
fn append_metadata_record(
    xml: &mut String,
    container: &str,
    group: Option<&str>,
    entry: &str,
    fragment: String,
) -> Result<usize> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    ensure!(
        root.has_tag_name((NS, "metadata")),
        "无效的工作簿元数据根节点"
    );
    let matching: Vec<_> = root
        .children()
        .filter(|n| {
            n.has_tag_name((NS, container)) && group.is_none_or(|g| n.unqualified_attr("name") == Some(g))
        })
        .collect();
    let (index, edits) = if let Some(&node) = matching.last() {
        let total_prior: usize = matching
            .iter()
            .map(|n| n.children().filter(|c| c.has_tag_name((NS, entry))).count())
            .sum();
        let last_len = node
            .children()
            .filter(|c| c.has_tag_name((NS, entry)))
            .count();
        let before = node
            .children()
            .find(|c| c.has_tag_name((NS, "extLst")))
            .map(|c| c.range().start);
        (
            total_prior,
            insert_child(xml, node, before, fragment, Some(last_len + 1)),
        )
    } else {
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
            format!("<{container} xmlns=\"{NS}\"{name} count=\"1\">{fragment}</{container}>");
        (0, insert_child(xml, root, before, fragment, None))
    };
    apply_edits(xml, edits);
    Ok(index)
}

/// Ensure an existing `xl/metadata.xml` contains a standalone `XLDAPR` `cellMetadata` record
/// (preserving existing `XLRICHVALUE` / `valueMetadata` / `extLst` untouched) and return its
/// 1-based `cm` index.
pub(super) fn ensure_dynamic_metadata(meta_xml: &mut String) -> Result<u32> {
    if let Some(cm) = read_indices_from_xml(meta_xml, true)?.into_iter().min() {
        return Ok(cm);
    }

    let doc = Document::parse(meta_xml)?;
    let root = doc.root_element();
    ensure!(
        root.has_tag_name((NS, "metadata")),
        "无效的工作簿元数据根节点"
    );
    let existing_type = root
        .children()
        .find(|n| n.has_tag_name((NS, "metadataTypes")))
        .and_then(|n| {
            n.children()
                .filter(|c| c.has_tag_name((NS, "metadataType")))
                .position(|c| c.unqualified_attr("name") == Some("XLDAPR"))
        });
    let existing_future = root
        .children()
        .filter(|n| n.has_tag_name((NS, "futureMetadata")) && n.unqualified_attr("name") == Some("XLDAPR"))
        .flat_map(|n| n.children().filter(|c| c.has_tag_name((NS, "bk"))))
        .enumerate()
        .find(|(_, bk)| {
            standalone_dynamic(*bk)
                && bk.descendants().any(|p| {
                    p.has_tag_name((XDA, "dynamicArrayProperties"))
                        && matches!(p.unqualified_attr("fDynamic"), Some("1" | "true"))
                })
        })
        .map(|(i, _)| i);
    drop(doc);

    let t = match existing_type {
        Some(i) => i + 1,
        None => {
            append_metadata_record(
                meta_xml,
                "metadataTypes",
                None,
                "metadataType",
                format!(
                    r#"<metadataType xmlns="{NS}" name="XLDAPR" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1" cellMeta="1"/>"#
                ),
            )? + 1
        }
    };
    let f = match existing_future {
        Some(i) => i,
        None => append_metadata_record(
            meta_xml,
            "futureMetadata",
            Some("XLDAPR"),
            "bk",
            format!(
                r#"<bk xmlns="{NS}"><extLst><ext uri="{{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}}"><xda:dynamicArrayProperties xmlns:xda="{XDA}" fDynamic="1" fCollapsed="0"/></ext></extLst></bk>"#
            ),
        )?,
    };
    let cm = u32::try_from(
        append_metadata_record(
            meta_xml,
            "cellMetadata",
            None,
            "bk",
            format!(r#"<bk xmlns="{NS}"><rc t="{t}" v="{f}"/></bk>"#),
        )? + 1,
    )?;
    Ok(cm)
}

pub(super) fn area(key: crate::CellRef, (h, w): (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    let last_row = key.row.checked_add(h.saturating_sub(1))?;
    let last_col = key.col.checked_add(w.saturating_sub(1))?;
    (last_row < crate::sync::MAX_ROWS && last_col < crate::sync::MAX_COLS)
        .then_some((key.row, key.col, last_row, last_col))
}

pub(super) fn reference(rect: (u32, u32, u32, u32)) -> String {
    if (rect.0, rect.1) == (rect.2, rect.3) {
        crate::model::cell_name(rect.0, rect.1)
    } else {
        crate::arr::a1_range(rect)
    }
}

pub(super) fn declare(xml: &mut String, part: &str) -> Result<()> {
    if part == RELS {
        use crate::package_rels as rels;
        let known = rels::parse(xml)?;
        ensure!(!known.iter().any(|rel| rel.kind == REL), "工作簿已引用元数据");
        let id = rels::next_id(known.iter().map(|rel| rel.id.as_str()));
        *xml = rels::append(xml, &[rels::Rel::new(id, REL, "metadata.xml")])?;
        return Ok(());
    }
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    ensure!(root.tag_name().name() == "Types", "元数据清单无效");
    let bounds = root.range();
    let root_slice = &xml[bounds.clone()];
    let root_qname = root_slice
        .strip_prefix('<')
        .and_then(|s| s.split(|c: char| c.is_whitespace() || c == '>' || c == '/').next())
        .filter(|s| !s.is_empty())
        .context("元数据清单无效")?;
    let pfx = root_qname
        .split_once(':')
        .map(|(p, _)| format!("{p}:"))
        .unwrap_or_default();
    ensure!(
        !root.children().any(|r| r.unqualified_attr("PartName") == Some("/xl/metadata.xml")),
        "元数据类型已占用"
    );
    let record = format!("<{pfx}Override PartName=\"/xl/metadata.xml\" ContentType=\"{TYPE}\"/>");
    if root_slice.ends_with("/>") {
        let replacement = format!(">{record}</{root_qname}>");
        xml.replace_range(bounds.end - 2..bounds.end, &replacement);
    } else {
        let close_tag = format!("</{root_qname}");
        let rel = root_slice
            .rfind(&close_tag)
            .or_else(|| root_slice.rfind("</"))
            .context("元数据清单无效")?;
        xml.insert_str(bounds.start + rel, &record);
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn indices(zip: &mut zip::ZipArchive<File>, rels: &[u8]) -> Result<HashSet<u32>> {
    read_indices(zip,rels,false)
}

fn standalone_dynamic(block: roxmltree::Node<'_, '_>) -> bool {
    let mut node = block;
    for (ns,name) in [(NS,"extLst"),(NS,"ext"),(XDA,"dynamicArrayProperties")] {
        let mut children = node.children().filter(|n| n.is_element());
        let Some(child) = children.next() else { return false };
        if children.next().is_some() || !child.has_tag_name((ns,name)) { return false; }
        node = child;
    }
    !node.children().any(|n| n.is_element()) &&
        node.attributes().all(|a| a.namespace().is_none() && matches!(a.name(),"fDynamic" | "fCollapsed")) &&
        matches!(node.unqualified_attr("fCollapsed"),None | Some("0" | "false"))
}

fn read_indices_from_xml(body: &str, standalone: bool) -> Result<HashSet<u32>> {
    let mut result = HashSet::new();
    let doc = Document::parse(body)?;
    let root = doc.root_element();
    let child = |n| root.children().find(|e| e.has_tag_name((NS, n)));
    let (Some(types), Some(cells)) = (child("metadataTypes"), child("cellMetadata")) else {
        return Ok(result);
    };
    let Some(t) = types
        .children()
        .filter(|n| n.has_tag_name((NS, "metadataType")))
        .position(|n| n.unqualified_attr("name") == Some("XLDAPR"))
    else {
        return Ok(result);
    };
    let dynamic: HashSet<_> = root
        .children()
        .filter(|n| n.has_tag_name((NS, "futureMetadata")) && n.unqualified_attr("name") == Some("XLDAPR"))
        .flat_map(|n| n.children().filter(|n| n.has_tag_name((NS, "bk"))))
        .enumerate()
        .filter(|(_, n)| {
            (!standalone || standalone_dynamic(*n)) && n.descendants().any(|p| {
                p.has_tag_name((XDA, "dynamicArrayProperties"))
                    && matches!(p.unqualified_attr("fDynamic"), Some("1" | "true"))
            })
        })
        .map(|(i, _)| i)
        .collect();
    for (i, block) in cells
        .children()
        .filter(|n| n.has_tag_name((NS, "bk")))
        .enumerate()
    {
        if standalone && (block.attributes().len() != 0 || block.children().filter(|r| r.is_element()).count() != 1) {
            continue;
        }
        if block.children().any(|r| {
            r.has_tag_name((NS, "rc"))
                && (!standalone || (r.attributes().len() == 2 && !r.children().any(|child| child.is_element())))
                && r.unqualified_attr("t").and_then(|a| a.parse().ok()) == Some(t + 1)
                && r.unqualified_attr("v")
                    .and_then(|a| a.parse::<usize>().ok())
                    .is_some_and(|v| dynamic.contains(&v))
        }) {
            result.insert(u32::try_from(i + 1)?);
        }
    }
    Ok(result)
}

fn read_indices<R: std::io::Read + std::io::Seek>(zip: &mut zip::ZipArchive<R>, rels: &[u8], standalone: bool) -> Result<HashSet<u32>> {
    let Some(part) = part_path_from_rels(&super::patch_xml_text(rels, RELS)?) else {
        return Ok(HashSet::new());
    };
    let body = super::read_zip_text(zip, &part)?;
    read_indices_from_xml(&body, standalone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn mixed_metadata_resolves_the_dynamic_type_and_future_block_at_their_actual_indexes() {
        let metadata = format!(
            r#"<metadata xmlns="{NS}" xmlns:xda="{XDA}"><metadataTypes count="2"><metadataType name="XLRICHVALUE"/><metadataType name="XLDAPR"/></metadataTypes><futureMetadata name="XLDAPR" count="2"><bk><extLst><ext><xda:dynamicArrayProperties fDynamic="0"/></ext></extLst></bk><bk><extLst><ext><xda:dynamicArrayProperties fDynamic="1"/></ext></extLst></bk></futureMetadata><cellMetadata count="3"><bk><rc t="1" v="0"/></bk><bk><rc t="2" v="1"/></bk><bk><rc t="2" v="0"/></bk></cellMetadata></metadata>"#
        );
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
        zip.start_file(
            "xl/custom/meta1.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(metadata.as_bytes()).unwrap();
        zip.finish().unwrap();
        let rels = format!(
            r#"<Relationships><Relationship Id="rId9" Type="{REL}" Target="custom/meta1.xml"/></Relationships>"#
        );
        let mut zip = zip::ZipArchive::new(tmp.reopen().unwrap()).unwrap();
        assert_eq!(
            indices(&mut zip, rels.as_bytes()).unwrap(),
            HashSet::from([2])
        );
        assert_eq!(read_indices(&mut zip,rels.as_bytes(),true).unwrap(),HashSet::from([2]));
    }

    #[test]
    fn metadata_counts_and_dynamic_indices_ignore_extension_attributes() {
        let mut meta = format!(r#"<metadata xmlns="{NS}" xmlns:v="urn:other">
            <metadataTypes v:count="9" count="1"><metadataType v:name="XLDAPR" name="XLRICHVALUE"/></metadataTypes>
            <futureMetadata v:name="XLDAPR" name="XLRICHVALUE" count="1"><bk/></futureMetadata>
            <cellMetadata v:count="10" count="1"><bk><rc v:t="2" t="1" v="0"/></bk></cellMetadata>
        </metadata>"#);
        let slot = ensure_dynamic_metadata(&mut meta).unwrap();
        assert_eq!(slot, 2);
        let doc = Document::parse(&meta).unwrap();
        for (tag, vendor) in [("metadataTypes", "9"), ("cellMetadata", "10")] {
            let parent = doc.root_element().children().find(|c| c.has_tag_name((NS, tag))).unwrap();
            assert_eq!(parent.attribute(("urn:other", "count")), Some(vendor));
            assert_eq!(parent.attributes().find(|a| a.name() == "count" && a.namespace().is_none()).unwrap().value(), "2");
        }
        assert_eq!(read_indices_from_xml(&meta, false).unwrap(), HashSet::from([2]));
        assert_eq!(ensure_dynamic_metadata(&mut meta).unwrap(), 2);
    }

    #[test]
    fn h18_ensure_dynamic_metadata_appends_xldapr_preserving_xlrichvalue() {
        let mut meta = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><metadata xmlns="{NS}"><metadataTypes count="1"><metadataType name="XLRICHVALUE" minSupportedVersion="120000"/></metadataTypes><futureMetadata name="XLRICHVALUE" count="1"><bk><extLst><ext uri="{{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}}"><rvb xmlns="http://schemas.microsoft.com/office/spreadsheetml/2017/richdata" i="0"/></ext></extLst></bk></futureMetadata><valueMetadata count="1"><bk><rc t="1" v="0"/></bk></valueMetadata></metadata>"#
        );
        let cm = ensure_dynamic_metadata(&mut meta).expect("inject XLDAPR");
        assert_eq!(cm, 1);
        assert!(meta.contains("XLRICHVALUE"));
        assert!(meta.contains("XLDAPR"));
        // CT_Metadata schema order: cellMetadata MUST precede valueMetadata.
        let cell_pos = meta.find("<cellMetadata").expect("cellMetadata present");
        let val_pos = meta.find("<valueMetadata").expect("valueMetadata present");
        assert!(cell_pos < val_pos, "cellMetadata must precede valueMetadata: {meta}");
        assert_eq!(
            read_indices_from_xml(&meta, true).unwrap(),
            HashSet::from([1])
        );
        // Second call is idempotent and returns the same cm index.
        let before = meta.clone();
        assert_eq!(ensure_dynamic_metadata(&mut meta).unwrap(), 1);
        assert_eq!(meta, before);
    }

    #[test]
    fn l1_declare_supports_prefixed_and_self_closing_manifests() {
        // 1) Namespace-prefixed <r:Relationships>
        let mut rels_pfx = r#"<?xml version="1.0" encoding="UTF-8"?>
<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships"><r:Relationship Id="rId1" Type="http://example.com/ws" Target="worksheets/sheet1.xml"/></r:Relationships>"#.to_string();
        declare(&mut rels_pfx, RELS).unwrap();
        assert!(rels_pfx.contains("<r:Relationship Id=\"rId2\""), "{rels_pfx}");
        let doc = Document::parse(&rels_pfx).expect("prefixed rels must parse");
        assert!(doc.root_element().children().any(|n| n.attribute("Type") == Some(REL)));

        // 2) Self-closing prefixed <r:Relationships .../>
        let mut rels_empty = r#"<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships"/>"#.to_string();
        declare(&mut rels_empty, RELS).unwrap();
        assert!(rels_empty.contains("<r:Relationship Id=\"rId1\""), "{rels_empty}");
        assert!(rels_empty.ends_with("</r:Relationships>"), "{rels_empty}");
        Document::parse(&rels_empty).expect("expanded self-closing rels must parse");

        // 3) Namespace-prefixed <ct:Types>
        let mut ct_pfx = r#"<?xml version="1.0" encoding="UTF-8"?>
<ct:Types xmlns:ct="http://schemas.openxmlformats.org/package/2006/content-types"><ct:Default Extension="xml" ContentType="application/xml"/></ct:Types>"#.to_string();
        declare(&mut ct_pfx, TYPES).unwrap();
        assert!(ct_pfx.contains("<ct:Override PartName=\"/xl/metadata.xml\""), "{ct_pfx}");
        Document::parse(&ct_pfx).expect("prefixed Types must parse");

        // 4) Self-closing <ct:Types .../>
        let mut ct_empty = r#"<ct:Types xmlns:ct="http://schemas.openxmlformats.org/package/2006/content-types"/>"#.to_string();
        declare(&mut ct_empty, TYPES).unwrap();
        assert!(ct_empty.contains("<ct:Override PartName=\"/xl/metadata.xml\""), "{ct_empty}");
        assert!(ct_empty.ends_with("</ct:Types>"), "{ct_empty}");
        Document::parse(&ct_empty).expect("expanded self-closing Types must parse");

        // 5) Invalid root tag still rejected.
        let mut invalid = "<Other/>".to_string();
        assert!(declare(&mut invalid, RELS).is_err());
        assert!(declare(&mut invalid, TYPES).is_err());
    }
}
