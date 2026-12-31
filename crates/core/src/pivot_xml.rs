//! 真正的 Excel 数据透视表部件（可刷新、可拖字段）。
//!
//! 需要三个部分：
//! 1. `xl/pivotCache/pivotCacheDefinitionN.xml` —— 数据源与字段缓存
//! 2. `xl/pivotTables/pivotTableN.xml` —— 版面、行/列/值字段
//! 3. 关系与内容类型：workbook 的 `<pivotCaches>`、两处 rels、`[Content_Types]`
//!
//! 结果区仍然由我们写一份「值」，这样即使 Excel 不刷新也能看到数字；
//! 缓存定义保留工作簿的打开时刷新设置。

#[path = "pivot_number_formats.rs"]
pub(crate) mod number_formats;

use crate::package_rels::{self as rels, part_for as rels_path};
use anyhow::{Context, Result, ensure};
use quick_xml::{Reader, Writer, XmlVersion, events::{BytesStart, Event}};
use std::{collections::{HashMap, HashSet}, path::Path};

const MAIN_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

// Both the container URI and the qualified payload identify an Office 2010 option.
pub(crate) const X14_NS: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
pub(crate) const X14_FIELD: &str = "{2946ED86-A175-432a-8AC1-64E0C546D7DE}";
pub(crate) const X14_TABLE: &str = "{962EF5D1-5CA2-4c93-8EF4-DBF5C05439D2}";
pub(crate) const X14_MEASURE: &str = "{E15A36E0-9728-4e99-A89B-3F7291B0FE68}";

use crate::pivot_parts2::esc;

fn attr(tag: &BytesStart<'_>, key: &str) -> Result<Option<String>> {
    for attribute in tag.attributes() {
        let attribute = attribute?;
        if attribute.key.as_ref() == key {
            return Ok(Some(attribute.normalized_value(XmlVersion::Implicit1_0)?.into_owned()));
        }
    }
    Ok(None)
}

