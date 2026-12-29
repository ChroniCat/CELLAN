//! XML 片段的词法边界取自原文，前缀绑定取自完整部件中的节点。
use anyhow::{Context, Result};
use roxmltree::Node;

/// XML default namespaces apply to elements only. roxmltree's string lookup
/// matches the local name in *any* namespace, including vendor extensions.
/// Use the same exact selector to read an attribute and to edit its byte range.
pub(crate) trait UnqualifiedAttrs<'a, 'i: 'a> {
    fn unqualified_attr_node(&self, name: &str) -> Option<roxmltree::Attribute<'a, 'i>>;

    fn unqualified_attr(&self, name: &str) -> Option<&'a str> {
        self.unqualified_attr_node(name).map(|attr| attr.value())
    }
}

impl<'a, 'i: 'a> UnqualifiedAttrs<'a, 'i> for Node<'a, 'i> {
    fn unqualified_attr_node(&self, name: &str) -> Option<roxmltree::Attribute<'a, 'i>> {
        self.attributes().find(|attr| attr.name() == name && attr.namespace().is_none())
    }
}

pub(crate) const XDR: &str = "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing";
pub(crate) const DRAWING: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
pub(crate) const MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

/// 只认 workbook 的直接 sheets。扩展可以嵌套同名清单。
pub(crate) fn sheet_list<'a, 'i>(doc: &'a roxmltree::Document<'i>) -> Result<Node<'a, 'i>> {
    let root = doc.root_element();
    let namespace = root.tag_name().namespace();
    anyhow::ensure!(root.has_tag_name("workbook") && matches!(namespace, None
        | Some("http://schemas.openxmlformats.org/spreadsheetml/2006/main")
        | Some("http://purl.oclc.org/ooxml/spreadsheetml/main")), "无法确认工作簿命名空间");
    let mut parents = root.children().filter(|n| {
        n.has_tag_name("sheets") && n.tag_name().namespace() == namespace
    });
    let parent = parents.next().context("工作簿缺失 sheets")?;
    anyhow::ensure!(parents.next().is_none(), "工作簿包含多个 sheets");
    Ok(parent)
}

pub(crate) fn sheet_nodes<'a, 'i>(parent: Node<'a, 'i>) -> impl DoubleEndedIterator<Item = Node<'a, 'i>> {
    parent.children().filter(move |node| node.has_tag_name("sheet")
        && node.tag_name().namespace() == parent.tag_name().namespace())
}

pub(crate) fn sheet_names(doc: &roxmltree::Document<'_>) -> Vec<String> {
    let Ok(parent) = sheet_list(doc) else { return Vec::new() };
    sheet_nodes(parent).filter_map(|n| n.unqualified_attr("name").map(str::to_owned)).collect()
}

pub(crate) const OFFICE_RELS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub(crate) const STRICT_RELS: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships";

pub(crate) fn is_office_rels_ns(uri: &str) -> bool {
    matches!(uri, OFFICE_RELS | STRICT_RELS)
}

pub(crate) fn spreadsheet_rels(parent: Node<'_, '_>) -> &'static str {
    if parent.tag_name().namespace() == Some("http://purl.oclc.org/ooxml/spreadsheetml/main") {
        STRICT_RELS
    } else {
        OFFICE_RELS
    }
}

/// A vendor's id can precede r:id. Read the value and its source span from the same attribute.
pub(crate) fn office_rid_attr<'a, 'i>(node: Node<'a, 'i>) -> Option<roxmltree::Attribute<'a, 'i>> {
    let mut ids = node.attributes().filter(|a| a.name() == "id"
        && a.namespace().is_some_and(is_office_rels_ns));
    let attr = ids.next()?;
    (!attr.value().is_empty() && ids.next().is_none()).then_some(attr)
}

pub(crate) fn sheet_rid<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    office_rid_attr(node).map(|attr| attr.value())
}

