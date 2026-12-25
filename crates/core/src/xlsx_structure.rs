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
    _scratch: Option<tempfile::TempDir>,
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

fn is_office_rels_ns(uri: &str) -> bool {
    uri == "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
        || uri == "http://purl.oclc.org/ooxml/officeDocument/relationships"
}

fn extract_rels_prefix_decl(tag: &BytesStart<'_>) -> Option<String> {
    for a in tag.attributes().flatten() {
        let key = a.key.as_ref();
        if let Some(pfx) = key.strip_prefix("xmlns:") {
            let val = crate::model::xml_unescape(&a.value);
            if is_office_rels_ns(&val) {
                return Some(pfx.to_owned());
            }
        }
    }
    None
}

fn sheet_rid_attr(tag: &BytesStart<'_>, rid_attr_name: &str) -> Option<String> {
    attr(tag, rid_attr_name)
        .or_else(|| attr(tag, "r:id"))
        .or_else(|| {
            tag.attributes()
                .flatten()
                .find(|a| a.key.as_ref().ends_with(":id"))
                .map(|a| crate::model::xml_unescape(&a.value))
        })
}

fn strip_calc_chain_rels(rels_xml: &[u8]) -> Result<(Vec<u8>, HashSet<String>, bool)> {
    const RELS: &str = "xl/_rels/workbook.xml.rels";
    let text = crate::xlsx::patch_xml_text(rels_xml, RELS)?;
    let mut reader = Reader::from_str(&text);
    let mut writer = Writer::new(Vec::new());
    let mut calc_chain_parts = HashSet::new();
    let mut removed_any = false;
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Empty(e)
                if e.local_name().as_ref() == "Relationship"
                    && attr(e, "Type").is_some_and(|t| t.ends_with("/calcChain")) =>
            {
                removed_any = true;
                let external = attr(e, "TargetMode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("External"));
                if !external && let Some(target) = attr(e, "Target") {
                    calc_chain_parts.insert(crate::fixups::resolve_target(RELS, &target));
                }
            }
            Event::Start(e)
                if e.local_name().as_ref() == "Relationship"
                    && attr(e, "Type").is_some_and(|t| t.ends_with("/calcChain")) =>
            {
                removed_any = true;
                let external = attr(e, "TargetMode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("External"));
                if !external && let Some(target) = attr(e, "Target") {
                    calc_chain_parts.insert(crate::fixups::resolve_target(RELS, &target));
                }
                reader.read_to_end(e.name())?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    Ok((writer.into_inner(), calc_chain_parts, removed_any))
}

fn strip_removed_overrides(
    types_xml: &[u8],
    calc_chain_parts: &HashSet<String>,
    removed_parts: &HashSet<String>,
) -> Result<(Vec<u8>, bool)> {
    let text = crate::xlsx::patch_xml_text(types_xml, "[Content_Types].xml")?;
    let mut reader = Reader::from_str(&text);
    let mut writer = Writer::new(Vec::new());
    let mut removed_any = false;
    let is_removed_override = |e: &BytesStart<'_>| -> bool {
        if e.local_name().as_ref() != "Override" {
            return false;
        }
        if !calc_chain_parts.is_empty()
            && attr(e, "ContentType").is_some_and(|ct| ct.ends_with(".calcChain+xml"))
        {
            return true;
        }
        attr(e, "PartName").is_some_and(|pn| {
            let norm = pn.trim_start_matches('/');
            calc_chain_parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case(norm))
                || removed_parts.iter().any(|p| p.eq_ignore_ascii_case(norm))
        })
    };
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Empty(e) if is_removed_override(e) => {
                removed_any = true;
            }
            Event::Start(e) if is_removed_override(e) => {
                removed_any = true;
                reader.read_to_end(e.name())?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    Ok((writer.into_inner(), removed_any))
}

fn rels_path_for(part: &str) -> Option<String> {
    part.rsplit_once('/')
        .map(|(dir, file)| format!("{dir}/_rels/{file}.rels"))
}

fn parse_rels_targets<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    rels_part: &str,
) -> Vec<(String, String)> {
    let Ok(mut entry) = zip.by_name(rels_part) else {
        return Vec::new();
    };
    let Ok(bytes) = crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES)
    else {
        return Vec::new();
    };
    let Ok(text) = crate::xlsx::patch_xml_text(&bytes, rels_part) else {
        return Vec::new();
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for rel in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
    {
        if rel
            .attribute("TargetMode")
            .is_some_and(|m| m.eq_ignore_ascii_case("external"))
        {
            continue;
        }
        let Some(target) = rel.attribute("Target") else {
            continue;
        };
        let ty = rel.attribute("Type").unwrap_or("").to_ascii_lowercase();
        let resolved = crate::fixups::resolve_target(rels_part, target);
        out.push((ty, resolved));
    }
    out
}

/// When one or more worksheets/chartsheets are deleted, trace drawing & chart/chartEx
/// parts (plus chart style/colors companions and `.rels`) that are no longer referenced
/// by any surviving sheet/part in the base archive.
fn collect_orphaned_sheet_drawings_and_charts(
    base: &Path,
    deleted_sheets: &[String],
    surviving_sheets: &[String],
    already_removed: &HashSet<String>,
) -> HashSet<String> {
    let mut orphans = HashSet::new();
    if deleted_sheets.is_empty() {
        return orphans;
    }
    let Ok(file) = std::fs::File::open(base) else {
        return orphans;
    };
    let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, file)) else {
        return orphans;
    };

    let mut candidate_drawings: HashSet<String> = HashSet::new();
    for sheet in deleted_sheets {
        if let Some(rp) = rels_path_for(sheet) {
            for (ty, target) in parse_rels_targets(&mut zip, &rp) {
                if ty.ends_with("/drawing") {
                    candidate_drawings.insert(target);
                }
            }
        }
    }
    if candidate_drawings.is_empty() {
        return orphans;
    }

    let mut surviving_drawings: HashSet<String> = HashSet::new();
    for sheet in surviving_sheets {
        if let Some(rp) = rels_path_for(sheet) {
            for (ty, target) in parse_rels_targets(&mut zip, &rp) {
                if ty.ends_with("/drawing") {
                    surviving_drawings.insert(target.to_ascii_lowercase());
                }
            }
        }
    }

    let mut orphan_drawings: Vec<String> = Vec::new();
    let mut candidate_charts: HashSet<String> = HashSet::new();
    for drawing in candidate_drawings {
        if surviving_drawings.contains(&drawing.to_ascii_lowercase()) {
            continue;
        }
        orphan_drawings.push(drawing.clone());
        orphans.insert(drawing.clone());
        if let Some(drp) = rels_path_for(&drawing) {
            for (ty, target) in parse_rels_targets(&mut zip, &drp) {
                if ty.ends_with("/chart") || ty.ends_with("/chartex") {
                    candidate_charts.insert(target);
                }
            }
            orphans.insert(drp);
        }
    }
    if candidate_charts.is_empty() {
        return orphans;
    }

    // Collect all parts still referenced by any non-removed `.rels` in the archive.
    let all_rels: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.name_for_index(i).map(str::to_owned))
        .filter(|name| {
            name.ends_with(".rels")
                && !already_removed.iter().any(|r| r.eq_ignore_ascii_case(name))
                && !orphans.iter().any(|r| r.eq_ignore_ascii_case(name))
        })
        .collect();
    let mut referenced_by_other_rels: HashSet<String> = HashSet::new();
    let mut chart_rels_entries: Vec<String> = Vec::new();
    for rp in &all_rels {
        let is_cand_chart_rels = candidate_charts.iter().any(|c| {
            rels_path_for(c).is_some_and(|cr| cr.eq_ignore_ascii_case(rp))
        });
        if is_cand_chart_rels {
            chart_rels_entries.push(rp.clone());
            continue;
        }
        for (_, target) in parse_rels_targets(&mut zip, rp) {
            referenced_by_other_rels.insert(target.to_ascii_lowercase());
        }
    }

    let mut candidate_companions: HashSet<String> = HashSet::new();
    for chart in candidate_charts {
        if referenced_by_other_rels.contains(&chart.to_ascii_lowercase()) {
            continue;
        }
        orphans.insert(chart.clone());
        if let Some(crp) = rels_path_for(&chart) {
            for (ty, target) in parse_rels_targets(&mut zip, &crp) {
                let fname = target
                    .rsplit('/')
                    .next()
                    .unwrap_or(&target)
                    .to_ascii_lowercase();
                let is_companion = (fname.starts_with("style") && fname.ends_with(".xml"))
                    || (fname.starts_with("colors") && fname.ends_with(".xml"))
                    || ty.ends_with("/chartstyle")
                    || ty.ends_with("/chartcolorstyle");
                if is_companion {
                    candidate_companions.insert(target);
                }
            }
            orphans.insert(crp);
        }
    }
    // Check surviving chart `.rels` before removing chart style/colors companions.
    for crp in chart_rels_entries {
        if orphans.iter().any(|r| r.eq_ignore_ascii_case(&crp)) {
            continue;
        }
        for (_, target) in parse_rels_targets(&mut zip, &crp) {
            referenced_by_other_rels.insert(target.to_ascii_lowercase());
        }
    }
    for comp in candidate_companions {
        if !referenced_by_other_rels.contains(&comp.to_ascii_lowercase()) {
            orphans.insert(comp);
        }
    }
    let _ = orphan_drawings;
    orphans
}

