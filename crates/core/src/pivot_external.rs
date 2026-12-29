//! Metadata retained from external PivotCaches. It is read entirely from the OOXML package.
use super::{attr, parse_a1_range};
use quick_xml::{Reader, events::Event};
use std::{collections::HashMap, sync::Arc};

#[path = "pivot_external_lookup.rs"]
pub(super) mod lookup;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Relational,
    Olap,
    WorkbookModel,
    LinkedWorkbook,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalField {
    pub name: String,
    pub caption: String,
    pub measure: bool,
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalCache {
    dimensions: Vec<lookup::CacheField>,
    pub connection_name: String,
    pub kind: SourceKind,
    pub fields: Vec<ExternalField>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalControl {
    pub name: String,
    pub field: String,
    pub timeline: bool,
    pub members: Vec<(String, String)>,
    pub selected: Vec<String>,
    pub range: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalPivot {
    pub(crate) generation: Arc<crate::xlsx::Generation>,
    pub sheet_id: u64,
    pub(super) lookup: Arc<lookup::Layout>,
    pub controls: Vec<std::sync::Arc<ExternalControl>>,
    pub name: String,
    pub part: String,
    pub original_rect: (u32, u32, u32, u32),
    pub rect: (u32, u32, u32, u32),
    pub cache: Arc<ExternalCache>,
}

impl ExternalPivot {
    pub fn contains(&self, id: u64, (row, col): (u32, u32)) -> bool {
        self.sheet_id == id
            && (self.rect.0..=self.rect.2).contains(&row)
            && (self.rect.1..=self.rect.3).contains(&col)
    }

    #[doc(hidden)]
    pub fn stub_for_test(sheet_id: u64, name: String, part: String, rect: (u32, u32, u32, u32)) -> Self {
        Self {
            sheet_id,
            generation: Default::default(),
            lookup: Arc::new(lookup::Layout::default()),
            controls: Vec::new(),
            name,
            part,
            original_rect: rect,
            rect,
            cache: Arc::new(ExternalCache {
                dimensions: Vec::new(),
                connection_name: String::new(),
                kind: SourceKind::WorkbookModel,
                fields: Vec::new(),
            }),
        }
    }
}

pub(super) fn connections(xml: &[u8]) -> HashMap<u32, (String, SourceKind)> {
    let mut map = HashMap::new();
    let Ok(s) = std::str::from_utf8(xml) else {
        return map;
    };
    let Ok(doc) = roxmltree::Document::parse(s) else {
        return map;
    };
    for node in doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("connection"))
    {
        let Some(id) = node.attribute("id").and_then(|s| s.parse().ok()) else {
            continue;
        };
        let kind = if node.descendants().any(|n| {
            n.has_tag_name("connection") && matches!(n.attribute("model"), Some("1" | "true"))
        }) {
            SourceKind::WorkbookModel
        } else if node.descendants().any(|n| n.has_tag_name("olapPr")) {
            SourceKind::Olap
        } else {
            SourceKind::Relational
        };
        map.insert(id, (node.attribute("name").unwrap_or("").to_owned(), kind));
    }
    map
}

pub(super) fn location(xml: &[u8]) -> Option<(String, (u32, u32, u32, u32), u32)> {
    let mut r = Reader::from_reader(xml);
    let mut root = None;
    loop {
        match r.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                "pivotTableDefinition" if root.is_none() => {
                    root = Some((attr(&e, "name")?, attr(&e, "cacheId")?.parse().ok()?));
                }
                "location" => {
                    let (name, id) = root?;
                    return Some((name, parse_a1_range(&attr(&e, "ref")?)?, id));
                }
                _ => (),
            },
            Event::Eof => return None,
            _ => (),
        }
    }
}

