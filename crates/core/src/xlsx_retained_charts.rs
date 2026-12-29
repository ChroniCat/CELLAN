//! CellFit persists cell coordinates but not sub-cell offsets. A saved row
//! deletion can change the span and thereby erase all four offsets. Keep
//! only the markers of uniquely bound native charts for that deleted pivot.
//! The chart, its content, and all user layout edits stay in the live drawing.
use super::{PivotOwner, Plan, Reader, binding, links, native, read_zip_text, rels, xml_scope};
use crate::charts::{Chart, ChartPlacement};
use crate::{Sheet, Workbook};
use anyhow::Result;
use roxmltree::{Document, Node};
use std::{collections::HashMap, hash::Hash};

const CHART_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
type Point = (u32, i64, u32, i64);

#[derive(Debug, Clone, Eq, PartialEq)]
pub(super) struct Original {
    uid: u64,
    part: String,
    drawing: String,
    source: String,
}

impl Original {
    fn new(c: &Chart) -> Self {
        Self {
            uid: c.uid.raw(),
            part: c.part.clone(),
            drawing: c.drawing.clone(),
            source: c.pivot_source.clone(),
        }
    }

    fn matches(&self, c: &Chart) -> bool {
        self.uid == c.uid.raw()
            && self.part == c.part
            && self.drawing == c.drawing
            && self.source == c.pivot_source
            && c.placement == ChartPlacement::CellFit
    }
}

// Bind to the last *accepted* version. A chart replaced before the row
// deletion must not acquire its predecessor's offsets even if it reuses its part.
pub(super) fn remember(wb: &Workbook, pivots: &mut HashMap<String, PivotOwner>) {
    if pivots.is_empty() {
        return;
    }
    let sheets: std::collections::HashSet<_> = pivots.values().map(|p| p.sheet).collect();
    let mut by_name = unique(
        pivots
            .values_mut()
            .map(|p| ((p.sheet, p.name.as_str()), &mut p.charts)),
    );
    for s in &wb.sheets {
        if s.charts.is_empty() || !sheets.contains(&s.identity()) {
            continue;
        }
        let prefix = format!("]{}!", s.name());
        for c in owned_models(s) {
            if let Some((_, name)) = c.pivot_source.rsplit_once(prefix.as_str())
                && let Some(Some(list)) = by_name.get_mut(&(s.identity(), name))
            {
                list.push(Original::new(c));
            }
        }
    }
}

// An ambiguous key stays ambiguous even if it occurs three or more times.
fn unique<K: Eq + Hash, V>(items: impl Iterator<Item = (K, V)>) -> HashMap<K, Option<V>> {
    let mut index = HashMap::new();
    for (k, v) in items {
        index.entry(k).and_modify(|x| *x = None).or_insert(Some(v));
    }
    index
}

fn owned_models(s: &Sheet) -> impl Iterator<Item = &Chart> {
    let uids = unique(s.charts.iter().map(|c| (c.uid.raw(), ())));
    unique(
        s.charts
            .iter()
            .filter(|c| !c.part.is_empty())
            .map(|c| (c.part.as_str(), c)),
    )
    .into_values()
    .flatten()
    .filter(move |c| {
        !c.drawing.is_empty()
            && !c.pivot_source.is_empty()
            && c.placement == ChartPlacement::CellFit
            && matches!(uids.get(&c.uid.raw()), Some(Some(())))
    })
}

struct Binding<'a, 'i> {
    live: &'a Chart,
    link: &'a rels::Rel,
    anchor: Node<'a, 'i>,
}

fn native_anchor<'a, 'i>(chart: Node<'a, 'i>, root: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    let data = chart.parent_element()?;
    let graphic = data.parent_element()?;
    let frame = graphic.parent_element()?;
    let anchor = frame.parent_element()?;
    (data.has_tag_name((xml_scope::DRAWING, "graphicData"))
        && graphic.has_tag_name((xml_scope::DRAWING, "graphic"))
        && frame.has_tag_name((xml_scope::XDR, "graphicFrame"))
        && anchor.has_tag_name((xml_scope::XDR, "twoCellAnchor"))
        && anchor.parent() == Some(root))
    .then_some(anchor)
}