/// Parse before writing, including closing tags and attributes. Truncated XML
/// must not turn an attachment into a successful but unregistered ZIP entry.
fn tags(xml: &[u8]) -> Result<Vec<(usize, BytesStart<'static>)>> {
    let mut reader = Reader::from_reader(xml);
    let mut result = Vec::new();
    let mut depth = 0usize;
    let mut roots = 0;
    loop {
        let event = reader.read_event()?;
        match event {
            Event::Start(e) => {
                if depth == 0 { roots += 1; }
                for a in e.attributes() { a?.normalized_value(XmlVersion::Implicit1_0)?; }
                result.push((depth, e.into_owned()));
                depth += 1;
            }
            Event::Empty(e) => {
                if depth == 0 { roots += 1; }
                for a in e.attributes() { a?.normalized_value(XmlVersion::Implicit1_0)?; }
                result.push((depth, e.into_owned()));
            }
            Event::End(_) => {
                ensure!(depth > 0, "XML 结束标签没有开始标签");
                depth -= 1;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(roots == 1 && depth == 0, "XML 根元素缺失或不完整");
    Ok(result)
}

fn root_is_reader<R: std::io::BufRead>(input: R, root: &str) -> Result<()> {
    let mut reader = Reader::from_reader(input);
    let mut buf = Vec::with_capacity(4096);
    let mut depth = 0usize;
    let mut roots = 0usize;
    let mut root_matched = false;
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf)? {
            Event::Start(e) => {
                if depth == 0 {
                    roots += 1;
                    if roots == 1 {
                        root_matched = e.local_name().as_ref() == root;
                    }
                }
                for a in e.attributes() {
                    a?.normalized_value(XmlVersion::Implicit1_0)?;
                }
                depth += 1;
            }
            Event::Empty(e) => {
                if depth == 0 {
                    roots += 1;
                    if roots == 1 {
                        root_matched = e.local_name().as_ref() == root;
                    }
                }
                for a in e.attributes() {
                    a?.normalized_value(XmlVersion::Implicit1_0)?;
                }
            }
            Event::End(_) => {
                ensure!(depth > 0, "XML 结束标签没有开始标签");
                depth -= 1;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(roots == 1 && depth == 0, "XML 根元素缺失或不完整");
    ensure!(root_matched, "XML 根元素应为 {root}");
    Ok(())
}

fn root_is(xml: &[u8], root: &str) -> Result<()> {
    root_is_reader(xml, root)
}

fn append_element(xml: &[u8], parent: &str, children: &[BytesStart<'_>]) -> Result<Vec<u8>> {
    append_at(xml, parent, 0, children)
}

fn append_at(xml: &[u8], parent: &str, parent_depth: usize, children: &[BytesStart<'_>]) -> Result<Vec<u8>> {
    let mut reader = Reader::from_reader(xml);
    let mut writer = Writer::new(Vec::new());
    let mut depth = 0;
    let mut inserted = false;
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Start(_) => { depth += 1; writer.write_event(event)?; }
            Event::Empty(e) if depth == parent_depth && e.local_name().as_ref() == parent => {
                ensure!(!inserted, "重复的 {parent} 登记");
                writer.write_event(Event::Start(e.clone()))?;
                for child in children { writer.write_event(Event::Empty(child.clone()))?; }
                writer.write_event(Event::End(e.to_end()))?;
                inserted = true;
            }
            Event::End(e) => {
                depth -= 1;
                if depth == parent_depth && e.local_name().as_ref() == parent {
                    ensure!(!inserted, "重复的 {parent} 登记");
                    for child in children { writer.write_event(Event::Empty(child.clone()))?; }
                    inserted = true;
                }
                writer.write_event(event)?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    ensure!(inserted, "缺少 {parent} 登记");
    Ok(writer.into_inner())
}

fn add_relationship(xml: &[u8], id: &str, kind: &str, target: &str) -> Result<Vec<u8>> {
    let xml = crate::xlsx::patch_xml_text(xml, "关系部件")?;
    Ok(rels::append(&xml, &[rels::Rel::office(id, kind, target)])?.into_bytes())
}

pub(crate) fn add_cache_registration(xml: &[u8], id: u32, rid: &str) -> Result<Vec<u8>> {
    let mut cache = BytesStart::new("pivotCache");
    cache.push_attribute(("xmlns", MAIN_NS));
    cache.push_attribute(("xmlns:r", REL_NS));
    cache.push_attribute(("cacheId", id.to_string().as_str()));
    cache.push_attribute(("r:id", rid));
    if tags(xml)?.iter().any(|(depth, e)| *depth == 1 && e.local_name().as_ref() == "pivotCaches") {
        return append_at(xml, "pivotCaches", 1, &[cache]);
    }
    let mut container = BytesStart::new("pivotCaches");
    container.push_attribute(("xmlns", MAIN_NS));
    let mut reader = Reader::from_reader(xml);
    let mut writer = Writer::new(Vec::new());
    let mut depth = 0;
    let mut inserted = false;
    loop {
        let event = reader.read_event()?;
        // CT_Workbook places pivotCaches after calcPr/oleSize/customWorkbookViews
        // and before these following elements; extLst must remain last.
        let before = match &event {
            Event::Start(e) | Event::Empty(e) if depth == 1 => matches!(e.local_name().as_ref(),
                "smartTagPr" | "smartTagTypes" | "webPublishing" | "fileRecoveryPr" | "webPublishObjects" | "extLst"),
            Event::End(_) if depth == 1 => true,
            _ => false,
        };
        if before && !inserted {
            writer.write_event(Event::Start(container.clone()))?;
            writer.write_event(Event::Empty(cache.clone()))?;
            writer.write_event(Event::End(container.to_end()))?;
            inserted = true;
        }
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            Event::Eof => break,
            _ => {}
        }
        writer.write_event(event)?;
    }
    ensure!(inserted, "缺少工作簿根元素");
    Ok(writer.into_inner())
}


fn resolve_target(owner: &str, target: &str) -> Result<String> {
    let mut pieces: Vec<_> = if target.starts_with('/') { Vec::new() }
        else { owner.rsplit_once('/').map(|(dir, _)| dir.split('/').collect()).unwrap_or_default() };
    for piece in target.split('/') {
        match piece {
            "" | "." => {}
            ".." => { ensure!(pieces.pop().is_some(), "关系目标超出包根目录"); }
            _ => pieces.push(piece),
        }
    }
    ensure!(!pieces.is_empty(), "关系目标为空");
    Ok(pieces.join("/"))
}

fn relative_target(owner: &str, target: &str) -> String {
    crate::fixups::relative_to(&rels_path(owner), target)
}

fn available_id(mut free: impl FnMut(u32) -> bool) -> Result<u32> {
    let mut id = 1u32;
    loop {
        if free(id) { return Ok(id); }
        id = id.checked_add(1).context("没有可用的透视表编号")?;
    }
}

fn relationship_ids(xml: &[u8]) -> Result<HashSet<String>> {
    root_is(xml, "Relationships")?;
    let mut ids = HashSet::new();
    for (_, e) in tags(xml)? {
        if e.local_name().as_ref() == "Relationship" {
            let id = attr(&e, "Id")?.context("关系缺少 Id")?;
            ensure!(ids.insert(id), "重复的关系 Id");
        }
    }
    Ok(ids)
}

struct AttachmentPlan {
    cache_id: u32,
    table_idx: u32,
    table_name: String,
    cache_rid: String,
    table_rid: String,
    sheet_part: String,
    workbook: Vec<u8>,
    workbook_rels: Vec<u8>,
    sheet_rels: Vec<u8>,
    types: Vec<u8>,
}

impl AttachmentPlan {
    fn read(path: &Path, sheet_name: &str) -> Result<Self> {
        let staged = crate::patch::stage_active_for(path);
        let mut disk_zip = if staged {
            None
        } else {
            Some(zip::ZipArchive::new(std::fs::File::open(path)?)?)
        };
        let parts: HashSet<String> = if staged {
            crate::patch::stage_entries(path).into_iter().collect()
        } else {
            let zip = disk_zip.as_mut().unwrap();
            (0..zip.len())
                .map(|i| zip.by_index_raw(i).and_then(|e| e.name().map(|n| n.into_owned())))
                .collect::<std::result::Result<_, _>>()?
        };
        fn read_part(
            path: &Path,
            staged: bool,
            disk_zip: &mut Option<zip::ZipArchive<std::fs::File>>,
            part: &str,
        ) -> Result<Vec<u8>> {
            if staged {
                crate::patch::stage_read_part(path, part)
                    .with_context(|| format!("缺少部件 {part}"))
            } else {
                let mut entry = disk_zip
                    .as_mut()
                    .unwrap()
                    .by_name(part)
                    .with_context(|| format!("缺少部件 {part}"))?;
                Ok(crate::fixups::read_zip_entry_limited(
                    &mut entry,
                    crate::fixups::open_part_cap(part),
                )?)
            }
        }
        let workbook = read_part(path, staged, &mut disk_zip, "xl/workbook.xml")?;
        let workbook_rels = read_part(path, staged, &mut disk_zip, "xl/_rels/workbook.xml.rels")?;
        let types = read_part(path, staged, &mut disk_zip, "[Content_Types].xml")?;
        root_is(&workbook, "workbook")?;
        root_is(&types, "Types")?;
        let workbook_ids = relationship_ids(&workbook_rels)?;
        let sheet_tag = tags(&workbook)?.into_iter().find(|(_, e)| {
            e.local_name().as_ref() == "sheet" && attr(e, "name").ok().flatten().as_deref() == Some(sheet_name)
        }).with_context(|| format!("找不到工作表 {sheet_name}"))?.1;
        let sheet_rid = sheet_tag.attributes().find_map(|a| {
            let a = a.ok()?;
            a.key.as_ref().ends_with(":id").then(|| a.normalized_value(XmlVersion::Implicit1_0).ok().map(|s| s.into_owned())).flatten()
        }).context("工作表缺少关系 Id")?;
        let sheet_rel = tags(&workbook_rels)?.into_iter().find(|(_, e)| attr(e, "Id").ok().flatten().as_ref() == Some(&sheet_rid))
            .context("找不到工作表关系")?.1;
        ensure!(attr(&sheet_rel, "Type")?.is_some_and(|t| t.ends_with("/worksheet"))
            && attr(&sheet_rel, "TargetMode")?.as_deref() != Some("External"), "工作表关系无效");
        let sheet_part = resolve_target("xl/workbook.xml", &attr(&sheet_rel, "Target")?.context("工作表关系缺少目标")?)?;
        if staged {
            if let Some(Some(body)) = crate::patch::staged_at(path, &sheet_part) {
                root_is_reader(std::io::Cursor::new(body), "worksheet")?;
            } else {
                let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
                let entry = zip
                    .by_name(&sheet_part)
                    .with_context(|| format!("缺少部件 {sheet_part}"))?;
                root_is_reader(std::io::BufReader::new(entry), "worksheet")?;
            }
        } else {
            let entry = disk_zip
                .as_mut()
                .unwrap()
                .by_name(&sheet_part)
                .with_context(|| format!("缺少部件 {sheet_part}"))?;
            root_is_reader(std::io::BufReader::new(entry), "worksheet")?;
        }
        let sheet_rels_part = rels_path(&sheet_part);
        let sheet_rels = if parts.contains(&sheet_rels_part) {
            read_part(path, staged, &mut disk_zip, &sheet_rels_part)?
        } else {
            rels::document(&[]).into_bytes()
        };
        let sheet_ids = relationship_ids(&sheet_rels)?;
        let mut reserved = parts.clone();
        let mut table_parts = HashSet::new();
        for (_, e) in tags(&types)? {
            if e.local_name().as_ref() != "Override" { continue; }
            if let Some(part) = attr(&e, "PartName")? {
                let part = resolve_target("", &part)?;
                reserved.insert(part.clone());
                if attr(&e, "ContentType")?.is_some_and(|t| t.ends_with(".pivotTable+xml")) { table_parts.insert(part); }
            }
        }
        // Reserve even dangling relationship targets: allocating that path
        // would silently retarget an existing relationship to the new pivot.
        for part in &parts {
            if !part.ends_with(".rels") { continue; }
            let owner = if part == "_rels/.rels" { String::new() }
                else if let Some((dir, file)) = part.rsplit_once("/_rels/") { format!("{dir}/{}", file.trim_end_matches(".rels")) }
                else if let Some(file) = part.strip_prefix("_rels/") { file.trim_end_matches(".rels").to_owned() }
                else { continue };
            for (_, e) in tags(&read_part(path, staged, &mut disk_zip, part)?)? {
                if e.local_name().as_ref() != "Relationship" || attr(&e, "TargetMode")?.as_deref() == Some("External") { continue; }
                if let Some(target) = attr(&e, "Target")? { reserved.insert(resolve_target(&owner, &target)?); }
            }
        }
        let mut cache_ids = HashSet::new();
        for (_, e) in tags(&workbook)? {
            if e.local_name().as_ref() == "pivotCache" {
                cache_ids.insert(attr(&e, "cacheId")?.context("透视缓存缺少编号")?.parse::<u32>()?);
            }
        }
        let mut table_names = HashSet::new();
        for part in &parts {
            if !table_parts.contains(part) && !(part.starts_with("xl/pivotTables/") && part.ends_with(".xml")) { continue; }
            for (_, e) in tags(&read_part(path, staged, &mut disk_zip, part)?)? {
                if e.local_name().as_ref() != "pivotTableDefinition" { continue; }
                if let Some(id) = attr(&e, "cacheId")? { cache_ids.insert(id.parse::<u32>()?); }
                if let Some(name) = attr(&e, "name")? { table_names.insert(name.to_lowercase()); }
            }
        }
        let cache_id = available_id(|id| !cache_ids.contains(&id) && [
            format!("xl/pivotCache/pivotCacheDefinition{id}.xml"),
            format!("xl/pivotCache/pivotCacheRecords{id}.xml"),
            format!("xl/pivotCache/_rels/pivotCacheDefinition{id}.xml.rels"),
            format!("xl/pivotCache/_rels/pivotCacheRecords{id}.xml.rels"),
        ].iter().all(|part| !reserved.contains(part)))?;
        let table_idx = available_id(|id| !reserved.contains(&format!("xl/pivotTables/pivotTable{id}.xml"))
            && !reserved.contains(&format!("xl/pivotTables/_rels/pivotTable{id}.xml.rels"))
            && !table_names.contains(&format!("数据透视表{id}")))?;
        let cache_rid = format!("rIdPivotCache{}", available_id(|id| !workbook_ids.contains(&format!("rIdPivotCache{id}")))?);
        let table_rid = format!("rIdPivotTable{}", available_id(|id| !sheet_ids.contains(&format!("rIdPivotTable{id}")))?);
        Ok(Self { cache_id, table_idx, table_name: format!("数据透视表{table_idx}"), cache_rid,
            table_rid, sheet_part, workbook, workbook_rels, sheet_rels, types })
    }
}
/// 把缓存与透视表部件写进包，并注册 workbook/sheet 关系与内容类型。
/// 当 `records` 为 `None`（`saveData="0"`）时不写出 `pivotCacheRecords*.xml` 及其关系与内容类型覆盖。
#[allow(clippy::too_many_arguments)]
fn write_parts(
    path: &Path,
    plan: &AttachmentPlan,
    cache_id: u32,
    table_idx: u32,
    def: String,
    records: Option<crate::pivot_parts2::RecordStream>,
    def_table: String,
    styles: Option<(String, Vec<u8>)>,
) -> Result<u32> {
    // ---------- 写 zip ----------
    let cache_part = format!("xl/pivotCache/pivotCacheDefinition{cache_id}.xml");
    let table_part = format!("xl/pivotTables/pivotTable{table_idx}.xml");

    // A PivotTable is an implicit worksheet relationship, not a worksheet XML
    // child. Its own relationship to the cache is also required by OPC.
    let table_conn = rels::document(&[rels::Rel::office(
        "rId1",
        "pivotCacheDefinition",
        format!("../pivotCache/pivotCacheDefinition{cache_id}.xml"),
    )]);
    let workbook = add_cache_registration(&plan.workbook, cache_id, &plan.cache_rid)?;
    let workbook_rels = add_relationship(&plan.workbook_rels, &plan.cache_rid,
        "pivotCacheDefinition", &format!("pivotCache/pivotCacheDefinition{cache_id}.xml"))?;
    let sheet_rels = add_relationship(&plan.sheet_rels, &plan.table_rid,
        "pivotTable", &relative_target(&plan.sheet_part, &table_part))?;
    let mut types = plan.types.clone();
    let mut override_parts: Vec<(&str, &str)> = vec![
        (cache_part.as_str(), "pivotCacheDefinition"),
        (table_part.as_str(), "pivotTable"),
    ];
    let records_part = format!("xl/pivotCache/pivotCacheRecords{cache_id}.xml");
    if records.is_some() {
        override_parts.insert(1, (records_part.as_str(), "pivotCacheRecords"));
    }
    for (part, kind) in override_parts {
        let mut tag = BytesStart::new("Override");
        tag.push_attribute(("xmlns", "http://schemas.openxmlformats.org/package/2006/content-types"));
        tag.push_attribute(("PartName", format!("/{part}").as_str()));
        tag.push_attribute(("ContentType", format!("application/vnd.openxmlformats-officedocument.spreadsheetml.{kind}+xml").as_str()));
        types = append_element(&types, "Types", &[tag])?;
    }
    let mut entries = vec![
        (cache_part, def.into_bytes()),
        (table_part.clone(), def_table.into_bytes()),
        (rels_path(&table_part), table_conn.into_bytes()),
        ("xl/workbook.xml".into(), workbook), ("xl/_rels/workbook.xml.rels".into(), workbook_rels),
        (rels_path(&plan.sheet_part), sheet_rels), ("[Content_Types].xml".into(), types),
    ];
    if records.is_some() {
        let cache_rels = format!("xl/pivotCache/_rels/pivotCacheDefinition{cache_id}.xml.rels");
        let cache_conn =
            rels::document(&[rels::Rel::office("rId1", "pivotCacheRecords", format!("pivotCacheRecords{cache_id}.xml"))]);
        entries.push((cache_rels, cache_conn.into_bytes()));
    }
    entries.extend(styles);
    crate::patch::append_entries_with_records(path, &entries, records.map(|r| (records_part, r)))?;
    Ok(cache_id)
}

#[derive(Clone, Debug)]
pub(crate) struct AttachedPivot {
    pub(crate) table_part: String,
    pub(crate) cache_part: String,
}

fn validate_pivot_model(model: &crate::pivot_engine::PivotTableModel) -> Result<()> {
    let valid_rect = |(r1, c1, r2, c2)| r1 <= r2 && c1 <= c2 && r2 < 1_048_576 && c2 < 16_384;
    ensure!(valid_rect(model.spec.source), "透视表源区域无效");
    ensure!(valid_rect(model.rect), "透视表输出区域无效");
    let valid_field = |col| col >= model.spec.source.1 && col <= model.spec.source.3;
    ensure!(
        model.spec.rows.iter().all(|f| valid_field(f.col))
            && model.spec.cols.iter().all(|f| valid_field(f.col))
            && model.spec.values.iter().all(|f| valid_field(f.col))
            && model.spec.filters.iter().all(|f| valid_field(f.col)),
        "透视表字段超出源区域"
    );
    Ok(())
}

fn apply_named_source_override(
    wb: &crate::model::Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    def: &mut String,
) -> Result<()> {
    if let Some(source_name) = &model.source_name {
        let si = wb.sheets.iter().position(|s| s.name == model.source_sheet);
        if crate::pivot_parse::named_pivot_source(wb, si, source_name)
            .is_some_and(|(source_si, rect)| Some(source_si) == si && rect == model.spec.source)
        {
            let parsed = roxmltree::Document::parse(def)?;
            if let Some(node) = parsed
                .descendants()
                .find(|n| n.has_tag_name("worksheetSource"))
            {
                let range = node.range();
                let tag = format!(
                    r#"<worksheetSource name="{}" sheet="{}"/>"#,
                    esc(source_name),
                    esc(&model.source_sheet)
                );
                def.replace_range(range, &tag);
            }
        }
    }
    Ok(())
}

/// 将共享同一源缓存的一组 [`crate::pivot_engine::PivotTableModel`] 一次写入单份 `pivotCacheDefinition`
/// （及可选 `pivotCacheRecords`）与 N 份 `pivotTable` 部件（F10），并用确定性组签名标记 `refreshedBy`。
pub(crate) fn attach_shared_group_for_session_wb(
    path: &Path,
    wb: &crate::model::Workbook,
    models: &[(usize, &crate::pivot_engine::PivotTableModel)],
    session: &str,
) -> Result<Vec<(usize, AttachedPivot)>> {
    if models.is_empty() {
        return Ok(Vec::new());
    }
    for &(_, model) in models {
        validate_pivot_model(model)?;
        ensure!(
            model.target_sheet < wb.sheets.len(),
            "透视表目标工作表不存在"
        );
    }
    let host = models
        .iter()
        .map(|&(_, m)| m)
        .max_by_key(|m| (m.options.calc_fields.len(), m.options.slicers.len()))
        .unwrap();
    let peers: Vec<&crate::pivot_engine::PivotTableModel> =
        models.iter().map(|&(_, m)| m).collect();
    let prepared = crate::pivot_parts2::build_shared_cache(wb, host, &peers)?;

    let staged = crate::patch::stage_active_for(path);
    let mut disk_zip = if staged {
        None
    } else {
        Some(zip::ZipArchive::new(std::fs::File::open(path)?)?)
    };
    let parts: HashSet<String> = if staged {
        crate::patch::stage_entries(path).into_iter().collect()
    } else {
        let zip = disk_zip.as_mut().unwrap();
        (0..zip.len())
            .map(|i| zip.by_index_raw(i).and_then(|e| e.name().map(|n| n.into_owned())))
            .collect::<std::result::Result<_, _>>()?
    };
    fn read_part(
        path: &Path,
        staged: bool,
        disk_zip: &mut Option<zip::ZipArchive<std::fs::File>>,
        part: &str,
    ) -> Result<Vec<u8>> {
        if staged {
            crate::patch::stage_read_part(path, part)
                .with_context(|| format!("缺少部件 {part}"))
        } else {
            let mut entry = disk_zip
                .as_mut()
                .unwrap()
                .by_name(part)
                .with_context(|| format!("缺少部件 {part}"))?;
            Ok(crate::fixups::read_zip_entry_limited(
                &mut entry,
                crate::fixups::open_part_cap(part),
            )?)
        }
    }
    let workbook = read_part(path, staged, &mut disk_zip, "xl/workbook.xml")?;
    let workbook_rels = read_part(path, staged, &mut disk_zip, "xl/_rels/workbook.xml.rels")?;
    let types = read_part(path, staged, &mut disk_zip, "[Content_Types].xml")?;
    root_is(&workbook, "workbook")?;
    root_is(&types, "Types")?;
    let workbook_ids = relationship_ids(&workbook_rels)?;
    let wb_tags = tags(&workbook)?;
    let wb_rel_tags = tags(&workbook_rels)?;

    let mut reserved = parts.clone();
    let mut table_parts = HashSet::new();
    for (_, e) in tags(&types)? {
        if e.local_name().as_ref() != "Override" {
            continue;
        }
        if let Some(part) = attr(&e, "PartName")? {
            let part = resolve_target("", &part)?;
            reserved.insert(part.clone());
            if attr(&e, "ContentType")?.is_some_and(|t| t.ends_with(".pivotTable+xml")) {
                table_parts.insert(part);
            }
        }
    }
    for part in &parts {
        if !part.ends_with(".rels") {
            continue;
        }
        let owner = if part == "_rels/.rels" {
            String::new()
        } else if let Some((dir, file)) = part.rsplit_once("/_rels/") {
            format!("{dir}/{}", file.trim_end_matches(".rels"))
        } else if let Some(file) = part.strip_prefix("_rels/") {
            file.trim_end_matches(".rels").to_owned()
        } else {
            continue;
        };
        for (_, e) in tags(&read_part(path, staged, &mut disk_zip, part)?)? {
            if e.local_name().as_ref() != "Relationship"
                || attr(&e, "TargetMode")?.as_deref() == Some("External")
            {
                continue;
            }
            if let Some(target) = attr(&e, "Target")? {
                reserved.insert(resolve_target(&owner, &target)?);
            }
        }
    }
    let mut cache_ids = HashSet::new();
    for (_, e) in &wb_tags {
        if e.local_name().as_ref() == "pivotCache" {
            cache_ids.insert(
                attr(e, "cacheId")?
                    .context("透视缓存缺少编号")?
                    .parse::<u32>()?,
            );
        }
    }
    let mut table_names = HashSet::new();
    for part in &parts {
        if !table_parts.contains(part)
            && !(part.starts_with("xl/pivotTables/") && part.ends_with(".xml"))
        {
            continue;
        }
        for (_, e) in tags(&read_part(path, staged, &mut disk_zip, part)?)? {
            if e.local_name().as_ref() != "pivotTableDefinition" {
                continue;
            }
            if let Some(id) = attr(&e, "cacheId")? {
                cache_ids.insert(id.parse::<u32>()?);
            }
            if let Some(name) = attr(&e, "name")? {
                table_names.insert(name.to_lowercase());
            }
        }
    }

    let cache_id = available_id(|id| {
        !cache_ids.contains(&id)
            && [
                format!("xl/pivotCache/pivotCacheDefinition{id}.xml"),
                format!("xl/pivotCache/pivotCacheRecords{id}.xml"),
                format!("xl/pivotCache/_rels/pivotCacheDefinition{id}.xml.rels"),
                format!("xl/pivotCache/_rels/pivotCacheRecords{id}.xml.rels"),
            ]
            .iter()
            .all(|part| !reserved.contains(part))
    })?;
    let cache_rid = format!(
        "rIdPivotCache{}",
        available_id(|id| !workbook_ids.contains(&format!("rIdPivotCache{id}")))?
    );
    let cache_part = format!("xl/pivotCache/pivotCacheDefinition{cache_id}.xml");

    struct PlannedTable<'a> {
        model_idx: usize,
        model: &'a crate::pivot_engine::PivotTableModel,
        table_part: String,
        table_name: String,
        sheet_part: String,
        table_rid: String,
    }
    let mut sheet_state: HashMap<String, (Vec<u8>, HashSet<String>)> = HashMap::new();
    let mut sheet_part_by_idx: HashMap<usize, String> = HashMap::new();
    let mut planned: Vec<PlannedTable<'_>> = Vec::with_capacity(models.len());

    for &(model_idx, model) in models {
        let sheet_part = if let Some(sp) = sheet_part_by_idx.get(&model.target_sheet) {
            sp.clone()
        } else {
            let sheet_name = &wb.sheets[model.target_sheet].name;
            let sheet_tag = wb_tags
                .iter()
                .find(|(_, e)| {
                    e.local_name().as_ref() == "sheet"
                        && attr(e, "name").ok().flatten().as_deref() == Some(sheet_name.as_str())
                })
                .with_context(|| format!("找不到工作表 {sheet_name}"))?
                .1
                .clone();
            let sheet_rid = sheet_tag
                .attributes()
                .find_map(|a| {
                    let a = a.ok()?;
                    a.key
                        .as_ref()
                        .ends_with(":id")
                        .then(|| {
                            a.normalized_value(XmlVersion::Implicit1_0)
                                .ok()
                                .map(|s| s.into_owned())
                        })
                        .flatten()
                })
                .context("工作表缺少关系 Id")?;
            let sheet_rel = wb_rel_tags
                .iter()
                .find(|(_, e)| attr(e, "Id").ok().flatten().as_ref() == Some(&sheet_rid))
                .context("找不到工作表关系")?
                .1
                .clone();
            ensure!(
                attr(&sheet_rel, "Type")?.is_some_and(|t| t.ends_with("/worksheet"))
                    && attr(&sheet_rel, "TargetMode")?.as_deref() != Some("External"),
                "工作表关系无效"
            );
            let sp = resolve_target(
                "xl/workbook.xml",
                &attr(&sheet_rel, "Target")?.context("工作表关系缺少目标")?,
            )?;
            if staged {
                if let Some(Some(body)) = crate::patch::staged_at(path, &sp) {
                    root_is_reader(std::io::Cursor::new(body), "worksheet")?;
                } else {
                    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
                    let entry = zip
                        .by_name(&sp)
                        .with_context(|| format!("缺少部件 {sp}"))?;
                    root_is_reader(std::io::BufReader::new(entry), "worksheet")?;
                }
            } else {
                let entry = disk_zip
                    .as_mut()
                    .unwrap()
                    .by_name(&sp)
                    .with_context(|| format!("缺少部件 {sp}"))?;
                root_is_reader(std::io::BufReader::new(entry), "worksheet")?;
            }
            let srels_part = rels_path(&sp);
            let srels = if parts.contains(&srels_part) {
                read_part(path, staged, &mut disk_zip, &srels_part)?
            } else {
                rels::document(&[]).into_bytes()
            };
            let sids = relationship_ids(&srels)?;
            sheet_state.insert(sp.clone(), (srels, sids));
            sheet_part_by_idx.insert(model.target_sheet, sp.clone());
            sp
        };
        let table_idx = available_id(|id| {
            !reserved.contains(&format!("xl/pivotTables/pivotTable{id}.xml"))
                && !reserved.contains(&format!("xl/pivotTables/_rels/pivotTable{id}.xml.rels"))
                && !table_names.contains(&format!("数据透视表{id}"))
        })?;
        let table_part = format!("xl/pivotTables/pivotTable{table_idx}.xml");
        reserved.insert(table_part.clone());
        reserved.insert(rels_path(&table_part));
        let default_name = format!("数据透视表{table_idx}");
        let table_name = if model.name.trim().is_empty() {
            default_name
        } else {
            model.name.clone()
        };
        table_names.insert(table_name.to_lowercase());
        let (_, sids) = sheet_state.get_mut(&sheet_part).unwrap();
        let table_rid = format!(
            "rIdPivotTable{}",
            available_id(|id| !sids.contains(&format!("rIdPivotTable{id}")))?
        );
        sids.insert(table_rid.clone());
        planned.push(PlannedTable {
            model_idx,
            model,
            table_part,
            table_name,
            sheet_part,
            table_rid,
        });
    }
    drop(disk_zip);

    let mut all_val_ext = Vec::new();
    for item in &planned {
        all_val_ext.extend(item.model.options.val_ext.iter().cloned());
    }
    let formats = number_formats::bind(path, &workbook_rels, &all_val_ext)?;

    let member_sigs: Vec<(&str, u64)> = planned
        .iter()
        .map(|item| {
            (
                item.table_part.as_str(),
                crate::pivot_parts2::pivot_content_sig(item.model, wb),
            )
        })
        .collect();
    let group_sig = crate::pivot_parts2::cache_group_sig(&member_sigs);
    let refreshed_by = format!("sheetcore:{session}:{group_sig:016x}");
    let mut def = prepared.build_cache_def_xml(wb, &refreshed_by);
    apply_named_source_override(wb, host, &mut def)?;

    let table_conn = rels::document(&[rels::Rel::office(
        "rId1",
        "pivotCacheDefinition",
        format!("../pivotCache/pivotCacheDefinition{cache_id}.xml"),
    )]);
    let workbook = add_cache_registration(&workbook, cache_id, &cache_rid)?;
    let workbook_rels = add_relationship(
        &workbook_rels,
        &cache_rid,
        "pivotCacheDefinition",
        &format!("pivotCache/pivotCacheDefinition{cache_id}.xml"),
    )?;
    let mut types = types;
    let records_part = format!("xl/pivotCache/pivotCacheRecords{cache_id}.xml");
    let mut override_parts: Vec<(String, &str)> = vec![(cache_part.clone(), "pivotCacheDefinition")];
    if prepared.records_xml.is_some() {
        override_parts.push((records_part.clone(), "pivotCacheRecords"));
    }

    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(planned.len() * 2 + 8);
    entries.push((cache_part.clone(), def.into_bytes()));
    if prepared.records_xml.is_some() {
        let cache_rels = format!("xl/pivotCache/_rels/pivotCacheDefinition{cache_id}.xml.rels");
        let cache_conn =
            rels::document(&[rels::Rel::office("rId1", "pivotCacheRecords", format!("pivotCacheRecords{cache_id}.xml"))]);
        entries.push((cache_rels, cache_conn.into_bytes()));
    }

    let mut fmt_offset = 0usize;
    let mut attached = Vec::with_capacity(planned.len());
    for item in &planned {
        let n_val = item.model.options.val_ext.len();
        let item_formats: &[Option<u32>] = if formats.ids.is_empty() {
            &[]
        } else {
            &formats.ids[fmt_offset..fmt_offset + n_val]
        };
        fmt_offset += n_val;
        let def_table = crate::pivot_parts2::build_table_xml_from_cache(
            wb,
            item.model,
            &prepared,
            cache_id,
            &item.table_name,
            item_formats,
        )?;
        entries.push((item.table_part.clone(), def_table.into_bytes()));
        entries.push((rels_path(&item.table_part), table_conn.as_bytes().to_vec()));
        override_parts.push((item.table_part.clone(), "pivotTable"));
        let (srels, _) = sheet_state.get_mut(&item.sheet_part).unwrap();
        *srels = add_relationship(
            srels,
            &item.table_rid,
            "pivotTable",
            &relative_target(&item.sheet_part, &item.table_part),
        )?;
        attached.push((
            item.model_idx,
            AttachedPivot {
                table_part: item.table_part.clone(),
                cache_part: cache_part.clone(),
            },
        ));
    }
    for (part, kind) in &override_parts {
        let mut tag = BytesStart::new("Override");
        tag.push_attribute((
            "xmlns",
            "http://schemas.openxmlformats.org/package/2006/content-types",
        ));
        tag.push_attribute(("PartName", format!("/{part}").as_str()));
        tag.push_attribute((
            "ContentType",
            format!("application/vnd.openxmlformats-officedocument.spreadsheetml.{kind}+xml")
                .as_str(),
        ));
        types = append_element(&types, "Types", &[tag])?;
    }
    entries.push(("xl/workbook.xml".into(), workbook));
    entries.push(("xl/_rels/workbook.xml.rels".into(), workbook_rels));
    for (sheet_part, (srels, _)) in sheet_state {
        entries.push((rels_path(&sheet_part), srels));
    }
    entries.push(("[Content_Types].xml".into(), types));
    entries.extend(formats.replacement);
    crate::patch::append_entries_with_records(
        path, &entries, prepared.records_xml.map(|r| (records_part, r)),
    )?;

    let slicer_models: Vec<&crate::pivot_engine::PivotTableModel> = planned
        .iter()
        .filter(|item| !item.model.options.slicers.is_empty())
        .map(|item| item.model)
        .collect();
    if !slicer_models.is_empty() {
        let was_staged = crate::patch::stage_active_for(path);
        if was_staged {
            crate::patch::commit_stage(path)?;
        }
        let mut res = Ok(());
        for model in slicer_models {
            if let Err(err) = crate::pivot_parse::controls::save(path, wb, model, cache_id) {
                res = Err(err);
                break;
            }
        }
        if was_staged {
            crate::patch::begin_stage_for(path);
        }
        res?;
    }
    Ok(attached)
}

/// Update `refreshedBy` on an already-written `pivotCacheDefinition*.xml` part (e.g. after
/// `controls::share` redirects another pivot table onto this cache).
pub(crate) fn update_cache_refreshed_by(
    path: &Path,
    cache_part: &str,
    refreshed_by: &str,
) -> Result<()> {
    let Some(bytes) = crate::xlsx::read_part(path, cache_part) else {
        return Ok(());
    };
    let text = std::str::from_utf8(&bytes)?;
    let escaped = esc(refreshed_by);
    let Some(updated) = set_root_attrs(text, "pivotCacheDefinition", &[("refreshedBy", &escaped)]) else {
        return Ok(());
    };
    if updated != text {
        crate::patch::append_entries(path, &[(cache_part.to_owned(), updated.into_bytes())])?;
    }
    Ok(())
}

/// 将一等公民 [`crate::pivot_engine::PivotTableModel`] 挂入已保存的 `.xlsx`（默认 `"sheetcore"` 来源标记）。
pub fn attach_model_wb(
    path: &Path,
    wb: &crate::model::Workbook,
    model: &crate::pivot_engine::PivotTableModel,
) -> Result<u32> {
    attach_model_impl(path, wb, model, "sheetcore")
}

/// 将一等公民 [`crate::pivot_engine::PivotTableModel`]（支持跨表源区/页筛选/排序/样式/计算字段）挂入已保存的 `.xlsx`。
pub fn attach_model_for_session_wb(
    path: &Path,
    wb: &crate::model::Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    session: &str,
) -> Result<u32> {
    attach_model_impl(path, wb, model, &format!("sheetcore:{session}"))
}

fn attach_model_impl(
    path: &Path,
    wb: &crate::model::Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    refreshed_by: &str,
) -> Result<u32> {
    validate_pivot_model(model)?;
    let target_sheet = wb
        .sheets
        .get(model.target_sheet)
        .context("透视表目标工作表不存在")?;
    let plan = AttachmentPlan::read(path, &target_sheet.name)?;
    let cache_id = plan.cache_id;
    let table_idx = plan.table_idx;
    let table_name = if model.name.trim().is_empty() {
        plan.table_name.clone()
    } else {
        model.name.clone()
    };
    let formats = number_formats::bind(path, &plan.workbook_rels, &model.options.val_ext)?;
    let (mut def, records, def_table) = crate::pivot_parts2::build_model_with_formats(
        wb,
        model,
        cache_id,
        &table_name,
        refreshed_by,
        &formats.ids,
    )?;
    apply_named_source_override(wb, model, &mut def)?;
    write_parts(path, &plan, cache_id, table_idx, def, records, def_table, formats.replacement)?;
    if !model.options.slicers.is_empty() {
        let was_staged = crate::patch::stage_active_for(path);
        if was_staged {
            crate::patch::commit_stage(path)?;
        }
        let res = crate::pivot_parse::controls::save(path, wb, model, cache_id);
        if was_staged {
            crate::patch::begin_stage_for(path);
        }
        res?;
    }
    Ok(cache_id)
}

fn pivot_field_part(name: &str) -> bool {
    name.ends_with(".xml") && (name.contains("pivotCacheDefinition") || name.starts_with("xl/pivotTables/"))
}

fn read_selected_parts(
    path: &Path,
    select: impl Fn(&str) -> bool,
) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    if crate::patch::stage_active_for(path) {
        let mut parts = Vec::new();
        for name in crate::patch::stage_entries(path) {
            if !select(&name) {
                continue;
            }
            if let Some(body) = crate::patch::stage_read_part(path, &name) {
                parts.push((name, body));
            }
        }
        return Ok(parts);
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let names: Vec<String> = zip.file_names().flatten().filter(|name| select(name)).map(|n| n.into_owned()).collect();
    let mut parts = Vec::new();
    for name in names {
        let mut entry = zip.by_name(&name)?;
        let body = crate::fixups::read_zip_entry_limited(
            &mut entry,
            crate::fixups::open_part_cap(&name),
        )?;
        parts.push((name, body));
    }
    Ok(parts)
}

/// 切换透视表布局（压缩 compact / 大纲 outline），只改 pivotTable*.xml 的四个属性。
///
/// Excel 的「压缩形式」= `compact="1" compactData="1" outline="0" outlineData="0"`；
/// 「大纲形式」= 我们生成时用的默认组合。实测 Excel 对两种组合都能正常打开并读回字段。
pub fn set_pivot_layout(path: &std::path::Path, compact: bool) -> anyhow::Result<usize> {
    let entries = read_selected_parts(path, |name| name.starts_with("xl/pivotTables/") && name.ends_with(".xml"))?;
    let mut changed = Vec::new();
    for (name, buf) in &entries {
        if !name.starts_with("xl/pivotTables/") || !name.ends_with(".xml") {
            continue;
        }
        let Ok(text) = std::str::from_utf8(buf) else { continue };
        let (c, cd, o, od) = if compact {
            ("1", "1", "0", "0")
        } else {
            ("0", "0", "1", "1")
        };
        let Some(out) = set_root_attrs(
            text,
            "pivotTableDefinition",
            &[
                ("compact", c),
                ("compactData", cd),
                ("outline", o),
                ("outlineData", od),
            ],
        ) else {
            continue;
        };
        if out != *text {
            changed.push((name.clone(), out.into_bytes()));
        }
    }
    crate::patch::append_entries(path, &changed)?;
    Ok(changed.len())
}

/// 计算字段（Excel：cacheField 带 formula + databaseField="0"）
///
/// 只改缓存定义，缓存记录与数据区不动：Excel 打开后按公式自己算这一列。

/// 解析 `sheet` 上透视表对应的 (缓存定义部件, 透视表部件) 清单。
fn sheet_cache_targets(entries: &[(String, Vec<u8>)], sheet: &str) -> (Vec<String>, Vec<String>) {
    fn text_of<'a>(
        entries: &'a [(String, Vec<u8>)],
        name: &str,
    ) -> Option<std::borrow::Cow<'a, str>> {
        entries
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, b)| crate::xlsx::patch_xml_text(b, name).ok())
    }
    /// 把 `../pivotTables/x.xml` 之类的相对 target 归一化成 zip 内的绝对名。
    fn join(base_dir: &str, target: &str) -> String {
        let normalized = target.replace('\\', "/");
        let mut parts: Vec<&str> = if normalized.starts_with('/') {
            Vec::new()
        } else {
            base_dir.split('/').filter(|p| !p.is_empty()).collect()
        };
        for seg in normalized.trim_start_matches('/').split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        parts.join("/")
    }
    fn rel_id_attr<'a>(node: roxmltree::Node<'a, '_>) -> Option<&'a str> {
        node.attributes()
            .find(|a| {
                a.name() == "id"
                    && a.namespace()
                        .is_some_and(|ns| ns.ends_with("/relationships"))
            })
            .or_else(|| node.attributes().find(|a| a.name() == "id"))
            .map(|a| a.value())
    }

    let mut caches = Vec::new();
    let mut tables = Vec::new();
    let Some(wb) = text_of(entries, "xl/workbook.xml") else {
        return (caches, tables);
    };
    let Some(wbrels) = text_of(entries, "xl/_rels/workbook.xml.rels") else {
        return (caches, tables);
    };
    let Ok(wb_doc) = roxmltree::Document::parse(&wb) else {
        return (caches, tables);
    };
    let Ok(wbrels_doc) = roxmltree::Document::parse(&wbrels) else {
        return (caches, tables);
    };
    let wb_rel_targets: HashMap<&str, &str> = wbrels_doc
        .descendants()
        .filter(|n| {
            n.is_element()
                && n.tag_name().name() == "Relationship"
                && n.attribute("TargetMode") != Some("External")
        })
        .filter_map(|n| Some((n.attribute("Id")?, n.attribute("Target")?)))
        .collect();

    let sheet_part = wb_doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "sheets")
        .into_iter()
        .flat_map(|sheets| {
            sheets
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "sheet")
        })
        .find(|n| n.attribute("name") == Some(sheet))
        .and_then(rel_id_attr)
        .and_then(|rid| wb_rel_targets.get(rid).copied())
        .map(|target| join("xl", target));
    let Some(sheet_part) = sheet_part else {
        return (caches, tables);
    };

    // 工作表 rels：找到它挂的 pivotTable 部件
    let dir = sheet_part.rsplit_once('/').map_or("xl", |(dir, _)| dir);
    let rels_name = rels_path(&sheet_part);
    let Some(srels) = text_of(entries, &rels_name) else {
        return (caches, tables);
    };
    let Ok(srels_doc) = roxmltree::Document::parse(&srels) else {
        return (caches, tables);
    };
    let mut table_caches: Vec<String> = Vec::new();
    for rel in srels_doc.descendants().filter(|n| {
        n.is_element()
            && n.tag_name().name() == "Relationship"
            && n.attribute("TargetMode") != Some("External")
    }) {
        let Some(t) = rel.attribute("Target") else { continue };
        let part = join(dir, t);
        let is_pivot_rel = part.starts_with("xl/pivotTables/")
            || rel
                .attribute("Type")
                .is_some_and(|ty| ty.trim_end_matches('/').ends_with("/pivotTable"));
        if !is_pivot_rel {
            continue;
        }
        if let Some(xml) = text_of(entries, &part)
            && let Ok(pt_doc) = roxmltree::Document::parse(&xml)
        {
            for n in pt_doc
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "pivotTableDefinition")
            {
                if let Some(cid) = n.attribute("cacheId") {
                    table_caches.push(cid.to_string());
                }
            }
        }
        tables.push(part);
    }
    // cacheId → 缓存定义部件（workbook.xml 的 pivotCaches + rels）
    for node in wb_doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "pivotCache")
    {
        let Some(cid) = node.attribute("cacheId") else { continue };
        if !table_caches.iter().any(|c| c == cid) {
            continue;
        }
        let Some(rid) = rel_id_attr(node) else { continue };
        if let Some(target) = wb_rel_targets.get(rid).copied() {
            let resolved = join("xl", target);
            if !caches.iter().any(|c| c == &resolved) {
                caches.push(resolved);
            }
        }
    }
    (caches, tables)
}