pub(super) fn cache(
    xml: &[u8],
    connections: &HashMap<u32, (String, SourceKind)>,
) -> Option<ExternalCache> {
    let mut r = Reader::from_reader(xml);
    let mut source = None;
    let mut fields = Vec::new();
    let mut hierarchies = Vec::new();
    loop {
        match r.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                "cacheSource" if attr(&e, "type").as_deref() == Some("external") => {
                    let id = attr(&e, "connectionId").and_then(|s| s.parse().ok());
                    source = Some(
                        id.and_then(|id| connections.get(&id).cloned())
                            .unwrap_or_else(|| (String::new(), SourceKind::Relational)),
                    );
                }
                "worksheetSource" if super::rel_id_attr(&e).is_some() => {
                    source = Some((String::new(), SourceKind::LinkedWorkbook));
                }
                "cacheField" | "cacheHierarchy" if source.is_some() => {
                    let hierarchy = e.local_name().as_ref() == "cacheHierarchy";
                    if let Some(name) = attr(&e, if hierarchy { "uniqueName" } else { "name" }) {
                        let field = ExternalField {
                            caption: attr(&e, "caption").unwrap_or_else(|| name.clone()),
                            name,
                            measure: matches!(attr(&e, "measure").as_deref(), Some("1" | "true")),
                            hidden: matches!(attr(&e, "hidden").as_deref(), Some("1" | "true")),
                        };
                        if hierarchy {
                            hierarchies.push(field)
                        } else {
                            fields.push(field)
                        }
                    }
                }
                _ => (),
            },
            Event::Eof => break,
            _ => (),
        }
    }
    let (connection_name, mut kind) = source?;
    if !hierarchies.is_empty() {
        if kind == SourceKind::Relational {
            kind = SourceKind::Olap
        }
        fields = hierarchies;
    }
    Some(ExternalCache {
        dimensions: lookup::fields(xml).unwrap_or_default(),
        connection_name,
        kind,
        fields,
    })
}

pub(crate) fn write_locations(
    path: &std::path::Path,
    wb: &crate::model::Workbook,
) -> anyhow::Result<()> {
    let parts: HashMap<_, _> = wb
        .external_pivots
        .iter()
        .filter(|p| wb.sheets.iter().any(|s| s.identity() == p.sheet_id))
        .map(|p| (p.part.as_str(), p.rect))
        .collect();
    crate::patch::rewrite_zip_borrowed(
        path,
        |name| parts.contains_key(name),
        |name, bytes| {
            let xml = std::str::from_utf8(bytes)?;
            let doc = roxmltree::Document::parse(xml)?;
            let attr = doc
                .root_element()
                .children()
                .find(|n| n.has_tag_name("location"))
                .and_then(|n| n.attribute_node("ref"))
                .ok_or_else(|| anyhow::anyhow!("透视表缺少输出区域"))?;
            let rect = parts[name];
            if parse_a1_range(attr.value()) == Some(rect) {
                return Ok(None);
            }
            let next = format!(
                "{}:{}",
                crate::model::cell_name(rect.0, rect.1),
                crate::model::cell_name(rect.2, rect.3)
            );
            let mut xml = xml.to_owned();
            xml.replace_range(attr.range_value(), &next);
            Ok(Some(xml.into_bytes()))
        },
    )
}

/// Serialize the current in-memory workbook, including unsaved edits, before asking the desktop
/// provider to act. The returned workbook owns its native package until the user saves or closes it.
pub fn desktop_snapshot(
    wb: &crate::Workbook,
    run: impl FnOnce(&std::path::Path, &std::path::Path, Option<&str>) -> anyhow::Result<()>,
) -> anyhow::Result<crate::Workbook> {
    use crate::xlsx;
    let dir = xlsx::private_workbook_dir()?;
    let ext = if wb.has_vba { "xlsm" } else { "xlsx" };
    let src = dir.path().join(format!("input.{ext}"));
    let out = dir.path().join(format!("result.{ext}"));
    xlsx::save_atomic(&src, wb)?;
    let password = wb.encryption.as_ref().map(|e| e.password.as_str());
    // Office's ForceDisable covers VBA but can still prompt for Excel 4.0 macro sheets.
    // Inspect the package before handing it to a hidden automation instance.
    fn check_for_macro_sheets<R: std::io::Read + std::io::Seek>(input: R) -> anyhow::Result<()> {
        let mut archive = zip::ZipArchive::new(input)?;
        let mut types = archive.by_name("[Content_Types].xml")?;
        let text = crate::fixups::read_zip_entry_string_limited(
            &mut types,
            crate::fixups::MAX_META_PART_BYTES,
        )?;
        let document = roxmltree::Document::parse(&text)?;
        let has_xlm = document
            .root_element()
            .children()
            .filter_map(|n| n.attribute("ContentType"))
            .any(|kind| kind.to_ascii_lowercase().contains("macrosheet"));
        anyhow::ensure!(
            !has_xlm,
            "该文件含 Excel 4.0 宏表，需要在可见的 Excel 窗口确认安全提示"
        );
        Ok(())
    }
    if let Some(pw) = password {
        check_for_macro_sheets(std::io::Cursor::new(crate::crypto::decrypt(&src, pw)?))?;
    } else {
        check_for_macro_sheets(std::fs::File::open(&src)?)?;
    }
    let read = |p: &std::path::Path| match password {
        Some(pw) => xlsx::load_with_password(p, pw),
        None => xlsx::load(p),
    };
    let check = |candidate: &crate::Workbook| -> anyhow::Result<()> {
        anyhow::ensure!(
            !candidate.load_incomplete,
            "透视结果工作簿有未读完的原生部件"
        );
        for p in &wb.external_pivots {
            let Some(sheet) = wb.sheets.iter().find(|s| s.identity() == p.sheet_id) else {
                continue;
            };
            let exists = candidate.external_pivots.iter().any(|new| {
                new.name == p.name
                    && new.cache.kind == p.cache.kind
                    && candidate
                        .sheets
                        .iter()
                        .any(|s| s.identity() == new.sheet_id && s.name == sheet.name)
            });
            anyhow::ensure!(exists, "数据透视表「{}」的缓存或连接缺失", p.name);
        }
        Ok(())
    };
    check(&read(&src)?)?;
    run(&src, &out, password)?;
    let mut result = read(&out)?;
    check(&result)?;
    xlsx::detach_as_base_package(&mut result, &out)?;
    result.dirty = true;
    Ok(result)
}