// A report title is not an identifier for a chart. Join each surviving
// instance to a single native frame through both the part and relationship ID.
fn bindings<'a, 'i>(
    s: &'a Sheet,
    part: &str,
    links: &'a [rels::Rel],
    root: Node<'a, 'i>,
) -> HashMap<u64, Binding<'a, 'i>> {
    let rp = rels::part_for(part);
    let ids = unique(links.iter().map(|l| (l.id.as_str(), ())));
    let targets = unique(
        links
            .iter()
            .filter(|l| native(l, "chart"))
            .filter_map(|l| Some((l.part(&rp)?, l))),
    );
    let frames = unique(
        root.descendants()
            .filter(|n| n.has_tag_name((CHART_NS, "chart")))
            .filter_map(|n| Some((xml_scope::sheet_rid(n)?, n))),
    );
    owned_models(s)
        .filter(|c| c.drawing == part)
        .filter_map(|live| {
            let link = (*targets.get(&live.part)?)?;
            ids.get(link.id.as_str())?.as_ref()?;
            let frame = (*frames.get(link.id.as_str())?)?;
            let anchor = native_anchor(frame, root)?;
            Some((live.uid.raw(), Binding { live, link, anchor }))
        })
        .collect()
}

#[derive(Debug)]
pub(super) struct Markers {
    owner: Original,
    drawing: rels::Rel,
    link: rels::Rel,
    projected: [u8; 32],
    from: Point,
    to: Point,
}

fn stamp(s: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes()).into()
}

fn drawing_link(zip: &mut Reader, sheet: &str) -> Option<(String, rels::Rel)> {
    let rp = rels::part_for(sheet);
    let all = links(zip, &rp).ok()?;
    let mut drawings = all.iter().filter(|r| native(r, "drawing"));
    let part = drawings.next()?.part(&rp)?;
    if drawings.next().is_some() {
        return None;
    }
    let rel = binding(&all, &rp, "drawing", &part).ok()?;
    Some((part, rel))
}

impl Markers {
    fn capture(binding: Binding<'_, '_>, xml: &str, drawing: &rels::Rel) -> Option<Self> {
        use crate::chart_write::{cell_marker, edit_chart_geometry};
        let c = binding.live;
        let node = binding.anchor;
        let from = cell_marker(node, "from")?;
        let to = cell_marker(node, "to")?;
        if (from.1, from.3, to.1, to.3) == (0, 0, 0, 0) {
            return None;
        }
        // The normal writer tolerates omitted zero offsets. Do not treat
        // malformed or only partially read coordinates as original markers.
        let mut edits = Vec::new();
        crate::pic::edit_point(xml, node, "from", from, &mut edits).ok()?;
        crate::pic::edit_point(xml, node, "to", to, &mut edits).ok()?;
        if !edits.is_empty() || from.0 > to.0 || from.2 > to.2 {
            return None;
        }
        edit_chart_geometry(xml, node, c.anchor, c.placement, &mut edits).ok()?;
        if edits.is_empty() {
            return None;
        }
        let projected = stamp(&xml_scope::edited_fragment(xml, node.range(), edits).ok()?);
        Some(Self {
            owner: Original::new(c),
            drawing: drawing.clone(),
            link: binding.link.clone(),
            projected,
            from,
            to,
        })
    }
    fn restore(
        &self,
        found: &Binding<'_, '_>,
        xml: &str,
        edits: &mut Vec<xml_scope::Edit>,
    ) -> Result<()> {
        let (c1, _, r1, _) = self.from;
        let (c2, _, r2, _) = self.to;
        let cells = (
            r1,
            c1,
            r2.max(r1.saturating_add(1)),
            c2.max(c1.saturating_add(1)),
        );
        if self.owner.matches(found.live)
            && found.live.anchor == cells
            && self.link == *found.link
            && stamp(&xml[found.anchor.range()]) == self.projected
        {
            crate::pic::edit_point(xml, found.anchor, "from", self.from, edits)?;
            crate::pic::edit_point(xml, found.anchor, "to", self.to, edits)?;
        }
        Ok(())
    }
}

fn capture(zip: &mut Reader, sheet: &Sheet, tab: &str) -> Option<HashMap<u64, Markers>> {
    let (drawing, link) = drawing_link(zip, tab)?;
    let xml = read_zip_text(zip, &drawing).ok()?;
    let doc = Document::parse(&xml).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name((xml_scope::XDR, "wsDr")) {
        return None;
    }
    let refs = links(zip, &rels::part_for(&drawing)).ok()?;
    Some(
        bindings(sheet, &drawing, &refs, root)
            .into_iter()
            .filter_map(|(uid, b)| Some((uid, Markers::capture(b, &xml, &link)?)))
            .collect(),
    )
}