pub fn add_calculated_fields(
    path: &std::path::Path,
    calc: &[(&str, &str)],
) -> anyhow::Result<usize> {
    add_calculated_fields_inner(path, None, calc)
}

/// 只把计算字段写进 `sheet` 上那张透视表所属的缓存（多透视表共存时不再污染别人的缓存）。
pub fn add_calculated_fields_on(
    path: &std::path::Path,
    sheet: &str,
    calc: &[(&str, &str)],
) -> anyhow::Result<usize> {
    add_calculated_fields_inner(path, Some(sheet), calc)
}

fn element_prefix<'a>(raw: &'a str, local_name: &str) -> &'a str {
    raw.strip_prefix('<')
        .and_then(|s| {
            s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                .next()
        })
        .and_then(|qname| qname.strip_suffix(local_name))
        .unwrap_or("")
}

fn element_qname<'a>(raw: &'a str) -> Option<&'a str> {
    raw.strip_prefix('<')?
        .split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .next()
        .filter(|s| !s.is_empty())
}

fn open_tag_insert_pos(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => {
                    return Some(if i > start && bytes[i - 1] == b'/' {
                        i - 1
                    } else {
                        i
                    });
                }
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// Update or insert attributes strictly on the root element matching `expected_root_local`
/// (namespace-prefix agnostic). Never mutates child elements.
fn set_root_attrs(
    xml: &str,
    expected_root_local: &str,
    attrs: &[(&str, &str)],
) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != expected_root_local {
        return None;
    }
    let insert_pos = open_tag_insert_pos(xml, root.range().start)?;
    let mut replacements: Vec<(std::ops::Range<usize>, &str)> = Vec::new();
    let mut additions = String::new();
    for &(k, v) in attrs {
        if let Some(attr_node) = root.attribute_node(k) {
            let rv = attr_node.range_value();
            if &xml[rv.clone()] != v {
                replacements.push((rv, v));
            }
        } else {
            additions.push(' ');
            additions.push_str(k);
            additions.push_str("=\"");
            additions.push_str(v);
            additions.push('"');
        }
    }
    if replacements.is_empty() && additions.is_empty() {
        return Some(xml.to_string());
    }
    let mut out = xml.to_string();
    if !additions.is_empty() {
        out.insert_str(insert_pos, &additions);
    }
    replacements.sort_by(|a, b| b.0.start.cmp(&a.0.start));
    for (range, val) in replacements {
        out.replace_range(range, val);
    }
    Some(out)
}