fn strip_calc_chain_overrides(
    types_xml: &[u8],
    calc_chain_parts: &HashSet<String>,
) -> Result<(Vec<u8>, bool)> {
    strip_removed_overrides(types_xml, calc_chain_parts, &HashSet::new())
}

fn mark_workbook_recalc(wb_bytes: &[u8], manual: bool) -> Result<Option<Vec<u8>>> {
    let wb_text = crate::xlsx::patch_xml_text(wb_bytes, "xl/workbook.xml")?;
    if let Some(updated) = super::delta::recalc_on_open(&wb_text, manual)? {
        return Ok(Some(updated));
    }
    // Fallback XML rewrite when `recalc_on_open` declines an unusual workbook shape.
    let mut reader = Reader::from_str(&wb_text);
    let mut writer = Writer::new(Vec::new());
    let mut saw_calc_pr = false;
    let mut wb_prefix = String::new();
    let mut changed = false;
    loop {
        let event = reader.read_event()?;
        match event {
            Event::Start(ref e) if e.local_name().as_ref() == "workbook" => {
                if let Some((pfx, _)) = e.name().as_ref().split_once(':') {
                    wb_prefix = format!("{pfx}:");
                }
                writer.write_event(event)?;
            }
            Event::Empty(ref e) | Event::Start(ref e) if e.local_name().as_ref() == "calcPr" => {
                saw_calc_pr = true;
                changed = true;
                let mut tag = BytesStart::new(e.name().as_ref().to_owned());
                for a in e.attributes().flatten() {
                    if a.key.as_ref() != "calcId" && (manual || a.key.as_ref() != "fullCalcOnLoad")
                    {
                        tag.push_attribute(a);
                    }
                }
                tag.push_attribute(("calcId", "0"));
                if !manual {
                    tag.push_attribute(("fullCalcOnLoad", "1"));
                }
                writer.write_event(if matches!(event, Event::Empty(_)) {
                    Event::Empty(tag)
                } else {
                    Event::Start(tag)
                })?;
            }
            Event::End(ref e) if e.local_name().as_ref() == "workbook" => {
                if !saw_calc_pr {
                    changed = true;
                    let name = format!("{wb_prefix}calcPr");
                    let mut tag = BytesStart::new(name.as_str());
                    if manual {
                        tag.push_attribute(("calcMode", "manual"));
                    }
                    tag.push_attribute(("calcId", "0"));
                    if !manual {
                        tag.push_attribute(("fullCalcOnLoad", "1"));
                    }
                    writer.write_event(Event::Empty(tag))?;
                }
                writer.write_event(event)?;
            }
            Event::Eof => break,
            _ => writer.write_event(event)?,
        }
    }
    Ok(changed.then(|| writer.into_inner()))
}