/// 旧版在带前缀的 OPC 根节点下写过无前缀、无命名空间的空元素。
/// 只有对应的工作表、关系和目标部件均能确认时才补齐父前缀。
pub(crate) fn qualify_legacy_children(
    xml: &str, namespace: &str, root_name: &str, local: &str,
    owned: impl Fn(Node<'_, '_>) -> bool,
) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    anyhow::ensure!(root.has_tag_name((namespace, root_name)), "未识别的 {root_name} 部件");
    let prefix = tag_prefix(&xml[root.range()]);
    if prefix.is_empty() {
        return Ok(None);
    }
    let mut out = String::new();
    let mut cursor = 0;
    for node in root.children().filter(|node| {
        node.has_tag_name(local) && node.tag_name().namespace().is_none() && !node.has_children()
            && node.lookup_namespace_uri(prefix.strip_suffix(':')) == Some(namespace)
    }) {
        if !owned(node) { continue }
        let range = node.range();
        let raw = &xml[range.clone()];
        if !raw.ends_with("/>") || raw.contains("xmlns") { continue }
        let at = range.start + 1;
        out.push_str(&xml[cursor..at]);
        out.push_str(prefix);
        cursor = at;
    }
    if cursor == 0 { return Ok(None) }
    out.push_str(&xml[cursor..]);
    Ok(Some(out))
}

pub(crate) fn is_anchor(node: Node<'_, '_>, xdr: &str) -> bool {
    node.tag_name().namespace() == Some(xdr)
        && matches!(node.tag_name().name(), "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor")
}

pub(crate) fn drawing_main(xdr: &str) -> Option<&'static str> {
    match xdr {
        XDR => Some(DRAWING),
        "http://purl.oclc.org/ooxml/drawingml/spreadsheetDrawing" => {
            Some("http://purl.oclc.org/ooxml/drawingml/main")
        }
        _ => None,
    }
}

pub(crate) fn child<'a, 'input>(
    parent: Node<'a, 'input>,
    local: &str,
) -> Option<Node<'a, 'input>> {
    parent.children().find(|n| n.is_element()
        && n.tag_name().namespace() == parent.tag_name().namespace()
        && n.tag_name().name() == local)
}

/// 读取标量子节点的逻辑文本。单段文本保持借用，混合 CDATA、引用和注释时只解码一次。
pub(crate) fn simple_text<'i>(
    mut read: impl FnMut() -> std::result::Result<quick_xml::events::Event<'i>, quick_xml::Error>,
) -> Result<std::borrow::Cow<'i, str>> {
    use quick_xml::events::Event;
    use std::borrow::Cow;
    let mut text = Cow::Borrowed("");
    loop {
        let next = match read()? {
            Event::Text(t) if !t.as_ref().contains('\r') => t.into_inner(),
            Event::CData(t) if !AsRef::<str>::as_ref(&t).contains('\r') => t.into_inner(),
            Event::Text(t) => Cow::Owned(t.xml10_content().into_owned()),
            Event::CData(t) => Cow::Owned(t.xml10_content().into_owned()),
            Event::GeneralRef(e) => {
                let s = crate::model::resolve_entity(e.as_ref().as_ref());
                anyhow::ensure!(!s.is_empty(), "无效 XML 实体");
                Cow::Owned(s)
            }
            Event::End(_) => return Ok(text),
            Event::Comment(_) | Event::PI(_) => continue,
            _ => anyhow::bail!("元素文本未正常结束"),
        };
        if text.is_empty() {
            text = next;
        } else {
            text.to_mut().push_str(&next);
        }
    }
}

pub(crate) type Edit = (std::ops::Range<usize>, String);