/// Insert `fragment` into `container` (before `insert_before_abs` if provided, else before the
/// closing tag — expanding self-closing `<tag .../>` as needed) and increment or add `count`.
fn patch_container_children(
    xml: &str,
    container: roxmltree::Node<'_, '_>,
    insert_before_abs: Option<usize>,
    fragment: &str,
    added: usize,
) -> Option<String> {
    let range = container.range();
    let raw = &xml[range.clone()];
    let qname = element_qname(raw)?;
    let old_count = container
        .attribute("count")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| container.children().filter(|c| c.is_element()).count());
    let new_count = (old_count + added).to_string();
    let count_val_rel = container.attribute_node("count").map(|a| {
        let r = a.range_value();
        (r.start - range.start)..(r.end - range.start)
    });
    let updated_container = if raw.ends_with("/>") {
        let mut open = raw[..raw.len() - 2].to_string();
        if let Some(r) = count_val_rel {
            open.replace_range(r, &new_count);
        } else {
            open.push_str(&format!(" count=\"{new_count}\""));
        }
        format!("{open}>{fragment}</{qname}>")
    } else {
        let insert_rel = match insert_before_abs {
            Some(abs) if abs >= range.start && abs <= range.end => abs - range.start,
            _ => raw.rfind("</")?,
        };
        let mut updated = raw.to_string();
        updated.insert_str(insert_rel, fragment);
        if let Some(r) = count_val_rel {
            updated.replace_range(r, &new_count);
        } else {
            updated.insert_str(1 + qname.len(), &format!(" count=\"{new_count}\""));
        }
        updated
    };
    let mut out = String::with_capacity(xml.len() + fragment.len() + 32);
    out.push_str(&xml[..range.start]);
    out.push_str(&updated_container);
    out.push_str(&xml[range.end..]);
    Some(out)
}

