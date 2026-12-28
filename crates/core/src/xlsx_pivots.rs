//! Remove only this session's generated pivot attachments from a private save
//! baseline. Imported pivots and parts shared with retained relationships stay
//! intact; the current pending model is attached again after serialization.

use crate::package_rels::part_for as rels_of;
use anyhow::{Context, Result};
use quick_xml::{Reader, Writer, events::{BytesStart, Event}};
use std::{collections::{HashMap, HashSet}, path::Path};

#[derive(Default)]
pub(super) struct StripPlan {
    pub removed: HashSet<String>,
    pub replacements: HashMap<String, Vec<u8>>,
}

#[derive(Clone)]
struct Relationship {
    id: String,
    kind: String,
    target: Option<String>,
}

fn attr(tag: &BytesStart<'_>, key: &str) -> Option<String> {
    tag.attributes().flatten().find(|a| a.key.as_ref() == key)
        .map(|a| crate::model::xml_unescape(&a.value))
}

fn relationship_id(tag: &BytesStart<'_>) -> Option<String> {
    tag.attributes().flatten().find(|a| a.key.as_ref().ends_with(":id"))
        .map(|a| crate::model::xml_unescape(&a.value))
}

fn owner(rels: &str) -> Option<String> {
    if rels == "_rels/.rels" { return Some(String::new()); }
    let (dir, file) = rels.rsplit_once("/_rels/")?;
    Some(format!("{dir}/{}", file.strip_suffix(".rels")?))
}


fn relationships(xml: &[u8], part: &str) -> Result<Vec<Relationship>> {
    let rels_part = rels_of(part);
    let xml = crate::xlsx::patch_xml_text(xml, &rels_part)?;
    crate::package_rels::parse(&xml)?
        .into_iter()
        .map(|rel| {
            anyhow::ensure!(!rel.id.is_empty(), "关系缺少 Id");
            Ok(Relationship { target: rel.part(&rels_part), id: rel.id, kind: rel.kind })
        })
        .collect()
}

fn tag_attr(xml: &[u8], tag: &str, attribute: &str) -> Result<Option<String>> {
    let mut reader = Reader::from_reader(xml);
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == tag => return Ok(attr(&e, attribute)),
            Event::Eof => return Ok(None),
            _ => {}
        }
    }
}

