use super::{parse_rels, read_zip_part, rels_path};
use crate::{
    model::Workbook,
    pivot::member_is_selected,
    pivot_engine::{PivotSlicerSpec, PivotTableModel, next_pivot_id},
};
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Seek},
    path::Path,
};

const WB: &str = "xl/workbook.xml";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
const X15: &str = "http://schemas.microsoft.com/office/spreadsheetml/2010/11/main";
const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const XDR: &str = "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing";
const DRAW: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
use crate::pivot_parts2::esc;

fn attr<'a>(n: roxmltree::Node<'a, '_>, k: &str) -> &'a str {
    n.attribute(k).unwrap_or("")
}

fn cache_member(n: roxmltree::Node, system: crate::model::DateSystem) -> Option<String> {
    crate::pivot_parts2::cache_items::parse_member(n.tag_name().name(), attr(n, "v"), system)
}
fn xml<R: Read + Seek>(z: &mut zip::ZipArchive<R>, part: &str) -> Option<String> {
    String::from_utf8(read_zip_part(z, part)?).ok()
}

fn d_selected(root: roxmltree::Node) -> Option<Vec<usize>> {
    let list = root.descendants().find(|n| n.has_tag_name("items"))?;
    let entries: Vec<_> = list.children().filter(|n| n.has_tag_name("i")).collect();
    let selected: Vec<_> = entries
        .iter()
        .filter(|n| matches!(n.attribute("s"), Some("1" | "true")))
        .filter_map(|n| attr(*n, "x").parse().ok())
        .collect();
    (selected.len() < entries.len()).then_some(selected)
}

pub(super) fn load<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
    sheets: &[(String, String)],
    sheet_ids: &HashMap<String, String>,
    rels: &[(String, String, String)],
    models: &mut [PivotTableModel],
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
) {
    if !rels
        .iter()
        .any(|(_, k, _)| k.ends_with("/slicerCache") || k.ends_with("/timelineCache"))
    {
        return;
    }
    let mut shared_by_cache = HashMap::new();
    for (_, kind, part) in rels {
        if !kind.ends_with("/pivotCacheDefinition") {
            continue;
        }
        let Some(s) = xml(zip, part) else { continue };
        let Ok(d) = roxmltree::Document::parse(&s) else {
            continue;
        };
        let Some(id) = d.descendants().find_map(|n| n.attribute("pivotCacheId")) else {
            continue;
        };
        for field in d.descendants().filter(|n| n.has_tag_name("cacheField")) {
            let Some(values) = field.children().find(|v| v.has_tag_name("sharedItems")) else {
                continue;
            };
            let labels = values
                .children()
                .filter(|v| v.is_element())
                .filter_map(|v| cache_member(v, wb.date_system))
                .collect::<Vec<_>>();
            shared_by_cache.insert((id.to_owned(), attr(field, "name").to_owned()), labels);
        }
    }
    let mut caches = HashMap::new();
    for (_, kind, part) in rels {
        if !kind.ends_with("/slicerCache") && !kind.ends_with("/timelineCache") {
            continue;
        }
        let Some(s) = xml(zip, part) else { continue };
        let Ok(doc) = roxmltree::Document::parse(&s) else {
            continue;
        };
        let root = doc.root_element();
        let targets: Vec<_> = root
            .descendants()
            .filter(|n| n.has_tag_name("pivotTable"))
            // tabId is workbook.xml's sheetId, not the tab position or the
            // sheet containing the drawing. Never broaden an unknown target.
            .filter_map(|n| {
                let sheet = sheet_ids.get(attr(n, "tabId"))?;
                let name = crate::xlsx::decode_xstring(n.attribute("name")?).into_owned();
                Some((sheet, name))
            })
            .collect();
        let field = attr(root, "sourceName").to_owned();
        let indices = d_selected(root);
        let selected = root
            .descendants()
            .find_map(|n| n.attribute("pivotCacheId"))
            .and_then(|id| shared_by_cache.get(&(id.to_owned(), field.clone())))
            .and_then(|labels| {
                indices.as_ref().map(|idx| {
                    idx.iter()
                        .filter_map(|&i| labels.get(i).cloned())
                        .collect::<Vec<_>>()
                })
            });
        let range = root
            .descendants()
            .find(|n| n.has_tag_name("selection"))
            .map(|n| {
                (
                    attr(n, "startDate").to_owned(),
                    attr(n, "endDate").to_owned(),
                )
            });
        caches.insert(
            attr(root, "name").to_owned(),
            (field, targets, selected, range),
        );
    }
    for (sheet, part) in sheets {
        let Some(host) = wb.sheets.iter().find(|s| s.name == *sheet) else {
            continue;
        };
        let Some(data) = read_zip_part(zip, &rels_path(part)) else {
            continue;
        };
        let rels = parse_rels(&data, part);
        let mut positions = HashMap::new();
        for (_, kind, p) in &rels {
            if !kind.ends_with("/drawing") {
                continue;
            }
            let s: std::sync::Arc<str> = match drawing_cache {
                Some(cache) => {
                    let Some(cached) = cache.get_or_read(zip, p) else { continue };
                    cached
                }
                None => {
                    let Some(raw) = xml(zip, p) else { continue };
                    raw.into()
                }
            };
            if !s.contains("slicer") && !s.contains("timeslicer") {
                continue;
            }
            let Ok(d) = roxmltree::Document::parse(&s) else {
                continue;
            };
            let grid = ControlGrid::new(host);
            for anchor in d.root_element().descendants().filter(is_control_anchor) {
                let Some(object) = anchor
                    .descendants()
                    .find(|n| n.has_tag_name("slicer") || n.has_tag_name("timeslicer"))
                else {
                    continue;
                };
                let xy = |end: &str| {
                    let n = anchor.children().find(|n| n.has_tag_name(end))?;
                    grid.point(n)
                };
                if let Some(from) = xy("from") {
                    let (w, h) = xy("to").map_or((224., 196.), |v| {
                        ((v[0] - from[0]).max(80.), (v[1] - from[1]).max(60.))
                    });
                    // Saving edits the first matching anchor. Keep that choice
                    // when another compatibility branch repeats the name.
                    positions.entry(attr(object, "name").to_owned()).or_insert((from, w, h));
                }
            }
        }
        for (_, kind, p) in &rels {
            let timeline = kind.ends_with("/timeline");
            if !timeline && !kind.ends_with("/slicer") {
                continue;
            }
            let Some(s) = xml(zip, p) else { continue };
            let Ok(d) = roxmltree::Document::parse(&s) else {
                continue;
            };
            for obj in d
                .root_element()
                .children()
                .filter(|n| n.has_tag_name(if timeline { "timeline" } else { "slicer" }))
            {
                let name = attr(obj, "name");
                let cache = attr(obj, "cache");
                let Some((field, pivots, selected, range)) = caches.get(cache) else {
                    continue;
                };
                let &(pos, width, height) = positions.get(name).unwrap_or(&([520., 210.], 224., if timeline { 132. } else { 196. }));
                let style_preset = style_preset_from_name(obj.attribute("styleName"));
                let timeline_level = attr(obj, "level")
                    .parse::<u8>()
                    .or_else(|_| attr(obj, "selectionLevel").parse::<u8>())
                    .unwrap_or(2)
                    .min(3);
                let timeline_range = if timeline {
                    range.as_ref().and_then(|(lo, hi)| {
                        let a = lo.get(..10).unwrap_or(lo).trim();
                        let b = hi.get(..10).unwrap_or(hi).trim();
                        (!a.is_empty() && !b.is_empty()).then(|| (a.to_owned(), b.to_owned()))
                    })
                } else {
                    None
                };
                for model in models
                    .iter_mut()
                    .filter(|m| wb.sheets.get(m.target_sheet).is_some_and(|target| {
                        pivots.iter().any(|(sheet, name)| {
                            **sheet == target.name && name.eq_ignore_ascii_case(&m.name)
                        })
                    }))
                {
                    let Some(src) = wb.sheets.iter().find(|s| s.name == model.source_sheet) else {
                        continue;
                    };
                    let Some(col) = crate::pivot_engine::source_field_names(src, model.spec.source).iter()
                        .position(|name| name.eq_ignore_ascii_case(&crate::xlsx::decode_xstring(field)))
                        .map(|i| model.spec.source.1 + i as u32)
                    else {
                        continue;
                    };
                    let keep = if timeline {
                        range.as_ref().map(|(lo, hi)| crate::pivot_source::timeline_members(
                            src,
                            crate::pivot_source::DateFormats::Table(&wb.styles),
                            model.spec.source,
                            col,
                            (lo, hi),
                            wb.date_system,
                        ))
                    } else {
                        selected.clone()
                    };
                    if let Some(keep) = keep
                        && !keep.is_empty()
                    {
                        // The report repeats the timeline's range as a filter of its own.
                        let range = timeline_range.as_ref().and_then(|r| crate::pivot_field_filter::date::between(r, wb.date_system));
                        let options = &mut model.options;
                        for (field, ext) in model.spec.rows.iter().zip(&mut options.row_ext)
                            .chain(model.spec.cols.iter().zip(&mut options.col_ext))
                        {
                            if timeline && field.col == col && ext.date_filter == range {
                                ext.date_filter = None;
                            }
                        }
                        if let Some(f) = model.spec.filters.iter_mut().find(|f| f.col == col) {
                            f.keep = keep;
                        } else {
                            model.options.slicer_filters.insert(col, keep);
                        }
                    }
                    model.options.slicers.push(PivotSlicerSpec {
                        id: next_pivot_id(),
                        col,
                        title: crate::xlsx::decode_xstring(obj.attribute("caption").unwrap_or(name)).into_owned(),
                        pos,
                        width,
                        height,
                        columns: attr(obj, "columnCount").parse().unwrap_or(1),
                        style_preset,
                        multi_select: false,
                        native_name: name.to_owned(),
                        cache_name: cache.to_owned(),
                        timeline,
                        timeline_level,
                        timeline_range: timeline_range.clone(),
                        display_sheet: Some(host.identity),
                    });
                }
            }
        }
    }
}