fn resolve_table_cache_part(
    entries: &[(String, Vec<u8>)],
    table_part: &str,
    table_xml: &str,
) -> Option<String> {
    fn entry_text<'a>(
        entries: &'a [(String, Vec<u8>)],
        name: &str,
    ) -> Option<std::borrow::Cow<'a, str>> {
        entries
            .iter()
            .find(|(p, _)| p == name)
            .and_then(|(_, b)| crate::xlsx::patch_xml_text(b, name).ok())
    }
    fn rel_id_attr<'a>(node: roxmltree::Node<'a, '_>) -> Option<&'a str> {
        node.attributes()
            .find(|a| {
                a.name() == "id"
                    && a.namespace()
                        .is_some_and(|ns| ns.ends_with("/relationships"))
            })
            .or_else(|| node.attributes().find(|a| a.name() == "id"))
            .map(|a| a.value())
    }
    // 1) Direct table .rels -> pivotCacheDefinition target
    let rels_name = rels_path(table_part);
    if let Some(rels_text) = entry_text(entries, &rels_name)
        && let Ok(rels_doc) = roxmltree::Document::parse(&rels_text)
    {
        for rel in rels_doc.descendants().filter(|n| {
            n.is_element()
                && n.tag_name().name() == "Relationship"
                && n.attribute("TargetMode") != Some("External")
        }) {
            if rel
                .attribute("Type")
                .is_some_and(|t| t.trim_end_matches('/').ends_with("/pivotCacheDefinition"))
                && let Some(target) = rel.attribute("Target")
                && let Ok(resolved) = resolve_target(table_part, &target.replace('\\', "/"))
            {
                return Some(resolved);
            }
        }
    }
    // 2) Fallback: pivotTableDefinition/@cacheId -> workbook.xml pivotCache -> workbook.xml.rels
    let pt_doc = roxmltree::Document::parse(table_xml).ok()?;
    let cache_id = pt_doc
        .root_element()
        .attribute("cacheId")?;
    let wb_text = entry_text(entries, "xl/workbook.xml")?;
    let wbrels_text = entry_text(entries, "xl/_rels/workbook.xml.rels")?;
    let wb_doc = roxmltree::Document::parse(&wb_text).ok()?;
    let wbrels_doc = roxmltree::Document::parse(&wbrels_text).ok()?;
    let rid = wb_doc
        .descendants()
        .find(|n| {
            n.is_element()
                && n.tag_name().name() == "pivotCache"
                && n.attribute("cacheId") == Some(cache_id)
        })
        .and_then(rel_id_attr)?;
    let target = wbrels_doc
        .descendants()
        .find(|n| {
            n.is_element()
                && n.tag_name().name() == "Relationship"
                && n.attribute("TargetMode") != Some("External")
                && n.attribute("Id") == Some(rid)
        })
        .and_then(|n| n.attribute("Target"))?;
    resolve_target("xl/workbook.xml", &target.replace('\\', "/")).ok()
}

fn add_calculated_fields_inner(
    path: &std::path::Path,
    sheet: Option<&str>,
    calc: &[(&str, &str)],
) -> anyhow::Result<usize> {
    if calc.is_empty() {
        return Ok(0);
    }
    let entries = read_selected_parts(path, |name| {
        pivot_field_part(name) || name == "xl/workbook.xml" || name.ends_with(".rels")
    })?;
    let targets = sheet.map(|sh| sheet_cache_targets(&entries, sh));
    let mut changed = Vec::new();
    let mut cache_added: HashMap<String, usize> = HashMap::new();
    for (name, buf) in &entries {
        if !name.contains("pivotCacheDefinition") || !name.ends_with(".xml") {
            continue;
        }
        if let Some((caches, _)) = &targets {
            if !caches.iter().any(|c| c == name) {
                continue;
            }
        }
        let Ok(text) = std::str::from_utf8(buf) else { continue };
        let Ok(doc) = roxmltree::Document::parse(text) else { continue };
        let root = doc.root_element();
        if root.tag_name().name() != "pivotCacheDefinition" {
            continue;
        }
        let Some(cf_container) = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "cacheFields")
        else {
            continue;
        };
        let pfx = element_prefix(&text[cf_container.range()], "cacheFields");
        let mut existing: HashSet<String> = cf_container
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "cacheField")
            .filter_map(|n| n.attribute("name").map(|v| crate::xlsx::decode_xstring(v).to_lowercase()))
            .collect();
        let mut add = String::new();
        let mut added_n = 0usize;
        for (n, f) in calc {
            if !existing.insert(n.to_lowercase()) {
                continue;
            }
            add.push_str(&format!(
                "<{pfx}cacheField name=\"{}\" numFmtId=\"0\" formula=\"{}\" databaseField=\"0\"/>",
                esc(n),
                esc(f)
            ));
            added_n += 1;
        }
        if added_n == 0 {
            continue;
        }
        let Some(out) = patch_container_children(text, cf_container, None, &add, added_n) else {
            continue;
        };
        cache_added.insert(name.clone(), added_n);
        changed.push((name.clone(), out.into_bytes()));
    }
    if cache_added.is_empty() {
        return Ok(0);
    }
    // 透视表定义里的 pivotFields 条数必须与缓存字段数一致（包括其他工作表上共享同一缓存的透视表），
    // 否则 Excel 打开时会报损坏修复。
    for (name, buf) in &entries {
        if !name.starts_with("xl/pivotTables/") || !name.ends_with(".xml") {
            continue;
        }
        let Ok(text) = std::str::from_utf8(buf) else { continue };
        let table_added = match resolve_table_cache_part(&entries, name, text) {
            Some(cache_part) => cache_added.get(&cache_part).copied().unwrap_or(0),
            None if sheet.is_none() && cache_added.len() == 1 => {
                *cache_added.values().next().unwrap_or(&0)
            }
            None => 0,
        };
        if table_added == 0 {
            continue;
        }
        let Ok(doc) = roxmltree::Document::parse(text) else { continue };
        let root = doc.root_element();
        if root.tag_name().name() != "pivotTableDefinition" {
            continue;
        }
        let Some(pf_container) = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "pivotFields")
        else {
            continue;
        };
        let pfx = element_prefix(&text[pf_container.range()], "pivotFields");
        let mut ins = String::new();
        for _ in 0..table_added {
            ins.push_str(&format!(
                "<{pfx}pivotField compact=\"0\" outline=\"0\" showAll=\"0\"/>"
            ));
        }
        if let Some(out) = patch_container_children(text, pf_container, None, &ins, table_added) {
            changed.push((name.clone(), out.into_bytes()));
        }
    }

    crate::patch::append_entries(path, &changed)?;
    Ok(changed.len())
}