fn filter_xml(xml: &[u8], remove: impl Fn(&BytesStart<'_>) -> bool) -> Result<Vec<u8>> {
    let mut reader = Reader::from_reader(xml);
    let mut writer = Writer::new(Vec::new());
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Start(e) if remove(e) => { reader.read_to_end(e.name())?; }
            Event::Empty(e) if remove(e) => {}
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    Ok(writer.into_inner())
}

/// Drop emptied optional pivot containers (and fix the legacy table-part count).
fn clean_containers(xml: &[u8]) -> Result<Vec<u8>> {
    let mut reader = Reader::from_reader(xml);
    let mut writer = Writer::new(Vec::new());
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Empty(e) if matches!(e.local_name().as_ref(), "pivotCaches" | "pivotTableParts") => {}
            Event::Start(e) if matches!(e.local_name().as_ref(), "pivotCaches" | "pivotTableParts") => {
                let child = if e.local_name().as_ref() == "pivotCaches" { "pivotCache" } else { "pivotTablePart" };
                let tag = e.clone().into_owned();
                let mut inner = Writer::new(Vec::new());
                let mut depth = 1;
                let mut count = 0;
                while depth > 0 {
                    let event = reader.read_event()?;
                    match &event {
                        Event::Start(e) => { depth += 1; if e.local_name().as_ref() == child { count += 1; } }
                        Event::Empty(e) if e.local_name().as_ref() == child => count += 1,
                        Event::End(_) => { depth -= 1; if depth == 0 { break; } }
                        Event::Eof => anyhow::bail!("透视表容器 XML 未结束"),
                        _ => {}
                    }
                    inner.write_event(event)?;
                }
                if count > 0 {
                    let mut updated = BytesStart::new(tag.name().as_ref().to_string());
                    for a in tag.attributes().flatten() {
                        if a.key.as_ref() != "count" { updated.push_attribute(a); }
                    }
                    let count = count.to_string();
                    if child == "pivotTablePart" { updated.push_attribute(("count", count.as_str())); }
                    writer.write_event(Event::Start(updated))?;
                    writer.get_mut().extend_from_slice(&inner.into_inner());
                    writer.write_event(Event::End(tag.to_end()))?;
                }
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    Ok(writer.into_inner())
}

pub(crate) fn is_session_pivot_cache_xml(xml: &[u8], session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let Ok(Some(refreshed_by)) = tag_attr(xml, "pivotCacheDefinition", "refreshedBy") else {
        return false;
    };
    is_current_session_marker(&refreshed_by, session)
}

fn is_current_session_marker(refreshed_by: &str, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let Some(rest) = refreshed_by.strip_prefix("sheetcore:") else {
        return false;
    };
    rest == session
        || rest
            .strip_prefix(session)
            .is_some_and(|tail| tail.starts_with(':'))
}

fn is_any_sheetcore_marker(refreshed_by: &str) -> bool {
    refreshed_by == "sheetcore" || refreshed_by.starts_with("sheetcore:")
}

fn collect_slicer_cache_ids(xml: &[u8], out: &mut HashSet<u32>) {
    let mut reader = Reader::from_reader(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if let Some(id) = attr(&e, "pivotCacheId").and_then(|s| s.parse::<u32>().ok()) {
                    out.insert(id);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

/// Reports in a file saved by another member of the room that this workbook no longer keeps
/// there: made, rewritten or deleted since this member opened the file. Without removing them
/// the next save would add its own copy beside each one. Only reports this program wrote are
/// listed, because it always reads those back as live models.
pub(super) fn superseded_tables<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &crate::model::Workbook,
) -> Result<Vec<String>> {
    let tables: Vec<String> = zip
        .file_names()
        .flatten()
        .filter(|n| n.starts_with("xl/pivotTables/") && !n.contains("/_rels/") && n.ends_with(".xml"))
        .map(|n| n.into_owned())
        .collect();
    let mut superseded = Vec::new();
    for part in tables {
        if wb.external_pivots.iter().any(|p| p.part.trim_start_matches('/') == part) {
            continue;
        }
        let mut read = |name: &str| -> Result<Vec<u8>> {
            let mut entry = zip.by_name(name)?;
            Ok(crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES)?)
        };
        let Ok(rels) = read(&rels_of(&part)) else { continue };
        let Some(cache) = relationships(&rels, &part)?
            .into_iter()
            .find(|r| r.kind.ends_with("/pivotCacheDefinition"))
            .and_then(|r| r.target)
        else {
            continue;
        };
        let refreshed_by = tag_attr(&read(&cache)?, "pivotCacheDefinition", "refreshedBy")?;
        if !refreshed_by.is_some_and(|by| is_any_sheetcore_marker(&by)) {
            continue;
        }
        let name = tag_attr(&read(&part)?, "pivotTableDefinition", "name")?;
        let kept = wb.pivots.iter().any(|p| {
            !p.needs_rebuild(wb)
                && p.imported_part.as_deref().is_some_and(|own| own.trim_start_matches('/') == part)
                && name.as_deref() == Some(p.name.as_str())
        });
        if !kept {
            superseded.push(part);
        }
    }
    Ok(superseded)
}

pub(super) fn strip_plan(
    path: &Path,
    session: &str,
    extra_removed_tables: &[String],
    retained_session_caches: &HashMap<String, (String, HashSet<String>)>,
) -> Result<StripPlan> {
    let mut plan = StripPlan::default();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let names: Vec<String> = zip.file_names().flatten().map(|n| n.into_owned()).collect();
    if extra_removed_tables.is_empty()
        && !names.iter().any(|n| n.contains("pivotCacheDefinition"))
    {
        return Ok(plan);
    }
    let mut parts = HashMap::new();
    // Read small metadata parts only. Worksheets are opened below only if a
    // removed relationship requires editing a legacy pivotTableParts element.
    for name in &names {
        if name.ends_with(".rels")
            || name.contains("pivotCacheDefinition")
            || name.starts_with("xl/pivotTables/")
            || name.starts_with("xl/slicerCaches/")
            || name.starts_with("xl/timelineCaches/")
            || name == "xl/workbook.xml"
            || name == "[Content_Types].xml"
        {
            let mut entry = zip.by_name(name)?;
            let body = crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES)?;
            parts.insert(name.clone(), body);
        }
    }
    let mut rels = HashMap::new();
    for (name, bytes) in &parts {
        if let Some(part) = owner(name) { rels.insert(part.clone(), relationships(bytes, &part)?); }
    }
    // Map workbook pivotCache cacheId <-> cache part path so table->cache matching covers both rels and cacheId.
    let mut cache_part_by_id: HashMap<String, String> = HashMap::new();
    let mut cache_id_by_part: HashMap<String, u32> = HashMap::new();
    if let (Some(wb_xml), Some(wb_rels)) = (parts.get("xl/workbook.xml"), rels.get("xl/workbook.xml")) {
        let mut reader = Reader::from_reader(wb_xml.as_slice());
        loop {
            match reader.read_event()? {
                Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "pivotCache" => {
                    if let (Some(id), Some(rid)) = (attr(&e, "cacheId"), relationship_id(&e))
                        && let Some(target) = wb_rels.iter().find(|r| r.id == rid).and_then(|r| r.target.as_ref())
                    {
                        cache_part_by_id.insert(id.clone(), target.clone());
                        if let Ok(num) = id.parse::<u32>() {
                            cache_id_by_part.insert(target.clone(), num);
                        }
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
    }
    let mut tables_by_cache: HashMap<String, HashSet<String>> = HashMap::new();
    for (part, body) in &parts {
        if !part.starts_with("xl/pivotTables/") || !part.ends_with(".xml") {
            continue;
        }
        let mut cache_target = rels.get(part).and_then(|list| {
            list.iter()
                .find(|r| r.kind.ends_with("/pivotCacheDefinition"))
                .and_then(|r| r.target.clone())
        });
        if cache_target.is_none()
            && let Some(cid) = tag_attr(body, "pivotTableDefinition", "cacheId")?
        {
            cache_target = cache_part_by_id.get(&cid).cloned();
        }
        if let Some(cache) = cache_target {
            tables_by_cache.entry(cache).or_default().insert(part.clone());
        }
    }
    let extra_set: HashSet<&str> = extra_removed_tables
        .iter()
        .map(|s| s.trim_start_matches('/'))
        .collect();
    // 1. 当前会话写出的缓存部件：仅当磁盘 refreshedBy 签名与当前工作簿活跃透视表集合完全匹配且无待删除表时保留；
    //    若发生编辑、撤销回旧快照或删除，签名/表集合失配，照常剥离以便后续重建或清理。
    let mut sheetcore_caches: Vec<String> = Vec::new();
    for (part, body) in &parts {
        if !(part.contains("pivotCacheDefinition") && part.ends_with(".xml")) {
            continue;
        }
        let Some(refreshed_by) = tag_attr(body, "pivotCacheDefinition", "refreshedBy")? else {
            continue;
        };
        if is_current_session_marker(&refreshed_by, session) {
            let can_retain = retained_session_caches
                .get(part)
                .is_some_and(|(expected_marker, expected_tables)| {
                    !expected_tables.is_empty()
                        && refreshed_by == *expected_marker
                        && tables_by_cache.get(part) == Some(expected_tables)
                        && !expected_tables
                            .iter()
                            .any(|t| extra_set.contains(t.as_str()))
                });
            if !can_retain {
                plan.removed.insert(part.clone());
            }
        } else if is_any_sheetcore_marker(&refreshed_by) {
            sheetcore_caches.push(part.clone());
        }
    }
    // 2. 用户在当前会话修改或删除的导入透视表：一并剥离旧 pivotTable 部件（及不再被引用的缓存定义）
    for part in parts.keys() {
        if extra_set.contains(part.as_str()) {
            plan.removed.insert(part.clone());
        }
    }
    // 若某个缓存定义只被已移除的 pivotTable 指向，则连同该缓存定义一并移除
    if !extra_set.is_empty() {
        let candidate_caches: HashSet<String> = rels
            .iter()
            .filter(|(part, _)| plan.removed.contains(*part))
            .flat_map(|(_, list)| {
                list.iter()
                    .filter(|r| r.kind.ends_with("/pivotCacheDefinition"))
                    .filter_map(|r| r.target.clone())
            })
            .collect();
        for cache in candidate_caches {
            let still_used_by_table = rels.iter().any(|(part, list)| {
                part.starts_with("xl/pivotTables/")
                    && !plan.removed.contains(part)
                    && list.iter().any(|r| r.target.as_ref() == Some(&cache))
            });
            if !still_used_by_table {
                plan.removed.insert(cache);
            }
        }
    }
    // 3. 跨会话遗留的冗余 sheetcore 缓存清理：没有任何未删除 pivotTable 指向、且未被切片器/时间线缓存引用时一并清理
    if !sheetcore_caches.is_empty() {
        let mut slicer_cache_ids: HashSet<u32> = HashSet::new();
        for (part, body) in &parts {
            if (part.starts_with("xl/slicerCaches/") || part.starts_with("xl/timelineCaches/"))
                && part.ends_with(".xml")
            {
                collect_slicer_cache_ids(body, &mut slicer_cache_ids);
            }
        }
        for cache in sheetcore_caches {
            if plan.removed.contains(&cache) {
                continue;
            }
            let used_by_live_table = tables_by_cache
                .get(&cache)
                .is_some_and(|set| set.iter().any(|t| !plan.removed.contains(t)));
            if used_by_live_table {
                continue;
            }
            let used_by_slicer = cache_id_by_part.get(&cache).is_some_and(|&cid| {
                slicer_cache_ids.contains(&cid)
                    || cid
                        .checked_add(1_000_000_000)
                        .is_some_and(|ext| slicer_cache_ids.contains(&ext))
            }) || parts.get(&cache).is_some_and(|body| {
                let mut ids = HashSet::new();
                collect_slicer_cache_ids(body, &mut ids);
                ids.iter().any(|id| slicer_cache_ids.contains(id))
            });
            if !used_by_slicer {
                plan.removed.insert(cache);
            }
        }
    }
    if plan.removed.is_empty() { return Ok(plan); }

    let wb_rels = rels.get("xl/workbook.xml").context("缺少透视表工作簿关系")?;
    let owned_rids: HashSet<String> = wb_rels.iter().filter(|r| r.target.as_ref().is_some_and(|t| plan.removed.contains(t))).map(|r| r.id.clone()).collect();
    let mut cache_ids = HashSet::new();
    let mut reader = Reader::from_reader(parts.get("xl/workbook.xml").context("缺少工作簿 XML")?.as_slice());
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "pivotCache"
                && relationship_id(&e).is_some_and(|rid| owned_rids.contains(&rid)) => {
                if let Some(id) = attr(&e, "cacheId") { cache_ids.insert(id); }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    for (part, body) in &parts {
        if part.starts_with("xl/pivotTables/") && part.ends_with(".xml") {
            let points_to_owned = rels.get(part).is_some_and(|relations| relations.iter()
                .any(|r| r.kind.ends_with("/pivotCacheDefinition") && r.target.as_ref().is_some_and(|t| plan.removed.contains(t))));
            if points_to_owned || tag_attr(body, "pivotTableDefinition", "cacheId")?.is_some_and(|id| cache_ids.contains(&id)) {
                plan.removed.insert(part.clone());
            }
        }
    }
    // Records can be shared with imported caches; remove them only if every
    // incoming internal relationship belongs to a removed part.
    let record_candidates: HashSet<String> = rels.iter().filter(|(part, _)| plan.removed.contains(*part))
        .flat_map(|(_, list)| list.iter().filter(|r| r.kind.ends_with("/pivotCacheRecords")).filter_map(|r| r.target.clone())).collect();
    for record in record_candidates {
        let retained = rels.iter().any(|(part, list)| !plan.removed.contains(part) && list.iter().any(|r| r.target.as_ref() == Some(&record)));
        if !retained { plan.removed.insert(record); }
    }
    for part in plan.removed.clone() { plan.removed.insert(rels_of(&part)); }

    for (part, list) in &rels {
        if plan.removed.contains(part) { continue; }
        let removed_ids: HashSet<_> = list.iter().filter(|r| r.target.as_ref().is_some_and(|target| plan.removed.contains(target)))
            .map(|r| r.id.clone()).collect();
        if removed_ids.is_empty() { continue; }
        let rels_part = rels_of(part);
        let body = parts.get(&rels_part).context("缺少关系 XML")?;
        plan.replacements.insert(rels_part, filter_xml(body, |tag| {
            tag.local_name().as_ref() == "Relationship" && attr(tag, "Id").is_some_and(|id| removed_ids.contains(&id))
        })?);
        if part == "xl/workbook.xml" || list.iter().any(|r| r.kind.ends_with("/pivotTable") && removed_ids.contains(&r.id)) {
            let mut entry = zip.by_name(part)?;
            let body = crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_SHEET_PART_BYTES)?;
            let body = filter_xml(&body, |tag| matches!(tag.local_name().as_ref(), "pivotCache" | "pivotTablePart")
                && relationship_id(tag).is_some_and(|id| removed_ids.contains(&id)))?;
            plan.replacements.insert(part.clone(), clean_containers(&body)?);
        }
    }
    let types = parts.get("[Content_Types].xml").context("缺少内容类型 XML")?;
    plan.replacements.insert("[Content_Types].xml".into(), filter_xml(types, |tag| {
        tag.local_name().as_ref() == "Override" && attr(tag, "PartName").is_some_and(|part| plan.removed.contains(part.trim_start_matches('/')))
    })?);
    Ok(plan)
}
