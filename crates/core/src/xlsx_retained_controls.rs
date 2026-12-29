//! A cache attaches to the workbook, but the corresponding slicer/timeline
//! and its drawing live on the worksheet. Recover just these removed entries,
//! never the whole workbook directory, an earlier grid or the surviving chart.
use super::{BOOK, Plan, Reader, add_link, delta, links, native, read_zip_text, rels, xml_scope};
use crate::xml_scope::UnqualifiedAttrs;
use anyhow::{Context, Result, ensure};
use roxmltree::{Document, Node};
use std::collections::{HashMap, HashSet};

const SLICER: &str = "http://schemas.microsoft.com/office/2007/relationships/slicer";
const TIMELINE: &str = "http://schemas.microsoft.com/office/2011/relationships/timeline";
const CACHE: &str = "http://schemas.microsoft.com/office/2007/relationships/slicerCache";
const TIME_CACHE: &str = "http://schemas.microsoft.com/office/2011/relationships/timelineCache";
const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
const X15: &str = "http://schemas.microsoft.com/office/spreadsheetml/2010/11/main";
const XSL: &str = "http://schemas.microsoft.com/office/drawing/2010/slicer";
const XTL: &str = "http://schemas.microsoft.com/office/drawing/2012/timeslicer";

#[derive(Debug)]
struct Item {
    part: String,
    link: rels::Rel,
    uri: String,
    tag: (&'static str, &'static str),
    ext: String,
}

impl Item {
    fn read(
        xml: &str,
        part: String,
        link: rels::Rel,
        ns: &'static str,
        leaf: &'static str,
    ) -> Result<Self> {
        let d = Document::parse(xml)?;
        let root = d.root_element();
        let list = xml_scope::child(root, "extLst").context("控件登记缺失")?;
        let mut items = list.children().filter(|e| {
            e.has_tag_name("ext")
                && e.tag_name().namespace() == root.tag_name().namespace()
                && e.descendants().any(|n| {
                    n.has_tag_name((ns, leaf)) && xml_scope::sheet_rid(n) == Some(&link.id)
                })
        });
        let item = items.next().context("控件关系未登记")?;
        ensure!(
            items.next().is_none()
                && item
                    .descendants()
                    .filter(|n| xml_scope::sheet_rid(*n).is_some())
                    .count()
                    == 1,
            "混合的控件登记不可单独恢复"
        );
        Ok(Self {
            part,
            link,
            uri: item
                .unqualified_attr("uri")
                .context("控件登记缺少标识")?
                .to_owned(),
            tag: (ns, leaf),
            ext: xml[item.range()].to_owned(),
        })
    }
}

fn attach_items(xml: &str, items: &[Item]) -> Result<String> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let list = xml_scope::child(root, "extLst").context("当前缺少控件扩展列表")?;
    let mut raw = String::new();
    for item in items {
        ensure!(
            !list
                .children()
                .any(|n| n.is_element() && n.unqualified_attr("uri") == Some(&item.uri)),
            "原控件登记已被占用"
        );
        raw.push_str(&item.ext);
    }
    let joined = crate::patch::append_to_node(xml, list, &raw)?;
    let check = Document::parse(&joined)?;
    let list = xml_scope::child(check.root_element(), "extLst").context("控件扩展列表丢失")?;
    for item in items {
        ensure!(
            list.children().any(|ext| {
                ext.has_tag_name("ext")
                    && ext.tag_name().namespace() == list.tag_name().namespace()
                    && ext.unqualified_attr("uri") == Some(&item.uri)
                    && ext.descendants().any(|n| {
                        n.has_tag_name(item.tag) && xml_scope::sheet_rid(n) == Some(&item.link.id)
                    })
            }),
            "扩展关系前缀已变化"
        );
    }
    Ok(joined)
}

type Stamp = [u8; 32];

fn stamp(s: &str) -> Stamp {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes()).into()
}

fn identity<'a, 'i>(node: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    node.descendants()
        .find(|n| n.has_tag_name((xml_scope::XDR, "cNvPr")))
}

// A position is before a particular surviving object. Unlike an ordinal,
// this remains valid if the survivor moved, or a new sibling was inserted.
fn sibling(xml: &str, node: Node<'_, '_>) -> Stamp {
    stamp(&xml[identity(node).unwrap_or(node).range()])
}

#[derive(Debug)]
struct SavedDrawing {
    part: String,
    link: rels::Rel,
    scope: Vec<(Option<String>, String)>,
    ids: HashSet<String>,
    before: HashMap<Stamp, String>,
    tail: String,
}

