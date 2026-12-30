//! 单元格超链接：读 `<hyperlinks>` + 工作表 rels，写回时重建这两块。
//!
//! 外部链接用 `r:id` 指到 `_rels/sheetN.xml.rels` 里的 Target；
//! 内部链接（本簿某处）用 `location`。Excel 两种都认。

use crate::package_rels as rels;
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Hyperlink {
    /// 外部地址（http(s)://、mailto:、相对文件路径…）
    pub target: String,
    /// 本簿内位置（#Sheet1!A1）
    pub location: String,
    pub tooltip: String,
    pub external: bool,
    /// Inclusive distance from the anchor to the end of an OOXML ref rectangle.
    pub span: (u32, u32),
    /// Additional OOXML attributes such as display.
    pub attributes: Vec<(String, String)>,
}

impl Hyperlink {
    /// The link editor and the collaboration message only supply a destination
    /// and tooltip. Retain the existing OOXML rectangle and opaque attributes.
    pub fn retarget(existing: Option<&Self>, address: &str, tooltip: String) -> Self {
        let mut link = existing.cloned().unwrap_or_default();
        if let Some(location) = address.strip_prefix('#') {
            link.external = false;
            link.target.clear();
            link.location = location.to_owned();
        } else {
            link.external = true;
            link.target = address.to_owned();
            link.location.clear();
        }
        link.tooltip = tooltip;
        link
    }

    pub fn rect(&self, (row, col): (u32, u32)) -> (u32, u32, u32, u32) {
        (row, col, row.saturating_add(self.span.0), col.saturating_add(self.span.1))
    }

    #[inline]
    pub fn covers(&self, anchor: (u32, u32), cell: (u32, u32)) -> bool {
        let (r1, c1, r2, c2) = self.rect(anchor);
        cell.0 >= r1 && cell.0 <= r2 && cell.1 >= c1 && cell.1 <= c2
    }
}

/// Fast-path lookup for a hyperlink at `(r, c)`, checking direct anchor first and
/// falling back to multi-cell spanned hyperlinks when `may_have_span` is true.
pub fn lookup_with_hint<'a>(
    map: &'a crate::model::CellMetadata<(u32, u32), Hyperlink>,
    r: u32,
    c: u32,
    may_have_span: bool,
) -> Option<((u32, u32), &'a Hyperlink)> {
    if map.is_empty() {
        return None;
    }
    if let Some(link) = map.get(&(r, c)) {
        return Some(((r, c), link));
    }
    if !may_have_span {
        return None;
    }
    let anchor = SPANNED.with(|cache| cache.borrow_mut().index(map).find(r, c))?;
    map.get(&anchor).map(|link| (anchor, link))
}

thread_local! {
    static SPANNED: std::cell::RefCell<SpannedCache> = const { std::cell::RefCell::new(SpannedCache(Vec::new())) };
}

/// Links covering several cells, so that drawing a cell does not search every link of the sheet.
/// Metadata revisions are unique, so an entry can never describe other contents.
struct SpannedCache(Vec<(u64, SpannedLinks)>);

impl SpannedCache {
    fn index(&mut self, map: &crate::model::CellMetadata<(u32, u32), Hyperlink>) -> &SpannedLinks {
        const SHEETS: usize = 8;
        let rev = map.revision();
        let at = match self.0.iter().position(|(r, _)| *r == rev) {
            Some(at) => at,
            None => {
                if self.0.len() >= SHEETS {
                    self.0.remove(0);
                }
                self.0.push((rev, SpannedLinks::new(map)));
                self.0.len() - 1
            }
        };
        &self.0[at].1
    }
}

struct SpannedLinks {
    /// Covered rectangles by first row, then first column.
    rects: Vec<(u32, u32, u32, u32)>,
    /// Lowest row reached by this rectangle or any before it.
    reach: Vec<u32>,
}

impl SpannedLinks {
    fn new(map: &crate::model::CellMetadata<(u32, u32), Hyperlink>) -> Self {
        let mut rects: Vec<_> = map
            .iter()
            .filter(|(_, link)| link.span != (0, 0))
            .map(|(&pos, link)| link.rect(pos))
            .collect();
        rects.sort_unstable();
        let mut lowest = 0;
        let reach = rects
            .iter()
            .map(|rect| {
                lowest = lowest.max(rect.2);
                lowest
            })
            .collect();
        Self { rects, reach }
    }

    fn find(&self, r: u32, c: u32) -> Option<(u32, u32)> {
        let end = self.rects.partition_point(|rect| rect.0 <= r);
        (0..end)
            .rev()
            .take_while(|&i| self.reach[i] >= r)
            .map(|i| self.rects[i])
            .find(|rect| rect.2 >= r && rect.1 <= c && c <= rect.3)
            .map(|rect| (rect.0, rect.1))
    }
}

