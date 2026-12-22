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
const PKG: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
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
            .map(|n| attr(n, "name").to_owned())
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
            for anchor in d.root_element().children().filter(|n| n.is_element()) {
                let Some(object) = anchor
                    .descendants()
                    .find(|n| n.has_tag_name("slicer") || n.has_tag_name("timeslicer"))
                else {
                    continue;
                };
                let xy = |end: &str| {
                    let n = anchor.children().find(|n| n.has_tag_name(end))?;
                    let value = |s| {
                        n.children()
                            .find(|n| n.has_tag_name(s))
                            .and_then(|n| n.text())?
                            .parse::<f32>()
                            .ok()
                    };
                    Some([
                        value("col")? * 64. + value("colOff")? / 9525.,
                        value("row")? * 20. + value("rowOff")? / 9525.,
                    ])
                };
                if let Some(from) = xy("from") {
                    let (w, h) = xy("to").map_or((224., 196.), |v| {
                        ((v[0] - from[0]).max(80.), (v[1] - from[1]).max(60.))
                    });
                    positions.insert(attr(object, "name").to_owned(), (from, w, h));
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
                    .filter(|m| pivots.iter().any(|s| s.eq_ignore_ascii_case(&m.name)))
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
                            |row| crate::style::is_calendar_format(&wb.styles.get(src.style_of(row, col)).format),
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
        let id = (1..)
            .map(|i| format!("rId{i}"))
            .find(|id| !rels.iter().any(|r| r.0 == *id))
            .unwrap();
        let path = rels_path(p);
        let mut x = self
            .read(&path)
            .unwrap_or_else(|| format!(r#"<Relationships xmlns="{PKG}"/>"#));
        let rel =
            format!(r#"<Relationship xmlns="{PKG}" Id="{id}" Type="{kind}" Target="/{part}"/>"#);
        insert(&mut x, "Relationships", &rel)?;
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
    ) -> Result<()> {
        let mut x = self.read(part).context("缺少切片器宿主部件")?;
        let child = format!(r#"<p:{item} xmlns:p="{ns}" xmlns:r="{REL}" r:id="{rid}"/>"#);
        let doc = roxmltree::Document::parse(&x)?;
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

fn drawing_frame(s: &PivotSlicerSpec, name: &str, id: u32) -> String {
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
        let x = x.max(0.);
        let y = y.max(0.);
        format!(
            "<xdr:{tag}><xdr:col>{}</xdr:col><xdr:colOff>{}</xdr:colOff><xdr:row>{}</xdr:row><xdr:rowOff>{}</xdr:rowOff></xdr:{tag}>",
            (x / 64.) as u32,
            ((x % 64.) * 9525.) as u32,
            (y / 20.) as u32,
            ((y % 20.) * 9525.) as u32
        )
    };
    let from = marker("from", s.pos[0], s.pos[1]);
    let to = marker("to", s.pos[0] + s.width, s.pos[1] + s.height.max(60.));
    format!(
        r#"<xdr:twoCellAnchor xmlns:xdr="{XDR}" xmlns:a="{DRAW}">{from}{to}<xdr:graphicFrame macro=""><xdr:nvGraphicFramePr><xdr:cNvPr id="{id}" name="{name}"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm><a:graphic><a:graphicData uri="{uri}"><sle:{tag} xmlns:sle="{uri}" name="{name}"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor>"#
    )
}
fn date(s: &str, ds: crate::model::DateSystem) -> Option<String> {
    let v = crate::pivot::member_date(s).or_else(|| s.parse::<f64>().ok())
        .map(crate::model::Value::Number)
        .unwrap_or_else(|| crate::model::Value::Text(s.into()));
    let (y, m, d) = crate::formula::with_date_system(ds, || crate::pivot::parse_date_ymd(&v))?;
    Some(format!("{y:04}-{m:02}-{d:02}T00:00:00"))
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
    let has_pivot_cache_ext = roxmltree::Document::parse(&cache_def)?
        .descendants()
        .any(|n| n.has_tag_name((X14, "pivotCacheDefinition")));
    if !has_pivot_cache_ext {
        let ext = format!(
            r#"<ext xmlns="{MAIN}" uri="{{725AE2AE-9491-48be-B2B4-4EB974FC3084}}"><x14:pivotCacheDefinition xmlns:x14="{X14}" pivotCacheId="{extended_id}"/></ext>"#
        );
        if roxmltree::Document::parse(&cache_def)?
            .root_element()
            .children()
            .any(|n| n.has_tag_name("extLst"))
        {
            insert(&mut cache_def, "extLst", &ext)?;
        } else {
            insert(
                &mut cache_def,
                "pivotCacheDefinition",
                &format!(r#"<extLst xmlns="{MAIN}">{ext}</extLst>"#),
            )?;
        }
    }
    let source = wb
        .sheets
        .iter()
        .find(|s| s.name == model.source_sheet)
        .context("透视表源工作表不存在")?;
    let workbook = pkg.read(WB).context("工作簿不存在")?;
    let wd = roxmltree::Document::parse(&workbook)?;
    for s in &model.options.slicers {
        let host = s
            .display_sheet
            .and_then(|i| wb.sheets.iter().find(|sh| sh.identity == i))
            .unwrap_or_else(|| wb.sheet(model.target_sheet));
        let sheet = targets.get(&host.name).context("切片器工作表不存在")?;
        let (name, cache) = control_names(s);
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
        let name = esc(&name);
        // Blank and repeated headers have a generated cache field name.
        let field = s.col.checked_sub(model.spec.source.1)
            .and_then(|i| crate::pivot_engine::source_field_names(source, model.spec.source).into_iter().nth(i as usize))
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
        let d = roxmltree::Document::parse(&cache_def)?;
        let f = d
            .descendants()
            .find(|n| n.has_tag_name("cacheField") && crate::xlsx::decode_xstring(attr(*n, "name")) == field)
            .context("切片器字段不存在")?;
        let items = f
            .children()
            .find(|n| n.has_tag_name("sharedItems"))
            .context("缓存缺少项")?;
        let labels: Vec<_> = items
            .children()
            .filter(|n| n.is_element())
            .map(|n| attr(n, "v").to_owned())
            .collect();
        let member_keys: Vec<_> = items.children().filter(|n| n.is_element())
            .filter_map(|n| cache_member(n, wb.date_system)).collect();
        let keep: &[String] = model
            .spec
            .filters
            .iter()
            .find(|f| f.col == s.col)
            .map(|f| f.keep.as_slice())
            .or_else(|| model.options.slicer_filters.get(&s.col).map(Vec::as_slice))
            .unwrap_or(&[]);
        let selected = keep.iter().map(String::as_str).collect::<std::collections::HashSet<_>>();
        let style_name = style_name_for_preset(s.timeline, s.style_preset);
        let (data, attrs) = if s.timeline {
            let has_dates = member_keys.iter().any(|k| crate::pivot::member_date(k).is_some());
            let parsed: Vec<(&String, Option<String>)> = labels.iter().zip(&member_keys)
                .map(|(v, key)| (v, if has_dates { date(key, wb.date_system) } else { date(v, wb.date_system) }))
                .collect();
            let valid_dates: Vec<&String> = parsed
                .iter()
                .filter_map(|(_, d)| d.as_ref())
                .collect();
            let min = valid_dates.iter().copied().min().context("日程表要求日期字段")?;
            let max = valid_dates.iter().copied().max().unwrap();
            let selection: Vec<&String> = parsed
                .iter()
                .zip(&member_keys)
                .filter(|(_, key)| member_is_selected(key, &selected))
                .filter_map(|((_, d), _)| d.as_ref())
                .collect();
            let filt = if let Some((lo, hi)) = &s.timeline_range {
                let lo_iso = if lo.contains('T') { lo.clone() } else { format!("{lo}T00:00:00") };
                let hi_iso = if hi.contains('T') { hi.clone() } else { format!("{hi}T00:00:00") };
                format!(r#"<selection startDate="{lo_iso}" endDate="{hi_iso}"/>"#)
            } else if let (Some(lo), Some(hi)) = (selection.iter().min(), selection.iter().max()) {
                format!(r#"<selection startDate="{lo}" endDate="{hi}"/>"#)
            } else {
                String::new()
            };
            // Date cells are already stored as dates. Dates typed as text or bare numbers are
            // rewritten, because a timeline only accepts a date field.
            if !has_dates {
                let blank = labels.iter().any(String::is_empty);
                let text = parsed.iter().any(|(raw, d)| d.is_none() && !raw.is_empty());
                let mut flags = String::new();
                if !blank && !text { flags.push_str(r#" containsSemiMixedTypes="0""#); }
                if !text { flags.push_str(r#" containsNonDate="0" containsString="0""#); }
                flags.push_str(r#" containsDate="1""#);
                if blank { flags.push_str(r#" containsBlank="1""#); }
                if text { flags.push_str(r#" containsMixedTypes="1""#); }
                let field_items = parsed
                    .iter()
                    .map(|(raw, d)| match d {
                        Some(v) => format!(r#"<d v="{v}"/>"#),
                        None if raw.is_empty() => "<m/>".to_string(),
                        None => format!(r#"<s v="{}"/>"#, esc(&crate::xlsx::decode_xstring(raw))),
                    })
                    .collect::<String>();
                cache_def.replace_range(
                    items.range(),
                    &format!(
                        r#"<sharedItems xmlns="{MAIN}" count="{}"{flags} minDate="{min}" maxDate="{max}">{field_items}</sharedItems>"#,
                        labels.len()
                    ),
                );
            }
            let lvl = s.timeline_level.min(3);
            let filter_type = if crate::pivot_field_filter::date::timeline_filter(model, s.col, &member_keys, wb.date_system).is_some() {
                "dateBetween"
            } else {
                "unknown"
            };
            (
                format!(
                    r#"<state minimalRefreshVersion="6" lastRefreshVersion="6" pivotCacheId="{extended_id}" filterType="{filter_type}">{filt}<bounds startDate="{min}" endDate="{max}"/></state>"#
                ),
                format!(r#"level="{lvl}" selectionLevel="{lvl}" scrollPosition="{min}" styleName="{style_name}""#),
            )
        } else {
            let items = member_keys
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    format!(
                        r#"<i x="{i}" s="{}"/>"#,
                        u8::from(keep.is_empty() || member_is_selected(v, &selected))
                    )
                })
                .collect::<String>();
            (
                format!(
                    r#"<data><tabular pivotCacheId="{extended_id}"><items count="{}">{items}</items></tabular></data>"#,
                    member_keys.len()
                ),
                format!(r#"rowHeight="209550" columnCount="{}" styleName="{style_name}""#, s.columns.max(1)),
            )
        };
        let mut peers = Vec::new();
        for p in &wb.pivots {
            if p.id != model.id
                && !(model.shares_cache(p)
                    && p.options
                        .slicers
                        .iter()
                        .any(|o| control_names(o).1 == cache))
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
        pkg.register(WB, cguid, clist, cref, ns, &cr)?;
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
        pkg.register(sheet, sguid, slist, sref, ns, &rid)?;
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
        let matched = dd.root_element().children().find(|n| {
            n.descendants().any(|q| {
                (q.has_tag_name("slicer") || q.has_tag_name("timeslicer"))
                    && esc(attr(q, "name")) == name
            })
        });
        if let Some(anchor) = matched {
            let from = anchor.children().find(|n| n.has_tag_name("from"));
            let to = anchor.children().find(|n| n.has_tag_name("to"));
            if let (Some(from), Some(to)) = (from, to) {
                let component = |n: roxmltree::Node, key: &str| {
                    n.children()
                        .find(|q| q.has_tag_name(key))
                        .and_then(|q| q.text())?
                        .parse::<f32>()
                        .ok()
                };
                let x = component(from, "col").unwrap_or(0.) * 64.
                    + component(from, "colOff").unwrap_or(0.) / 9525.;
                let y = component(from, "row").unwrap_or(0.) * 20.
                    + component(from, "rowOff").unwrap_or(0.) / 9525.;
                let h = component(to, "row").unwrap_or(0.) * 20.
                    + component(to, "rowOff").unwrap_or(0.) / 9525.
                    - y;
                let w = component(to, "col").unwrap_or(0.) * 64.
                    + component(to, "colOff").unwrap_or(0.) / 9525.
                    - x;
                let want_h = s.height.max(60.);
                if (x - s.pos[0]).abs() + (y - s.pos[1]).abs() + (w - s.width).abs() + (h - want_h).abs() > 1. {
                    let markers = [
                        (from, s.pos[0], s.pos[1]),
                        (to, s.pos[0] + s.width, s.pos[1] + want_h),
                    ];
                    let mut changes = Vec::new();
                    for (node, x, y) in markers {
                        for (tag, v) in [
                            ("col", x / 64.),
                            ("colOff", (x % 64.) * 9525.),
                            ("row", y / 20.),
                            ("rowOff", (y % 20.) * 9525.),
                        ] {
                            if let Some(text) = node
                                .children()
                                .find(|q| q.has_tag_name(tag))
                                .and_then(|q| q.first_child())
                            {
                                changes.push((text.range(), (v.max(0.) as u32).to_string()));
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
            insert(&mut dx, "wsDr", &drawing_frame(s, &name, id))?;
            pkg.put(&drawing, dx);
        }
        let dr = pkg.link(sheet, &drawing, &format!("{REL}/drawing"))?;
        if !linked.iter().any(|(_, k, _)| k.ends_with("/drawing")) {
            let mut sx = pkg.read(sheet).context("工作表不存在")?;
            let sd = roxmltree::Document::parse(&sx)?;
            let before = sd
                .root_element()
                .children()
                .find(|n| n.has_tag_name("extLst") || n.has_tag_name("tableParts"))
                .map(|n| n.range().start);
            let child = format!(r#"<drawing xmlns="{MAIN}" xmlns:r="{REL}" r:id="{dr}"/>"#);
            if let Some(i) = before {
                sx.insert_str(i, &child)
            } else {
                insert(&mut sx, "worksheet", &child)?;
            }
            pkg.put(sheet, sx);
        }
        pkg.override_part(
            &drawing,
            "application/vnd.openxmlformats-officedocument.drawing+xml",
        )?;
    }
    pkg.put(&cache_part, cache_def);
    let output = pkg
        .writes
        .into_iter()
        .map(|(k, v)| (k, v.into_bytes()))
        .collect::<Vec<_>>();
    drop(zip);
    crate::patch::append_entries(path, &output)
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
    if changed.is_empty() {
        return Ok(());
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut pkg = Parts {
        zip: &mut zip,
        writes: BTreeMap::new(),
    };
    let mut removed = HashSet::new();
    let mut affected = HashSet::new();
    let mut gone_caches = HashSet::new();
    let kept: HashSet<_> = wb
        .pivots
        .iter()
        .flat_map(|p| p.options.slicers.iter().map(control_names))
        .collect();
    let mut owners = vec![];
    for (id, kind, cache) in pkg.rels(WB) {
        if !kind.ends_with("/slicerCache") && !kind.ends_with("/timelineCache") {
            continue;
        }
        let Some(x) = pkg.read(&cache) else { continue };
        let d = roxmltree::Document::parse(&x)?;
        let names: Vec<_> = d
            .descendants()
            .filter(|n| n.has_tag_name("pivotTable"))
            .map(|n| attr(n, "name"))
            .collect();
        if names.is_empty() || !names.iter().all(|s| changed.contains(*s)) {
            continue;
        }
        let cache_name = attr(d.root_element(), "name").to_owned();
        affected.insert(cache_name.clone());
        if !kept.iter().any(|(_, c)| *c == cache_name) {
            gone_caches.insert(cache_name);
            removed.insert(cache);
            owners.push((WB.to_owned(), id));
        }
    }
    if affected.is_empty() {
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
    let sheets = crate::patch::sheet_targets(path)?;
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
    let mut tables = HashMap::new();
    for part in crate::patch::sheet_targets(path)?.values() {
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
                    tables.insert(
                        attr(d.root_element(), "name").to_owned(),
                        (table, attr(d.root_element(), "cacheId").to_owned(), cache.2),
                    );
                }
            }
        }
    }
    let mut remapped: Vec<(String, String)> = Vec::new();
    let mut redirected_caches: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, _, group) in &groups {
        let first = group
            .iter()
            .max_by_key(|m| (m.options.calc_fields.len(), m.options.slicers.len()))
            .unwrap();
        let (_, id, canonical) = tables.get(&first.name).context("共享缓存宿主不存在")?;
        let ext_id = format!("{}", 1_000_000_000u32 + id.parse::<u32>()?);
        for p in group {
            let (part, _, cache) = tables.get(&p.name).context("共享报表不存在")?;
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
                n.has_tag_name("pivotTable") && group.iter().any(|p| p.name == attr(n, "name"))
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