impl SavedDrawing {
    fn restore(&self, zip: &mut Reader) -> Result<String> {
        let base = read_zip_text(zip, &self.part)?;
        let doc = Document::parse(&base)?;
        let root = doc.root_element();
        ensure!(
            root.has_tag_name((xml_scope::XDR, "wsDr")),
            "绘图根元素异常"
        );
        // Raw control fragments may use prefixes declared only on wsDr.
        ensure!(
            self.scope
                .iter()
                .all(|(prefix, uri)| root.lookup_namespace_uri(prefix.as_deref())
                    == Some(uri.as_str())),
            "控件绘图命名空间已变化"
        );
        ensure!(
            !root
                .descendants()
                .any(|n| n.has_tag_name((xml_scope::XDR, "cNvPr"))
                    && n.unqualified_attr("id")
                        .is_some_and(|id| self.ids.contains(id))),
            "原绘图编号已被占用"
        );
        let mut edits = Vec::new();
        if !self.before.is_empty() {
            let mut seen = HashSet::new();
            for node in root.children().filter(|n| n.is_element()) {
                let key = sibling(&base, node);
                if let Some(raw) = self.before.get(&key) {
                    ensure!(seen.insert(key), "原控件相邻对象不唯一");
                    let pos = node.range().start;
                    edits.push((pos..pos, raw.clone()));
                }
            }
            ensure!(seen.len() == self.before.len(), "无法定位原控件的相邻对象");
        }
        let out = xml_scope::edited_fragment(&base, 0..base.len(), edits)?;
        let check = Document::parse(&out)?;
        if self.tail.is_empty() {
            return Ok(out);
        }
        let joined = crate::patch::append_to_node(&out, check.root_element(), &self.tail)?;
        Document::parse(&joined)?;
        Ok(joined)
    }
}

#[derive(Debug, Default)]
pub(super) struct Controls {
    caches: Vec<Item>,
    visible: Vec<Item>,
    labels: Vec<(String, String)>,
    drawing: Option<SavedDrawing>,
}

impl Controls {
    pub(super) fn targets(&self) -> impl Iterator<Item = &str> {
        self.caches
            .iter()
            .chain(&self.visible)
            .map(|i| i.part.as_str())
    }

    pub(super) fn read(
        zip: &mut Reader,
        sheet: &str,
        rid: &str,
        name: &str,
        names: &[String],
        rows: bool,
    ) -> Result<Self> {
        let mut out = Self::default();
        if names.is_empty() {
            return Ok(out);
        }
        let book = read_zip_text(zip, BOOK)?;
        let doc = Document::parse(&book)?;
        let tab_id = xml_scope::sheet_nodes(xml_scope::sheet_list(&doc)?)
            .find(|s| xml_scope::sheet_rid(*s) == Some(rid))
            .and_then(|s| s.unqualified_attr("sheetId"))
            .context("控件工作表未登记")?;
        let mut expected: HashSet<_> = names.iter().map(String::as_str).collect();
        for link in links(zip, rels::WORKBOOK)? {
            let (ns, kind) = match link.kind.as_str() {
                CACHE => (X14, "slicerCache"),
                TIME_CACHE => (X15, "timelineCacheRef"),
                _ => continue,
            };
            let part = link.part(rels::WORKBOOK).context("控件缓存路径无效")?;
            let xml = read_zip_text(zip, &part)?;
            let d = Document::parse(&xml)?;
            let root = d.root_element();
            let Some(label) = root.unqualified_attr("name") else {
                continue;
            };
            if !expected.remove(label) {
                continue;
            }
            let mut targets = root
                .descendants()
                .filter(|n| n.has_tag_name((ns, "pivotTable")));
            ensure!(
                targets
                    .next()
                    .is_some_and(|n| n.unqualified_attr("tabId") == Some(tab_id)
                        && n.unqualified_attr("name") == Some(name))
                    && targets.next().is_none(),
                "控件缓存涉及其他报表，不能整项恢复"
            );
            out.caches.push(Item::read(&book, part, link, ns, kind)?);
            if let Some(list) = xml_scope::child(doc.root_element(), "definedNames")
                && let Some(n) = list.children().find(|n| {
                    n.has_tag_name("definedName")
                        && n.tag_name().namespace() == list.tag_name().namespace()
                        && n.unqualified_attr("name") == Some(label)
                        && n.unqualified_attr("localSheetId").is_none()
                        && n.text() == Some("#N/A")
                })
            {
                out.labels
                    .push((label.to_owned(), book[n.range()].to_owned()));
            }
        }
        ensure!(expected.is_empty(), "无法确定原控件缓存归属");
        // A restored tab already includes its own relationships and drawing.
        if !rows {
            return Ok(out);
        }
        let rel_path = rels::part_for(sheet);
        let sheet_links = links(zip, &rel_path)?;
        let shell =
            delta::extract_clean_shell_from_zip(zip, sheet).context("无法核实原控件工作表")?;
        let mut anchors = HashSet::new();
        for link in &sheet_links {
            let (ns, kind) = match link.kind.as_str() {
                SLICER => (X14, "slicer"),
                TIMELINE => (X15, "timelineRef"),
                _ => continue,
            };
            let part = link.part(&rel_path).context("控件路径无效")?;
            let xml = read_zip_text(zip, &part)?;
            let d = Document::parse(&xml)?;
            let mut affected = 0;
            let mut count = 0;
            for n in d.root_element().children().filter(|n| n.is_element()) {
                count += 1;
                if n.unqualified_attr("cache")
                    .is_some_and(|s| names.iter().any(|v| s == v))
                {
                    anchors.insert(
                        n.unqualified_attr("name")
                            .context("控件缺少名称")?
                            .to_owned(),
                    );
                    affected += 1;
                }
            }
            if affected > 0 {
                ensure!(count == affected, "共用控件部件需分别还原");
                out.visible
                    .push(Item::read(&shell, part, link.clone(), ns, kind)?);
            }
        }
        ensure!(!out.visible.is_empty(), "无法证明控件归属");
        let drawing_link = sheet_links
            .iter()
            .find(|r| native(r, "drawing"))
            .context("原控件绘图缺失")?;
        let drawing = drawing_link.part(&rel_path).context("原绘图关系无效")?;
        let link = super::binding(&sheet_links, &rel_path, "drawing", &drawing)?;
        let xml = read_zip_text(zip, &drawing)?;
        let d = Document::parse(&xml)?;
        let root = d.root_element();
        ensure!(
            root.has_tag_name((xml_scope::XDR, "wsDr")),
            "控件绘图根元素无效"
        );
        let mut before = HashMap::new();
        let mut pending = String::new();
        let mut ids = HashSet::new();
        for n in root.children().filter(|n| n.is_element()) {
            if xml_scope::is_anchor(n, xml_scope::XDR)
                && n.descendants().any(|a| {
                    (a.has_tag_name((XSL, "slicer")) || a.has_tag_name((XTL, "timeslicer")))
                        && a.unqualified_attr("name")
                            .is_some_and(|s| anchors.remove(s))
                })
            {
                let id = identity(n)
                    .and_then(|a| a.unqualified_attr("id"))
                    .context("控件绘图标识缺失")?;
                ensure!(ids.insert(id.to_owned()), "控件绘图标识重复");
                pending.push_str(&xml[n.range()]);
            } else if !pending.is_empty() {
                ensure!(
                    before
                        .insert(sibling(&xml, n), std::mem::take(&mut pending))
                        .is_none(),
                    "原控件相邻对象重复"
                );
            }
        }
        ensure!(anchors.is_empty(), "未找到原控件锚点");
        out.drawing = Some(SavedDrawing {
            part: drawing,
            link,
            scope: root
                .namespaces()
                .map(|ns| (ns.name().map(str::to_owned), ns.uri().to_owned()))
                .collect(),
            ids,
            before,
            tail: pending,
        });
        Ok(out)
    }

