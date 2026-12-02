use anyhow::{Context, Result};
use roxmltree::Document;
use std::collections::HashMap;
use std::path::Path;

use crate::pivot_engine::ValueFieldExt;

#[derive(Default)]
pub(crate) struct PivotStyles {
    pub(crate) default_style: Option<String>,
    formats: HashMap<u32, String>,
}

impl PivotStyles {
    pub(crate) fn read(xml: &[u8]) -> Result<Self> {
        let doc = Document::parse(std::str::from_utf8(xml)?)?;
        let mut styles = Self::default();
        for node in doc.root_element().children() {
            if node.has_tag_name("tableStyles") {
                styles.default_style = node
                    .attribute("defaultPivotStyle")
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            } else if node.has_tag_name("numFmts") {
                for fmt in node.children().filter(|n| n.has_tag_name("numFmt")) {
                    if let (Some(id), Some(code)) = (
                        fmt.attribute("numFmtId").and_then(|s| s.parse().ok()),
                        fmt.attribute("formatCode"),
                    ) {
                        styles.formats.insert(id, code.to_owned());
                    }
                }
            }
        }
        Ok(styles)
    }

    pub(crate) fn code(&self, id: u32) -> Option<String> {
        self.formats.get(&id).cloned().or_else(|| {
            let id = u16::try_from(id).ok()?;
            crate::xls_style::builtin_format(id)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    }
}

pub(super) struct FormatBindings {
    pub(super) ids: Vec<Option<u32>>,
    pub(super) replacement: Option<(String, Vec<u8>)>,
}

/// Styles can be appended to an existing workbook, so resolve the real IDs in its
/// saved stylesheet. A field with no visible values may need a new number format.
pub(super) fn bind(
    path: &Path,
    workbook_rels: &[u8],
    fields: &[ValueFieldExt],
) -> Result<FormatBindings> {
    let mut bindings = FormatBindings {
        ids: Vec::new(),
        replacement: None,
    };
    if !fields
        .iter()
        .any(|f| f.num_format.as_deref().is_some_and(|s| !s.is_empty()))
    {
        return Ok(bindings);
    }
    let rels = Document::parse(std::str::from_utf8(workbook_rels)?)?;
    let target = rels
        .root_element()
        .children()
        .find(|n| {
            n.attribute("Type")
                .is_some_and(|ty| ty.ends_with("/styles"))
                && n.attribute("TargetMode") != Some("External")
        })
        .and_then(|n| n.attribute("Target"))
        .context("透视表值字段缺少样式表关系")?;
    let part = super::resolve_target("xl/workbook.xml", target)?;
    let xml = String::from_utf8(
        crate::xlsx::read_part(path, &part).context("无法读取透视表值字段样式")?,
    )?;
    let styles = PivotStyles::read(xml.as_bytes())?;
    let mut by_code: HashMap<&str, u32> = styles
        .formats
        .iter()
        .map(|(&id, code)| (code.as_str(), id))
        .collect();
    let mut next = styles.formats.keys().max().copied().unwrap_or(163).max(163);
    let mut added = Vec::new();
    for field in fields {
        let Some(code) = field.num_format.as_deref().filter(|f| !f.is_empty()) else {
            bindings.ids.push(None);
            continue;
        };
        let id = if code.eq_ignore_ascii_case("General") {
            0
        } else if let Some(&id) = by_code.get(code) {
            id
        } else if let Some(id) =
            (1..=49).find(|&i| crate::xls_style::builtin_format(i) == Some(code))
        {
            u32::from(id)
        } else {
            next = next
                .checked_add(1)
                .context("工作簿的自定义数字格式编号已用尽")?;
            by_code.insert(code, next);
            added.push((next, code));
            next
        };
        bindings.ids.push(Some(id));
    }
    if !added.is_empty() {
        let doc = Document::parse(&xml)?;
        let root = doc.root_element();
        let existing = root.children().find(|n| n.has_tag_name("numFmts"));
        let count = existing.map_or(0, |n| {
            n.children().filter(|c| c.has_tag_name("numFmt")).count()
        }) + added.len();
        let mut additions = String::new();
        for (id, code) in added {
            use std::fmt::Write;
            write!(
                additions,
                r#"<numFmt xmlns="{}" numFmtId="{id}" formatCode="{}"/>"#,
                super::MAIN_NS,
                super::esc(code)
            )?;
        }
        let mut updated = xml.clone();
        if let Some(section) = existing {
            // Keep prefixes, attributes and existing definitions verbatim. Apply the
            // later insertion first so the count attribute keeps its original offset.
            let range = section.range();
            let empty = xml[..range.end].ends_with("/>");
            let mut pos = if empty {
                range.end - 2
            } else {
                xml[..range.end].rfind("</").context("无效的数字格式定义")?
            };
            if empty {
                let start = &xml[range.start + 1..pos];
                let tag = start
                    .split_whitespace()
                    .next()
                    .context("缺少数字格式节点")?;
                updated.replace_range(pos..range.end, &format!(">{additions}</{tag}>"));
            } else {
                updated.insert_str(pos, &additions);
            }
            if let Some(attr) = section.attribute_node("count") {
                updated.replace_range(attr.range_value(), &count.to_string());
            } else {
                pos = range.start
                    + 1
                    + xml[range.start + 1..]
                        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
                        .context("缺少数字格式节点")?;
                updated.insert_str(pos, &format!(r#" count="{count}""#));
            }
        } else {
            let insertion = root
                .children()
                .find(|n| n.is_element())
                .map(|n| n.range().start)
                .or_else(|| xml[..root.range().end].rfind("</"))
                .context("无效的工作簿样式表")?;
            updated.insert_str(
                insertion,
                &format!(
                    r#"<numFmts xmlns="{}" count="{count}">{additions}</numFmts>"#,
                    super::MAIN_NS
                ),
            );
        }
        bindings.replacement = Some((part, updated.into_bytes()));
    }
    Ok(bindings)
}