/// Full lookup for a hyperlink covering `(r, c)` (direct anchor or multi-cell span).
pub fn lookup<'a>(
    map: &'a crate::model::CellMetadata<(u32, u32), Hyperlink>,
    r: u32,
    c: u32,
) -> Option<((u32, u32), &'a Hyperlink)> {
    lookup_with_hint(map, r, c, true)
}

#[inline]
pub fn has_spanned(map: &crate::model::CellMetadata<(u32, u32), Hyperlink>) -> bool {
    !map.is_empty() && map.values().any(|link| link.span != (0, 0))
}

/// The room message that sets or removes the link anchored at `pos`.
pub fn sync_kind(pos: (u32, u32), link: Option<&Hyperlink>) -> crate::sync::SheetMetaKind {
    crate::sync::SheetMetaKind::Hyperlink {
        row: pos.0,
        col: pos.1,
        target: link.map(|l| {
            if l.location.is_empty() { l.target.clone() }
            else if l.location.starts_with('#') { l.location.clone() }
            else { format!("#{}", l.location) }
        }),
        tooltip: link.map_or_else(String::new, |l| l.tooltip.clone()),
    }
}

pub type LinkChange = (usize, (u32, u32), Option<Hyperlink>, Option<Hyperlink>);

/// Reorder the cell coverage of each link. A rectangular link may become several
/// disjoint rectangles when only some of its rows or columns move.
pub(crate) fn reorder_links(
    sheet: &crate::Sheet, sheet_idx: usize, rect: (u32, u32, u32, u32),
    order: &[u32], inverse: &HashMap<u32, u32>, horizontal: bool,
) -> Vec<LinkChange> {
    let mut removed = Vec::new();
    let mut placed = Vec::new();
    let (first, last) = if horizontal { (rect.1, rect.3) } else { (rect.0, rect.2) };
    for (&pos, link) in &sheet.hyperlinks {
        let source = link.rect(pos);
        let overlap = (source.0.max(rect.0), source.1.max(rect.1), source.2.min(rect.2), source.3.min(rect.3));
        if overlap.0 > overlap.2 || overlap.1 > overlap.3 { continue; }
        let (lo, hi) = if horizontal { (overlap.1, overlap.3) } else { (overlap.0, overlap.2) };
        let mut spans: Vec<(u32, u32)> = Vec::new();
        if (lo, hi) == (first, last) {
            if !order.is_empty() { spans.push((first, first + order.len() as u32 - 1)); }
        } else if lo == hi {
            if let Some(&dst) = inverse.get(&lo) { spans.push((dst, dst)); }
        } else {
            let mut lines: Vec<_> = (lo..=hi).filter_map(|line| inverse.get(&line).copied()).collect();
            lines.sort_unstable();
            for line in lines {
                match spans.last_mut() {
                    Some((_, end)) if *end + 1 == line => *end = line,
                    _ => spans.push((line, line)),
                }
            }
        }
        if spans.as_slice() == [(lo, hi)] { continue; }
        removed.push(pos);
        let moved = spans.into_iter().map(|(lo, hi)| if horizontal {
            (overlap.0, lo, overlap.2, hi)
        } else {
            (lo, overlap.1, hi, overlap.3)
        });
        for (r, c, end_r, end_c) in crate::cf::subtract_rect(&[source], overlap).into_iter().chain(moved) {
            let mut part = link.clone();
            part.span = (end_r - r, end_c - c);
            placed.push(((r, c), Some(part)));
        }
    }
    let mut changes: std::collections::BTreeMap<_, _> = removed.into_iter().map(|pos| (pos, None)).collect();
    changes.extend(placed);
    changes.into_iter().filter_map(|(pos, after)| {
        let before = sheet.hyperlinks.get(&pos);
        (before != after.as_ref()).then(|| (sheet_idx, pos, before.cloned(), after))
    }).collect()
}