/// Unconditionally strip `xl/calcChain.xml`, any `/calcChain` relationships and their target
/// parts, matching `[Content_Types].xml` overrides, and mark `<calcPr>` for recalc when
/// `delta::invalidate_chain` declines a non-canonical base package.
pub(super) fn force_invalidate_calc_chain<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    manual: bool,
) -> Result<(HashMap<String, Vec<u8>>, HashSet<String>)> {
    const RELS: &str = "xl/_rels/workbook.xml.rels";
    const TYPES: &str = "[Content_Types].xml";
    const BOOK: &str = "xl/workbook.xml";

    let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
    let mut calc_chain_parts: HashSet<String> = HashSet::new();
    calc_chain_parts.insert("xl/calcChain.xml".to_owned());

    if zip.index_for_name(RELS).is_some() {
        let rels_text = super::read_zip_text(zip, RELS)?;
        let (updated_rels, rel_targets, removed_any) = strip_calc_chain_rels(rels_text.as_bytes())?;
        calc_chain_parts.extend(rel_targets);
        if removed_any {
            replacements.insert(RELS.to_owned(), updated_rels);
        }
    }

    let mut deleted: HashSet<String> = HashSet::new();
    for i in 0..zip.len() {
        if let Some(name) = zip.name_for_index(i)
            && calc_chain_parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case(name))
        {
            deleted.insert(name.to_owned());
        }
    }

    if zip.index_for_name(TYPES).is_some() {
        let types_text = super::read_zip_text(zip, TYPES)?;
        let (updated_types, removed_any) =
            strip_calc_chain_overrides(types_text.as_bytes(), &calc_chain_parts)?;
        if removed_any {
            replacements.insert(TYPES.to_owned(), updated_types);
        }
    }

    if zip.index_for_name(BOOK).is_some() {
        let book_text = super::read_zip_text(zip, BOOK)?;
        if let Some(updated_book) = mark_workbook_recalc(book_text.as_bytes(), manual)? {
            replacements.insert(BOOK.to_owned(), updated_book);
        }
    }

    Ok((replacements, deleted))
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
    let text = crate::xlsx::patch_xml_text(xml, "xl/pivotCache/pivotCacheDefinition.xml")?;
    let mut reader = Reader::from_str(&text);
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
        _scratch: None,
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
    let wb_text = crate::xlsx::patch_xml_text(&xml, "xl/workbook.xml")?;
    let mut reader = Reader::from_str(&wb_text);
    let mut old = Vec::new();
    let mut sheet_tag_name = String::from("sheet");
    let mut declared_rels_prefix: Option<String> = None;
    loop {
        match reader.read_event()? {
            Event::Start(e) if e.local_name().as_ref() == "workbook" => {
                if declared_rels_prefix.is_none() {
                    declared_rels_prefix = extract_rels_prefix_decl(&e);
                }
            }
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "sheets" => {
                if let Some((pfx, _)) = e.name().as_ref().split_once(':') {
                    sheet_tag_name = format!("{pfx}:sheet");
                }
                if declared_rels_prefix.is_none() {
                    declared_rels_prefix = extract_rels_prefix_decl(&e);
                }
            }
            Event::Empty(e) | Event::Start(e) if e.local_name().as_ref() == "sheet" => {
                old.push(e.into_owned());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let has_declared_rels_ns = declared_rels_prefix.is_some();
    let rels_prefix = declared_rels_prefix.unwrap_or_else(|| "r".to_owned());
    let rid_attr_name = format!("{rels_prefix}:id");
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
    let kept_ids: HashSet<String> = selected
        .iter()
        .filter_map(|(_, _, e)| sheet_rid_attr(e, &rid_attr_name))
        .collect();
    let mut removed_parts = owned.removed.clone();
    let mut any_sheet_deleted = false;
    let mut deleted_sheet_parts: Vec<String> = Vec::new();
    let mut surviving_sheet_parts: Vec<String> = Vec::new();
    for (i, name) in old_names.iter().enumerate() {
        if let Some(part) = targets.get(name) {
            if !used.contains(&i) {
                any_sheet_deleted = true;
                deleted_sheet_parts.push(part.clone());
                removed_parts.insert(part.clone());
                if let Some((dir, file)) = part.rsplit_once('/') {
                    removed_parts.insert(format!("{dir}/_rels/{file}.rels"));
                }
            } else {
                surviving_sheet_parts.push(part.clone());
            }
        } else if !used.contains(&i) {
            any_sheet_deleted = true;
        }
    }
    if !deleted_sheet_parts.is_empty() {
        let orphans = collect_orphaned_sheet_drawings_and_charts(
            base,
            &deleted_sheet_parts,
            &surviving_sheet_parts,
            &removed_parts,
        );
        for existing in &part_names_from_base {
            if orphans.iter().any(|p| p.eq_ignore_ascii_case(existing)) {
                removed_parts.insert(existing.clone());
            }
        }
        removed_parts.extend(orphans);
    }

    // Include new sheets in the prepared manifest, not only in umya's output.
    // Otherwise localSheetId values refer to a shorter list here, and restoring
    // the original workbook skeleton would drop the new sheets/relationships.
    let rels = rels_from_base.context("读取基准工作簿关系失败")?;
    let rels_text = crate::xlsx::patch_xml_text(&rels, "xl/_rels/workbook.xml.rels")?;
    let mut relationship_ids = HashSet::new();
    let mut calc_chain_parts = HashSet::new();
    if any_sheet_deleted {
        calc_chain_parts.insert("xl/calcChain.xml".to_owned());
    }
    let mut reader = Reader::from_str(&rels_text);
    loop {
        match reader.read_event()? {
            Event::Empty(e) | Event::Start(e) if e.local_name().as_ref() == "Relationship" => {
                if let Some(id) = attr(&e, "Id") { relationship_ids.insert(id); }
                if any_sheet_deleted
                    && attr(&e, "Type").is_some_and(|t| t.ends_with("/calcChain"))
                {
                    let external = attr(&e, "TargetMode")
                        .is_some_and(|m| m.eq_ignore_ascii_case("External"));
                    if !external && let Some(target) = attr(&e, "Target") {
                        calc_chain_parts.insert(crate::fixups::resolve_target(
                            "xl/_rels/workbook.xml.rels",
                            &target,
                        ));
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if any_sheet_deleted {
        for existing in &part_names_from_base {
            if calc_chain_parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case(existing))
            {
                removed_parts.insert(existing.clone());
            }
        }
        removed_parts.extend(calc_chain_parts.iter().cloned());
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
        let mut tag = BytesStart::new(sheet_tag_name.as_str());
        if !has_declared_rels_ns {
            tag.push_attribute((
                "xmlns:r",
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships",
            ));
        }
        tag.push_attribute(("name", sheet.name.as_str()));
        let id = sheet_id.to_string();
        tag.push_attribute(("sheetId", id.as_str()));
        tag.push_attribute((rid_attr_name.as_str(), rid.as_str()));
        manifest.push(tag.into_owned());
        let mut rel = BytesStart::new("Relationship");
        rel.push_attribute(("Id", rid.as_str()));
        rel.push_attribute(("Type", "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"));
        rel.push_attribute(("Target", part.trim_start_matches("xl/")));
        added.push((part, rel.into_owned()));
    }

    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_str(&wb_text);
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
            Event::Empty(ref e) if e.local_name().as_ref() == "sheets" => {
                writer.write_event(Event::Start(e.clone()))?;
                for tag in &manifest {
                    writer.write_event(Event::Empty(tag.clone()))?;
                }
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
    let mut workbook = writer.into_inner();
    if any_sheet_deleted
        && let Some(updated) = mark_workbook_recalc(&workbook, wb.calc_manual)?
    {
        workbook = updated;
    }
    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_str(&rels_text);
    let should_drop_rel = |e: &BytesStart<'_>| -> bool {
        if e.local_name().as_ref() != "Relationship" {
            return false;
        }
        let ty = attr(e, "Type");
        if ty.as_deref().is_some_and(|t| {
            t.ends_with("/worksheet")
                || t.ends_with("/chartsheet")
                || t.ends_with("/dialogsheet")
        }) && !attr(e, "Id").is_some_and(|id| kept_ids.contains(&id))
        {
            return true;
        }
        any_sheet_deleted && ty.as_deref().is_some_and(|t| t.ends_with("/calcChain"))
    };
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Empty(e) if should_drop_rel(e) => {}
            Event::Start(e) if should_drop_rel(e) => {
                reader.read_to_end(e.name())?;
            }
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
    let types_stripped = if any_sheet_deleted || !removed_parts.is_empty() {
        strip_removed_overrides(&types, &calc_chain_parts, &removed_parts)?.0
    } else {
        types
    };
    let types_text = crate::xlsx::patch_xml_text(&types_stripped, "[Content_Types].xml")?;
    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_str(&types_text);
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

    let _ = output;
    let scratch = crate::xlsx::private_workbook_dir()?;
    let path = scratch.path().join("prepared-base.xlsx");
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    let mut prepared = PreparedBase {
        path,
        removed_pivot_parts: owned.removed,
        modified_parts: HashSet::new(),
        temporary: true,
        _scratch: Some(scratch),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};

    #[test]
    fn c2a_prepare_base_deleting_sheet_strips_calc_chain_and_marks_calc_pr() {
        for manual in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join(format!("c2a_manual_{manual}.xlsx"));
            let mut seed = Workbook::new_blank();
            seed.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(2.0),
                    formula: Some("=1+1".into()),
                },
            );
            let mut s2 = Sheet::new("ToDelete");
            s2.set(
                0,
                0,
                Cell {
                    value: Value::Number(4.0),
                    formula: Some("=2+2".into()),
                },
            );
            seed.sheets.push(s2);
            crate::xlsx::save_atomic(&base, &seed).unwrap();

            // Inject custom calcChain rel + part AND orphan xl/calcChain.xml + Overrides + calcPr.
            let rels_name = "xl/_rels/workbook.xml.rels";
            let ct_name = "[Content_Types].xml";
            let custom_chain = "xl/calculation/customChain.xml";
            let std_chain = "xl/calcChain.xml";
            let rels = String::from_utf8(crate::xlsx::read_part(&base, rels_name).unwrap())
                .unwrap()
                .replace(
                    "</Relationships>",
                    r#"<Relationship Id="rIdCalc" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/calcChain" Target="calculation/customChain.xml"/></Relationships>"#,
                );
            let types = String::from_utf8(crate::xlsx::read_part(&base, ct_name).unwrap())
                .unwrap()
                .replace(
                    "</Types>",
                    r#"<Override PartName="/xl/calculation/customChain.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml"/><Override PartName="/xl/calcChain.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml"/></Types>"#,
                );
            let wb_xml_orig =
                String::from_utf8(crate::xlsx::read_part(&base, "xl/workbook.xml").unwrap())
                    .unwrap();
            let calc_pr_tag = if manual {
                r#"<calcPr calcId="191029" calcMode="manual"/>"#
            } else {
                r#"<calcPr calcId="191029"/>"#
            };
            let wb_xml = if let Some(start) = wb_xml_orig.find("<calcPr") {
                let end = wb_xml_orig[start..].find("/>").unwrap() + start + 2;
                format!("{}{calc_pr_tag}{}", &wb_xml_orig[..start], &wb_xml_orig[end..])
            } else {
                wb_xml_orig.replace("</workbook>", &format!("{calc_pr_tag}</workbook>"))
            };
            let chain_xml = br#"<calcChain xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><c r="A1" i="2"/></calcChain>"#;
            crate::fixups::write_parts(
                &base,
                &[
                    (rels_name.into(), rels.into_bytes()),
                    (ct_name.into(), types.into_bytes()),
                    ("xl/workbook.xml".into(), wb_xml.into_bytes()),
                    (custom_chain.into(), chain_xml.to_vec()),
                    (std_chain.into(), chain_xml.to_vec()),
                ],
            )
            .unwrap();

            let (mut wb, diag) = crate::xlsx::load_diag(&base).unwrap();
            assert!(diag.is_complete(), "{:?}", diag.problems);
            wb.calc_manual = manual;
            wb.sheets.remove(1);

            let out = dir.path().join(format!("c2a_out_{manual}.xlsx"));
            let prepared = prepare_base(&base, &out, &wb).unwrap();
            assert!(crate::xlsx::read_part(&prepared.path, custom_chain).is_none());
            assert!(crate::xlsx::read_part(&prepared.path, std_chain).is_none());
            let prep_rels =
                String::from_utf8(crate::xlsx::read_part(&prepared.path, rels_name).unwrap())
                    .unwrap();
            assert!(
                !prep_rels.contains("/calcChain") && prep_rels.contains("/worksheet"),
                "manual={manual}: {prep_rels}"
            );
            let prep_ct =
                String::from_utf8(crate::xlsx::read_part(&prepared.path, ct_name).unwrap())
                    .unwrap();
            assert!(
                !prep_ct.contains("calcChain") && prep_ct.contains("/xl/workbook.xml"),
                "manual={manual}: {prep_ct}"
            );
            let prep_wb =
                String::from_utf8(crate::xlsx::read_part(&prepared.path, "xl/workbook.xml").unwrap())
                    .unwrap();
            assert!(prep_wb.contains(r#"calcId="0""#), "manual={manual}: {prep_wb}");
            if manual {
                assert!(
                    !prep_wb.contains(r#"fullCalcOnLoad="1""#),
                    "manual mode must not force fullCalcOnLoad=1: {prep_wb}"
                );
            } else {
                assert!(
                    prep_wb.contains(r#"fullCalcOnLoad="1""#),
                    "auto mode must set fullCalcOnLoad=1: {prep_wb}"
                );
            }
            drop(prepared);

            // End-to-end save_atomic roundtrip verifies final package cleanly.
            crate::xlsx::save_atomic(&out, &wb).unwrap();
            assert!(crate::xlsx::read_part(&out, custom_chain).is_none());
            assert!(crate::xlsx::read_part(&out, std_chain).is_none());
            let (reopened, rdiag) = crate::xlsx::load_diag(&out).unwrap();
            assert!(rdiag.is_complete(), "{:?}", rdiag.problems);
            assert_eq!(reopened.sheets.len(), 1);
            assert_eq!(reopened.sheets[0].formula_of(0, 0), Some("=1+1"));
        }
    }

    #[test]
    fn m3_prepare_base_inherits_prefixed_sheets_and_custom_rels_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("m3_prefixed.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        crate::xlsx::save_atomic(&base, &seed).unwrap();

        // Rewrite xl/workbook.xml to use `x:` SpreadsheetML prefix and `rel:` relationships prefix.
        let orig_wb =
            String::from_utf8(crate::xlsx::read_part(&base, "xl/workbook.xml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&orig_wb).unwrap();
        let sheet_node = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "sheet")
            .unwrap();
        let orig_rid = sheet_node
            .attributes()
            .find(|a| a.name() == "id")
            .unwrap()
            .value()
            .to_owned();
        let orig_name = sheet_node.attribute("name").unwrap().to_owned();
        let prefixed_wb = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
                r#"<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#,
                r#"xmlns:rel="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
                r#"<x:sheets><x:sheet name="{name}" sheetId="1" rel:id="{rid}"/></x:sheets>"#,
                r#"</x:workbook>"#
            ),
            name = orig_name,
            rid = orig_rid
        );
        crate::fixups::write_parts(&base, &[("xl/workbook.xml".into(), prefixed_wb.into_bytes())])
            .unwrap();

        let (mut wb, diag) = crate::xlsx::load_diag(&base).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        let mut added = Sheet::new("AddedSheet");
        added.set(0, 0, Cell { value: Value::Text("hello".into()), formula: None });
        wb.sheets.push(added);

        let out = dir.path().join("m3_out.xlsx");
        let prepared = prepare_base(&base, &out, &wb).unwrap();
        let prep_wb =
            String::from_utf8(crate::xlsx::read_part(&prepared.path, "xl/workbook.xml").unwrap())
                .unwrap();
        // Must parse as namespace-valid XML (would fail if unprefixed <sheet> or undeclared r:id).
        let parsed = roxmltree::Document::parse(&prep_wb)
            .unwrap_or_else(|e| panic!("invalid XML namespaces in prepared workbook.xml: {e}\n{prep_wb}"));
        let sheets: Vec<_> = parsed
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "sheet")
            .collect();
        assert_eq!(sheets.len(), 2, "{prep_wb}");
        assert!(
            prep_wb.contains(r#"<x:sheet name="AddedSheet""#) && !prep_wb.contains(" r:id="),
            "added sheet must inherit x:sheet and rel:id, not sheet/r:id: {prep_wb}"
        );
        let prep_rels = String::from_utf8(
            crate::xlsx::read_part(&prepared.path, "xl/_rels/workbook.xml.rels").unwrap(),
        )
        .unwrap();
        assert!(
            prep_rels.contains(&format!(r#"Id="{orig_rid}""#)),
            "existing sheet rel must be kept when using rel:id: {prep_rels}"
        );
        drop(prepared);

        // Full save + reload roundtrip.
        crate::xlsx::save_atomic(&out, &wb).unwrap();
        let (reopened, rdiag) = crate::xlsx::load_diag(&out).unwrap();
        assert!(rdiag.is_complete(), "{:?}", rdiag.problems);
        assert_eq!(reopened.sheets.len(), 2);
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(7.0));
        assert_eq!(reopened.sheets[1].name, "AddedSheet");
        assert_eq!(reopened.sheets[1].value(0, 0), Value::Text("hello".into()));
    }

    #[test]
    fn h1_prepare_base_uses_private_workbook_dir_not_bare_temp() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("h1_struct_base.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Text("绝密数据".into()), formula: None });
        crate::xlsx::save_atomic(&base, &seed).unwrap();

        let mut wb = crate::xlsx::load(&base).unwrap();
        wb.sheets[0].name = "RenamedSecret".into();

        let out = dir.path().join("h1_struct_out.xlsx");
        let prepared = prepare_base(&base, &out, &wb).unwrap();
        let parent = prepared.path.parent().expect("prepared base must have a parent dir");
        assert_ne!(
            parent,
            std::env::temp_dir().as_path(),
            "prepare_base must not drop plaintext archives directly into raw %TEMP%"
        );
        let dir_name = parent
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        assert!(
            dir_name.starts_with(&format!("cellan-workbook-{}-", std::process::id())),
            "prepare_base must stage inside owner-only private_workbook_dir, got {dir_name}"
        );
        let parent_buf = parent.to_path_buf();
        let file_buf = prepared.path.clone();
        assert!(file_buf.is_file());
        drop(prepared);
        assert!(!file_buf.exists(), "prepared base file must be removed on drop");
        assert!(!parent_buf.exists(), "private scratch dir must be removed on drop");
    }
}
