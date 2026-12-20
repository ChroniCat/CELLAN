//! Reconcile sheet identities in a temporary base package before serialization.
//! Keeping worksheet part paths stable lets the existing preservation pipeline
//! retain drawings, extensions and relationships through rename/reorder/delete.

use crate::model::Workbook;
use anyhow::{Context, Result, ensure};
use quick_xml::{Reader, Writer, events::{BytesStart, BytesText, Event}};
use std::{collections::{HashMap, HashSet}, io::Write, path::{Path, PathBuf}};

pub(super) struct PreparedBase {
    pub path: PathBuf,
    pub removed_pivot_parts: HashSet<String>,
    pub modified_parts: HashSet<String>,
    temporary: bool,
}

impl PreparedBase {
    /// When `PreparedBase` owns a temporary archive in `%TEMP%`, try to move it O(1) to `dst`
    /// instead of copying 350+ MiB a second time.
    pub(super) fn try_move_into(&mut self, dst: &Path) -> bool {
        if !self.temporary {
            return false;
        }
        if std::fs::rename(&self.path, dst).is_ok() {
            self.temporary = false;
            return true;
        }
        false
    }
}

impl Drop for PreparedBase {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn attr(tag: &BytesStart<'_>, key: &str) -> Option<String> {
    tag.attributes().flatten().find(|a| a.key.as_ref() == key)
        .map(|a| crate::model::xml_unescape(&a.value))
}

fn replace_attr(tag: &BytesStart<'_>, key: &str, value: &str) -> BytesStart<'static> {
    let mut out = BytesStart::new(tag.name().as_ref().to_string());
    for a in tag.attributes().flatten() {
        if a.key.as_ref() != key {
            out.push_attribute(a);
        }
    }
    out.push_attribute((key, value));
    out.into_owned()
}

fn rewrite_qualifiers(text: &str, changes: &[(String, Option<String>)]) -> String {
    let mut result = text.to_string();
    // Invalid sheet names are temporary tokens only; two passes allow swaps
    // without cascading a rename into the next sheet's original qualifier.
    for (i, (old, new)) in changes.iter().enumerate() {
        let temporary = format!(":sheetflow-rename-{i}:");
        result = crate::refs::rewrite_sheet(&result, old, new.as_ref().map(|_| temporary.as_str()));
    }
    for (i, (_, new)) in changes.iter().enumerate() {
        if let Some(name) = new {
            result = crate::refs::rewrite_sheet(&result, &format!(":sheetflow-rename-{i}:"), Some(name));
        }
    }
    result
}

pub(super) fn rewrite_pivot_source(xml: &[u8], changes: &[(String, Option<String>)]) -> Result<Vec<u8>> {
    let mut reader = Reader::from_reader(xml);
    let mut writer = Writer::new(Vec::new());
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Empty(e) | Event::Start(e) if e.local_name().as_ref() == "worksheetSource" => {
                let changed = attr(e, "sheet").and_then(|sheet| {
                    changes.iter().find(|(old, _)| old.eq_ignore_ascii_case(&sheet))
                });
                if let Some((_, new)) = changed {
                    let tag = replace_attr(e, "sheet", new.as_deref().unwrap_or("#REF!"));
                    writer.write_event(if matches!(event, Event::Empty(_)) { Event::Empty(tag) } else { Event::Start(tag) })?;
                } else { writer.write_event(event)?; }
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    Ok(writer.into_inner())
}

/// Return the original package when the manifest is unchanged; otherwise make a
/// private raw-copy package with only workbook metadata and deleted sheet parts
/// changed. No source file is ever modified here.
pub(super) fn prepare_base(base: &Path, output: &Path, wb: &Workbook) -> Result<PreparedBase> {
    let original = || PreparedBase {
        path: base.into(),
        removed_pivot_parts: HashSet::new(),
        modified_parts: HashSet::new(),
        temporary: false,
    };
    if !base.exists() {
        return Ok(original());
    }
    let mut extra_removed: Vec<String> = wb.pivots_removed_parts.clone();
    let mut session_groups: HashMap<String, Vec<(String, u64)>> = HashMap::new();
    for p in &wb.pivots {
        if p.needs_rebuild(wb) {
            if let Some(part) = &p.imported_part {
                extra_removed.push(part.clone());
            }
        } else if let (Some(table_part), Some(cache_part)) =
            (p.imported_part.as_deref(), p.imported_cache.as_deref())
        {
            let table_norm = table_part.trim_start_matches('/').to_owned();
            let cache_norm = cache_part.trim_start_matches('/').to_owned();
            if !table_norm.is_empty() && !cache_norm.is_empty() {
                let sig = crate::pivot_parts2::pivot_content_sig(p, wb);
                session_groups
                    .entry(cache_norm)
                    .or_default()
                    .push((table_norm, sig));
            }
        }
    }
    let session = wb.pivot_session.token();
    let mut retained_session_caches: HashMap<String, (String, HashSet<String>)> = HashMap::new();
    for (cache_part, members) in session_groups {
        let refs: Vec<(&str, u64)> = members.iter().map(|(t, s)| (t.as_str(), *s)).collect();
        let group_sig = crate::pivot_parts2::cache_group_sig(&refs);
        let expected_marker = format!("sheetcore:{session}:{group_sig:016x}");
        let expected_tables: HashSet<String> = members.into_iter().map(|(t, _)| t).collect();
        retained_session_caches.insert(cache_part, (expected_marker, expected_tables));
    }
    let owned = super::pivots::strip_plan(
        base,
        session,
        &extra_removed,
        &retained_session_caches,
    )?;
    // Single ZIP open on `base` to inspect workbook manifest & relationships (instead of 2-3 separate opens).
    let (xml, rels_from_base, part_names_from_base, targets) = {
        let mut zip = zip::ZipArchive::new(std::io::BufReader::with_capacity(
            64 * 1024,
            std::fs::File::open(base)?,
        ))?;
        let wb_bytes = match owned.replacements.get("xl/workbook.xml") {
            Some(b) => b.clone(),
            None => {
                let mut e = zip
                    .by_name("xl/workbook.xml")
                    .context("读取基准工作簿目录失败")?;
                crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES)
                    .context("读取基准工作簿目录失败")?
            }
        };
        let rels_bytes = match owned.replacements.get("xl/_rels/workbook.xml.rels") {
            Some(b) => Some(b.clone()),
            None => zip.by_name("xl/_rels/workbook.xml.rels").ok().and_then(|mut e| {
                crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES).ok()
            }),
        };
        let wb_text = crate::xlsx::patch_xml_text(&wb_bytes, "xl/workbook.xml").ok();
        let rels_text = rels_bytes
            .as_deref()
            .and_then(|b| crate::xlsx::patch_xml_text(b, "xl/_rels/workbook.xml.rels").ok());
        let targets =
            crate::patch::sheet_targets_xml(wb_text.as_deref(), rels_text.as_deref());
        let names: HashSet<String> = (0..zip.len())
            .filter_map(|i| zip.name_for_index(i).map(str::to_owned))
            .collect();
        (wb_bytes, rels_bytes, names, targets)
    };
    let mut reader = Reader::from_reader(xml.as_slice());
    let mut old = Vec::new();
    loop {
        match reader.read_event()? {
            Event::Empty(e) | Event::Start(e) if e.local_name().as_ref() == "sheet" => {
                old.push(e.into_owned());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let old_names: Vec<String> = old.iter().map(|e| attr(e, "name").unwrap_or_default()).collect();
    let mut used = HashSet::new();
    let mut selected = Vec::new(); // (old index, final index, renamed tag)
    let mut names = HashSet::new();
    for (new_index, sheet) in wb.sheets.iter().enumerate() {
        ensure!(names.insert(sheet.name.to_lowercase()), "重复的工作表名称: {}", sheet.name);
        let source = match &sheet.source_part {
            Some(part) => old_names.iter().position(|name| targets.get(name) == Some(part)),
            // None means a genuinely new sheet, including a replacement that
            // reuses a deleted sheet's name. Rebuild it from the in-memory model
            // on subsequent saves rather than adopting an unrelated old part.
            None => None,
        };
        if let Some(i) = source {
            ensure!(used.insert(i), "工作表身份重复: {}", sheet.name);
            selected.push((i, new_index, replace_attr(&old[i], "name", &sheet.name)));
        }
    }
    let unchanged = selected.len() == old.len() && selected.len() == wb.sheets.len()
        && selected.iter().enumerate().all(|(i, (old_i, new_i, tag))| {
            i == *old_i && i == *new_i && attr(tag, "name").as_ref() == Some(&old_names[i])
        });
    if unchanged && owned.removed.is_empty() {
        return Ok(original());
    }

    let changes: Vec<(String, Option<String>)> = old_names.iter().enumerate().filter_map(|(i, old)| {
        let new = selected.iter().find(|(old_i, _, _)| *old_i == i).and_then(|(_, _, tag)| attr(tag, "name"));
        if new.as_ref() == Some(old) { None } else { Some((old.clone(), new)) }
    }).collect();

    let local_indices: HashMap<usize, usize> = selected.iter().map(|(a, b, _)| (*a, *b)).collect();
    let kept_ids: HashSet<String> = selected.iter().filter_map(|(_, _, e)| attr(e, "r:id")).collect();
    let mut removed_parts = owned.removed.clone();
    for (i, name) in old_names.iter().enumerate() {
        if !used.contains(&i) {
            if let Some(part) = targets.get(name) {
                removed_parts.insert(part.clone());
                if let Some((dir, file)) = part.rsplit_once('/') {
                    removed_parts.insert(format!("{dir}/_rels/{file}.rels"));
                }
            }
        }
    }

    // Include new sheets in the prepared manifest, not only in umya's output.
    // Otherwise localSheetId values refer to a shorter list here, and restoring
    // the original workbook skeleton would drop the new sheets/relationships.
    let rels = rels_from_base.context("读取基准工作簿关系失败")?;
    let mut relationship_ids = HashSet::new();
    let mut reader = Reader::from_reader(rels.as_slice());
    loop {
        match reader.read_event()? {
            Event::Empty(e) | Event::Start(e) if e.local_name().as_ref() == "Relationship" => {
                if let Some(id) = attr(&e, "Id") { relationship_ids.insert(id); }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut part_names = part_names_from_base;
    let mut sheet_id = old.iter().filter_map(|e| attr(e, "sheetId")?.parse::<u64>().ok()).max().unwrap_or(0);
    let mut manifest = Vec::new();
    let mut added = Vec::new(); // (part, relationship)
    for (index, sheet) in wb.sheets.iter().enumerate() {
        if let Some((_, _, tag)) = selected.iter().find(|(_, new_index, _)| *new_index == index) {
            manifest.push(tag.clone());
            continue;
        }
        let mut suffix = 0;
        let (part, rid) = loop {
            let token = format!("{}-{suffix}", sheet.identity);
            let part = format!("xl/worksheets/native-sheet-{token}.xml");
            let rid = format!("rIdNativeSheet{token}");
            if !part_names.contains(&part) && !relationship_ids.contains(&rid) {
                part_names.insert(part.clone());
                relationship_ids.insert(rid.clone());
                break (part, rid);
            }
            suffix += 1;
        };
        sheet_id += 1;
        let mut tag = BytesStart::new("sheet");
        tag.push_attribute(("name", sheet.name.as_str()));
        let id = sheet_id.to_string();
        tag.push_attribute(("sheetId", id.as_str()));
        tag.push_attribute(("r:id", rid.as_str()));
        manifest.push(tag.into_owned());
        let mut rel = BytesStart::new("Relationship");
        rel.push_attribute(("Id", rid.as_str()));
        rel.push_attribute(("Type", "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"));
        rel.push_attribute(("Target", part.trim_start_matches("xl/")));
        added.push((part, rel.into_owned()));
    }

    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_reader(xml.as_slice());
    loop {
        let event = reader.read_event()?;
        match event {
            Event::Start(ref e) if e.local_name().as_ref() == "sheets" => {
                writer.write_event(Event::Start(e.clone()))?;
                for tag in &manifest {
                    writer.write_event(Event::Empty(tag.clone()))?;
                }
                reader.read_to_end(e.name())?;
                writer.write_event(Event::End(e.to_end()))?;
            }
            Event::Start(ref e) if e.local_name().as_ref() == "definedName" => {
                let tag = if let Some(index) = attr(e, "localSheetId").and_then(|s| s.parse::<usize>().ok()) {
                    if let Some(new_index) = local_indices.get(&index) {
                        replace_attr(e, "localSheetId", &new_index.to_string())
                    } else {
                        reader.read_to_end(e.name())?;
                        continue;
                    }
                } else {
                    e.clone().into_owned()
                };
                let original_text = reader.read_text(e.name())?;
                let text = rewrite_qualifiers(&crate::model::xml_unescape(original_text.as_ref()), &changes);
                writer.write_event(Event::Start(tag))?;
                writer.write_event(Event::Text(BytesText::new(&text)))?;
                writer.write_event(Event::End(e.to_end()))?;
            }
            Event::Empty(ref e) if e.local_name().as_ref() == "workbookView" => {
                let active = attr(e, "activeTab").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                writer.write_event(Event::Empty(replace_attr(e, "activeTab", &local_indices.get(&active).copied().unwrap_or(0).to_string())))?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    let workbook = writer.into_inner();
    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_reader(rels.as_slice());
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Empty(e) if e.local_name().as_ref() == "Relationship"
                && attr(e, "Type").is_some_and(|t| t.ends_with("/worksheet"))
                && !attr(e, "Id").is_some_and(|id| kept_ids.contains(&id)) => {}
            Event::End(e) if e.local_name().as_ref() == "Relationships" => {
                for (_, rel) in &added { writer.write_event(Event::Empty(rel.clone()))?; }
                writer.write_event(event)?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    let relationships = writer.into_inner();
    let types = owned.replacements.get("[Content_Types].xml").cloned()
        .or_else(|| crate::fixups::read_part_file(base, "[Content_Types].xml"))
        .context("读取基准工作簿内容类型失败")?;
    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_reader(types.as_slice());
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::End(e) if e.local_name().as_ref() == "Types" => {
                for (part, _) in &added {
                    let mut tag = BytesStart::new("Override");
                    let part = format!("/{part}");
                    tag.push_attribute(("PartName", part.as_str()));
                    tag.push_attribute(("ContentType", "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"));
                    writer.write_event(Event::Empty(tag))?;
                }
                writer.write_event(event)?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    let content_types = writer.into_inner();

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _ = output;
    let path = std::env::temp_dir().join(format!(
        "cellan-base-{}-{seq}.xlsx", std::process::id()));
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    let mut prepared = PreparedBase {
        path,
        removed_pivot_parts: owned.removed,
        modified_parts: HashSet::new(),
        temporary: true,
    };
    let mut zip = zip::ZipArchive::new(std::io::BufReader::with_capacity(
        64 * 1024,
        std::fs::File::open(base)?,
    ))?;
    let mut out = zip::ZipWriter::new(std::io::BufWriter::with_capacity(256 * 1024, file));
    for i in 0..zip.len() {
        let name = zip.name_for_index(i).context("缺少 ZIP 条目名")?.to_owned();
        if removed_parts.contains(&name) { continue; }
        let pivot = if name.contains("pivotCacheDefinition") && name.ends_with(".xml") {
            let mut entry = zip.by_index(i)?;
            let bytes = crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES)?;
            Some(rewrite_pivot_source(&bytes, &changes)?)
        } else { None };
        let replacement = match name.as_str() {
            "xl/workbook.xml" => Some(&workbook),
            "xl/_rels/workbook.xml.rels" => Some(&relationships),
            "[Content_Types].xml" => Some(&content_types),
            _ => pivot.as_ref().or_else(|| owned.replacements.get(&name)),
        };
        if let Some(bytes) = replacement {
            prepared.modified_parts.insert(name.clone());
            out.start_file(&name, crate::patch::zip_options_for_part(&name, Some(2)))?;
            out.write_all(bytes)?;
        } else {
            out.raw_copy_file(zip.by_index_raw(i)?)?;
        }
    }
    for (part, _) in added {
        prepared.modified_parts.insert(part.clone());
        out.start_file(&part, crate::patch::zip_options_for_part(&part, Some(2)))?;
        out.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData/></worksheet>")?;
    }
    out.finish()?;
    Ok(prepared)
}