/// 计算项（Excel：缓存 sharedItems 里加 `<s v="名字" f="1"/>`，再写 `<calculatedItems>`）
///
/// `field` 是轴上的字段名，`item_idx` 是它在 sharedItems 里的新下标，
/// `field_idx` 是这个字段在缓存里的序号（0 起），`pivot_field_idx` 是 pivotTable 里对应 pivotField 的序号。
pub fn add_calculated_item(
    path: &std::path::Path,
    field: &str,
    item: &str,
    formula: &str,
    field_idx: usize,
    item_idx: usize,
    pivot_field_idx: usize,
) -> anyhow::Result<usize> {
    let entries = read_selected_parts(path, |name| {
        pivot_field_part(name) || name == "xl/workbook.xml" || name.ends_with(".rels")
    })?;
    let mut changed = Vec::new();
    let mut modified_caches: HashMap<String, (usize, usize)> = HashMap::new();

    for (name, buf) in &entries {
        if !name.contains("pivotCacheDefinition") || !name.ends_with(".xml") {
            continue;
        }
        let Ok(text) = std::str::from_utf8(buf) else { continue };
        let Ok(doc) = roxmltree::Document::parse(text) else { continue };
        let root = doc.root_element();
        if root.tag_name().name() != "pivotCacheDefinition" {
            continue;
        }
        let Some(cf_container) = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "cacheFields")
        else {
            continue;
        };
        let Some((actual_field_idx, cache_field)) = cf_container
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "cacheField")
            .enumerate()
            .find(|(_, n)| {
                n.attribute("name")
                    .is_some_and(|v| crate::xlsx::decode_xstring(v) == field)
            })
        else {
            continue;
        };
        let Some(shared_items) = cache_field
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "sharedItems")
        else {
            continue;
        };
        let actual_item_idx = shared_items.children().filter(|n| n.is_element()).count();
        let pfx = element_prefix(&text[shared_items.range()], "sharedItems");
        let new_item = format!("<{pfx}s v=\"{}\" f=\"1\"/>", esc(item));
        let Some(mut out) = patch_container_children(text, shared_items, None, &new_item, 1) else {
            continue;
        };
        // ECMA-376 CT_PivotArea/@cacheIndex is xsd:boolean ("1" = indices refer to cache items).
        let calc_item_xml = format!(
            "<{pfx}calculatedItem formula=\"{}\"><{pfx}pivotArea cacheIndex=\"1\" outline=\"0\" fieldPosition=\"0\"><{pfx}references count=\"1\"><{pfx}reference field=\"{actual_field_idx}\" count=\"1\"><{pfx}x v=\"{actual_item_idx}\"/></{pfx}reference></{pfx}references></{pfx}pivotArea></{pfx}calculatedItem>",
            esc(formula),
        );
        let Ok(doc2) = roxmltree::Document::parse(&out) else { continue };
        let root2 = doc2.root_element();
        if let Some(existing_ci) = root2
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "calculatedItems")
        {
            if let Some(merged) = patch_container_children(&out, existing_ci, None, &calc_item_xml, 1) {
                out = merged;
            } else {
                continue;
            }
        } else {
            // CT_PivotCacheDefinition places <calculatedItems> before calculatedMembers/dimensions/measureGroups/maps/extLst.
            let anchor = root2
                .children()
                .find(|n| {
                    n.is_element()
                        && matches!(
                            n.tag_name().name(),
                            "calculatedMembers" | "dimensions" | "measureGroups" | "maps" | "extLst"
                        )
                })
                .map(|n| n.range().start)
                .or_else(|| {
                    let rr = root2.range();
                    out[rr.clone()].rfind("</").map(|rel| rr.start + rel)
                })
                .unwrap_or(out.len());
            let block = format!(
                "<{pfx}calculatedItems count=\"1\">{calc_item_xml}</{pfx}calculatedItems>"
            );
            out.insert_str(anchor, &block);
        }
        modified_caches.insert(name.clone(), (actual_field_idx, actual_item_idx));
        changed.push((name.clone(), out.into_bytes()));
    }

    if !modified_caches.is_empty() {
        for (name, buf) in &entries {
            if !name.starts_with("xl/pivotTables/") || !name.ends_with(".xml") {
                continue;
            }
            let Ok(text) = std::str::from_utf8(buf) else { continue };
            let (target_pf_idx, target_item_idx) = match resolve_table_cache_part(&entries, name, text) {
                Some(cache_part) => {
                    let Some(&(actual_field_idx, actual_item_idx)) = modified_caches.get(&cache_part) else {
                        continue;
                    };
                    let pf_idx = if actual_field_idx == field_idx {
                        pivot_field_idx
                    } else {
                        actual_field_idx
                    };
                    (pf_idx, actual_item_idx)
                }
                None if modified_caches.len() == 1 => {
                    let &(actual_field_idx, actual_item_idx) = modified_caches.values().next().unwrap();
                    let pf_idx = if actual_field_idx == field_idx {
                        pivot_field_idx
                    } else {
                        actual_field_idx
                    };
                    (pf_idx, actual_item_idx)
                }
                None => (pivot_field_idx, item_idx),
            };
            let Ok(doc) = roxmltree::Document::parse(text) else { continue };
            let root = doc.root_element();
            if root.tag_name().name() != "pivotTableDefinition" {
                continue;
            }
            let Some(pf_container) = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "pivotFields")
            else {
                continue;
            };
            let Some(target_pf) = pf_container
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "pivotField")
                .nth(target_pf_idx)
            else {
                continue;
            };
            let pfx = element_prefix(&text[target_pf.range()], "pivotField");
            let item_tag = format!("<{pfx}item f=\"1\" x=\"{target_item_idx}\"/>");
            let updated = if let Some(items_node) = target_pf
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "items")
            {
                let default_pos = items_node
                    .children()
                    .find(|n| {
                        n.is_element()
                            && n.tag_name().name() == "item"
                            && n.attribute("t") == Some("default")
                    })
                    .map(|n| n.range().start);
                patch_container_children(text, items_node, default_pos, &item_tag, 1)
            } else {
                // Target <pivotField> has no <items> child (possibly self-closing): insert one.
                let pf_range = target_pf.range();
                let pf_raw = &text[pf_range.clone()];
                let pf_qname = element_qname(pf_raw);
                let items_block = format!("<{pfx}items count=\"1\">{item_tag}</{pfx}items>");
                if pf_raw.ends_with("/>") {
                    pf_qname.map(|qname| {
                        let open = &pf_raw[..pf_raw.len() - 2];
                        let mut out = String::with_capacity(text.len() + items_block.len() + qname.len() + 8);
                        out.push_str(&text[..pf_range.start]);
                        out.push_str(open);
                        out.push('>');
                        out.push_str(&items_block);
                        out.push_str("</");
                        out.push_str(qname);
                        out.push('>');
                        out.push_str(&text[pf_range.end..]);
                        out
                    })
                } else {
                    let anchor = target_pf
                        .children()
                        .find(|n| {
                            n.is_element()
                                && matches!(n.tag_name().name(), "autoSortScope" | "extLst")
                        })
                        .map(|n| n.range().start)
                        .or_else(|| pf_raw.rfind("</").map(|rel| pf_range.start + rel));
                    anchor.map(|pos| {
                        let mut out = String::with_capacity(text.len() + items_block.len());
                        out.push_str(&text[..pos]);
                        out.push_str(&items_block);
                        out.push_str(&text[pos..]);
                        out
                    })
                }
            };
            if let Some(out) = updated {
                changed.push((name.clone(), out.into_bytes()));
            }
        }
    }

    crate::patch::append_entries(path, &changed)?;
    Ok(changed.len())
}