// A single deleted band can remove several pivots on one tab. Read its
// drawing once and assign every proof to exactly one undo lifetime.
#[derive(Default)]
pub(super) struct Capture(HashMap<u64, HashMap<u64, Markers>>);
impl Capture {
    pub(super) fn take(
        &mut self,
        zip: &mut Reader,
        tab: &str,
        live: &Sheet,
        owner: &PivotOwner,
    ) -> Vec<Markers> {
        if owner.charts.is_empty() {
            return vec![];
        }
        let available = self
            .0
            .entry(owner.sheet)
            .or_insert_with(|| capture(zip, live, tab).unwrap_or_default());
        owner
            .charts
            .iter()
            .filter_map(|o| {
                let proof = available.remove(&o.uid)?;
                (o == &proof.owner).then_some(proof)
            })
            .collect()
    }
}

// Apply every proof for this drawing in one pass, *after* re-inserting
// controls. Never replace those edits with the original drawing.
pub(super) fn restore(
    plan: &mut Plan,
    zip: &mut Reader,
    sheet: &Sheet,
    list: Vec<&Markers>,
) -> Result<()> {
    let Some((drawing, owner)) = sheet
        .source_part
        .as_deref()
        .and_then(|tab| drawing_link(zip, tab))
    else {
        return Ok(());
    };
    let original;
    let xml = if let Some(patch) = plan.patches.get(&drawing) {
        patch.as_str()
    } else {
        original = read_zip_text(zip, &drawing)?;
        &original
    };
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    if !root.has_tag_name((xml_scope::XDR, "wsDr")) {
        return Ok(());
    }
    let refs = links(zip, &rels::part_for(&drawing))?;
    let current = bindings(sheet, &drawing, &refs, root);
    let mut edits = Vec::new();
    for (uid, proof) in unique(list.into_iter().map(|m| (m.owner.uid, m))) {
        if let Some(m) = proof
            && m.drawing == owner
            && let Some(found) = current.get(&uid)
        {
            m.restore(found, xml, &mut edits)?;
        }
    }
    if !edits.is_empty() {
        let body = xml_scope::edited_fragment(xml, 0..xml.len(), edits)?;
        Document::parse(&body)?;
        plan.patches.insert(drawing, body);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pivot_469_duplicate_relation_id_or_chart_reference_is_never_resolved_by_position() {
        let drawing = "xl/drawings/drawing1.xml";
        let mut s = Sheet::new("Report");
        let mut refs = Vec::new();
        for i in 1..=2 {
            s.charts.push(Chart {
                drawing: drawing.into(),
                part: format!("xl/charts/chart{i}.xml"),
                pivot_source: "[file.xlsx]Report!SalesPivot".into(),
                ..Chart::default()
            });
            refs.push(rels::Rel::office(
                format!("rId{i}"),
                "chart",
                format!("../charts/chart{i}.xml"),
            ));
        }
        let ids = [s.charts[0].uid.raw(), s.charts[1].uid.raw()];
        let frame = |id| {
            format!(
                r#"<xdr:twoCellAnchor><xdr:graphicFrame><a:graphic><a:graphicData uri="{CHART_NS}"><c:chart r:id="rId{id}"/></a:graphicData></a:graphic></xdr:graphicFrame></xdr:twoCellAnchor>"#
            )
        };
        let resolve = |s: &Sheet, rels: &[rels::Rel], repeat: usize| {
            let xml = format!(
                r#"<xdr:wsDr xmlns:xdr="{}" xmlns:a="{}" xmlns:c="{CHART_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">{}{}</xdr:wsDr>"#,
                xml_scope::XDR,
                xml_scope::DRAWING,
                frame(1).repeat(repeat),
                frame(2)
            );
            let doc = Document::parse(&xml).unwrap();
            let matches = bindings(s, drawing, rels, doc.root_element());
            ids.map(|id| matches.contains_key(&id))
        };
        assert_eq!(resolve(&s, &refs, 1), [true, true]);
        for repeat in [2, 3] {
            assert_eq!(resolve(&s, &refs, repeat), [false, true]);
        }
        refs.push(rels::Rel::office("rId1", "chart", "../charts/other.xml"));
        assert_eq!(resolve(&s, &refs, 1), [false, true]);
        refs.pop();
        let uid = s.charts[0].uid;
        s.charts[1].uid = uid;
        assert_eq!(resolve(&s, &refs, 1), [false, false]);
    }
}