// The patch is staged in memory so all relationships, extensions and object parts
// are installed together. Unknown extensions and unrelated drawings remain intact.
struct Parts<'a, R: Read + Seek> {
    zip: &'a mut zip::ZipArchive<R>,
    writes: BTreeMap<String, String>,
}
impl<R: Read + Seek> Parts<'_, R> {
    fn read(&mut self, p: &str) -> Option<String> {
        self.writes.get(p).cloned().or_else(|| xml(self.zip, p))
    }
    fn put(&mut self, p: &str, s: String) {
        self.writes.insert(p.to_owned(), s);
    }
    fn rels(&mut self, p: &str) -> Vec<(String, String, String)> {
        self.read(&rels_path(p))
            .map(|s| parse_rels(s.as_bytes(), p))
            .unwrap_or_default()
    }
    fn link(&mut self, p: &str, part: &str, kind: &str) -> Result<String> {
        let rels = self.rels(p);
        if let Some((id, _, _)) = rels.iter().find(|(_, k, t)| k == kind && t == part) {
            return Ok(id.clone());
        }
        use crate::package_rels as rels;
        let path = rels_path(p);
        let x = self.read(&path).unwrap_or_else(|| rels::document(&[]));
        let id = rels::next_id_in(&x);
        let x = rels::append(&x, &[rels::Rel::new(id.as_str(), kind, format!("/{part}"))])?;
        self.put(&path, x);
        Ok(id)
    }
    fn override_part(&mut self, part: &str, kind: &str) -> Result<()> {
        let p = "[Content_Types].xml";
        let mut x = self.read(p).context("缺少内容类型表")?;
        let existing = roxmltree::Document::parse(&x)?.descendants().any(|n| {
            n.attribute("PartName")
                .is_some_and(|s| s.trim_start_matches('/') == part)
        });
        if !existing {
            insert(
                &mut x,
                "Types",
                &format!(
                    r#"<Override xmlns="http://schemas.openxmlformats.org/package/2006/content-types" PartName="/{part}" ContentType="{kind}"/>"#
                ),
            )?;
            self.put(p, x);
        }
        Ok(())
    }
    fn register(
        &mut self,
        part: &str,
        guid: &str,
        list: &str,
        item: &str,
        ns: &str,
        rid: &str,
        grid: Option<&mut ControlGrid<'_>>,
    ) -> Result<()> {
        let mut x = self.read(part).context("缺少切片器宿主部件")?;
        let child = format!(r#"<p:{item} xmlns:p="{ns}" xmlns:r="{REL}" r:id="{rid}"/>"#);
        let doc = roxmltree::Document::parse(&x)?;
        if let Some(grid) = grid {
            grid.project_saved_rows(doc.root_element());
        }
        if let Some(l) = doc.descendants().find(|n| n.has_tag_name((ns, list))) {
            if l.children().any(|n| n.attribute((REL, "id")) == Some(rid)) {
                return Ok(());
            }
            let range = l.range();
            let frag = append_node(&x, l, &child)?;
            x.replace_range(range, &frag);
        } else {
            let ext = format!(
                r#"<ext xmlns="{MAIN}" uri="{guid}"><p:{list} xmlns:p="{ns}">{child}</p:{list}></ext>"#
            );
            if let Some(el) = doc
                .root_element()
                .children()
                .find(|n| n.has_tag_name("extLst"))
            {
                let range = el.range();
                let frag = append_node(&x, el, &ext)?;
                x.replace_range(range, &frag);
            } else {
                let root = doc.root_element().tag_name().name().to_owned();
                insert(
                    &mut x,
                    &root,
                    &format!(r#"<extLst xmlns="{MAIN}">{ext}</extLst>"#),
                )?;
            }
        }
        self.put(part, x);
        Ok(())
    }
    fn fresh(&mut self, dir: &str, name: &str) -> String {
        (1..)
            .map(|i| format!("xl/{dir}/{name}{i}.xml"))
            .find(|p| !self.writes.contains_key(p) && self.zip.index_for_name(p).is_none())
            .unwrap()
    }
}
fn append_node(xml: &str, n: roxmltree::Node, child: &str) -> Result<String> {
    let old = &xml[n.range()];
    if let Some(start) = old.strip_suffix("/>") {
        let nm = start
            .trim_start_matches('<')
            .split_ascii_whitespace()
            .next()
            .context("空元素")?;
        Ok(format!("{start}>{child}</{nm}>"))
    } else {
        let i = old.rfind("</").context("缺少元素结束标记")?;
        Ok(format!("{}{child}{}", &old[..i], &old[i..]))
    }
}
fn insert(xml: &mut String, parent: &str, child: &str) -> Result<()> {
    let d = roxmltree::Document::parse(xml)?;
    let n = d
        .descendants()
        .find(|n| n.has_tag_name(parent))
        .context("缺少父元素")?;
    let range = n.range();
    let s = append_node(xml, n, child)?;
    xml.replace_range(range, &s);
    Ok(())
}
fn control_names(s: &PivotSlicerSpec) -> (String, String) {
    let stem = if s.timeline { "Timeline" } else { "Slicer" };
    let name = if s.native_name.is_empty() {
        format!("{stem}_{}", s.id)
    } else {
        s.native_name.clone()
    };
    let cache = if s.cache_name.is_empty() {
        format!("{name}_Cache")
    } else {
        s.cache_name.clone()
    };
    (name, cache)
}
/// Slicer and cache names as written to the file.
///
/// Pivots which can no longer use one PivotCache cannot keep a common slicer cache either. The
/// first of them keeps the names, the others get their own, derived from their stable id so that
/// every later save finds the same parts again.
fn saved_control_names(
    wb: &Workbook,
    model: &PivotTableModel,
    s: &PivotSlicerSpec,
) -> (String, String) {
    let (name, cache) = control_names(s);
    let mut groups: Vec<Vec<&PivotTableModel>> = Vec::new();
    for p in &wb.pivots {
        if !p.options.slicers.iter().any(|o| control_names(o).1 == cache) {
            continue;
        }
        match groups.iter_mut().find(|g| {
            g.iter().all(|o| o.shares_cache(p) && o.can_share_slicer_cache(p, wb))
        }) {
            Some(group) => group.push(p),
            None => groups.push(vec![p]),
        }
    }
    let own = groups.iter().position(|g| g.iter().any(|p| p.id == model.id)).unwrap_or(0);
    if own == 0 {
        return (name, cache);
    }
    let id = groups[own][0].id;
    let name_taken = groups[..own].iter().flatten().any(|p| {
        p.options.slicers.iter().any(|o| control_names(o) == (name.clone(), cache.clone()))
    });
    (
        if name_taken { format!("{name}_p{id}") } else { name },
        format!("{cache}_p{id}"),
    )
}
fn style_preset_from_name(name: Option<&str>) -> u8 {
    let Some(s) = name else { return 0 };
    let low = s.to_ascii_lowercase();
    if low.ends_with("dark1") || low.ends_with("light5") || low.contains("dark") {
        4
    } else if low.ends_with("light6") || low.contains("green") {
        1
    } else if low.ends_with("light2") || low.contains("orange") {
        2
    } else if low.ends_with("light3") || low.contains("gray") {
        3
    } else if low.ends_with("light4") || low.contains("pink") {
        5
    } else {
        0
    }
}

fn style_name_for_preset(timeline: bool, preset: u8) -> &'static str {
    if timeline {
        match preset {
            1 => "TimeSlicerStyleLight6",
            2 => "TimeSlicerStyleLight2",
            3 => "TimeSlicerStyleLight3",
            4 => "TimeSlicerStyleDark1",
            5 => "TimeSlicerStyleLight4",
            _ => "TimeSlicerStyleLight1",
        }
    } else {
        match preset {
            1 => "SlicerStyleLight6",
            2 => "SlicerStyleLight2",
            3 => "SlicerStyleLight3",
            4 => "SlicerStyleDark1",
            5 => "SlicerStyleLight4",
            _ => "SlicerStyleLight1",
        }
    }
}

fn is_control_anchor(n: &roxmltree::Node<'_, '_>) -> bool {
    n.has_tag_name("twoCellAnchor")
        || n.has_tag_name("oneCellAnchor")
        || n.has_tag_name("absoluteAnchor")
}

struct ControlGrid<'a> {
    cols: std::borrow::Cow<'a, crate::layout::Axis>,
    rows: std::borrow::Cow<'a, crate::layout::Axis>,
}

impl<'a> ControlGrid<'a> {
    fn new(sheet: &'a crate::model::Sheet) -> Self {
        Self {
            cols: crate::pic::visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None),
            rows: crate::pic::visible_axis_cow(
                &sheet.rows,
                &sheet.hidden_rows,
                Some(&sheet.hidden_rows_user),
            ),
        }
    }

    // 新簿写出的默认行高可能与内存值不同。只投影默认尺寸，保留显式行高和隐藏段。
    fn project_saved_rows(&mut self, root: roxmltree::Node<'_, '_>) {
        use crate::xml_scope::UnqualifiedAttrs;
        let Some(format) = crate::xml_scope::child(root, "sheetFormatPr") else {
            return;
        };
        let px = if format
            .unqualified_attr("zeroHeight")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            0.
        } else if let Some(pt) = format
            .unqualified_attr("defaultRowHeight")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.)
        {
            crate::layout::pt_to_px(pt)
        } else {
            return;
        };
        if (px - self.rows.default_size()).abs() > 0.01 {
            self.rows.to_mut().set_default(px);
        }
    }

    fn point(&self, marker: roxmltree::Node<'_, '_>) -> Option<[f32; 2]> {
        let part = |key: &str| {
            marker
                .children()
                .find(|q| q.has_tag_name(key))?
                .text()?
                .trim()
                .parse::<i64>()
                .ok()
        };
        let x = u32::try_from(part("col")?).ok()?;
        let y = u32::try_from(part("row")?).ok()?;
        if x > crate::sync::MAX_COLS || y > crate::sync::MAX_ROWS {
            return None;
        }
        Some([
            self.cols.pos(x) + part("colOff").unwrap_or_default() as f32 / 9525.,
            self.rows.pos(y) + part("rowOff").unwrap_or_default() as f32 / 9525.,
        ])
    }

    fn marker(&self, x: f32, y: f32) -> [u32; 4] {
        let axis = |a: &crate::layout::Axis, px: f32, max: u32| {
            let px = px.max(0.);
            let i = a.index_at(px).min(max - 1);
            (i, ((px - a.pos(i)) * 9525.).round().max(0.) as u32)
        };
        let (col, dx) = axis(&self.cols, x, crate::sync::MAX_COLS);
        let (row, dy) = axis(&self.rows, y, crate::sync::MAX_ROWS);
        [col, dx, row, dy]
    }
}

fn drawing_frame(s: &PivotSlicerSpec, name: &str, id: u32, grid: &ControlGrid<'_>) -> String {
    let (tag, uri) = if s.timeline {
        (
            "timeslicer",
            "http://schemas.microsoft.com/office/drawing/2012/timeslicer",
        )
    } else {
        (
            "slicer",
            "http://schemas.microsoft.com/office/drawing/2010/slicer",
        )
    };
    let marker = |tag, x: f32, y: f32| {
        let [col, dx, row, dy] = grid.marker(x, y);
        format!(
            "<xdr:{tag}><xdr:col>{}</xdr:col><xdr:colOff>{}</xdr:colOff><xdr:row>{}</xdr:row><xdr:rowOff>{}</xdr:rowOff></xdr:{tag}>",
            col, dx, row, dy
        )
    };
    let from = marker("from", s.pos[0], s.pos[1]);
    let to = marker("to", s.pos[0] + s.width, s.pos[1] + s.height.max(60.));
    format!(
        r#"<xdr:twoCellAnchor xmlns:xdr="{XDR}" xmlns:a="{DRAW}">{from}{to}<xdr:graphicFrame macro=""><xdr:nvGraphicFramePr><xdr:cNvPr id="{id}" name="{name}"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm><a:graphic><a:graphicData uri="{uri}"><sle:{tag} xmlns:sle="{uri}" name="{name}"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor>"#
    )
}
struct SharedItemNode {
    tag: String,
    raw_v: String,
    raw_xml: String,
    member_key: Option<String>,
}

fn date_for_cache_item(
    tag: &str,
    raw_v: &str,
    has_dates: bool,
    ds: crate::model::DateSystem,
) -> Option<String> {
    let parse_tag = if has_dates {
        if tag == "d" { "d" } else { return None }
    } else {
        match tag {
            "d" | "n" | "s" => tag,
            _ => return None,
        }
    };
    let value = crate::pivot_parts2::cache_items::parse_cache_value(parse_tag, raw_v, ds)?;
    let (y, m, d) = crate::formula::with_date_system(ds, || crate::pivot::parse_date_ymd(&value))?;
    Some(format!("{y:04}-{m:02}-{d:02}T00:00:00"))
}