/// Reorder hyperlink coverage using an explicit source->destination row mapping (used for
/// filtered deduplication where filter-hidden rows stay fixed in place while visible rows compact).
pub(crate) fn reorder_links_mapped_rows(
    sheet: &crate::Sheet,
    sheet_idx: usize,
    rect: (u32, u32, u32, u32),
    inverse: &HashMap<u32, u32>,
) -> Vec<LinkChange> {
    if sheet.hyperlinks.is_empty() {
        return Vec::new();
    }
    let mut removed = Vec::new();
    let mut placed = Vec::new();
    for (&pos, link) in &sheet.hyperlinks {
        let source = link.rect(pos);
        let overlap = (
            source.0.max(rect.0),
            source.1.max(rect.1),
            source.2.min(rect.2),
            source.3.min(rect.3),
        );
        if overlap.0 > overlap.2 || overlap.1 > overlap.3 {
            continue;
        }
        let (lo, hi) = (overlap.0, overlap.2);
        let mut lines: Vec<u32> = Vec::new();
        for row in lo..=hi {
            if sheet.hidden_rows.contains(&row) {
                lines.push(row);
            } else if let Some(&dst) = inverse.get(&row) {
                lines.push(dst);
            }
        }
        lines.sort_unstable();
        lines.dedup();
        let mut spans: Vec<(u32, u32)> = Vec::new();
        for line in lines {
            match spans.last_mut() {
                Some((_, end)) if *end + 1 == line => *end = line,
                _ => spans.push((line, line)),
            }
        }
        if spans.as_slice() == [(lo, hi)] {
            continue;
        }
        removed.push(pos);
        let moved = spans
            .into_iter()
            .map(|(a, b)| (a, overlap.1, b, overlap.3));
        for (r, c, end_r, end_c) in crate::cf::subtract_rect(&[source], overlap)
            .into_iter()
            .chain(moved)
        {
            let mut part = link.clone();
            part.span = (end_r - r, end_c - c);
            placed.push(((r, c), Some(part)));
        }
    }
    let mut changes: std::collections::BTreeMap<_, _> =
        removed.into_iter().map(|pos| (pos, None)).collect();
    changes.extend(placed);
    changes
        .into_iter()
        .filter_map(|(pos, after)| {
            let before = sheet.hyperlinks.get(&pos);
            (before != after.as_ref()).then(|| (sheet_idx, pos, before.cloned(), after))
        })
        .collect()
}

/// Move the hyperlinks covered by a cut, clearing links in overwritten cells.
/// Each block maps a contiguous set of physical source rows to destination rows.
pub fn cut_links(
    wb: &crate::Workbook, from: usize, source: (u32,u32,u32,u32), to: usize, dest: (u32,u32),
    rows: Option<&[u32]>, dest_rows: Option<&[u32]>, values_only: bool,
) -> Vec<LinkChange> {
    if wb.sheet(from).hyperlinks.is_empty() && wb.sheet(to).hyperlinks.is_empty() { return Vec::new(); }
    let (r1,c1,r2,c2) = source;
    let height = rows.map_or(r2-r1+1, |v| v.len() as u32);
    if height == 0 { return Vec::new(); }
    let mut blocks: Vec<(u32,u32,u32)> = Vec::new(); // source first, source last, destination first
    if rows.is_none() && dest_rows.is_none() {
        blocks.push((r1, r2, dest.0));
    } else {
        for i in 0..height {
            let src = rows.map_or(r1+i, |v| v[i as usize]);
            let dst = dest_rows.map_or(dest.0+i, |v| v[i as usize]);
            match blocks.last_mut() {
                Some((a,b,d)) if *b+1 == src && *d+(src-*a) == dst => *b = src,
                _ => blocks.push((src,src,dst)),
            }
        }
    }
    let mut touched = std::collections::BTreeMap::new();
    let mut incoming = Vec::new();
    let src_min_r = blocks[0].0;
    let src_max_r = blocks.last().unwrap().1;
    let dst_min_r = blocks[0].2;
    let dst_max_r = {
        let &(a, b, d) = blocks.last().unwrap();
        d + (b - a)
    };
    let width_m1 = c2 - c1;
    for si in [Some(from), (from != to).then_some(to)].into_iter().flatten() {
        for (&pos, link) in &wb.sheet(si).hyperlinks {
            let rect = link.rect(pos);
            let hits_src = si == from
                && rect.3 >= c1
                && rect.1 <= c2
                && rect.2 >= src_min_r
                && rect.0 <= src_max_r;
            let hits_dst = si == to
                && rect.3 >= dest.1
                && rect.1 <= dest.1 + width_m1
                && rect.2 >= dst_min_r
                && rect.0 <= dst_max_r;
            if !hits_src && !hits_dst {
                continue;
            }
            let mut pieces = vec![rect];
            for (source_side, hits) in [(true, hits_src), (false, hits_dst)] {
                if !hits {
                    continue;
                }
                let left = if source_side { c1 } else { dest.1 };
                let right = left + width_m1;
                if source_side && !values_only {
                    let first = blocks.partition_point(|&(_, b, _)| b < rect.0);
                    for &(a, b, d) in &blocks[first..] {
                        if a > rect.2 {
                            break;
                        }
                        let r = d + (rect.0.max(a) - a);
                        let c = dest.1 + (rect.1.max(c1) - c1);
                        let mut moved = link.clone();
                        moved.span = (
                            rect.2.min(b) - rect.0.max(a),
                            rect.3.min(c2) - rect.1.max(c1),
                        );
                        incoming.push(((to, (r, c)), Some(moved)));
                    }
                }
                // Linear O(B) 1D vertical-band sweep per disjoint piece (replaces O(B^2) repeated subtract_rect).
                let mut next_pieces = Vec::with_capacity(pieces.len());
                for (pr1, pc1, pr2, pc2) in pieces {
                    if pc2 < left || right < pc1 {
                        next_pieces.push((pr1, pc1, pr2, pc2));
                        continue;
                    }
                    let first = blocks.partition_point(|&(a, b, d)| {
                        if source_side {
                            b < pr1
                        } else {
                            d + (b - a) < pr1
                        }
                    });
                    let mut any_cut = false;
                    let mid_c1 = pc1.max(left);
                    let mid_c2 = pc2.min(right);
                    let mut cur_r = pr1;
                    let mut mid_bands: Vec<(u32, u32)> = Vec::new();
                    for &(a, b, d) in &blocks[first..] {
                        let top = if source_side { a } else { d };
                        if top > pr2 {
                            break;
                        }
                        let bottom = top + (b - a);
                        any_cut = true;
                        if cur_r < top {
                            mid_bands.push((cur_r, top - 1));
                        }
                        match bottom.checked_add(1) {
                            Some(n) if n <= pr2 => cur_r = cur_r.max(n),
                            _ => {
                                cur_r = pr2.saturating_add(1);
                                break;
                            }
                        }
                    }
                    if !any_cut {
                        next_pieces.push((pr1, pc1, pr2, pc2));
                        continue;
                    }
                    if cur_r <= pr2 {
                        mid_bands.push((cur_r, pr2));
                    }
                    if pc1 < left {
                        next_pieces.push((pr1, pc1, pr2, left - 1));
                    }
                    for (br1, br2) in mid_bands {
                        next_pieces.push((br1, mid_c1, br2, mid_c2));
                    }
                    if right < pc2 {
                        next_pieces.push((pr1, right + 1, pr2, pc2));
                    }
                }
                pieces = next_pieces;
            }
            if pieces.as_slice() == [rect] { continue; }
            touched.insert((si,pos),None);
            for (r,c,b,d) in pieces {
                let mut remaining = link.clone();
                remaining.span = (b-r,d-c);
                touched.insert((si,(r,c)),Some(remaining));
            }
        }
    }
    touched.extend(incoming);
    touched.into_iter().filter_map(|((si,pos),after)| {
        let before = wb.sheet(si).hyperlinks.get(&pos);
        (before != after.as_ref()).then(|| (si,pos,before.cloned(),after))
    }).collect()
}