pub(crate) fn collect_text_token_edits(
    xml: &str,
    node: roxmltree::Node,
    new_text: &str,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    // roxmltree coalesces adjacent text and CDATA. Use XML token byte spans
    // so character entities, split CDATA and intervening comments stay valid.
    let range = node.range();
    let mut reader = quick_xml::Reader::from_str(&xml[range.clone()]);
    let mut replacement = Some(crate::xml_text::text(new_text));
    loop {
        let start = range.start + reader.buffer_position() as usize;
        match reader.read_event()? {
            quick_xml::events::Event::Text(_)
            | quick_xml::events::Event::CData(_)
            | quick_xml::events::Event::GeneralRef(_) => {
                let end = range.start + reader.buffer_position() as usize;
                edits.push((start..end, replacement.take().unwrap_or_default()));
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    Ok(())
}

/// Refill only matched, direct native-object slots in their original parent. Unmatched
/// slots are deleted; all unrelated siblings and whitespace stay at the same boundary.
/// Each source slot contributes at most once. New objects use the existing append path.
pub(crate) fn drawing_slots(
    xml: &str,
    slots: &[std::ops::Range<usize>],
    mut wanted: Vec<(usize, String)>,
) -> String {
    let mut active = wanted.iter().map(|(start, _)| *start).collect::<Vec<_>>();
    active.sort_unstable();
    let mut pieces = wanted.drain(..).map(|(_, text)| text);
    let mut beyond = active.into_iter().peekable();
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0;
    for range in slots {
        out.push_str(&xml[cursor..range.start]);
        if beyond.next_if_eq(&range.start).is_some() {
            out.push_str(&pieces.next().expect("one fragment per matched slot"));
        }
        cursor = range.end;
    }
    debug_assert!(beyond.next().is_none() && pieces.next().is_none());
    out.push_str(&xml[cursor..]);
    out
}

/// 编辑区间均来自同一份完整部件。截取待重排片段时，不能失去原始字节坐标。
pub(crate) fn edited_fragment(
    xml: &str,
    range: std::ops::Range<usize>,
    mut edits: Vec<Edit>,
) -> Result<String> {
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = String::with_capacity(range.len());
    let mut cursor = range.start;
    for (r, text) in edits {
        anyhow::ensure!(cursor <= r.start && r.start <= r.end && r.end <= range.end,
            "绘图修改区间超出元素或相互重叠");
        out.push_str(&xml[cursor..r.start]);
        out.push_str(&text);
        cursor = r.end;
    }
    out.push_str(&xml[cursor..range.end]);
    Ok(out)
}

pub(crate) fn set_number(
    xml: &str,
    node: Node<'_, '_>,
    name: &str,
    value: i64,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    if let Some(attr) = node.unqualified_attr_node(name) {
        if attr.value().trim().parse::<i64>().ok() != Some(value) {
            edits.push((attr.range_value(), value.to_string()));
        }
    } else {
        let gt = open_tag_end(xml, node.range().start)?;
        let pos = gt - usize::from(xml.as_bytes()[gt - 1] == b'/');
        edits.push((pos..pos, format!(r#" {name}="{value}""#)));
    }
    Ok(())
}

/// 已确认元素原文的限定名，不含 `<`、空白或结束标记。
pub(crate) fn tag_qname(element: &str) -> &str {
    element.strip_prefix('<').unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next().unwrap_or_default()
}

/// 原元素的词法前缀，带冒号。无前缀时沿用默认命名空间。
pub(crate) fn tag_prefix(element: &str) -> &str {
    let name = tag_qname(element);
    name.find(':').map_or("", |i| &name[..=i])
}

pub(crate) fn open_tag_end(xml: &str, start: usize) -> Result<usize> {
    crate::patch::open_tag_end(xml, start).context("XML 开始标签未闭合")
}

/// 选择在声明点和使用点均有效的显式前缀。属性和 Ignorable 不能使用
/// 默认命名空间。返回的布尔值表示需要在声明点增加 xmlns。
pub(crate) fn prefix_for(
    root: Node<'_, '_>,
    at: Node<'_, '_>,
    uri: &str,
    preferred: &str,
) -> (String, bool) {
    for binding in root.namespaces() {
        if binding.uri() == uri && let Some(p) = binding.name()
            && at.lookup_namespace_uri(Some(p)) == Some(uri)
        {
            return (p.to_owned(), false);
        }
    }
    let mut name = preferred.to_owned();
    let mut n = 1;
    while root.lookup_namespace_uri(Some(&name)).is_some()
        || at.lookup_namespace_uri(Some(&name)).is_some_and(|bound| bound != uri)
    {
        name = format!("{preferred}{n}");
        n += 1;
    }
    (name, true)
}