#[cfg(test)]
mod f10_tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};
    use crate::pivot::{Agg, GroupBy};
    use crate::pivot_engine::{PivotTableModel, compute_table_with_styles, write_table_styled};
    use crate::pivot_multi::{AxisField, PivotSpec2, ValueField};
    use std::io::Read;

    fn temp_xlsx(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cellan-f10-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("book.xlsx")
    }

    fn set_val(sh: &mut crate::model::Sheet, r: u32, c: u32, value: Value) {
        sh.set(r, c, Cell { value, formula: None });
    }

    fn make_sales_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.name = "Sales".into();
        let rows: &[(&str, &str, f64)] = &[
            ("North", "Fruit", 10.0),
            ("South", "Fruit", 20.0),
            ("North", "Veg", 30.0),
            ("South", "Veg", 40.0),
        ];
        set_val(sh, 0, 0, Value::Text("Region".into()));
        set_val(sh, 0, 1, Value::Text("Category".into()));
        set_val(sh, 0, 2, Value::Text("Amount".into()));
        for (i, (r, c, v)) in rows.iter().enumerate() {
            let row = (i + 1) as u32;
            set_val(sh, row, 0, Value::Text((*r).into()));
            set_val(sh, row, 1, Value::Text((*c).into()));
            set_val(sh, row, 2, Value::Number(*v));
        }
        wb
    }

    fn attach_live_pivot(
        wb: &mut Workbook,
        name: &str,
        row_col: u32,
        agg: Agg,
        anchor: (u32, u32),
        save_data: bool,
    ) {
        let src_id = wb.sheets[0].identity;
        let spec = PivotSpec2 {
            source: (0, 0, 4, 2),
            rows: vec![AxisField {
                col: row_col,
                group: GroupBy::None,
            }],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 2,
                agg,
                label: None,
                show_as: Default::default(),
                base: None,
            }],
            filters: Vec::new(),
            layout: Default::default(),
        };
        let mut model = PivotTableModel::new(
            name.into(),
            "Sales".into(),
            Some(src_id),
            0,
            anchor,
            spec,
        );
        model.options.save_data = save_data;
        let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
        let src_rev = wb.sheets[0].cell_revision();
        let rect = write_table_styled(
            &mut wb.sheets[0],
            &mut wb.styles,
            anchor,
            &computed,
            &model,
        );
        model.rect = rect;
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        model.last_meta.record_written_styles(&wb.sheets[0]);
        model.last_source_rev = src_rev;
        wb.pivots.push(model);
    }

    fn zip_part_names(path: &Path) -> Vec<String> {
        let f = std::fs::File::open(path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        let mut names = Vec::with_capacity(z.len());
        for i in 0..z.len() {
            names.push(z.by_index_raw(i).unwrap().name().unwrap().into_owned());
        }
        names.sort();
        names
    }

    fn zip_read_bytes(path: &Path, name: &str) -> Vec<u8> {
        let f = std::fs::File::open(path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        let mut e = z.by_name(name).unwrap();
        let mut buf = Vec::new();
        e.read_to_end(&mut buf).unwrap();
        buf
    }

    #[test]
    fn f10_new_pivot_double_save_reopen_preserves_parts_and_skips_second_rebuild() {
        let path = temp_xlsx("double-save");
        let mut wb = make_sales_wb();
        attach_live_pivot(&mut wb, "Pivot1", 0, Agg::Sum, (0, 5), true);
        assert!(wb.pivots[0].modified);
        assert!(wb.pivots[0].imported_part.is_none());

        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();

        assert!(
            !wb.pivots[0].modified,
            "Save 1 receipt must clear pivot.modified"
        );
        let table_part = wb.pivots[0]
            .imported_part
            .clone()
            .expect("Save 1 receipt must record imported_part");
        let cache_part = wb.pivots[0]
            .imported_cache
            .clone()
            .expect("Save 1 receipt must record imported_cache");
        let def1 = zip_read_bytes(&path, &cache_part);
        let tbl1 = zip_read_bytes(&path, &table_part);
        let rec1 = zip_read_bytes(&path, "xl/pivotCache/pivotCacheRecords1.xml");
        let def1_text = std::str::from_utf8(&def1).unwrap();
        let expected_prefix = format!("refreshedBy=\"sheetcore:{}:", wb.pivot_session.token());
        assert!(
            def1_text.contains(&expected_prefix),
            "cache refreshedBy must carry session signature: {def1_text}"
        );

        // Second save after editing an unrelated cell must retain session pivot parts verbatim.
        set_val(&mut wb.sheets[0], 0, 25, Value::Text("note".into()));
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(
            r2.used_cell_delta,
            "Save 2 after unrelated cell edit should use cell delta without rebuilding pivot"
        );
        r2.adopt_document(&mut wb, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();

        assert!(!wb.pivots[0].modified);
        assert_eq!(wb.pivots[0].imported_part.as_deref(), Some(table_part.as_str()));
        assert_eq!(wb.pivots[0].imported_cache.as_deref(), Some(cache_part.as_str()));
        assert_eq!(zip_read_bytes(&path, &cache_part), def1);
        assert_eq!(zip_read_bytes(&path, &table_part), tbl1);
        assert_eq!(zip_read_bytes(&path, "xl/pivotCache/pivotCacheRecords1.xml"), rec1);

        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert!(!reopened.pivots[0].modified);
        assert_eq!(reopened.pivots[0].spec.values[0].agg, Agg::Sum);
        assert_eq!(reopened.sheets[0].value(0, 25), Value::Text("note".into()));
    }

    #[test]
    fn f10_shared_source_pivots_deduplicate_cache_and_clean_cross_session_redundancy() {
        let path = temp_xlsx("shared-cache");
        let mut wb = make_sales_wb();
        attach_live_pivot(&mut wb, "PivotRegion", 0, Agg::Sum, (0, 5), true);
        attach_live_pivot(&mut wb, "PivotCategory", 1, Agg::Count, (10, 5), true);

        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();

        let names = zip_part_names(&path);
        let defs: Vec<_> = names
            .iter()
            .filter(|n| n.starts_with("xl/pivotCache/pivotCacheDefinition") && n.ends_with(".xml"))
            .collect();
        let recs: Vec<_> = names
            .iter()
            .filter(|n| n.starts_with("xl/pivotCache/pivotCacheRecords") && n.ends_with(".xml"))
            .collect();
        let tbls: Vec<_> = names
            .iter()
            .filter(|n| n.starts_with("xl/pivotTables/pivotTable") && n.ends_with(".xml"))
            .collect();
        assert_eq!(defs.len(), 1, "two same-source pivots must share 1 cache definition: {defs:?}");
        assert_eq!(recs.len(), 1, "two same-source pivots must share 1 cache records: {recs:?}");
        assert_eq!(tbls.len(), 2, "must write both pivotTable parts: {tbls:?}");
        assert_eq!(wb.pivots[0].imported_cache, wb.pivots[1].imported_cache);
        assert!(!wb.pivots[0].modified && !wb.pivots[1].modified);

        // Save 2 keeps the shared cache intact.
        set_val(&mut wb.sheets[0], 0, 20, Value::Number(7.0));
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta);
        r2.adopt_document(&mut wb, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();

        // Inject an unreferenced cross-session redundant sheetcore cache and reopen as a fresh session.
        let orphan_def = b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotCacheDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" refreshedBy=\"sheetcore:stale-prior-session\" recordCount=\"0\"><cacheSource type=\"worksheet\"><worksheetSource ref=\"A1:C5\" sheet=\"Sales\"/></cacheSource><cacheFields count=\"0\"/></pivotCacheDefinition>";
        let wb_xml = zip_read_bytes(&path, "xl/workbook.xml");
        let wb_rels = zip_read_bytes(&path, "xl/_rels/workbook.xml.rels");
        let ct_xml = zip_read_bytes(&path, "[Content_Types].xml");
        let wb_xml2 = add_cache_registration(&wb_xml, 99, "rIdPivotCache99").unwrap();
        let wb_rels2 = add_relationship(
            &wb_rels,
            "rIdPivotCache99",
            "pivotCacheDefinition",
            "pivotCache/pivotCacheDefinition99.xml",
        )
        .unwrap();
        let mut ov = BytesStart::new("Override");
        ov.push_attribute(("xmlns", "http://schemas.openxmlformats.org/package/2006/content-types"));
        ov.push_attribute(("PartName", "/xl/pivotCache/pivotCacheDefinition99.xml"));
        ov.push_attribute((
            "ContentType",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml",
        ));
        let ct_xml2 = append_element(&ct_xml, "Types", &[ov]).unwrap();
        crate::patch::append_entries(
            &path,
            &[
                ("xl/pivotCache/pivotCacheDefinition99.xml".into(), orphan_def.to_vec()),
                ("xl/workbook.xml".into(), wb_xml2),
                ("xl/_rels/workbook.xml.rels".into(), wb_rels2),
                ("[Content_Types].xml".into(), ct_xml2),
            ],
        )
        .unwrap();

        let mut reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots.len(), 2);
        assert_eq!(reopened.pivots[0].imported_cache, reopened.pivots[1].imported_cache);
        set_val(&mut reopened.sheets[0], 1, 20, Value::Number(9.0));
        let r3 = crate::xlsx::save_atomic_with_receipt(&path, &reopened).unwrap();
        r3.adopt_document(&mut reopened, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();

        let after_names = zip_part_names(&path);
        assert!(
            !after_names.iter().any(|n| n.contains("pivotCacheDefinition99")),
            "cross-session unreferenced sheetcore cache must be cleaned up: {after_names:?}"
        );
        let live_defs: Vec<_> = after_names
            .iter()
            .filter(|n| n.starts_with("xl/pivotCache/pivotCacheDefinition") && n.ends_with(".xml"))
            .collect();
        assert_eq!(live_defs.len(), 1);
    }

    #[test]
    fn f10_undo_after_save_strips_session_parts_and_restores_prior_pivot() {
        // (a) Create pivot -> Save 1 -> Undo creation -> Save 2 must remove all pivot parts.
        let path_a = temp_xlsx("undo-create");
        let mut wb = make_sales_wb();
        attach_live_pivot(&mut wb, "PivotUndoCreate", 0, Agg::Sum, (0, 5), true);
        let r1 = crate::xlsx::save_atomic_with_receipt(&path_a, &wb).unwrap();
        r1.adopt_document(&mut wb, &path_a, true);
        assert!(!wb.pivots[0].modified);

        // Undo creation: model is gone and pivots_removed_parts is empty (brand-new pivot had no pre-existing part).
        wb.pivots.clear();
        wb.pivots_removed_parts.clear();
        let r2 = crate::xlsx::save_atomic_with_receipt(&path_a, &wb).unwrap();
        r2.adopt_document(&mut wb, &path_a, true);
        crate::xlsx::verify_saved_package(&path_a).unwrap();
        let names_a = zip_part_names(&path_a);
        assert!(
            !names_a.iter().any(|n| n.starts_with("xl/pivot")),
            "undoing pivot creation after Save 1 must strip session pivot parts: {names_a:?}"
        );
        assert!(crate::xlsx::load(&path_a).unwrap().pivots.is_empty());

        // (b) Imported pivot (Sum) -> edit to Count -> Save 1 -> Undo back to pre-Save-1 snapshot
        //     (which still has modified=false & same imported_part!) -> Save 2 must restore Sum!
        let path_b = temp_xlsx("undo-imported");
        let mut seed = make_sales_wb();
        attach_live_pivot(&mut seed, "PivotImported", 0, Agg::Sum, (0, 5), true);
        crate::xlsx::save_atomic(&path_b, &seed).unwrap();

        let mut loaded = crate::xlsx::load(&path_b).unwrap();
        assert_eq!(loaded.pivots.len(), 1);
        assert!(!loaded.pivots[0].modified);
        let pre_edit_snapshot = loaded.pivots[0].clone();

        loaded.pivots[0].spec.values[0].agg = Agg::Count;
        loaded.pivots[0].modified = true;
        let rb1 = crate::xlsx::save_atomic_with_receipt(&path_b, &loaded).unwrap();
        rb1.adopt_document(&mut loaded, &path_b, true);
        assert!(!loaded.pivots[0].modified);
        assert_eq!(crate::xlsx::load(&path_b).unwrap().pivots[0].spec.values[0].agg, Agg::Count);

        // Undo back to pre-Save-1 snapshot (`modified == false`, same `imported_part`).
        loaded.pivots[0] = pre_edit_snapshot;
        let rb2 = crate::xlsx::save_atomic_with_receipt(&path_b, &loaded).unwrap();
        rb2.adopt_document(&mut loaded, &path_b, true);
        crate::xlsx::verify_saved_package(&path_b).unwrap();
        let reopened_b = crate::xlsx::load(&path_b).unwrap();
        assert_eq!(reopened_b.pivots.len(), 1);
        assert_eq!(
            reopened_b.pivots[0].spec.values[0].agg,
            Agg::Sum,
            "undoing edit back to pre-Save-1 snapshot must rebuild Sum rather than keeping Save 1 Count"
        );

        // (c) Session-created pivot: Save 1 (Sum) -> edit Max -> Save 2 -> Undo back to post-Save-1 -> Save 3.
        let path_c = temp_xlsx("undo-session");
        let mut wbc = make_sales_wb();
        attach_live_pivot(&mut wbc, "PivotSession", 0, Agg::Sum, (0, 5), true);
        let rc1 = crate::xlsx::save_atomic_with_receipt(&path_c, &wbc).unwrap();
        rc1.adopt_document(&mut wbc, &path_c, true);
        let post_save1 = wbc.pivots[0].clone();
        assert!(!post_save1.modified);

        wbc.pivots[0].spec.values[0].agg = Agg::Max;
        wbc.pivots[0].modified = true;
        let rc2 = crate::xlsx::save_atomic_with_receipt(&path_c, &wbc).unwrap();
        rc2.adopt_document(&mut wbc, &path_c, true);
        assert_eq!(crate::xlsx::load(&path_c).unwrap().pivots[0].spec.values[0].agg, Agg::Max);

        wbc.pivots[0] = post_save1;
        let rc3 = crate::xlsx::save_atomic_with_receipt(&path_c, &wbc).unwrap();
        rc3.adopt_document(&mut wbc, &path_c, true);
        crate::xlsx::verify_saved_package(&path_c).unwrap();
        let reopened_c = crate::xlsx::load(&path_c).unwrap();
        assert_eq!(reopened_c.pivots.len(), 1);
        assert_eq!(reopened_c.pivots[0].spec.values[0].agg, Agg::Sum);
    }

    #[test]
    fn f10_save_data_false_skips_records_part_and_roundtrips() {
        let path = temp_xlsx("save-data-false");
        let mut wb = make_sales_wb();
        attach_live_pivot(&mut wb, "PivotNoData", 0, Agg::Sum, (0, 5), false);

        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();

        let names = zip_part_names(&path);
        assert!(
            !names.iter().any(|n| n.contains("pivotCacheRecords")),
            "save_data=false must not emit pivotCacheRecords parts: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("xl/pivotCache/_rels/")),
            "save_data=false must not emit pivotCacheDefinition.rels: {names:?}"
        );
        let cache_part = wb.pivots[0].imported_cache.as_deref().unwrap();
        let def_bytes = zip_read_bytes(&path, cache_part);
        let def_xml = std::str::from_utf8(&def_bytes).unwrap();
        assert!(def_xml.contains("saveData=\"0\""), "missing saveData=0: {def_xml}");
        assert!(def_xml.contains("recordCount=\"0\""), "missing recordCount=0: {def_xml}");
        assert!(!def_xml.contains("r:id="), "save_data=false cache def must omit r:id: {def_xml}");

        // Second save preserves saveData="0" without creating records.
        set_val(&mut wb.sheets[0], 0, 22, Value::Number(123.0));
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta);
        r2.adopt_document(&mut wb, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();
        assert!(!zip_part_names(&path).iter().any(|n| n.contains("pivotCacheRecords")));

        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert!(!reopened.pivots[0].options.save_data);
    }

    #[test]
    fn f10_concurrent_pivot_edit_during_save_keeps_modified_true() {
        let path = temp_xlsx("concurrent-edit");
        let mut live = make_sales_wb();
        attach_live_pivot(&mut live, "PivotRace", 0, Agg::Sum, (0, 5), true);
        let snapshot = live.clone();

        // Background worker saves `snapshot` (Agg::Sum).
        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &snapshot).unwrap();

        // Meanwhile live document edits pivot to Agg::Avg before receipt adoption.
        live.pivots[0].spec.values[0].agg = Agg::Avg;
        live.pivots[0].modified = true;

        r1.adopt_document(&mut live, &path, true);
        assert!(live.pivots[0].imported_part.is_some());
        assert!(live.pivots[0].imported_cache.is_some());
        assert!(
            live.pivots[0].modified,
            "concurrent pivot edit during background save must keep modified=true"
        );
        assert!(live.dirty, "concurrent pivot edit must keep wb.dirty=true");

        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &live).unwrap();
        r2.adopt_document(&mut live, &path, true);
        crate::xlsx::verify_saved_package(&path).unwrap();
        assert!(!live.pivots[0].modified);

        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert_eq!(reopened.pivots[0].spec.values[0].agg, Agg::Avg);
    }

    #[test]
    fn m6_sheet_cache_targets_and_add_calculated_item_xml() {
        // 1) sheet_cache_targets handles XML entities (`&`, `'`) and `<x:sheet>` / `<r:Relationship>` prefixes.
        let entries: Vec<(String, Vec<u8>)> = vec![
            (
                "xl/workbook.xml".into(),
                concat!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                    r#"<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
                    r#"<x:sheets>"#,
                    r#"<x:sheet name="销售&amp;利润" sheetId="1" r:id="rId1"/>"#,
                    r#"<x:sheet name="Bob&apos;s" sheetId="2" r:id="rId2"/>"#,
                    r#"</x:sheets>"#,
                    r#"<x:pivotCaches>"#,
                    r#"<x:pivotCache cacheId="11" r:id="rId10"/>"#,
                    r#"<x:pivotCache cacheId="22" r:id="rId20"/>"#,
                    r#"</x:pivotCaches>"#,
                    r#"</x:workbook>"#,
                )
                .as_bytes()
                .to_vec(),
            ),
            (
                "xl/_rels/workbook.xml.rels".into(),
                concat!(
                    r#"<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships">"#,
                    r#"<r:Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="./worksheets/sheet1.xml"/>"#,
                    r#"<r:Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>"#,
                    r#"<r:Relationship Id="rId10" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition1.xml"/>"#,
                    r#"<r:Relationship Id="rId20" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition2.xml"/>"#,
                    r#"</r:Relationships>"#,
                )
                .as_bytes()
                .to_vec(),
            ),
            (
                "xl/worksheets/_rels/sheet1.xml.rels".into(),
                r#"<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships"><r:Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable1.xml"/></r:Relationships>"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "xl/worksheets/_rels/sheet2.xml.rels".into(),
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable2.xml"/></Relationships>"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "xl/pivotTables/pivotTable1.xml".into(),
                r#"<x:pivotTableDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P1" cacheId="11"/>"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "xl/pivotTables/pivotTable2.xml".into(),
                r#"<pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P2" cacheId="22"/>"#
                    .as_bytes()
                    .to_vec(),
            ),
        ];
        assert_eq!(
            sheet_cache_targets(&entries, "销售&利润"),
            (
                vec!["xl/pivotCache/pivotCacheDefinition1.xml".to_string()],
                vec!["xl/pivotTables/pivotTable1.xml".to_string()],
            )
        );
        assert_eq!(
            sheet_cache_targets(&entries, "Bob's"),
            (
                vec!["xl/pivotCache/pivotCacheDefinition2.xml".to_string()],
                vec!["xl/pivotTables/pivotTable2.xml".to_string()],
            )
        );

        // 2) add_calculated_item inserts `<s v="..." f="1"/>` INSIDE `<sharedItems>` (both normal and self-closing).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m6_calc_item.xlsx");
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("xl/pivotCache/pivotCacheDefinition1.xml", opts).unwrap();
            std::io::Write::write_all(
                &mut zw,
                br#"<?xml version="1.0" encoding="UTF-8"?><pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cacheFields count="1"><cacheField name="Region" numFmtId="0"><sharedItems containsString="1" count="2"><s v="East"/><s v="West"/></sharedItems></cacheField></cacheFields><extLst><ext uri="{TEST}"/></extLst></pivotCacheDefinition>"#,
            )
            .unwrap();
            zw.start_file("xl/pivotCache/pivotCacheDefinition2.xml", opts).unwrap();
            std::io::Write::write_all(
                &mut zw,
                br#"<?xml version="1.0" encoding="UTF-8"?><pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cacheFields count="1"><cacheField name="Region" numFmtId="0"><sharedItems/></cacheField></cacheFields></pivotCacheDefinition>"#,
            )
            .unwrap();
            zw.start_file("xl/pivotTables/pivotTable1.xml", opts).unwrap();
            std::io::Write::write_all(
                &mut zw,
                br#"<?xml version="1.0" encoding="UTF-8"?><pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P1" cacheId="1"><pivotFields count="1"><pivotField axis="axisRow"><items count="3"><item x="0"/><item x="1"/><item t="default"/></items></pivotField></pivotFields></pivotTableDefinition>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }

        let updated = add_calculated_item(&path, "Region", "TotalEW", "East+West", 0, 2, 0).unwrap();
        assert_eq!(updated, 3);

        // Cache 1: existing `<sharedItems containsString="1" count="2">...</sharedItems>`
        let c1 = String::from_utf8(zip_read_bytes(&path, "xl/pivotCache/pivotCacheDefinition1.xml")).unwrap();
        let d1 = roxmltree::Document::parse(&c1).expect("cache1 XML must be valid");
        let cf1 = d1.descendants().find(|n| n.has_tag_name("cacheField")).unwrap();
        let si1 = cf1.children().find(|n| n.has_tag_name("sharedItems")).unwrap();
        assert_eq!(si1.attribute("count"), Some("3"), "sharedItems count must increment: {c1}");
        assert!(
            si1.children().any(|n| n.has_tag_name("s") && n.attribute("v") == Some("TotalEW") && n.attribute("f") == Some("1")),
            "<s v=\"TotalEW\" f=\"1\"/> must be INSIDE <sharedItems>: {c1}"
        );
        assert!(
            !cf1.children().any(|n| n.has_tag_name("s")),
            "<s/> must NOT be a direct child of <cacheField> outside <sharedItems>: {c1}"
        );
        let root_children: Vec<&str> = d1
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(root_children, vec!["cacheFields", "calculatedItems", "extLst"]);

        // Cache 2: self-closing `<sharedItems/>` expanded properly.
        let c2 = String::from_utf8(zip_read_bytes(&path, "xl/pivotCache/pivotCacheDefinition2.xml")).unwrap();
        let d2 = roxmltree::Document::parse(&c2).expect("cache2 XML must be valid");
        let si2 = d2.descendants().find(|n| n.has_tag_name("sharedItems")).unwrap();
        assert_eq!(si2.attribute("count"), Some("1"), "self-closing sharedItems count must become 1: {c2}");
        assert!(
            si2.children().any(|n| n.has_tag_name("s") && n.attribute("v") == Some("TotalEW") && n.attribute("f") == Some("1")),
            "self-closing <sharedItems/> must expand to contain <s/>: {c2}"
        );
    }

    #[test]
    fn ocr_pivot_m9_update_cache_refreshed_by_inserts_when_missing_on_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m9_refreshed_by.xlsx");
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("xl/pivotCache/pivotCacheDefinition1.xml", opts).unwrap();
            std::io::Write::write_all(
                &mut zw,
                br#"<?xml version="1.0" encoding="UTF-8"?><x:pivotCacheDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" recordCount="0"><x:cacheFields count="0"/></x:pivotCacheDefinition>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }
        update_cache_refreshed_by(&path, "xl/pivotCache/pivotCacheDefinition1.xml", "sheetcore:sess1:abc").unwrap();
        let xml = String::from_utf8(zip_read_bytes(&path, "xl/pivotCache/pivotCacheDefinition1.xml")).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        assert_eq!(doc.root_element().attribute("refreshedBy"), Some("sheetcore:sess1:abc"));
        // Updating an existing refreshedBy replaces it in place.
        update_cache_refreshed_by(&path, "xl/pivotCache/pivotCacheDefinition1.xml", "sheetcore:sess2:def").unwrap();
        let xml2 = String::from_utf8(zip_read_bytes(&path, "xl/pivotCache/pivotCacheDefinition1.xml")).unwrap();
        let doc2 = roxmltree::Document::parse(&xml2).unwrap();
        assert_eq!(doc2.root_element().attribute("refreshedBy"), Some("sheetcore:sess2:def"));
    }
}