    pub(super) fn attach(&self, plan: &mut Plan, zip: &mut Reader, sheet: &str) -> Result<()> {
        if self.caches.is_empty() {
            return Ok(());
        }
        for item in &self.caches {
            add_link(&mut plan.links, &item.link)?
        }
        plan.book = attach_items(&plan.book, &self.caches)?;
        if !self.labels.is_empty() {
            let d = Document::parse(&plan.book)?;
            let list =
                xml_scope::child(d.root_element(), "definedNames").context("原控件名称表缺失")?;
            let mut raw = String::new();
            for (label, item) in &self.labels {
                ensure!(
                    !list.children().any(|n| n.is_element()
                        && n.unqualified_attr("name")
                            .is_some_and(|name| name.eq_ignore_ascii_case(label))),
                    "原控件名称已被使用"
                );
                raw.push_str(item);
            }
            plan.book = crate::patch::append_to_node(&plan.book, list, &raw)?;
        }
        if self.visible.is_empty() {
            return Ok(());
        }
        let rp = rels::part_for(sheet);
        let sheet_rels = plan.patches.get_mut(&rp).context("缺少控件工作表关系")?;
        for item in &self.visible {
            add_link(sheet_rels, &item.link)?
        }
        if let Some(drawing) = &self.drawing {
            ensure!(
                super::binding(&links(zip, &rp)?, &rp, "drawing", &drawing.part)? == drawing.link,
                "控件绘图归属已变化"
            );
            let restored = drawing.restore(zip)?;
            ensure!(
                plan.patches
                    .insert(drawing.part.clone(), restored)
                    .is_none(),
                "多个透视表同时还原同一绘图"
            );
        }
        // Never hold a second grid in memory. Verify and replace only the
        // footer after sheetData, streaming the exact prefix of the current part.
        let shell =
            delta::extract_clean_shell_from_zip(zip, sheet).context("控件工作表边界不明")?;
        let doc = Document::parse(&shell)?;
        let grid = xml_scope::child(doc.root_element(), "sheetData").context("网格缺失")?;
        let end = grid.range().end;
        let updated = attach_items(&shell, &self.visible)?;
        ensure!(updated.starts_with(&shell[..end]), "控件登记位置异常");
        ensure!(
            plan.footers
                .insert(
                    sheet.to_owned(),
                    (shell[end..].to_owned(), updated[end..].to_owned())
                )
                .is_none(),
            "多个透视表同时还原同页控件"
        );
        Ok(())
    }
}