pub(super) fn load_controls<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &crate::Workbook,
    sheet_names: &HashMap<String, String>,
    rels: &[(String, String, String)],
    pivots: &mut [ExternalPivot],
) {
    if pivots.is_empty() {
        return;
    }
    for (_, kind, part) in rels {
        let timeline = kind.ends_with("/timelineCache");
        if !timeline && !kind.ends_with("/slicerCache") {
            continue;
        }
        let Some(bytes) = super::read_zip_part(zip, part) else {
            continue;
        };
        let Ok(s) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(d) = roxmltree::Document::parse(s) else {
            continue;
        };
        let root = d.root_element();
        let (Some(name), Some(field)) = (root.attribute("name"), root.attribute("sourceName"))
        else {
            continue;
        };
        let tabular = root
            .descendants()
            .find(|n| n.has_tag_name("tabular"))
            .map(|n| {
                n.descendants()
                    .filter(|i| i.has_tag_name("i"))
                    .filter_map(|i| {
                        Some((
                            i.attribute("x")?.parse::<usize>().ok()?,
                            matches!(i.attribute("s"), Some("1" | "true")),
                        ))
                    })
                    .collect::<Vec<_>>()
            });
        let members = root
            .descendants()
            .filter(|n| n.has_tag_name("i"))
            .filter_map(|n| {
                Some((
                    n.attribute("n")?.to_owned(),
                    n.attribute("c").unwrap_or(n.attribute("n")?).to_owned(),
                ))
            })
            .collect();
        let selected = root
            .descendants()
            .filter(|n| n.has_tag_name("selection"))
            .filter_map(|n| n.attribute("n").map(str::to_owned))
            .collect();
        let range = root
            .descendants()
            .filter(|n| n.has_tag_name("selection"))
            .find_map(|n| {
                Some((
                    n.attribute("startDate")?.to_owned(),
                    n.attribute("endDate")?.to_owned(),
                ))
            });
        let control = Arc::new(ExternalControl {
            name: name.to_owned(),
            field: field.to_owned(),
            timeline,
            members,
            selected,
            range,
        });
        for link in root.descendants().filter(|n| n.has_tag_name("pivotTable")) {
            let Some(target) = link.attribute("name") else {
                continue;
            };
            let Some(sheet) = link.attribute("tabId").and_then(|id| sheet_names.get(id)) else {
                continue;
            };
            if let Some(p) = pivots.iter_mut().find(|p| {
                p.name == target
                    && wb
                        .sheets
                        .iter()
                        .any(|s| s.identity() == p.sheet_id && &s.name == sheet)
            }) {
                let resolved = if let Some(items) = &tabular {
                    Arc::new(p.cache.tabular_control(&control, items))
                } else {
                    control.clone()
                };
                p.controls.push(resolved);
            }
        }
    }
}