/// 工作表 XML 里的 `<hyperlink>` 原始条目
#[derive(Clone, Debug, Default)]
pub struct RawLink {
    pub r: u32,
    pub c: u32,
    pub rid: Option<String>,
    pub location: Option<String>,
    pub tooltip: Option<String>,
    pub span: (u32, u32),
    pub attributes: Vec<(String, String)>,
}

fn namespaces(tag: &quick_xml::events::BytesStart<'_>, out: &mut HashMap<String, String>) {
    for attr in tag.attributes().flatten() {
        if let Some(prefix) = attr.key.as_ref().strip_prefix("xmlns:") {
            out.insert(prefix.to_owned(), crate::model::xml_unescape(&attr.value));
        }
    }
}

fn visit_links(xml: &str, mut visit: impl FnMut(usize, usize, &quick_xml::events::BytesStart<'_>, &HashMap<String, String>)) {
    use quick_xml::events::Event;
    if !xml.contains("hyperlink") { return; }
    let mut bindings = HashMap::new();
    let mut head = quick_xml::Reader::from_str(xml);
    loop {
        match head.read_event() {
            Ok(Event::Start(root)) => { namespaces(&root, &mut bindings); break; }
            Ok(Event::Eof) | Err(_) => return,
            _ => {}
        }
    }
    let offset = xml.find("</sheetData>").map_or(0, |i| i + "</sheetData>".len());
    let mut reader = quick_xml::Reader::from_str(&xml[offset..]);
    loop {
        let start = offset + reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "hyperlinks" =>
                namespaces(&e, &mut bindings),
            Ok(Event::Empty(e)) if e.local_name().as_ref() == "hyperlink" =>
                visit(start, offset + reader.buffer_position() as usize, &e, &bindings),
            Ok(Event::Start(e)) if e.local_name().as_ref() == "hyperlink" => {
                if reader.read_to_end(e.name()).is_err() { break; }
                visit(start, offset + reader.buffer_position() as usize, &e, &bindings);
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "hyperlinks" => break,
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

pub fn parse_sheet(xml: &str) -> Vec<RawLink> {
    let mut out = Vec::new();
    visit_links(xml, |_, _, tag, inherited| {
        let mut link = RawLink::default();
        let mut anchor = None;
        let has_local_xmlns = tag
            .attributes()
            .flatten()
            .any(|a| a.key.as_ref().starts_with("xmlns:"));
        let owned_bindings;
        let bindings = if has_local_xmlns {
            let mut b = inherited.clone();
            namespaces(tag, &mut b);
            owned_bindings = b;
            &owned_bindings
        } else {
            inherited
        };
        for a in tag.attributes().flatten() {
            let name = a.key.as_ref();
            let value = crate::model::xml_unescape(&a.value);
            match name {
                "ref" => {
                    let (first, last) = value.split_once(':').unwrap_or((&value, &value));
                    if let (Some((r, c)), Some((r2, c2))) = (
                        crate::a1::parse_cell_anchored(first),
                        crate::a1::parse_cell_anchored(last),
                    ) {
                        if r2 >= r && c2 >= c {
                            anchor = Some((r, c));
                            link.span = (r2 - r, c2 - c);
                        }
                    }
                }
                "location" => link.location = Some(value),
                "tooltip" => link.tooltip = Some(value),
                n if n == "r:id" || n.strip_suffix(":id").and_then(|p| bindings.get(p))
                    .is_some_and(|ns| ns.ends_with("/relationships")) => link.rid = Some(value),
                n if n.starts_with("xmlns:") => {}
                n => {
                    if let Some((prefix, _)) = n.split_once(':') {
                        if let Some(uri) = bindings.get(prefix) {
                            let declaration = (format!("xmlns:{prefix}"), uri.clone());
                            if !link.attributes.contains(&declaration) { link.attributes.push(declaration); }
                        }
                    }
                    link.attributes.push((n.to_owned(), value));
                }
            }
        }
        if let Some((r, c)) = anchor {
            (link.r, link.c) = (r, c);
            out.push(link);
        }
    });
    out
}

/// umya expects one cell per hyperlink and panics on rectangular references.
pub(crate) fn remove_range_links(xml: &mut String) -> bool {
    let mut ranges = Vec::new();
    visit_links(xml, |start, end, tag, _| {
        if tag.attributes().flatten().any(|a| a.key.as_ref() == "ref" && a.value.contains(':')) {
            ranges.push(start..end);
        }
    });
    if ranges.is_empty() {
        return false;
    }
    let removed_len: usize = ranges.iter().map(|r| r.len()).sum();
    let mut out = String::with_capacity(xml.len().saturating_sub(removed_len));
    let mut pos = 0usize;
    for range in ranges {
        if range.start > pos {
            out.push_str(&xml[pos..range.start]);
        }
        pos = pos.max(range.end);
    }
    out.push_str(&xml[pos..]);
    *xml = out;
    true
}

fn parse_rels_xml(xml: &str) -> HashMap<String, (String, bool)> {
    crate::package_rels::list(xml).into_iter().map(|rel| (rel.id, (rel.target, rel.external))).collect()
}

/// 读工作表 rels：rId → (Target, 是否外部)
pub fn read_rels(path: &Path, sheet_part: &str) -> HashMap<String, (String, bool)> {
    let Some(body) = crate::fixups::read_part(path, &rels_part(sheet_part)) else {
        return HashMap::new();
    };
    let Ok(xml) = crate::xlsx::patch_xml_text(&body, sheet_part) else {
        return HashMap::new();
    };
    parse_rels_xml(&xml)
}

pub(crate) fn read_rels_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    sheet_part: &str,
) -> HashMap<String, (String, bool)> {
    let rels = rels_part(sheet_part);
    let actual = if zip.index_for_name(&rels).is_some() {
        rels
    } else {
        let Some(found) = zip
            .file_names()
            .flatten()
            .find(|name| name.replace('\\', "/").eq_ignore_ascii_case(&rels))
            .map(|n| n.into_owned())
        else {
            return HashMap::new();
        };
        found
    };
    let Ok(xml) = crate::xlsx::read_zip_text(zip, &actual) else {
        return HashMap::new();
    };
    parse_rels_xml(&xml)
}

pub fn rels_part(sheet_part: &str) -> String {
    rels::part_for(sheet_part)
}

pub(crate) fn resolve_links(raw: Vec<RawLink>, rels: HashMap<String, (String, bool)>) -> HashMap<(u32, u32), Hyperlink> {
    raw.into_iter().filter_map(|link| {
        let (target, external) = link.rid.as_ref().and_then(|id| rels.get(id))
            .cloned().unwrap_or_default();
        let location = link.location.unwrap_or_default();
        (!target.is_empty() || !location.is_empty()).then(|| ((link.r, link.c), Hyperlink {
            target, location, external, tooltip: link.tooltip.unwrap_or_default(),
            span: link.span, attributes: link.attributes,
        }))
    }).collect()
}

pub(crate) fn load_sheet(path: &Path, part: &str, xml: &str) -> HashMap<(u32, u32), Hyperlink> {
    let raw = parse_sheet(xml);
    let rels = if raw.iter().any(|link| link.rid.is_some()) {
        read_rels(path, part)
    } else { HashMap::new() };
    resolve_links(raw, rels)
}

pub(crate) fn load_sheet_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    part: &str,
    xml: &str,
) -> HashMap<(u32, u32), Hyperlink> {
    let raw = parse_sheet(xml);
    let rels = if raw.iter().any(|link| link.rid.is_some()) {
        read_rels_from_zip(zip, part)
    } else { HashMap::new() };
    resolve_links(raw, rels)
}

/// 把模型里的链接写回工作表（只处理 dirty 的表）
pub fn apply(path: &Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    apply_after_save(path, wb, false)
}

pub(crate) fn apply_after_save(
    path: &Path, wb: &crate::model::Workbook, rebuilt: bool,
) -> anyhow::Result<()> {
    // A rebuilt sheet may have lost its original relationship IDs. Check only
    // those sheets before deciding whether a repair is actually necessary.
    let needs_check = |s: &crate::model::Sheet| s.hyperlinks_dirty
        || (rebuilt && !s.hyperlinks.is_empty() && !crate::fixups::can_restore_sheet_xml(s));
    if !wb.sheets.iter().any(&needs_check) {
        return Ok(());
    }
    let targets = crate::patch::sheet_targets(path)?;
    let mut pending: Vec<(String, Vec<u8>)> = Vec::new();
    for sheet in &wb.sheets {
        if !needs_check(sheet) {
            continue;
        }
        let Some(part) = targets.get(&sheet.name) else {
            continue;
        };
        let bytes = crate::patch::stage_read_part(path, part)
            .ok_or_else(|| anyhow::anyhow!("缺少工作表 {part}"))?;
        if !sheet.hyperlinks_dirty {
            let xml = crate::xlsx::patch_xml_text(&bytes, part)?;
            if load_sheet(path, part, &xml) == *sheet.hyperlinks {
                continue;
            }
        }
        let rels_name = rels_part(part);
        let rels_xml = rels::read(path, &rels_name)?.unwrap_or_else(|| rels::document(&[]));
        // 去掉旧的 hyperlink 关系，保留根元素、图片/图表等
        let kept_rels = rels::remove(&rels_xml, |rel| rel.has_type("hyperlink"))?.unwrap_or_else(|| rels_xml.clone());
        let taken_ids: std::collections::HashSet<String> =
            rels::list(&kept_rels).into_iter().map(|rel| rel.id).collect();
        let mut links_xml = String::new();
        let mut rels_add = Vec::new();
        let mut items: Vec<((u32, u32), &Hyperlink)> = sheet
            .hyperlinks
            .iter()
            .map(|(k, v)| (*k, v))
            .collect();
        items.sort_by_key(|(k, _)| *k);
        let mut n = 0usize;
        for ((r, c), link) in items {
            let mut reference = crate::model::cell_name(r, c);
            if link.span != (0, 0) {
                reference.push(':');
                reference.push_str(&crate::model::cell_name(r.saturating_add(link.span.0), c.saturating_add(link.span.1)));
            }
            links_xml.push_str(&format!("<hyperlink ref=\"{reference}\""));
            if !link.target.is_empty() {
                let rid = loop {
                    n += 1;
                    let rid = format!("rIdHk{n}");
                    if !taken_ids.contains(rid.as_str()) { break rid; }
                };
                links_xml.push_str(&format!(" r:id=\"{rid}\""));
                rels_add.push(rels::Rel {
                    external: link.external,
                    ..rels::Rel::office(rid, "hyperlink", link.target.as_str())
                });
            }
            if !link.location.is_empty() {
                links_xml.push_str(&format!(" location=\"{}\"", crate::xml_text::attr(&link.location)));
            }
            if !link.tooltip.is_empty() {
                links_xml.push_str(&format!(" tooltip=\"{}\"", crate::xml_text::attr(&link.tooltip)));
            }
            for (name, value) in &link.attributes {
                links_xml.push_str(&format!(" {name}=\"{}\"", crate::xml_text::attr(value)));
            }
            links_xml.push_str("/>");
        }
        let block = if !links_xml.is_empty() {
            let ns = if !rels_add.is_empty() {
                " xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\""
            } else { "" };
            Some(format!("<hyperlinks{ns}>{links_xml}</hyperlinks>"))
        } else {
            None
        };
        if let Some(updated_sheet) = crate::patch::transform_worksheet(part, &bytes, true, |shell| {
            Ok(splice_links(shell, block.as_deref()))
        })? {
            pending.push((part.clone(), updated_sheet));
        }
        let new_rels = rels::append(&kept_rels, &rels_add)?;
        if new_rels != rels_xml {
            pending.push((rels_name, new_rels.into_bytes()));
        }
    }
    if !pending.is_empty() {
        crate::patch::append_entries(path, &pending)?;
    }
    Ok(())
}


/// 剥离旧 `<hyperlinks>…</hyperlinks>`（支持 `<x:worksheet>` 等命名空间前缀）并按 schema 位置插入新块。
fn splice_links(xml: &str, new_block: Option<&str>) -> String {
    let pfx = crate::patch::worksheet_root_prefix(xml);
    let stripped = crate::patch::strip_tag_for_prefix(xml, "hyperlinks", pfx);
    let Some(block) = new_block else {
        return stripped;
    };
    let block_out = crate::patch::apply_xml_prefix(block, pfx);
    let at = find_insert(&stripped, pfx);
    let mut out = String::with_capacity(stripped.len() + block_out.len());
    out.push_str(&stripped[..at]);
    out.push_str(&block_out);
    out.push_str(&stripped[at..]);
    out
}

/// schema 位置：在 dataValidations 之后，printOptions/pageMargins/pageSetup 之前（支持命名空间前缀且不误匹配嵌套 extLst）
fn find_insert(xml: &str, pfx: &str) -> usize {
    const AFTER_HYPERLINKS: &[&str] = &[
        "printOptions",
        "pageMargins",
        "pageSetup",
        "headerFooter",
        "rowBreaks",
        "colBreaks",
        "customProperties",
        "cellWatches",
        "ignoredErrors",
        "smartTags",
        "drawing",
        "legacyDrawing",
        "drawingHF",
        "picture",
        "oleObjects",
        "controls",
        "webPublishItems",
        "tableParts",
        "extLst",
    ];
    crate::patch::find_worksheet_insert_pos(xml, pfx, AFTER_HYPERLINKS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retarget_preserves_worksheet_range_and_unedited_attributes() {
        let link = Hyperlink {
            span: (3, 4),
            attributes: vec![("display".into(), "old".into())],
            target: "https://example.com".into(),
            external: true,
            ..Default::default()
        };
        let edited = Hyperlink::retarget(Some(&link), "#Budget!B2", "tip".into());
        assert_eq!(edited.span, link.span);
        assert_eq!(edited.attributes, link.attributes);
        assert!(!edited.external && edited.target.is_empty());
        assert_eq!(edited.location, "Budget!B2");
        let back = Hyperlink::retarget(Some(&edited), &link.target, String::new());
        assert_eq!(back, link);
    }

    #[test]
    fn parses_hyperlink_tags() {
        let xml = r#"<worksheet><hyperlinks><hyperlink ref="A1" r:id="rId1"/><hyperlink ref="B2" location="Sheet1!A1" tooltip="内部"/></hyperlinks></worksheet>"#;
        let list = parse_sheet(xml);
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].r, list[0].c), (0, 0));
        assert_eq!(list[0].rid.as_deref(), Some("rId1"));
        assert_eq!(list[1].location.as_deref(), Some("Sheet1!A1"));
    }

    #[test]
    fn rels_part_path() {
        assert_eq!(rels_part("xl/worksheets/sheet1.xml"), "xl/worksheets/_rels/sheet1.xml.rels");
    }

    #[test]
    fn splice_links_replaces_and_clears_the_block() {
        let sheet_with = r#"<worksheet><sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData><hyperlinks><hyperlink ref="A1" r:id="rId1"/></hyperlinks><pageMargins/></worksheet>"#;
        let replaced = splice_links(sheet_with, Some(r#"<hyperlinks><hyperlink ref="B2" r:id="rId2"/></hyperlinks>"#));
        assert!(!replaced.contains("rId1") && replaced.contains("rId2") && replaced.contains("<sheetData>"));
        let cleared = splice_links(sheet_with, None);
        assert!(!cleared.contains("<hyperlinks") && cleared.contains("<pageMargins/>"));
    }

    #[test]
    fn spanned_lookup_finds_the_same_cells_as_reading_every_link() {
        let mut map: crate::model::CellMetadata<(u32, u32), Hyperlink> = Default::default();
        // Rectangles that do not overlap: tall, wide, blocks and single cells.
        for k in 0..40u32 {
            let span = [(0, 0), (3, 0), (0, 2), (4, 2)][k as usize % 4];
            map.insert((k * 6, k % 5), Hyperlink { location: format!("k{k}"), span, ..Default::default() });
        }
        map.insert((2, 10), Hyperlink { location: "long".into(), span: (230, 0), ..Default::default() });
        let check = |map: &crate::model::CellMetadata<(u32, u32), Hyperlink>| {
            for r in 0..250 {
                for c in 0..12 {
                    let want = map.iter().find(|(pos, link)| link.covers(**pos, (r, c))).map(|(pos, _)| *pos);
                    assert_eq!(lookup(map, r, c).map(|(pos, _)| pos), want, "({r}, {c})");
                }
            }
        };
        check(&map);
        map.remove(&(2, 10));
        check(&map);
        map.insert((100, 8), Hyperlink { location: "new".into(), span: (1, 3), ..Default::default() });
        check(&map);
    }

    #[test]
    fn lookup_handles_spanned_hyperlinks_and_case_insensitive_external_rels() {
        let xml = r#"<worksheet xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData/><hyperlinks><hyperlink ref="B2:B5" r:id="rId1" location="/sheets/1"/></hyperlinks></worksheet>"#;
        let rels_xml = "\u{feff}<?xml version=\"1.0\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"https://pcnfjf3zymdu.feishu.cn/wiki/abc\" TargetMode=\"external\"/></Relationships>";
        let raw = parse_sheet(xml);
        let rels = parse_rels_xml(rels_xml);
        let map: crate::model::CellMetadata<(u32, u32), Hyperlink> = resolve_links(raw, rels).into();
        assert!(has_spanned(&map));
        assert!(lookup(&map, 0, 1).is_none());
        let (anchor, link) = lookup(&map, 3, 1).expect("B4 inside B2:B5 span must resolve");
        assert_eq!(anchor, (1, 1));
        assert!(link.external);
        assert_eq!(link.target, "https://pcnfjf3zymdu.feishu.cn/wiki/abc");
        assert_eq!(link.location, "/sheets/1");
        assert!(lookup_with_hint(&map, 3, 1, false).is_none());
        assert!(lookup_with_hint(&map, 1, 1, false).is_some());
    }

    #[test]
    fn h7_splice_links_handles_prefixed_worksheet_and_schema_order() {
        let ws = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><x:sheetData/><x:conditionalFormatting sqref="A1"><x:cfRule type="dataBar" priority="1"><x:extLst/></x:cfRule></x:conditionalFormatting><x:pageMargins left="0.7"/><x:extLst/></x:worksheet>"#;
        let block = r#"<hyperlinks xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><hyperlink ref="A1" r:id="rId1"/></hyperlinks>"#;
        let inserted = splice_links(ws, Some(block));
        let doc = roxmltree::Document::parse(&inserted).expect("prefixed worksheet with hyperlinks must be well-formed");
        let root_children: Vec<&str> = doc
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(
            root_children,
            vec!["sheetData", "conditionalFormatting", "hyperlinks", "pageMargins", "extLst"]
        );
        assert!(inserted.contains("<x:hyperlinks") && inserted.contains("<x:hyperlink "));

        let replaced = splice_links(&inserted, Some(r#"<hyperlinks><hyperlink ref="B2" location="Sheet2!A1"/></hyperlinks>"#));
        assert!(!replaced.contains("rId1") && replaced.contains("<x:hyperlink ref=\"B2\""));
        let cleared = splice_links(&replaced, None);
        assert!(!cleared.contains("hyperlinks") && cleared.contains("<x:pageMargins"));
    }

    #[test]
    fn h3_hyperlinks_esc_strips_xml_illegal_control_chars() {
        let escaped = crate::xml_text::attr("提示\x00\x08\x0B\x0C\x1F\r\n\t\u{FFFE}\u{FFFF}&<>\"");
        let xml = format!(r#"<hyperlink ref="A1" tooltip="{escaped}"/>"#);
        roxmltree::Document::parse(&xml).expect("escaped hyperlink attribute must be valid XML 1.0");
        assert!(escaped.contains("&#13;"));
        assert!(!escaped.contains('\x00') && !escaped.contains('\x0B') && !escaped.contains('\x0C'));
        assert!(!escaped.contains('\u{FFFE}') && !escaped.contains('\u{FFFF}'));
    }
}