fn rewrite_timeline_shared_items(
    item_nodes: &[SharedItemNode],
    parsed_dates: &[Option<String>],
    min_date: &str,
    max_date: &str,
) -> String {
    use std::fmt::Write as _;
    let mut has_blank = false;
    let mut has_string = false;
    let mut long_text = false;
    let mut fraction = false;
    let mut numbers: Option<(f64, f64)> = None;
    let mut field_items = String::new();
    for (node, parsed) in item_nodes.iter().zip(parsed_dates) {
        if let Some(iso) = parsed {
            let _ = write!(field_items, r#"<d v="{iso}"/>"#);
            continue;
        }
        match node.tag.as_str() {
            "m" => {
                has_blank = true;
                field_items.push_str("<m/>");
            }
            "b" | "e" => {
                has_string = true;
                field_items.push_str(&node.raw_xml);
            }
            "n" => {
                if let Ok(n) = node.raw_v.parse::<f64>()
                    && n.is_finite()
                {
                    fraction |= n.fract() != 0.0;
                    numbers = Some(numbers.map_or((n, n), |(lo, hi)| (lo.min(n), hi.max(n))));
                    field_items.push_str(&node.raw_xml);
                } else {
                    has_string = true;
                    field_items.push_str(&node.raw_xml);
                }
            }
            "s" => {
                has_string = true;
                let decoded = crate::xlsx::decode_xstring(&node.raw_v);
                long_text |= decoded.len() > 255 && decoded.encode_utf16().count() > 255;
                field_items.push_str(&node.raw_xml);
            }
            _ => {
                has_string = true;
                field_items.push_str(&node.raw_xml);
            }
        }
    }
    let has_numbers = numbers.is_some();
    let mut flags = String::new();
    if !has_string && !has_blank {
        flags.push_str(r#" containsSemiMixedTypes="0""#);
    }
    if !has_string && !has_numbers {
        flags.push_str(r#" containsNonDate="0""#);
    }
    flags.push_str(r#" containsDate="1""#);
    if !has_string {
        flags.push_str(r#" containsString="0""#);
    }
    if has_blank {
        flags.push_str(r#" containsBlank="1""#);
    }
    if [has_string, has_numbers, true]
        .iter()
        .filter(|&&kind| kind)
        .count()
        > 1
    {
        flags.push_str(r#" containsMixedTypes="1""#);
    }
    if !has_numbers {
        let _ = write!(flags, r#" minDate="{min_date}" maxDate="{max_date}""#);
    }
    if let Some((lo, hi)) = numbers {
        flags.push_str(r#" containsNumber="1""#);
        if !fraction {
            flags.push_str(r#" containsInteger="1""#);
        }
        let _ = write!(flags, r#" minValue="{lo}" maxValue="{hi}""#);
    }
    if long_text {
        flags.push_str(r#" longText="1""#);
    }
    format!(
        r#"<sharedItems xmlns="{MAIN}" count="{}"{flags}>{field_items}</sharedItems>"#,
        item_nodes.len()
    )
}

fn ensure_pivot_cache_ext(cache_def: &mut String, extended_id: u32) -> Result<()> {
    let has_pivot_cache_ext = roxmltree::Document::parse(cache_def)?
        .descendants()
        .any(|n| n.has_tag_name((X14, "pivotCacheDefinition")));
    if !has_pivot_cache_ext {
        let ext = format!(
            r#"<ext xmlns="{MAIN}" uri="{{725AE2AE-9491-48be-B2B4-4EB974FC3084}}"><x14:pivotCacheDefinition xmlns:x14="{X14}" pivotCacheId="{extended_id}"/></ext>"#
        );
        if roxmltree::Document::parse(cache_def)?
            .root_element()
            .children()
            .any(|n| n.has_tag_name("extLst"))
        {
            insert(cache_def, "extLst", &ext)?;
        } else {
            insert(
                cache_def,
                "pivotCacheDefinition",
                &format!(r#"<extLst xmlns="{MAIN}">{ext}</extLst>"#),
            )?;
        }
    }
    Ok(())
}

pub(crate) fn save(
    path: &Path,
    wb: &Workbook,
    model: &PivotTableModel,
    cache_id: u32,
) -> Result<()> {
    if model.options.slicers.is_empty() {
        return Ok(());
    }
    let targets = crate::patch::sheet_targets(path)?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut pkg = Parts {
        zip: &mut zip,
        writes: BTreeMap::new(),
    };
    let cache_part = format!("xl/pivotCache/pivotCacheDefinition{cache_id}.xml");
    let mut cache_def = pkg.read(&cache_part).context("透视缓存不存在")?;
    let extended_id = 1_000_000_000u32
        .checked_add(cache_id)
        .context("缓存编号溢出")?;
    let source = wb
        .sheets
        .iter()
        .find(|s| {
            model.source_sheet_id == Some(s.identity)
                || s.name.eq_ignore_ascii_case(&model.source_sheet)
        })
        .context("透视表源工作表不存在")?;
    let field_names = crate::pivot_engine::source_field_names(source, model.spec.source);
    let workbook = pkg.read(WB).context("工作簿不存在")?;
    let wd = roxmltree::Document::parse(&workbook)?;
    let mut wrote_any_control = false;
    let mut skipped_timelines: Vec<(String, String)> = Vec::new();
    let mut grids = HashMap::new();
    for s in &model.options.slicers {
        let host = s
            .display_sheet
            .and_then(|i| wb.sheets.iter().find(|sh| sh.identity == i))
            .unwrap_or_else(|| wb.sheet(model.target_sheet));
        let sheet = targets.get(&host.name).context("切片器工作表不存在")?;
        let (raw_name, cache) = saved_control_names(wb, model, s);
        // Blank and repeated headers have a generated cache field name.
        let field = s
            .col
            .checked_sub(model.spec.source.1)
            .and_then(|i| field_names.get(i as usize))
            .cloned()
            .context("切片器字段不存在")?;
        let (ns, year, kind, root, obj, clist, cref, sguid, cguid, slist, sref) = if s.timeline {
            (
                X15,
                2011,
                "timeline",
                "timelines",
                "timeline",
                "timelineCacheRefs",
                "timelineCacheRef",
                "{7E03D99C-DC04-49d9-9315-930204A7B6E9}",
                "{D0CA8CA8-9F24-4464-BF8E-62219DCF47F9}",
                "timelineRefs",
                "timelineRef",
            )
        } else {
            (
                X14,
                2007,
                "slicer",
                "slicers",
                "slicer",
                "slicerCaches",
                "slicerCache",
                "{A8765BA9-456A-4dab-B4F3-ACF838C121DE}",
                "{BBE1A952-AA13-448e-AADC-164F8A28A991}",
                "slicerList",
                "slicer",
            )
        };
        let prefix = format!("http://schemas.microsoft.com/office/{year}/relationships/");
        let ckind = format!("{kind}Cache");
        let (item_nodes, items_range) = {
            let d = roxmltree::Document::parse(&cache_def)?;
            let f = d
                .descendants()
                .find(|n| {
                    n.has_tag_name("cacheField")
                        && crate::xlsx::decode_xstring(attr(*n, "name")) == field
                })
                .context("切片器字段不存在")?;
            let items = f
                .children()
                .find(|n| n.has_tag_name("sharedItems"))
                .context("缓存缺少项")?;
            let nodes: Vec<SharedItemNode> = items
                .children()
                .filter(|n| n.is_element())
                .map(|n| SharedItemNode {
                    tag: n.tag_name().name().to_owned(),
                    raw_v: attr(n, "v").to_owned(),
                    raw_xml: cache_def[n.range()].to_owned(),
                    member_key: cache_member(n, wb.date_system),
                })
                .collect();
            (nodes, items.range())
        };
        let member_keys: Vec<String> = item_nodes
            .iter()
            .filter_map(|n| n.member_key.clone())
            .collect();
        let keep: &[String] = model
            .spec
            .filters
            .iter()
            .find(|f| f.col == s.col)
            .map(|f| f.keep.as_slice())
            .or_else(|| model.options.slicer_filters.get(&s.col).map(Vec::as_slice))
            .unwrap_or(&[]);
        let selected = keep
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        let style_name = style_name_for_preset(s.timeline, s.style_preset);
        let (data, attrs) = if s.timeline {
            let has_dates = item_nodes.iter().any(|n| n.tag == "d");
            let parsed_dates: Vec<Option<String>> = item_nodes
                .iter()
                .map(|n| date_for_cache_item(&n.tag, &n.raw_v, has_dates, wb.date_system))
                .collect();
            let valid_dates: Vec<&str> = parsed_dates
                .iter()
                .filter_map(|d| d.as_deref())
                .collect();
            let (Some(&min), Some(&max)) = (valid_dates.iter().min(), valid_dates.iter().max())
            else {
                skipped_timelines.push((raw_name, cache));
                continue;
            };
            let min = min.to_owned();
            let max = max.to_owned();
            let selection: Vec<&str> = item_nodes
                .iter()
                .zip(&parsed_dates)
                .filter(|(node, _)| {
                    node.member_key
                        .as_deref()
                        .is_some_and(|key| member_is_selected(key, &selected))
                })
                .filter_map(|(_, d)| d.as_deref())
                .collect();
            let filt = if let Some((lo, hi)) = &s.timeline_range {
                let lo_iso = if lo.contains('T') {
                    lo.clone()
                } else {
                    format!("{lo}T00:00:00")
                };
                let hi_iso = if hi.contains('T') {
                    hi.clone()
                } else {
                    format!("{hi}T00:00:00")
                };
                format!(r#"<selection startDate="{lo_iso}" endDate="{hi_iso}"/>"#)
            } else if let (Some(&lo), Some(&hi)) = (selection.iter().min(), selection.iter().max())
                // A timeline can only express one interval. Keep disjoint page selections in
                // the report instead of widening them to include every intervening member.
                && parsed_dates.iter().zip(&item_nodes).all(|(date, node)| {
                    !date.as_deref().is_some_and(|date| (lo..=hi).contains(&date))
                        || node.member_key.as_deref().is_some_and(|k| member_is_selected(k, &selected))
                })
            {
                format!(r#"<selection startDate="{lo}" endDate="{hi}"/>"#)
            } else {
                String::new()
            };
            // Date cells are already stored as dates. Dates typed as text or bare numbers are
            // rewritten, because a timeline only accepts a date field.
            if !has_dates {
                let rewritten =
                    rewrite_timeline_shared_items(&item_nodes, &parsed_dates, &min, &max);
                cache_def.replace_range(items_range, &rewritten);
            }
            let lvl = s.timeline_level.min(3);
            let filter_type = if crate::pivot_field_filter::date::timeline_filter(
                model,
                s.col,
                &member_keys,
                wb.date_system,
            )
            .is_some()
            {
                "dateBetween"
            } else {
                "unknown"
            };
            (
                format!(
                    r#"<state minimalRefreshVersion="6" lastRefreshVersion="6" pivotCacheId="{extended_id}" filterType="{filter_type}">{filt}<bounds startDate="{min}" endDate="{max}"/></state>"#
                ),
                format!(
                    r#"level="{lvl}" selectionLevel="{lvl}" scrollPosition="{min}" styleName="{style_name}""#
                ),
            )
        } else {
            let axis_hidden: std::collections::HashSet<&str> = model
                .spec
                .rows
                .iter()
                .enumerate()
                .filter(|(_, f)| f.col == s.col && f.group == crate::pivot::GroupBy::None)
                .filter_map(|(idx, _)| model.options.row_ext.get(idx))
                .chain(
                    model
                        .spec
                        .cols
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| f.col == s.col && f.group == crate::pivot::GroupBy::None)
                        .filter_map(|(idx, _)| model.options.col_ext.get(idx)),
                )
                .flat_map(|ext| ext.hidden_items.iter().map(String::as_str))
                .collect();
            let items = member_keys
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let is_selected = (keep.is_empty() || member_is_selected(v, &selected))
                        && !member_is_selected(v, &axis_hidden);
                    format!(r#"<i x="{i}" s="{}"/>"#, u8::from(is_selected))
                })
                .collect::<String>();
            (
                format!(
                    r#"<data><tabular pivotCacheId="{extended_id}"><items count="{}">{items}</items></tabular></data>"#,
                    member_keys.len()
                ),
                format!(
                    r#"rowHeight="209550" columnCount="{}" styleName="{style_name}""#,
                    s.columns.max(1)
                ),
            )
        };
        let cache_path = pkg
            .rels(WB)
            .into_iter()
            .filter(|(_, k, _)| k == &format!("{prefix}{ckind}"))
            .find_map(|(_, _, p)| {
                let x = pkg.read(&p)?;
                let d = roxmltree::Document::parse(&x).ok()?;
                (attr(d.root_element(), "name") == cache).then_some(p)
            })
            .unwrap_or_else(|| pkg.fresh(&format!("{ckind}s"), &ckind));
        if !wrote_any_control {
            ensure_pivot_cache_ext(&mut cache_def, extended_id)?;
            wrote_any_control = true;
        }
        // Excel resolves each slicer/timeline cache through its workbook name, even
        // though the name's value is the #N/A sentinel.
        let mut wx = pkg.read(WB).context("工作簿不存在")?;
        let document = roxmltree::Document::parse(&wx)?;
        let defined = document.descendants().find(|n| {
            n.has_tag_name("definedName")
                && n.attribute("name")
                    .is_some_and(|v| v.eq_ignore_ascii_case(&cache))
        });
        if let Some(existing) = defined {
            anyhow::ensure!(
                existing.text() == Some("#N/A"),
                "切片器缓存名称与工作簿定义名称重名"
            );
        } else {
            let child = format!(
                r#"<definedName xmlns="{MAIN}" name="{}">#N/A</definedName>"#,
                esc(&cache)
            );
            if document
                .root_element()
                .children()
                .any(|n| n.has_tag_name("definedNames"))
            {
                insert(&mut wx, "definedNames", &child)?;
            } else {
                let at = document
                    .root_element()
                    .children()
                    .find(|n| {
                        matches!(
                            n.tag_name().name(),
                            "calcPr"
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
                    })
                    .map(|n| n.range().start);
                let block = format!(r#"<definedNames xmlns="{MAIN}">{child}</definedNames>"#);
                if let Some(i) = at {
                    wx.insert_str(i, &block)
                } else {
                    insert(&mut wx, "workbook", &block)?;
                }
            }
            pkg.put(WB, wx);
        }
        let name = esc(&raw_name);
        let mut peers = Vec::new();
        for p in &wb.pivots {
            if p.id != model.id
                && !p.options.slicers.iter().any(|o| saved_control_names(wb, p, o).1 == cache)
            {
                continue;
            }
            let sheet = &wb.sheet(p.target_sheet).name;
            let tab = wd
                .descendants()
                .find(|n| n.has_tag_name("sheet") && n.attribute("name") == Some(sheet))
                .and_then(|n| n.attribute("sheetId"))
                .context("透视表目标表不存在")?;
            peers.push(format!(
                r#"<pivotTable tabId="{tab}" name="{}"/>"#,
                esc(&p.name)
            ));
        }
        let pivot_list = format!("<pivotTables>{}</pivotTables>", peers.concat());
        pkg.put(&cache_path,format!(r#"<{ckind}Definition xmlns="{ns}" name="{}" sourceName="{}">{pivot_list}{data}</{ckind}Definition>"#,esc(&cache),esc(&field)));
        let cr = pkg.link(WB, &cache_path, &format!("{prefix}{ckind}"))?;
        pkg.register(WB, cguid, clist, cref, ns, &cr, None)?;
        pkg.override_part(
            &cache_path,
            &format!("application/vnd.ms-excel.{ckind}+xml"),
        )?;
        let linked = pkg.rels(sheet);
        let op = linked
            .iter()
            .find(|(_, k, _)| k == &format!("{prefix}{kind}"))
            .map(|r| r.2.clone())
            .unwrap_or_else(|| pkg.fresh(root, kind));
        let mut x = pkg
            .read(&op)
            .unwrap_or_else(|| format!(r#"<{root} xmlns="{ns}"/>"#));
        let entry = format!(
            r#"<{obj} xmlns="{ns}" name="{name}" cache="{}" caption="{}" {attrs}/>"#,
            esc(&cache),
            esc(&s.title)
        );
        let doc = roxmltree::Document::parse(&x)?;
        let range = doc
            .descendants()
            .find(|n| n.has_tag_name(obj) && esc(attr(*n, "name")) == name)
            .map(|n| n.range());
        if let Some(r) = range {
            x.replace_range(r, &entry)
        } else {
            insert(&mut x, root, &entry)?;
        }
        pkg.put(&op, x);
        let rid = pkg.link(sheet, &op, &format!("{prefix}{kind}"))?;
        let grid = grids.entry(host.identity).or_insert_with(|| ControlGrid::new(host));
        pkg.register(sheet, sguid, slist, sref, ns, &rid, Some(grid))?;
        pkg.override_part(&op, &format!("application/vnd.ms-excel.{kind}+xml"))?;
        let drawing = linked
            .iter()
            .find(|(_, k, _)| k.ends_with("/drawing"))
            .map(|r| r.2.clone())
            .unwrap_or_else(|| pkg.fresh("drawings", "drawing"));
        let mut dx = pkg
            .read(&drawing)
            .unwrap_or_else(|| format!(r#"<xdr:wsDr xmlns:xdr="{XDR}" xmlns:a="{DRAW}"/>"#));
        let dd = roxmltree::Document::parse(&dx)?;
        let matched = dd.root_element().descendants().filter(is_control_anchor).find(|n| {
            n.descendants().any(|q| {
                (q.has_tag_name("slicer") || q.has_tag_name("timeslicer"))
                    && esc(attr(q, "name")) == name
            })
        });
        if let Some(anchor) = matched {
            let from = anchor.children().find(|n| n.has_tag_name("from"));
            let to = anchor.children().find(|n| n.has_tag_name("to"));
            if let (Some(from), Some(to)) = (from, to)
                && let Some([x, y]) = grid.point(from)
                && let Some([right, bottom]) = grid.point(to)
            {
                let w = right - x;
                let h = bottom - y;
                let want_h = s.height.max(60.);
                if (x - s.pos[0]).abs() + (y - s.pos[1]).abs() + (w - s.width).abs() + (h - want_h).abs() > 1. {
                    let markers = [
                        (from, s.pos[0], s.pos[1]),
                        (to, s.pos[0] + s.width, s.pos[1] + want_h),
                    ];
                    let mut changes = Vec::new();
                    for (node, x, y) in markers {
                        for (tag, v) in ["col", "colOff", "row", "rowOff"]
                            .into_iter()
                            .zip(grid.marker(x, y))
                        {
                            if let Some(text) = node
                                .children()
                                .find(|q| q.has_tag_name(tag))
                                .and_then(|q| q.first_child())
                            {
                                changes.push((text.range(), v.to_string()));
                            }
                        }
                    }
                    changes.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
                    for (r, v) in changes {
                        dx.replace_range(r, &v);
                    }
                    pkg.put(&drawing, dx);
                }
            }
        } else {
            let id = dd
                .descendants()
                .filter(|n| n.has_tag_name("cNvPr"))
                .filter_map(|n| attr(n, "id").parse::<u32>().ok())
                .max()
                .unwrap_or(0)
                + 1;
            insert(&mut dx, "wsDr", &drawing_frame(s, &name, id, grid))?;
            pkg.put(&drawing, dx);
        }
        let dr = pkg.link(sheet, &drawing, &format!("{REL}/drawing"))?;
        if !linked.iter().any(|(_, k, _)| k.ends_with("/drawing")) {
            let sx = pkg.read(sheet).context("工作表不存在")?;
            let sx = crate::textbox::insert_drawing_tag(&sx, &dr)?;
            pkg.put(sheet, sx);
        }
        pkg.override_part(
            &drawing,
            "application/vnd.openxmlformats-officedocument.drawing+xml",
        )?;
    }
    if wrote_any_control {
        pkg.put(&cache_part, cache_def);
    }
    let mut removed_parts: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !skipped_timelines.is_empty() {
        let skipped_caches: std::collections::HashSet<String> = skipped_timelines
            .iter()
            .map(|(_, c)| c.clone())
            .collect();
        let skipped_names: std::collections::HashSet<String> = skipped_timelines
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        let mut owners: Vec<(String, String)> = Vec::new();
        let mut gone_caches: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (rid, kind, part) in pkg.rels(WB) {
            if !kind.ends_with("/timelineCache") {
                continue;
            }
            let Some(x) = pkg.read(&part) else { continue };
            let Ok(d) = roxmltree::Document::parse(&x) else {
                continue;
            };
            let cname = attr(d.root_element(), "name").to_owned();
            if skipped_caches.contains(&cname) {
                gone_caches.insert(cname);
                removed_parts.insert(part);
                owners.push((WB.to_owned(), rid));
            }
        }
        if !gone_caches.is_empty()
            && let Some(wx) = pkg.read(WB)
        {
            let cleaned = omit(&wx, |n| {
                n.has_tag_name("definedName")
                    && gone_caches.contains(attr(n, "name"))
                    && n.text() == Some("#N/A")
            })?;
            if cleaned != wx {
                pkg.put(WB, cleaned);
            }
        }
        for sheet_part in targets.values() {
            let mut gone_objs: std::collections::HashSet<String> = std::collections::HashSet::new();
            let rels = pkg.rels(sheet_part);
            for (rid, kind, part) in &rels {
                if !kind.ends_with("/timeline") {
                    continue;
                }
                let Some(x) = pkg.read(part) else { continue };
                let Ok(doc) = roxmltree::Document::parse(&x) else {
                    continue;
                };
                for n in doc.root_element().children().filter(|n| n.is_element()) {
                    let obj_name = attr(n, "name").to_owned();
                    let obj_cache = attr(n, "cache").to_owned();
                    if skipped_caches.contains(&obj_cache) || skipped_names.contains(&obj_name) {
                        gone_objs.insert(obj_name);
                    }
                }
                let rest = omit(&x, |n| {
                    n.has_tag_name("timeline") && gone_objs.contains(attr(n, "name"))
                })?;
                if rest == x {
                    continue;
                }
                if roxmltree::Document::parse(&rest)?
                    .root_element()
                    .children()
                    .any(|n| n.is_element())
                {
                    pkg.put(part, rest);
                } else {
                    removed_parts.insert(part.clone());
                    owners.push((sheet_part.clone(), rid.clone()));
                }
            }
            if gone_objs.is_empty() {
                continue;
            }
            for (_, kind, part) in &rels {
                if !kind.ends_with("/drawing") {
                    continue;
                }
                let Some(x) = pkg.read(part) else { continue };
                let out = omit(&x, |n| {
                    matches!(
                        n.tag_name().name(),
                        "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor"
                    ) && n.descendants().any(|q| {
                        q.has_tag_name("timeslicer") && gone_objs.contains(attr(q, "name"))
                    })
                })?;
                if x != out {
                    pkg.put(part, out);
                }
            }
        }
        for (p, id) in owners {
            if let Some(x) = pkg.read(&p) {
                let rest = omit(&x, |n| n.attribute((REL, "id")) == Some(id.as_str()))?;
                let clean = omit(&rest, |n| {
                    n.has_tag_name("ext")
                        && n.children().any(|c| {
                            matches!(c.tag_name().name(), "timelineRefs" | "timelineCacheRefs")
                                && !c.children().any(|v| v.is_element())
                        })
                })?;
                pkg.put(&p, clean);
            }
            let rp = rels_path(&p);
            if let Some(x) = pkg.read(&rp) {
                pkg.put(
                    &rp,
                    omit(&x, |n| {
                        n.has_tag_name("Relationship") && attr(n, "Id") == id
                    })?,
                );
            }
        }
        if !removed_parts.is_empty() {
            for part in &removed_parts {
                pkg.writes.remove(part);
            }
            let types = "[Content_Types].xml";
            if let Some(x) = pkg.read(types) {
                let out = omit(&x, |n| {
                    n.has_tag_name("Override")
                        && removed_parts.contains(attr(n, "PartName").trim_start_matches('/'))
                })?;
                if x != out {
                    pkg.put(types, out);
                }
            }
        }
    }
    let output = pkg
        .writes
        .into_iter()
        .map(|(k, v)| (k, v.into_bytes()))
        .collect::<Vec<_>>();
    drop(zip);
    if !output.is_empty() {
        crate::patch::append_entries(path, &output)?;
    }
    if !removed_parts.is_empty() {
        crate::patch::remove_entries(path, &removed_parts.into_iter().collect::<Vec<_>>())?;
    }
    Ok(())
}

fn omit(xml: &str, test: impl Fn(roxmltree::Node) -> bool) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut spans: Vec<_> = doc
        .descendants()
        .filter(|n| n.is_element() && test(*n))
        .map(|n| n.range())
        .collect();
    spans.sort_by_key(|r| (r.start, std::cmp::Reverse(r.end)));
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;
    for range in spans {
        if range.start >= pos {
            out.push_str(&xml[pos..range.start]);
            pos = range.end;
        }
    }
    out.push_str(&xml[pos..]);
    Ok(out)
}
/// Remove object parts/anchors owned by controls actually deleted from a supported pivot.
pub(crate) fn prune(
    path: &Path,
    wb: &Workbook,
    extra_removed_base: Option<(&Path, &std::collections::HashSet<String>)>,
) -> Result<()> {
    use std::collections::HashSet;
    let mut changed: HashSet<String> = wb
        .pivots
        .iter()
        .filter(|p| p.modified)
        .map(|p| p.name.clone())
        .collect();
    if let Some(base) = &wb.path {
        for part in &wb.pivots_removed_parts {
            if let Some(data) = crate::fixups::read_part_file(base, part)
                && let Ok(s) = std::str::from_utf8(&data)
                && let Ok(d) = roxmltree::Document::parse(s)
                && let Some(name) = d.root_element().attribute("name")
            {
                changed.insert(name.to_owned());
            }
        }
    }
    if let Some((base, removed_parts)) = extra_removed_base {
        for part in removed_parts {
            if !part.starts_with("xl/pivotTables/") || !part.ends_with(".xml") {
                continue;
            }
            if let Some(data) = crate::fixups::read_part_file(base, part)
                && let Ok(s) = std::str::from_utf8(&data)
                && let Ok(d) = roxmltree::Document::parse(s)
                && let Some(name) = d.root_element().attribute("name")
            {
                changed.insert(name.to_owned());
            }
        }
    }
    let has_removed_parts = !wb.pivots_removed_parts.is_empty()
        || extra_removed_base.is_some_and(|(_, parts)| !parts.is_empty());
    if changed.is_empty() && !has_removed_parts {
        return Ok(());
    }
    let changed_lower: HashSet<String> = changed.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut pkg = Parts {
        zip: &mut zip,
        writes: BTreeMap::new(),
    };
    // Pivot names are only unique within a sheet, so a listing is matched by sheet as well.
    let tabs: HashMap<String, String> = {
        let x = pkg.read(WB).context("缺少工作簿")?;
        let d = roxmltree::Document::parse(&x)?;
        d.descendants()
            .filter(|n| n.has_tag_name("sheet"))
            .map(|n| (attr(n, "sheetId").to_owned(), attr(n, "name").to_owned()))
            .collect()
    };
    let mut removed = HashSet::new();
    let mut affected = HashSet::new();
    let mut gone_caches = HashSet::new();
    let mut modified_caches = false;
    // Controls of unchanged pivots are still listed in the file under the names they had.
    let kept: HashSet<_> = wb
        .pivots
        .iter()
        .filter(|p| p.needs_rebuild(wb))
        .flat_map(|p| p.options.slicers.iter().map(move |s| saved_control_names(wb, p, s)))
        .collect();
    let mut owners = vec![];
    for (id, kind, cache) in pkg.rels(WB) {
        if !kind.ends_with("/slicerCache") && !kind.ends_with("/timelineCache") {
            continue;
        }
        let Some(x) = pkg.read(&cache) else { continue };
        let d = roxmltree::Document::parse(&x)?;
        let listed = |n: roxmltree::Node| {
            (
                attr(n, "tabId").to_owned(),
                crate::xlsx::decode_xstring(attr(n, "name")).to_ascii_lowercase(),
            )
        };
        let names: Vec<(String, String)> = d
            .descendants()
            .filter(|n| n.has_tag_name("pivotTable"))
            .map(listed)
            .collect();
        if names.is_empty() {
            continue;
        }
        let cache_name = attr(d.root_element(), "name").to_owned();
        let kept_by_pivot = |(tab, pivot): &(String, String)| -> bool {
            let Some(sheet) = tabs.get(tab) else {
                return false;
            };
            if let Some(p) = wb.pivots.iter().find(|p| {
                p.name.eq_ignore_ascii_case(pivot) && wb.sheet(p.target_sheet).name == *sheet
            }) {
                !p.needs_rebuild(wb)
                    || p.options
                        .slicers
                        .iter()
                        .any(|s| saved_control_names(wb, p, s).1 == cache_name)
            } else {
                wb.external_pivots.iter().any(|p| {
                    p.name.eq_ignore_ascii_case(pivot)
                        && wb.sheets.iter().any(|s| s.identity == p.sheet_id && s.name == *sheet)
                })
            }
        };
        let dead_names: HashSet<(String, String)> =
            names.iter().filter(|n| !kept_by_pivot(n)).cloned().collect();
        let surviving = names.iter().filter(|n| !dead_names.contains(*n)).count();
        if surviving == 0 {
            affected.insert(cache_name.clone());
            if !kept.iter().any(|(_, c)| *c == cache_name) {
                gone_caches.insert(cache_name);
                removed.insert(cache);
                owners.push((WB.to_owned(), id));
            }
        } else if !dead_names.is_empty() {
            let cleaned = omit(&x, |n| {
                n.has_tag_name("pivotTable") && dead_names.contains(&listed(n))
            })?;
            if cleaned != x {
                pkg.put(&cache, cleaned);
                modified_caches = true;
            }
        } else if names.iter().all(|(tab, pivot)| {
            if let Some(sheet) = tabs.get(tab)
                && let Some(p) = wb.pivots.iter().find(|p| {
                    p.name.eq_ignore_ascii_case(pivot) && wb.sheet(p.target_sheet).name == *sheet
                })
            {
                p.modified || p.needs_rebuild(wb)
            } else {
                changed_lower.contains(pivot)
            }
        }) {
            affected.insert(cache_name.clone());
            if !kept.iter().any(|(_, c)| *c == cache_name) {
                gone_caches.insert(cache_name);
                removed.insert(cache);
                owners.push((WB.to_owned(), id));
            }
        }
    }
    if affected.is_empty() && !modified_caches {
        return Ok(());
    }
    if !gone_caches.is_empty() {
        let x = pkg.read(WB).context("缺少工作簿")?;
        pkg.put(
            WB,
            omit(&x, |n| {
                n.has_tag_name("definedName")
                    && gone_caches.contains(attr(n, "name"))
                    && n.text() == Some("#N/A")
            })?,
        );
    }
    let sheets = if affected.is_empty() {
        HashMap::new()
    } else {
        crate::patch::sheet_targets(path)?
    };
    for sheet in sheets.values() {
        let mut gone = HashSet::new();
        let rels = pkg.rels(sheet);
        for (rid, kind, part) in &rels {
            if !kind.ends_with("/slicer") && !kind.ends_with("/timeline") {
                continue;
            }
            let Some(x) = pkg.read(part) else { continue };
            let doc = roxmltree::Document::parse(&x)?;
            for n in doc.root_element().children().filter(|n| n.is_element()) {
                let (name, cache) = (attr(n, "name").to_owned(), attr(n, "cache").to_owned());
                if affected.contains(&cache) && !kept.contains(&(name.clone(), cache)) {
                    gone.insert(name);
                }
            }
            let rest = omit(&x, |n| {
                (n.has_tag_name("slicer") || n.has_tag_name("timeline"))
                    && gone.contains(attr(n, "name"))
            })?;
            if rest == x {
                continue;
            }
            if roxmltree::Document::parse(&rest)?
                .root_element()
                .children()
                .any(|n| n.is_element())
            {
                pkg.put(part, rest);
            } else {
                removed.insert(part.clone());
                owners.push((sheet.clone(), rid.clone()));
            }
        }
        if gone.is_empty() {
            continue;
        }
        for (_, kind, part) in &rels {
            if !kind.ends_with("/drawing") {
                continue;
            }
            let Some(x) = pkg.read(part) else { continue };
            let out = omit(&x, |n| {
                matches!(
                    n.tag_name().name(),
                    "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor"
                ) && n.descendants().any(|q| {
                    (q.has_tag_name("slicer") || q.has_tag_name("timeslicer"))
                        && gone.contains(attr(q, "name"))
                })
            })?;
            if x != out {
                pkg.put(part, out);
            }
        }
    }
    for (p, id) in owners {
        let x = pkg.read(&p).context("缺少宿主部件")?;
        let rest = omit(&x, |n| n.attribute((REL, "id")) == Some(id.as_str()))?;
        // Do not retain empty registrations: Excel treats a reference-less cache list as corrupt.
        let clean = omit(&rest, |n| {
            n.has_tag_name("ext")
                && n.children().any(|c| {
                    matches!(
                        c.tag_name().name(),
                        "slicerList" | "slicerCaches" | "timelineRefs" | "timelineCacheRefs"
                    ) && !c.children().any(|v| v.is_element())
                })
        })?;
        pkg.put(&p, clean);
        let rp = rels_path(&p);
        let x = pkg.read(&rp).context("缺少关系表")?;
        pkg.put(
            &rp,
            omit(&x, |n| {
                n.has_tag_name("Relationship") && attr(n, "Id") == id
            })?,
        );
    }
    let types = "[Content_Types].xml";
    let x = pkg.read(types).context("缺少内容类型表")?;
    let out = omit(&x, |n| {
        n.has_tag_name("Override") && removed.contains(attr(n, "PartName").trim_start_matches('/'))
    })?;
    if x != out {
        pkg.put(types, out);
    }
    let output = pkg
        .writes
        .into_iter()
        .map(|(k, v)| (k, v.into_bytes()))
        .collect::<Vec<_>>();
    drop(zip);
    if !output.is_empty() {
        crate::patch::append_entries(path, &output)?;
    }
    if !removed.is_empty() {
        crate::patch::remove_entries(path, &removed.into_iter().collect::<Vec<_>>())?;
    }
    Ok(())
}

/// Excel permits distinct PivotTables to share a slicer only when they also share a PivotCache.
/// Returns `(table_part, canonical_cache_part)` pairs for any tables whose cache was redirected,
/// and removes any secondary caches that became unreferenced after redirection.
pub(crate) fn share(path: &Path, wb: &Workbook) -> Result<Vec<(String, String)>> {
    let mut groups: Vec<(&str, crate::pivot_parts2::CacheShareKey, Vec<&PivotTableModel>)> = Vec::new();
    for p in &wb.pivots {
        if p.needs_rebuild(wb)
            && let Some(key) = p.imported_cache.as_deref()
        {
            // A table's field numbers are only valid in a cache with the same field layout.
            let layout = crate::pivot_parts2::cache_share_key(p, wb);
            match groups.iter_mut().find(|(k, l, group)| {
                *k == key && *l == layout && group.iter().all(|other| {
                    other.options.calc_fields == p.options.calc_fields
                        && other.options.calc_items == p.options.calc_items
                        && crate::pivot_parts2::can_share_cache(p, other, wb)
                })
            }) {
                Some((_, _, group)) => group.push(p),
                None => groups.push((key, layout, vec![p])),
            }
        }
    }
    groups.retain(|(_, _, g)| g.len() > 1);
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut pkg = Parts {
        zip: &mut zip,
        writes: BTreeMap::new(),
    };
    let sheet_targets = crate::patch::sheet_targets(path)?;
    // Pivot names are scoped to their worksheet, so key tables by `(sheet_part, pivot_name)`
    // and match slicer/timeline pivot listings by sheet tabId as well as name.
    let tabs: HashMap<String, String> = {
        let x = pkg.read(WB).context("缺少工作簿")?;
        let d = roxmltree::Document::parse(&x)?;
        d.descendants()
            .filter(|n| n.has_tag_name("sheet"))
            .map(|n| (attr(n, "sheetId").to_owned(), attr(n, "name").to_owned()))
            .collect()
    };
    let mut tables: HashMap<(String, String), (String, String, String)> = HashMap::new();
    for part in sheet_targets.values() {
        for (_, kind, table) in pkg.rels(part) {
            if !kind.ends_with("/pivotTable") {
                continue;
            }
            if let Some(x) = pkg.read(&table) {
                let d = roxmltree::Document::parse(&x)?;
                if let Some(cache) = pkg
                    .rels(&table)
                    .into_iter()
                    .find(|(_, k, _)| k.ends_with("/pivotCacheDefinition"))
                {
                    let pivot_name =
                        crate::xlsx::decode_xstring(attr(d.root_element(), "name")).into_owned();
                    tables.insert(
                        (part.clone(), pivot_name),
                        (table, attr(d.root_element(), "cacheId").to_owned(), cache.2),
                    );
                }
            }
        }
    }
    let key_for = |p: &PivotTableModel| -> Result<(String, String)> {
        let sheet_name = wb
            .sheets
            .get(p.target_sheet)
            .map(|s| s.name.as_str())
            .context("共享透视表目标工作表不存在")?;
        let sheet_part = sheet_targets
            .get(sheet_name)
            .context("共享透视表工作表部件不存在")?;
        Ok((sheet_part.clone(), p.name.clone()))
    };
    let mut remapped: Vec<(String, String)> = Vec::new();
    let mut redirected_caches: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, _, group) in &groups {
        let first = group
            .iter()
            .max_by_key(|m| (m.options.calc_fields.len(), m.options.slicers.len()))
            .unwrap();
        let first_key = key_for(first)?;
        let (_, id, canonical) = tables.get(&first_key).context("共享缓存宿主不存在")?;
        let ext_id = format!("{}", 1_000_000_000u32 + id.parse::<u32>()?);
        for p in group {
            let p_key = key_for(p)?;
            let (part, _, cache) = tables.get(&p_key).context("共享报表不存在")?;
            if cache != canonical {
                redirected_caches.insert(cache.clone());
                remapped.push((part.clone(), canonical.clone()));
                let mut x = pkg.read(part).context("缺少透视表")?;
                let d = roxmltree::Document::parse(&x)?;
                let a = d
                    .root_element()
                    .attribute_node("cacheId")
                    .context("透视表缺少缓存编号")?
                    .range_value();
                x.replace_range(a, id);
                pkg.put(part, x);
                let rp = rels_path(part);
                let mut x = pkg.read(&rp).context("缺少透视关系")?;
                let d = roxmltree::Document::parse(&x)?;
                let r = d
                    .descendants()
                    .find(|n| attr(*n, "Type").ends_with("/pivotCacheDefinition"))
                    .context("缺少缓存关系")?;
                x.replace_range(
                    r.attribute_node("Target").unwrap().range_value(),
                    &format!("/{canonical}"),
                );
                pkg.put(&rp, x);
            }
        }
        for (_, kind, part) in pkg.rels(WB) {
            if !kind.ends_with("/slicerCache") && !kind.ends_with("/timelineCache") {
                continue;
            }
            let Some(mut x) = pkg.read(&part) else {
                continue;
            };
            let d = roxmltree::Document::parse(&x)?;
            if !d.descendants().any(|n| {
                if !n.has_tag_name("pivotTable") {
                    return false;
                }
                let listed_name = crate::xlsx::decode_xstring(attr(n, "name"));
                let tab_id = attr(n, "tabId");
                group.iter().any(|p| {
                    p.name == listed_name.as_ref()
                        && (tab_id.is_empty()
                            || tabs
                                .get(tab_id)
                                .is_some_and(|s| wb.sheets.get(p.target_sheet).is_some_and(|sh| sh.name == *s)))
                })
            }) {
                continue;
            }
            if let Some(a) = d
                .descendants()
                .find_map(|n| n.attribute_node("pivotCacheId"))
            {
                x.replace_range(a.range_value(), &ext_id);
                pkg.put(&part, x);
            }
        }
    }
    let mut removed_parts: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !redirected_caches.is_empty() {
        let remap_map: HashMap<&str, &str> = remapped
            .iter()
            .map(|(t, c)| (t.as_str(), c.as_str()))
            .collect();
        let still_used: std::collections::HashSet<&str> = tables
            .values()
            .map(|(tpart, _, orig_cache)| {
                remap_map
                    .get(tpart.as_str())
                    .copied()
                    .unwrap_or(orig_cache.as_str())
            })
            .collect();
        let orphan_caches: Vec<String> = redirected_caches
            .into_iter()
            .filter(|c| !still_used.contains(c.as_str()))
            .collect();
        if !orphan_caches.is_empty() {
            let mut removed_wb_rids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (rid, kind, target) in pkg.rels(WB) {
                if kind.ends_with("/pivotCacheDefinition") && orphan_caches.contains(&target) {
                    removed_wb_rids.insert(rid);
                }
            }
            let all_live_record_targets: std::collections::HashSet<String> = pkg
                .rels(WB)
                .into_iter()
                .filter(|(_, k, t)| {
                    k.ends_with("/pivotCacheDefinition") && !orphan_caches.contains(t)
                })
                .flat_map(|(_, _, cache_part)| {
                    pkg.rels(&cache_part)
                        .into_iter()
                        .filter(|(_, k, _)| k.ends_with("/pivotCacheRecords"))
                        .map(|(_, _, r)| r)
                })
                .collect();
            for cache in &orphan_caches {
                for (_, kind, rec) in pkg.rels(cache) {
                    if kind.ends_with("/pivotCacheRecords") && !all_live_record_targets.contains(&rec) {
                        removed_parts.insert(rec.clone());
                        removed_parts.insert(rels_path(&rec));
                    }
                }
                removed_parts.insert(cache.clone());
                removed_parts.insert(rels_path(cache));
            }
            if !removed_wb_rids.is_empty() {
                if let Some(wb_xml) = pkg.read(WB) {
                    let clean_wb = omit(&wb_xml, |n| {
                        n.has_tag_name("pivotCache")
                            && n.attribute((REL, "id"))
                                .is_some_and(|rid| removed_wb_rids.contains(rid))
                    })?;
                    pkg.put(WB, clean_wb);
                }
                let wb_rels_part = rels_path(WB);
                if let Some(wb_rels_xml) = pkg.read(&wb_rels_part) {
                    let clean_rels = omit(&wb_rels_xml, |n| {
                        n.has_tag_name("Relationship") && removed_wb_rids.contains(attr(n, "Id"))
                    })?;
                    pkg.put(&wb_rels_part, clean_rels);
                }
            }
            let types = "[Content_Types].xml";
            if let Some(tx) = pkg.read(types) {
                let clean_types = omit(&tx, |n| {
                    n.has_tag_name("Override")
                        && removed_parts.contains(attr(n, "PartName").trim_start_matches('/'))
                })?;
                if clean_types != tx {
                    pkg.put(types, clean_types);
                }
            }
        }
    }
    let output = pkg
        .writes
        .into_iter()
        .map(|(k, v)| (k, v.into_bytes()))
        .collect::<Vec<_>>();
    drop(zip);
    if !output.is_empty() {
        crate::patch::append_entries(path, &output)?;
    }
    if !removed_parts.is_empty() {
        crate::patch::remove_entries(path, &removed_parts.into_iter().collect::<Vec<_>>())?;
    }
    Ok(remapped)
}

#[cfg(test)]
mod rt_controls_tests {
    use super::*;
    use crate::formula::ErrKind;
    use crate::model::{Cell, Sheet, Value, Workbook};
    use crate::pivot::{Agg, GroupBy};
    use crate::pivot_engine::{PivotSlicerSpec, PivotTableModel, next_pivot_id};
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

    fn make_base_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.name = "Data".into();
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Date".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("Sales".into()), formula: None });
            let date_sid = wb.styles.intern(crate::style::CellStyle {
                format: "yyyy-mm-dd".into(),
                ..Default::default()
            });
            for (i, (reg, serial, sales)) in [
                ("East", 45658.0, 100.0), // 2025-01-01
                ("West", 45689.0, 200.0), // 2025-02-01
            ]
            .iter()
            .enumerate()
            {
                let r = (i + 1) as u32;
                let sh = &mut wb.sheets[0];
                sh.set(r, 0, Cell { value: Value::Text((*reg).into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(*serial), formula: None });
                sh.set_style(r, 1, date_sid);
                sh.set(r, 2, Cell { value: Value::Number(*sales), formula: None });
            }
        }
        wb.sheets.push(Sheet::new("Report"));
        wb
    }

    fn make_pivot(wb: &Workbook, name: &str, anchor: (u32, u32)) -> PivotTableModel {
        let mut m = PivotTableModel::new(
            name.into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            anchor,
            PivotSpec2 {
                source: (0, 0, 2, 2),
                rows: vec![AxisField { col: 0, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: PivotLayout::default(),
            },
        );
        m.ensure_ext_synced();
        m.modified = true;
        m
    }

    #[test]
    fn pivot_h22_prune_strips_dead_pivot_table_from_partially_surviving_shared_slicer_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path1 = dir.path().join("h22_both.xlsx");
        let path2 = dir.path().join("h22_one_deleted.xlsx");
        let path3 = dir.path().join("h22_all_deleted.xlsx");

        let mut wb = make_base_wb();
        let mut p1 = make_pivot(&wb, "PivotA", (0, 0));
        let mut p2 = make_pivot(&wb, "PivotB", (0, 5));
        p1.imported_cache = Some("shared_cache_key".into());
        p2.imported_cache = Some("shared_cache_key".into());
        let shared_sl = PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_Shared".into(),
            cache_name: "Slicer_Shared_Cache".into(),
            ..Default::default()
        };
        p1.options.slicers.push(shared_sl.clone());
        let mut sl2 = shared_sl;
        sl2.id = next_pivot_id();
        p2.options.slicers.push(sl2);
        wb.pivots.push(p1);
        wb.pivots.push(p2);

        crate::xlsx::save(&path1, &wb).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path1).unwrap()).unwrap();
            let sc = String::from_utf8(read_zip_part(&mut zip, "xl/slicerCaches/slicerCache1.xml").unwrap()).unwrap();
            assert!(sc.contains(r#"name="PivotA""#) && sc.contains(r#"name="PivotB""#), "{sc}");
        }

        // Reload: delete ONLY PivotB while leaving PivotA untouched (modified = false)
        let mut loaded = crate::xlsx::load(&path1).unwrap();
        assert_eq!(loaded.pivots.len(), 2);
        let b_idx = loaded.pivots.iter().position(|p| p.name == "PivotB").unwrap();
        let removed_b = loaded.pivots.remove(b_idx);
        loaded.pivots_removed_parts.push(removed_b.imported_part.unwrap());
        assert!(!loaded.pivots[0].modified, "PivotA must stay untouched");

        crate::xlsx::save(&path2, &loaded).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path2).unwrap()).unwrap();
            let sc = String::from_utf8(read_zip_part(&mut zip, "xl/slicerCaches/slicerCache1.xml").unwrap()).unwrap();
            assert!(sc.contains(r#"name="PivotA""#), "surviving PivotA must remain in slicerCache: {sc}");
            assert!(!sc.contains(r#"name="PivotB""#), "dead PivotB must be stripped from slicerCache: {sc}");
            assert!(read_zip_part(&mut zip, "xl/slicers/slicer1.xml").is_some(), "slicer part must survive");
        }

        // Reload again and delete PivotA too -> zero surviving pivots -> whole slicer cache/part/anchor deleted
        let mut loaded2 = crate::xlsx::load(&path2).unwrap();
        let removed_a = loaded2.pivots.remove(0);
        loaded2.pivots_removed_parts.push(removed_a.imported_part.unwrap());
        crate::xlsx::save(&path3, &loaded2).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path3).unwrap()).unwrap();
            assert!(read_zip_part(&mut zip, "xl/slicerCaches/slicerCache1.xml").is_none(), "empty slicerCache must be deleted");
            assert!(read_zip_part(&mut zip, "xl/slicers/slicer1.xml").is_none(), "empty slicer part must be deleted");
            let wb_xml = String::from_utf8(read_zip_part(&mut zip, "xl/workbook.xml").unwrap()).unwrap();
            assert!(!wb_xml.contains("Slicer_Shared_Cache"), "definedName must be removed: {wb_xml}");
        }
    }

    #[test]
    fn pivot_h23_controls_save_never_lists_incompatible_pivot_in_slicer_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h23_incompat.xlsx");
        let mut wb = make_base_wb();
        let mut p1 = make_pivot(&wb, "PivotA", (0, 0));
        let mut p2 = make_pivot(&wb, "PivotB", (0, 5));
        // One calculated field with two meanings needs two PivotCaches.
        p1.options.calc_fields.push(("Bonus".into(), "=Sales*0.1".into()));
        p2.options.calc_fields.push(("Bonus".into(), "=Sales*0.2".into()));
        p1.imported_cache = Some("legacy_shared".into());
        p2.imported_cache = Some("legacy_shared".into());
        assert!(!p1.can_share_slicer_cache(&p2, &wb));

        p1.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_A".into(),
            cache_name: "Slicer_Shared_Cache".into(),
            ..Default::default()
        });
        p2.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_B".into(),
            cache_name: "Slicer_Shared_Cache".into(),
            ..Default::default()
        });
        wb.pivots.push(p1);
        wb.pivots.push(p2);

        crate::xlsx::save(&path, &wb).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut table_cache_ids = HashMap::new();
        for name in (0..zip.len())
            .filter_map(|i| zip.by_index(i).ok().and_then(|f| f.name().ok().map(|n| n.into_owned())))
            .collect::<Vec<_>>()
        {
            if name.starts_with("xl/pivotTables/") && name.ends_with(".xml") {
                let s = String::from_utf8(read_zip_part(&mut zip, &name).unwrap()).unwrap();
                let d = roxmltree::Document::parse(&s).unwrap();
                let root = d.root_element();
                let cid: u32 = root.attribute("cacheId").unwrap().parse().unwrap();
                table_cache_ids.insert(root.attribute("name").unwrap().to_owned(), 1_000_000_000 + cid);
            }
        }
        assert_ne!(table_cache_ids["PivotA"], table_cache_ids["PivotB"], "incompatible pivots must use distinct caches");

        let slicer_cache_parts: Vec<String> = (0..zip.len())
            .filter_map(|i| zip.by_index(i).ok().and_then(|f| f.name().ok().map(|n| n.into_owned())))
            .filter(|n| n.starts_with("xl/slicerCaches/") && n.ends_with(".xml"))
            .collect();
        assert!(!slicer_cache_parts.is_empty());
        for part in slicer_cache_parts {
            let s = String::from_utf8(read_zip_part(&mut zip, &part).unwrap()).unwrap();
            let d = roxmltree::Document::parse(&s).unwrap();
            let sc_cid: u32 = d
                .descendants()
                .find_map(|n| n.attribute("pivotCacheId"))
                .unwrap()
                .parse()
                .unwrap();
            for pt in d.descendants().filter(|n| n.has_tag_name("pivotTable")) {
                let pname = pt.attribute("name").unwrap();
                assert_eq!(
                    table_cache_ids.get(pname).copied(),
                    Some(sc_cid),
                    "slicerCache {part} must NEVER list pivot {pname} on a different pivotCacheId: {s}"
                );
            }
        }
        drop(zip);

        // Neither slicer may disappear, also not on a later save of the same or reopened workbook.
        let slicers = |wb: &Workbook| -> Vec<usize> {
            wb.pivots.iter().map(|p| p.options.slicers.len()).collect()
        };
        let mut reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(slicers(&reopened), [1, 1]);
        for round in 0..2 {
            for p in &mut reopened.pivots {
                p.modified = true;
            }
            let next = dir.path().join(format!("h23_again{round}.xlsx"));
            crate::xlsx::save(&next, &reopened).unwrap();
            reopened = crate::xlsx::load(&next).unwrap();
            assert_eq!(slicers(&reopened), [1, 1], "round {round}");
        }
    }

    fn zip_parts(path: &Path, prefix: &str) -> Vec<String> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let names: Vec<String> = zip.file_names().flatten().filter(|n| n.starts_with(prefix) && n.ends_with(".xml")).map(|n| n.into_owned()).collect();
        names.iter().map(|n| String::from_utf8(read_zip_part(&mut zip, n).unwrap()).unwrap()).collect()
    }

    fn shared_slicer(name: &str) -> PivotSlicerSpec {
        PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: name.into(),
            cache_name: "Slicer_Region".into(),
            ..Default::default()
        }
    }

    /// A normal dashboard: one slicer drives a plain report and one with dates by year and month.
    #[test]
    fn h23_one_slicer_keeps_driving_pivots_which_group_dates_differently() {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = make_base_wb();
        let mut p1 = make_pivot(&wb, "PivotA", (0, 0));
        let mut p2 = make_pivot(&wb, "PivotB", (0, 5));
        p2.spec.rows.push(AxisField { col: 1, group: GroupBy::Year });
        p2.ensure_ext_synced();
        for p in [&mut p1, &mut p2] {
            p.imported_cache = Some("shared".into());
            p.options.slicers.push(shared_slicer("Region"));
        }
        wb.pivots = vec![p1, p2];
        for round in 0..3 {
            let path = dir.path().join(format!("dashboard{round}.xlsx"));
            for p in &mut wb.pivots {
                p.modified = true;
            }
            crate::xlsx::save(&path, &wb).unwrap();
            let caches = zip_parts(&path, "xl/slicerCaches/");
            assert_eq!(caches.len(), 1, "round {round}: {caches:?}");
            assert_eq!(caches[0].matches("<pivotTable ").count(), 2, "round {round}: {caches:?}");
            assert_eq!(zip_parts(&path, "xl/pivotCache/pivotCacheDefinition").len(), 1, "round {round}");
            wb = crate::xlsx::load(&path).unwrap();
            assert_eq!(wb.pivots.iter().filter(|p| p.options.slicers.len() == 1).count(), 2, "round {round}");
            assert!(wb.pivots.iter().any(|p| p.spec.rows.iter().any(|f| f.group == GroupBy::Year)), "round {round}");
        }
    }

    /// The same slicer object on two pivots which stop being compatible, and become so again.
    #[test]
    fn h23_split_slicer_keeps_its_names_and_joins_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = make_base_wb();
        let mut p1 = make_pivot(&wb, "PivotA", (0, 0));
        let mut p2 = make_pivot(&wb, "PivotB", (0, 5));
        for p in [&mut p1, &mut p2] {
            p.imported_cache = Some("shared".into());
            p.options.slicers.push(shared_slicer("Region"));
        }
        wb.pivots = vec![p1, p2];
        let save = |wb: &mut Workbook, name: &str| {
            let path = dir.path().join(name);
            for p in &mut wb.pivots {
                p.modified = true;
            }
            crate::xlsx::save_atomic_with_receipt(&path, wb).unwrap().apply_to(wb);
            wb.path = Some(path.clone());
            (zip_parts(&path, "xl/slicerCaches/"), zip_parts(&path, "xl/slicers/").concat())
        };
        let (caches, objects) = save(&mut wb, "1.xlsx");
        assert_eq!((caches.len(), objects.matches("<slicer ").count()), (1, 1), "{objects}");

        wb.pivots[0].options.calc_fields.push(("Bonus".into(), "=Sales*0.1".into()));
        wb.pivots[1].options.calc_fields.push(("Bonus".into(), "=Sales*0.2".into()));
        for name in ["2.xlsx", "3.xlsx"] {
            let (caches, objects) = save(&mut wb, name);
            assert_eq!((caches.len(), objects.matches("<slicer ").count()), (2, 2), "{name}: {objects}");
            assert!(caches.iter().all(|c| c.matches("<pivotTable ").count() == 1), "{name}: {caches:?}");
        }

        wb.pivots[1].options.calc_fields.clear();
        wb.pivots[0].options.calc_fields.clear();
        // Connecting them again in the dialog puts both on one cache.
        let cache = wb.pivots[0].imported_cache.clone();
        wb.pivots[1].imported_cache = cache;
        let (caches, objects) = save(&mut wb, "4.xlsx");
        assert_eq!((caches.len(), objects.matches("<slicer ").count()), (1, 1), "{objects}");
        assert_eq!(caches[0].matches("<pivotTable ").count(), 2, "{caches:?}");
    }

    fn verify_one_connection(name: &str, other: &str) {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = make_base_wb();
        wb.sheets.push(Sheet::new("Second"));
        let mut connected = make_pivot(&wb, name, (0, 0));
        connected.options.slicers.push(shared_slicer("Region"));
        connected.options.slicer_filters.insert(0, vec!["East".into()]);
        let mut detached = make_pivot(&wb, other, (0, 0));
        detached.target_sheet = 2;
        for p in [&mut connected, &mut detached] {
            p.imported_cache = Some("shared".into());
            p.spec.rows[0] = AxisField::plain(1);
        }
        wb.pivots = vec![connected, detached];
        for round in 0..2 {
            let path = dir.path().join(format!("pass{round}.xlsx"));
            crate::xlsx::save(&path, &wb).unwrap();
            let cache = zip_parts(&path, "xl/slicerCaches/");
            assert_eq!(cache.len(), 1);
            assert_eq!(cache[0].matches("<pivotTable ").count(), 1);
            wb = crate::xlsx::load(&path).unwrap();
            assert_eq!(wb.pivots.len(), 2);
            for p in &wb.pivots {
                let linked = p.target_sheet == 1;
                assert_eq!(p.name, if linked { name } else { other });
                assert_eq!(p.options.slicers.len(), usize::from(linked), "sheet {}", p.target_sheet);
                assert_eq!(p.options.slicer_filters.contains_key(&0), linked);
                let cp = crate::pivot_engine::compute_table_with_styles(wb.sheet(0), &wb.styles, p);
                assert_eq!(cp.grid.rows.last().unwrap().last(), Some(&Value::Number(if linked { 100. } else { 300. })));
            }
            wb.pivots[0].modified = true;
            wb.pivots[0].options.banded_rows = true;
            wb.dirty = true;
        }
    }

    #[test]
    fn m417_slicer_target_uses_sheet_id_and_name() {
        verify_one_connection("Pivot", "Other");
        verify_one_connection("Pivot", "Pivot");
    }

    #[test]
    fn m417_slicer_target_decodes_xstring_once() {
        verify_one_connection("P_Sales", "Other");
        verify_one_connection("P_x0041_", "PA");
    }

    /// Two sheets may hold pivots of the same name. Only the deleted one leaves the slicer.
    #[test]
    fn h22_same_pivot_name_on_two_sheets_is_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same_name.xlsx");
        let mut wb = make_base_wb();
        wb.sheets.push(Sheet::new("Second"));
        let mut p1 = make_pivot(&wb, "Pivot", (0, 0));
        let mut p2 = make_pivot(&wb, "Pivot", (0, 0));
        p2.target_sheet = 2;
        for p in [&mut p1, &mut p2] {
            p.imported_cache = Some("shared".into());
            p.options.slicers.push(shared_slicer("Region"));
        }
        wb.pivots = vec![p1, p2];
        crate::xlsx::save(&path, &wb).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        assert_eq!(wb.pivots.len(), 2);
        let gone = wb.pivots.iter().position(|p| p.target_sheet == 2).unwrap();
        let removed = wb.pivots.remove(gone);
        wb.pivots_removed_parts.extend(removed.imported_part.clone());
        let out = dir.path().join("one_left.xlsx");
        crate::xlsx::save(&out, &wb).unwrap();
        let caches = zip_parts(&out, "xl/slicerCaches/");
        assert_eq!(caches.len(), 1, "{caches:?}");
        assert_eq!(caches[0].matches("<pivotTable ").count(), 1, "the deleted pivot must be unlisted: {caches:?}");
    }

    #[test]
    fn pivot_h25_slicer_drawing_inserted_before_legacy_drawing_and_picture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h25_drawing_order.xlsx");
        let mut wb = make_base_wb();
        // Add a cell note on Report sheet so xl/worksheets/sheet2.xml contains <legacyDrawing r:id="..."/>.
        wb.sheets[1].notes.insert(
            crate::model::CellRef::new(10, 0),
            crate::notes::Note {
                r: 10,
                c: 0,
                author: "tester".into(),
                text: "comment".into(),
            },
        );
        wb.sheets[1].notes_dirty = true;
        let mut p1 = make_pivot(&wb, "PivotH25", (0, 0));
        p1.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_H25".into(),
            cache_name: "Slicer_H25_Cache".into(),
            ..Default::default()
        });
        wb.pivots.push(p1);

        crate::xlsx::save(&path, &wb).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let sheet2 = String::from_utf8(read_zip_part(&mut zip, "xl/worksheets/sheet2.xml").unwrap()).unwrap();
        let drawing_pos = sheet2.find("<drawing ").expect("sheet2 must have <drawing>");
        let legacy_pos = sheet2.find("<legacyDrawing ").expect("sheet2 must have <legacyDrawing>");
        assert!(
            drawing_pos < legacy_pos,
            "<drawing> must precede <legacyDrawing> per CT_Worksheet schema: {sheet2}"
        );
    }

    #[test]
    fn pivot_h27_slicer_save_respects_ungrouped_axis_hidden_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h27_axis_hidden.xlsx");
        let mut wb = make_base_wb();
        let mut p1 = make_pivot(&wb, "PivotH27Axis", (0, 0));
        p1.options.row_ext[0].hidden_items = vec!["West".into()];
        // Regular slicer on col 0 with NO slicer_filters or spec.filters entry.
        p1.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_Axis".into(),
            cache_name: "Slicer_Axis_Cache".into(),
            ..Default::default()
        });
        wb.pivots.push(p1);

        crate::xlsx::save(&path, &wb).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let sc = String::from_utf8(read_zip_part(&mut zip, "xl/slicerCaches/slicerCache1.xml").unwrap()).unwrap();
        let pt = String::from_utf8(read_zip_part(&mut zip, "xl/pivotTables/pivotTable1.xml").unwrap()).unwrap();
        assert!(sc.contains(r#"<i x="0" s="1"/><i x="1" s="0"/>"#), "slicerCache must hide West matching row_ext.hidden_items: {sc}");
        assert!(pt.contains(r#"<item h="1" x="1"/>"#), "pivotTable must hide West: {pt}");
    }

    #[test]
    fn pivot_m17_timeline_on_non_date_column_skips_and_prunes_instead_of_failing_save() {
        let dir = tempfile::tempdir().unwrap();
        let path1 = dir.path().join("m17_initial_bad.xlsx");
        let path2 = dir.path().join("m17_valid_tl.xlsx");
        let path3 = dir.path().join("m17_pruned_tl.xlsx");

        // 1) Fresh workbook with timeline on text-only column + valid regular slicer -> save succeeds, bad timeline skipped
        let mut wb = make_base_wb();
        let mut p1 = make_pivot(&wb, "PivotM17", (0, 0));
        p1.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0, // Region ("East", "West") -> NO valid dates!
            title: "BadTimeline".into(),
            native_name: "Timeline_Bad".into(),
            cache_name: "Timeline_Bad_Cache".into(),
            timeline: true,
            ..Default::default()
        });
        p1.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_Good".into(),
            cache_name: "Slicer_Good_Cache".into(),
            timeline: false,
            ..Default::default()
        });
        wb.pivots.push(p1);
        crate::xlsx::save(&path1, &wb).expect("incompatible timeline must NOT abort workbook save");
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path1).unwrap()).unwrap();
            assert!(read_zip_part(&mut zip, "xl/slicerCaches/slicerCache1.xml").is_some(), "valid slicer must still be saved");
            assert!(read_zip_part(&mut zip, "xl/timelineCaches/timelineCache1.xml").is_none(), "invalid timeline cache must not be written");
            let wb_xml = String::from_utf8(read_zip_part(&mut zip, "xl/workbook.xml").unwrap()).unwrap();
            assert!(!wb_xml.contains("Timeline_Bad_Cache"), "dangling definedName must not be written: {wb_xml}");
        }

        // 2) Previously saved valid timeline whose column later becomes text-only -> old timeline parts pruned on save
        let mut wb2 = make_base_wb();
        let mut p2 = make_pivot(&wb2, "PivotM17Prune", (0, 0));
        p2.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 1, // Date column
            title: "Date".into(),
            native_name: "Timeline_Date".into(),
            cache_name: "Timeline_Date_Cache".into(),
            timeline: true,
            ..Default::default()
        });
        wb2.pivots.push(p2);
        crate::xlsx::save(&path2, &wb2).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path2).unwrap()).unwrap();
            assert!(read_zip_part(&mut zip, "xl/timelineCaches/timelineCache1.xml").is_some());
        }

        let mut loaded = crate::xlsx::load(&path2).unwrap();
        let plain_sid = loaded.styles.intern(crate::style::CellStyle::default());
        for r in 1..=2u32 {
            loaded.sheets[0].set(r, 1, Cell { value: Value::Text("TBD".into()), formula: None });
            loaded.sheets[0].set_style(r, 1, plain_sid);
        }
        loaded.pivots[0].modified = true;
        crate::xlsx::save(&path3, &loaded).expect("save must succeed when timeline column loses all dates");
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path3).unwrap()).unwrap();
            assert!(read_zip_part(&mut zip, "xl/timelineCaches/timelineCache1.xml").is_none(), "stale timelineCache must be pruned");
            assert!(read_zip_part(&mut zip, "xl/timelines/timeline1.xml").is_none(), "stale timeline part must be pruned");
            let wb_xml = String::from_utf8(read_zip_part(&mut zip, "xl/workbook.xml").unwrap()).unwrap();
            assert!(!wb_xml.contains("Timeline_Date_Cache"), "stale timeline definedName must be pruned: {wb_xml}");
        }
    }

    #[test]
    fn pivot_m17_timeline_rewrite_preserves_bool_and_error_shared_items_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m17_mixed_timeline.xlsx");
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.name = "Data".into();
            sh.set(0, 0, Cell { value: Value::Text("When".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Sales".into()), formula: None });
            let mixed_vals = [
                Value::Text("2025-01-01".into()),
                Value::Text("2025-02-01".into()),
                Value::Bool(true),
                Value::Bool(false),
                Value::Error(ErrKind::Div0),
                Value::Empty,
                Value::Text("1".into()),
            ];
            for (idx, val) in mixed_vals.into_iter().enumerate() {
                let r = (idx + 1) as u32;
                sh.set(r, 0, Cell { value: val, formula: None });
                sh.set(r, 1, Cell { value: Value::Number(10.0), formula: None });
            }
        }
        wb.sheets.push(Sheet::new("Report"));
        let mut model = PivotTableModel::new(
            "PivotM17Mixed".into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 7, 1),
                rows: vec![AxisField { col: 0, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: PivotLayout::default(),
            },
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "When".into(),
            native_name: "Timeline_Mixed".into(),
            cache_name: "Timeline_Mixed_Cache".into(),
            timeline: true,
            ..Default::default()
        });
        model.ensure_ext_synced();
        model.modified = true;
        wb.pivots.push(model);

        crate::xlsx::save(&path, &wb).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let cache_def = String::from_utf8(
            read_zip_part(&mut zip, "xl/pivotCache/pivotCacheDefinition1.xml").unwrap(),
        ).unwrap();
        let tl_cache = String::from_utf8(
            read_zip_part(&mut zip, "xl/timelineCaches/timelineCache1.xml").unwrap(),
        ).unwrap();
        assert!(cache_def.contains(r#"<d v="2025-01-01T00:00:00"/>"#), "{cache_def}");
        assert!(cache_def.contains(r#"<d v="2025-02-01T00:00:00"/>"#), "{cache_def}");
        assert!(cache_def.contains(r#"<b v="1"/>"#), "bool true must be preserved verbatim, not coerced to 1900-01-01: {cache_def}");
        assert!(cache_def.contains(r#"<b v="0"/>"#), "bool false must be preserved verbatim: {cache_def}");
        assert!(cache_def.contains(r##"<e v="#DIV/0!"/>"##), "error must be preserved verbatim: {cache_def}");
        assert!(cache_def.contains("<m/>"), "blank must be preserved verbatim: {cache_def}");
        assert!(cache_def.contains(r#"<s v="1"/>"#), "text '1' must be preserved verbatim: {cache_def}");
        assert!(!cache_def.contains("1900-01-01"), "must NEVER coerce <b v=1> or <s v=1> to 1900-01-01: {cache_def}");
        assert!(tl_cache.contains(r#"startDate="2025-01-01T00:00:00" endDate="2025-02-01T00:00:00""#), "{tl_cache}");
    }

    #[test]
    fn h10_share_keys_pivots_by_sheet_part_and_name() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("h10_initial.xlsx");
        let p2 = dir.path().join("h10_shared.xlsx");

        let mut wb = Workbook::new_blank();
        // Sheet 0: DataA
        {
            let sh = &mut wb.sheets[0];
            sh.name = "DataA".into();
            sh.set(0, 0, Cell { value: Value::Text("City".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Rev".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("BJ".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("SH".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
        }
        // Sheet 1: DataB
        let mut data_b = Sheet::new("DataB");
        data_b.set(0, 0, Cell { value: Value::Text("Dept".into()), formula: None });
        data_b.set(0, 1, Cell { value: Value::Text("Cost".into()), formula: None });
        data_b.set(1, 0, Cell { value: Value::Text("RD".into()), formula: None });
        data_b.set(1, 1, Cell { value: Value::Number(50.0), formula: None });
        data_b.set(2, 0, Cell { value: Value::Text("HR".into()), formula: None });
        data_b.set(2, 1, Cell { value: Value::Number(30.0), formula: None });
        let data_a_id = wb.sheets[0].identity;
        let data_b_id = data_b.identity;
        wb.sheets.push(data_b);
        wb.sheets.push(Sheet::new("Sheet1")); // idx 2
        wb.sheets.push(Sheet::new("Sheet2")); // idx 3
        wb.sheets.push(Sheet::new("Sheet3")); // idx 4

        let make_spec = || PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField { col: 0, group: GroupBy::None }],
            cols: vec![],
            filters: vec![],
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            layout: PivotLayout::default(),
        };

        // Sheet1 has "数据透视表1" on DataA (with its own slicer).
        let mut pv_a = PivotTableModel::new(
            "数据透视表1".into(),
            "DataA".into(),
            Some(data_a_id),
            2,
            (0, 0),
            make_spec(),
        );
        pv_a.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "City".into(),
            native_name: "Slicer_City".into(),
            cache_name: "Slicer_City_Cache".into(),
            ..Default::default()
        });
        pv_a.ensure_ext_synced();
        pv_a.modified = true;

        // Sheet2 ALSO has "数据透视表1" (same name, different sheet!) on DataB.
        let mut pv_b1 = PivotTableModel::new(
            "数据透视表1".into(),
            "DataB".into(),
            Some(data_b_id),
            3,
            (0, 0),
            make_spec(),
        );
        pv_b1.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Dept".into(),
            native_name: "Slicer_Dept".into(),
            cache_name: "Slicer_Dept_Cache".into(),
            ..Default::default()
        });
        pv_b1.ensure_ext_synced();
        pv_b1.modified = true;

        // Sheet3 has "数据透视表2" on DataB.
        let mut pv_b2 = PivotTableModel::new(
            "数据透视表2".into(),
            "DataB".into(),
            Some(data_b_id),
            4,
            (0, 0),
            make_spec(),
        );
        pv_b2.ensure_ext_synced();
        pv_b2.modified = true;

        wb.pivots = vec![pv_a, pv_b1, pv_b2];
        crate::xlsx::save_atomic(&p1, &wb).unwrap();

        // Reload, leave Sheet1's "数据透视表1" untouched, and mark Sheet2's "数据透视表1" +
        // Sheet3's "数据透视表2" as sharing a DataB cache and needing rebuild so `share()` runs.
        let mut loaded = crate::xlsx::load(&p1).unwrap();
        assert_eq!(loaded.pivots.len(), 3);
        let idx_s1 = loaded.pivots.iter().position(|p| p.target_sheet == 2).unwrap();
        let idx_s2 = loaded.pivots.iter().position(|p| p.target_sheet == 3).unwrap();
        let idx_s3 = loaded.pivots.iter().position(|p| p.target_sheet == 4).unwrap();
        assert_eq!(loaded.pivots[idx_s1].name, "数据透视表1");
        assert_eq!(loaded.pivots[idx_s2].name, "数据透视表1");
        assert!(!loaded.pivots[idx_s1].modified);

        let shared_b = loaded.pivots[idx_s2]
            .imported_cache
            .clone()
            .expect("Sheet2 pivot must have imported_cache");
        loaded.pivots[idx_s2].modified = true;
        loaded.pivots[idx_s3].imported_cache = Some(shared_b);
        loaded.pivots[idx_s3].modified = true;

        crate::xlsx::save_atomic(&p2, &loaded).unwrap();
        crate::xlsx::verify_saved_package(&p2).unwrap();

        // Inspect Sheet1, Sheet2, Sheet3 pivot tables and their cache definitions directly in ZIP.
        let targets = crate::patch::sheet_targets(&p2).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&p2).unwrap()).unwrap();
        let mut pkg = Parts {
            zip: &mut zip,
            writes: BTreeMap::new(),
        };
        let sheet_pivot_cache = |pkg: &mut Parts<'_, _>, sheet: &str| -> (String, String, String) {
            let sp = &targets[sheet];
            let pt = pkg
                .rels(sp)
                .into_iter()
                .find(|(_, k, _)| k.ends_with("/pivotTable"))
                .expect("sheet must have pivotTable rel")
                .2;
            let pt_xml = pkg.read(&pt).expect("pivotTable part must exist");
            let pt_doc = roxmltree::Document::parse(&pt_xml).unwrap();
            let cid = attr(pt_doc.root_element(), "cacheId").to_owned();
            let cache = pkg
                .rels(&pt)
                .into_iter()
                .find(|(_, k, _)| k.ends_with("/pivotCacheDefinition"))
                .expect("pivotTable must have cache rel")
                .2;
            let cache_xml = pkg.read(&cache).expect("cache definition part must still exist");
            (cid, cache, cache_xml)
        };
        let (cid_s1, cache_s1, xml_s1) = sheet_pivot_cache(&mut pkg, "Sheet1");
        let (cid_s2, cache_s2, xml_s2) = sheet_pivot_cache(&mut pkg, "Sheet2");
        let (cid_s3, cache_s3, _xml_s3) = sheet_pivot_cache(&mut pkg, "Sheet3");

        assert!(xml_s1.contains(r#"sheet="DataA""#), "Sheet1 pivot must keep DataA cache: {xml_s1}");
        assert!(xml_s2.contains(r#"sheet="DataB""#), "Sheet2 pivot must use DataB cache: {xml_s2}");
        assert_ne!(cache_s1, cache_s2, "Sheet1 and Sheet2 same-named pivots must NOT cross-wire caches");
        assert_eq!(cache_s2, cache_s3, "Sheet2 and Sheet3 DataB pivots must share one canonical cache");
        assert_eq!(cid_s2, cid_s3);

        // Verify Sheet1's slicerCache still points to Sheet1's cacheId (not DataB's).
        let want_s1_ext = format!("{}", 1_000_000_000u32 + cid_s1.parse::<u32>().unwrap());
        let mut saw_city_slicer = false;
        for (_, kind, part) in pkg.rels(WB) {
            if kind.ends_with("/slicerCache") {
                let xml = pkg.read(&part).unwrap();
                if xml.contains("Slicer_City_Cache") {
                    saw_city_slicer = true;
                    assert!(
                        xml.contains(&format!(r#"pivotCacheId="{want_s1_ext}""#))
                            || xml.contains(&format!(r#"pivotCacheId="{cid_s1}""#)),
                        "Sheet1 slicerCache was clobbered by Sheet2 same-named pivot: {xml}"
                    );
                }
            }
        }
        assert!(saw_city_slicer, "Sheet1 Slicer_City_Cache must survive");
        drop(zip);

        let (reopened, diag) = crate::xlsx::load_diag(&p2).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(reopened.pivots.len(), 3);
    }
}
