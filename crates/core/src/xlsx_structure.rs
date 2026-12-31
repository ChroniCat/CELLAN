//! Reconcile sheet identities in a temporary base package before serialization.
//! Keeping worksheet part paths stable lets the existing preservation pipeline
//! retain drawings, extensions and relationships through rename/reorder/delete.

use crate::xml_scope::UnqualifiedAttrs;
use crate::model::Workbook;
use anyhow::{Context, Result, ensure};
use quick_xml::{Reader, Writer, events::{BytesStart, BytesText, Event}};
use std::{collections::{HashMap, HashSet}, io::Write, path::{Path, PathBuf}};

pub(super) struct PreparedBase {
    pub path: PathBuf,
    pub removed_pivot_parts: HashSet<String>,
    pub modified_parts: HashSet<String>,
    /// Sheets recovered by undo whose original part no longer exists. The
    /// placeholder we just added is not a baseline, even if its name matches.
    pub restored_sheets: Vec<usize>,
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

fn strip_calc_chain_rels(rels_xml: &[u8]) -> Result<(Vec<u8>, HashSet<String>, bool)> {
    use crate::package_rels::{self, WORKBOOK};
    let text = crate::xlsx::patch_xml_text(rels_xml, WORKBOOK)?;
    let mut calc_chain_parts = HashSet::new();
    let stripped = package_rels::remove(&text, |rel| {
        if !rel.has_type("calcChain") {
            return false;
        }
        if let Some(part) = rel.part(WORKBOOK) {
            calc_chain_parts.insert(part);
        }
        true
    })?;
    let changed = stripped.is_some();
    Ok((stripped.unwrap_or_else(|| text.into_owned()).into_bytes(), calc_chain_parts, changed))
}

fn strip_removed_overrides(
    types_xml: &[u8],
    calc_chain_parts: &HashSet<String>,
    removed_parts: &HashSet<String>,
) -> Result<(Vec<u8>, bool)> {
    let text = crate::xlsx::patch_xml_text(types_xml, "[Content_Types].xml")?;
    let removed: HashSet<_> = calc_chain_parts.iter().chain(removed_parts)
        .map(|p| p.to_ascii_lowercase()).collect();
    let (updated, count) = crate::fixups::remove_overrides(&text, |part, ty| {
        (!calc_chain_parts.is_empty() && ty.ends_with(".calcChain+xml"))
            || removed.contains(&part.to_ascii_lowercase())
    })?;
    Ok((updated.into_bytes(), count != 0))
}

fn rels_path_for(part: &str) -> Option<String> {
    part.contains('/').then(|| crate::package_rels::part_for(part))
}

fn parse_rels_targets<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    rels_part: &str,
) -> Vec<(String, String)> {
    let Ok(text) = crate::xlsx::read_zip_text(zip, rels_part) else {
        return Vec::new();
    };
    crate::package_rels::list(&text)
        .into_iter()
        .filter_map(|rel| Some((rel.kind.to_ascii_lowercase(), rel.part(rels_part)?)))
        .collect()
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
        .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.into_owned()))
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
        if let Some(Ok(name)) = zip.name_for_index(i)
            && calc_chain_parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&name))
        {
            deleted.insert(name.into_owned());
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
        restored_sheets: Vec::new(),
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
    let mut owned = super::pivots::strip_plan(
        base,
        session,
        &extra_removed,
        &retained_session_caches,
    )?;
    // Single ZIP open on `base` to inspect workbook manifest & relationships (instead of 2-3 separate opens).
    let mut repaired_queries = false;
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
        // Normalize the small root and workbook relationships in this private
        // template only. No search through worksheets or linked resources.
        use crate::package_rels as links;
        if zip.index_for_name(links::ROOT).is_some() {
            let root = crate::xlsx::read_zip_text(&mut zip, links::ROOT)?;
            if let Some(fixed) = links::repair_external_queries(&root)? {
                owned.replacements.insert(links::ROOT.to_owned(), fixed.into_bytes());
                repaired_queries = true;
            }
        }
        let mut rels_bytes = match owned.replacements.get("xl/_rels/workbook.xml.rels") {
            Some(b) => Some(b.clone()),
            None => zip.by_name("xl/_rels/workbook.xml.rels").ok().and_then(|mut e| {
                crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES).ok()
            }),
        };
        let wb_text = crate::xlsx::patch_xml_text(&wb_bytes, "xl/workbook.xml").ok();
        let rels_text = rels_bytes
            .as_deref()
            .and_then(|b| crate::xlsx::patch_xml_text(b, "xl/_rels/workbook.xml.rels").ok());
        let repaired = rels_text.as_deref()
            .map(links::repair_external_queries).transpose()?.flatten();
        let targets = crate::patch::sheet_targets_xml(
            wb_text.as_deref(), repaired.as_deref().or(rels_text.as_deref()),
        );
        if let Some(fixed) = repaired {
            rels_bytes = Some(fixed.into_bytes());
            repaired_queries = true;
        }
        let names: HashSet<String> = (0..zip.len())
            .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.into_owned()))
            .collect();
        (wb_bytes, rels_bytes, names, targets)
    };
    let wb_text = crate::xlsx::patch_xml_text(&xml, "xl/workbook.xml")?;
    let wb_text = wb_text.strip_prefix('\u{feff}').unwrap_or(&wb_text);
    let doc = roxmltree::Document::parse(wb_text)?;
    let parent = crate::xml_scope::sheet_list(&doc)?;
    let prefix = crate::xml_scope::tag_prefix(&wb_text[parent.range()]);
    let sheet_tag_name = format!("{prefix}sheet");
    let rels_ns = crate::xml_scope::spreadsheet_rels(parent);
    let (rels_prefix, declare_rels) = crate::xml_scope::prefix_for(parent, parent, rels_ns, "r");
    let rid_attr_name = format!("{rels_prefix}:id");
    let mut old = Vec::new();
    let mut old_ids = Vec::new();
    let mut old_contents = Vec::new();
    for node in crate::xml_scope::sheet_nodes(parent) {
        let mut reader = Reader::from_str(&wb_text[node.range()]);
        let tag = match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) => e.into_owned(),
            _ => anyhow::bail!("无法确定工作表项边界"),
        };
        old_contents.push(if node.has_children() {
            let raw = &wb_text[node.range()];
            let end = raw.rfind("</").context("工作表项未闭合")?;
            Some(&raw[reader.buffer_position() as usize..end])
        } else { None });
        old.push(tag);
        old_ids.push(crate::xml_scope::sheet_rid(node).context("工作表缺少有效的关系 id")?);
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
    const WORKSHEET: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";
    let mut generated = HashMap::new();
    for (id, name) in old_ids.iter().zip(&old_names) {
        if let Some(token) = id.strip_prefix("rIdNativeSheet")
            && !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        {
            let part = format!("xl/worksheets/native-sheet-{token}.xml");
            if targets.get(name) == Some(&part) && part_names_from_base.contains(&part) {
                generated.insert(*id, part);
            }
        }
    }
    let mut repaired_types = None;
    let mut repaired_links = None;
    if !generated.is_empty() {
        use crate::package_rels as links;
        let bytes = rels_from_base.as_deref().context("找不到原工作簿关系")?;
        let text = crate::xlsx::patch_xml_text(bytes, links::WORKBOOK)?;
        let native = links::parse(&text)?;
        repaired_links = crate::xml_scope::qualify_legacy_children(
            &text, links::NS, "Relationships", "Relationship", |node| {
                let rel = links::Rel::read(node);
                rel.is("worksheet") && !native.iter().any(|r| r.id == rel.id)
                    && generated.get(rel.id.as_str()).is_some_and(|part| {
                        rel.part(links::WORKBOOK).as_ref() == Some(part)
                    })
            },
        )?;
        let ct = "[Content_Types].xml";
        let bytes = owned.replacements.get(ct).cloned()
            .or_else(|| crate::fixups::read_part_file(base, ct)).context("找不到原部件类型")?;
        let text = crate::xlsx::patch_xml_text(&bytes, ct)?;
        let parts: HashSet<_> = generated.values().map(String::as_str).collect();
        repaired_types = crate::xml_scope::qualify_legacy_children(
            &text, crate::fixups::TYPES_NS, "Types", "Override", |node| {
                node.unqualified_attr("ContentType") == Some(WORKSHEET)
                    && node.unqualified_attr("PartName").and_then(|p| p.strip_prefix('/')).is_some_and(|part| parts.contains(part))
            },
        )?;
    }
    if unchanged && owned.removed.is_empty() && !repaired_queries
        && repaired_links.is_none() && repaired_types.is_none()
    {
        return Ok(original());
    }

    let changes: Vec<(String, Option<String>)> = old_names.iter().enumerate().filter_map(|(i, old)| {
        let new = selected.iter().find(|(old_i, _, _)| *old_i == i).and_then(|(_, _, tag)| attr(tag, "name"));
        if new.as_ref() == Some(old) { None } else { Some((old.clone(), new)) }
    }).collect();

    let local_indices: HashMap<usize, usize> = selected.iter().map(|(a, b, _)| (*a, *b)).collect();
    let kept_ids: HashSet<String> = selected
        .iter()
        .map(|(index, _, _)| old_ids[*index].to_owned())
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
                removed_parts.insert(crate::package_rels::part_for(part));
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
    let rels = repaired_links.map(String::into_bytes).or(rels_from_base)
        .context("读取基准工作簿关系失败")?;
    let rels_text = crate::xlsx::patch_xml_text(&rels, "xl/_rels/workbook.xml.rels")?;
    let mut relationship_ids = HashSet::new();
    let mut calc_chain_parts = HashSet::new();
    if any_sheet_deleted {
        calc_chain_parts.insert("xl/calcChain.xml".to_owned());
    }
    let kept_rels = crate::package_rels::remove(&rels_text, |rel| {
        relationship_ids.insert(rel.id.clone());
        if any_sheet_deleted && rel.has_type("calcChain") {
            if let Some(part) = rel.part(crate::package_rels::WORKBOOK) {
                calc_chain_parts.insert(part);
            }
            return true;
        }
        (rel.has_type("worksheet") || rel.has_type("chartsheet") || rel.has_type("dialogsheet"))
            && !kept_ids.contains(&rel.id)
    })?;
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
    let mut contents = vec![None; wb.sheets.len()];
    let mut added = Vec::new();
    let mut added_rels = Vec::new();
    let mut restored_sheets = Vec::new();
    for (index, sheet) in wb.sheets.iter().enumerate() {
        if let Some((old_index, _, tag)) = selected.iter().find(|(_, new_index, _)| *new_index == index) {
            contents[index] = old_contents[*old_index];
            manifest.push(tag.clone());
            continue;
        }
        if let Some(part) = &sheet.source_part {
            ensure!(!part_names.contains(part),
                "工作表「{}」原部件仍存在但关联已断开。未覆盖文件，请保留当前修改并核对删除前的备份。", sheet.name);
            wb.package_revision.sheet_origins.require_rebuildable(sheet)?;
            restored_sheets.push(index);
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
        if declare_rels {
            let declaration = format!("xmlns:{rels_prefix}");
            tag.push_attribute((declaration.as_str(), rels_ns));
        }
        tag.push_attribute(("name", sheet.name.as_str()));
        let id = sheet_id.to_string();
        tag.push_attribute(("sheetId", id.as_str()));
        tag.push_attribute((rid_attr_name.as_str(), rid.as_str()));
        manifest.push(tag.into_owned());
        added_rels.push(crate::package_rels::Rel::new(rid, format!("{rels_ns}/worksheet"), part.trim_start_matches("xl/")));
        added.push((part, index));
    }

    let mut writer = Writer::new(Vec::new());
    let mut reader = Reader::from_str(wb_text);
    loop {
        let at = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) if at == parent.range().start => {
                writer.write_event(Event::Start(e.clone()))?;
                for (index, tag) in manifest.iter().enumerate() {
                    if let Some(raw) = contents[index] {
                        writer.write_event(Event::Start(tag.clone()))?;
                        writer.get_mut().write_all(raw.as_bytes())?;
                        writer.write_event(Event::End(tag.to_end()))?;
                    } else {
                        writer.write_event(Event::Empty(tag.clone()))?;
                    }
                }
                // 清单中的可忽略内容不参与工作表编号或关系认领。
                for child in parent.children() {
                    if !child.has_tag_name("sheet") || child.tag_name().namespace() != parent.tag_name().namespace() {
                        writer.get_mut().write_all(wb_text[child.range()].as_bytes())?;
                    }
                }
                if matches!(event, Event::Start(_)) {
                    reader.read_to_end(e.name())?;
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
    let relationships = if added_rels.is_empty() {
        kept_rels.map(String::into_bytes).unwrap_or(rels)
    } else {
        crate::package_rels::append(kept_rels.as_deref().unwrap_or(&rels_text), &added_rels)?.into_bytes()
    };
    let types = repaired_types.map(String::into_bytes)
        .or_else(|| owned.replacements.get("[Content_Types].xml").cloned())
        .or_else(|| crate::fixups::read_part_file(base, "[Content_Types].xml"))
        .context("读取基准工作簿内容类型失败")?;
    let types_stripped = if any_sheet_deleted || !removed_parts.is_empty() {
        strip_removed_overrides(&types, &calc_chain_parts, &removed_parts)?.0
    } else {
        types
    };
    let content_types = if added.is_empty() {
        types_stripped
    } else {
        let types_text = crate::xlsx::patch_xml_text(&types_stripped, "[Content_Types].xml")?;
        let new_parts = added.iter().map(|(part, _)| (part.as_str(), WORKSHEET));
        crate::fixups::append_content_types(&types_text, None, new_parts)?.map(String::into_bytes)
            .unwrap_or(types_stripped)
    };

    let _ = output;
    let scratch = crate::xlsx::private_workbook_dir()?;
    let path = scratch.path().join("prepared-base.xlsx");
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    let mut prepared = PreparedBase {
        path,
        removed_pivot_parts: owned.removed,
        modified_parts: HashSet::new(),
        restored_sheets,
        temporary: true,
        _scratch: Some(scratch),
    };
    let mut zip = zip::ZipArchive::new(std::io::BufReader::with_capacity(
        64 * 1024,
        std::fs::File::open(base)?,
    ))?;
    let mut out = zip::ZipWriter::new(std::io::BufWriter::with_capacity(256 * 1024, file));
    for i in 0..zip.len() {
        let name = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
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
    for (part, index) in added {
        prepared.modified_parts.insert(part.clone());
        out.start_file(&part, crate::patch::zip_options_for_part(&part, Some(2)))?;
        out.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">")?;
        if let Some((format, columns)) = super::fresh::shape_grid(&wb.sheets[index]) {
            out.write_all(format.as_bytes())?;
            out.write_all(columns.as_bytes())?;
        }
        out.write_all(b"<sheetData/></worksheet>")?;
    }
    out.finish()?;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use crate::xml_scope::is_office_rels_ns;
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
    fn added_sheet_uses_both_opc_parents_and_reopens() {
        use crate::{fixups, package_rels as rels, xlsx};
        const CT: &str = "[Content_Types].xml";
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("prefixed.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(41.0), formula: None });
        xlsx::save_atomic(&base, &seed).unwrap();
        let read = |path: &Path, part: &str| {
            String::from_utf8(fixups::read_part_file(path, part).unwrap()).unwrap()
        };
        // 无默认命名空间，新增的裸 Relationship/Override 仍是良构 XML，但不属于 OPC。
        let relationships = read(&base, rels::WORKBOOK)
            .replace("<Relationships xmlns=", "<r:Relationships xmlns:r=")
            .replace("<Relationship ", "<r:Relationship ")
            .replace("</Relationship", "</r:Relationship");
        let types = read(&base, CT)
            .replace("<Types xmlns=", "<c:Types xmlns:c=")
            .replace("<Default ", "<c:Default ")
            .replace("<Override ", "<c:Override ")
            .replace("</Default>", "</c:Default>")
            .replace("</Override>", "</c:Override>")
            .replace("</Types>", "</c:Types>");
        assert!(relationships.contains("<r:Relationships "));
        assert!(types.contains("<c:Types "));
        fixups::write_parts(&base, &[
            (rels::WORKBOOK.into(), relationships.into_bytes()),
            (CT.into(), types.into_bytes()),
        ]).unwrap();
        let mut model = xlsx::load(&base).unwrap();
        let mut added = Sheet::new("Added");
        added.set(0, 1, Cell { value: Value::Number(73.0), formula: None });
        model.sheets.push(added);
        let check_package = |path: &Path| {
            let book = read(path, "xl/workbook.xml");
            let doc = roxmltree::Document::parse(&book).unwrap();
            let sheet = doc.descendants().find(|n| n.has_tag_name("sheet") && n.attribute("name") == Some("Added")).unwrap();
            let id = sheet.attributes().find(|a| a.name() == "id" && a.namespace().is_some_and(is_office_rels_ns))
                .unwrap().value();
            let rel_xml = read(path, rels::WORKBOOK);
            let rels_doc = roxmltree::Document::parse(&rel_xml).unwrap();
            let nodes: Vec<_> = rels_doc.root_element().children().filter(|n| n.attribute("Id") == Some(id)).collect();
            assert_eq!(nodes.len(), 1, "{rel_xml}");
            assert!(nodes[0].has_tag_name((rels::NS, "Relationship")), "{rel_xml}");
            let rel = rels::Rel::read(nodes[0]);
            assert!(rel.is("worksheet"));
            let part = rel.part(rels::WORKBOOK).unwrap();
            assert!(fixups::read_part_file(path, &part).is_some());
            let absolute = format!("/{part}");
            let ct_xml = read(path, CT);
            let types_doc = roxmltree::Document::parse(&ct_xml).unwrap();
            let declared: Vec<_> = types_doc.root_element().children()
                .filter(|n| n.attribute("PartName") == Some(absolute.as_str())).collect();
            assert_eq!(declared.len(), 1, "{ct_xml}");
            assert!(declared[0].has_tag_name((fixups::TYPES_NS, "Override")), "{ct_xml}");
            assert!(declared[0].attribute("ContentType").unwrap().ends_with(".worksheet+xml"));
        };

        let out = dir.path().join("saved.xlsx");
        let prepared = prepare_base(&base, &out, &model).unwrap();
        check_package(&prepared.path);
        drop(prepared);
        xlsx::save_atomic(&out, &model).unwrap();
        check_package(&out);
        let (back, diag) = xlsx::load_diag(&out).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(back.sheets.len(), 2);
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(41.0));
        assert_eq!(back.sheets[1].name, "Added");
        assert_eq!(back.sheets[1].value(0, 1), Value::Number(73.0));

        // 在隔离副本模拟旧版只给父节点加前缀、漏掉新增表的两个声明。
        let legacy = dir.path().join("legacy.xlsx");
        std::fs::copy(&out, &legacy).unwrap();
        let added_part = back.sheets[1].source_part.as_deref().unwrap();
        let bare = |part: &str, prefix: &str, field: &str| {
            let xml = read(&legacy, part);
            let at = xml.find(field).unwrap();
            let from = xml[..at].rfind('<').unwrap();
            let mut bare = xml.clone();
            assert!(bare[from + 1..].starts_with(prefix));
            bare.replace_range(from + 1..from + 1 + prefix.len(), "");
            bare
        };
        let links = bare(rels::WORKBOOK, "r:", "rIdNativeSheet");
        let types = bare(CT, "c:", added_part);
        fixups::write_parts(&legacy, &[
            (rels::WORKBOOK.into(), links.into_bytes()), (CT.into(), types.into_bytes()),
        ]).unwrap();
        let mut old = xlsx::load(&legacy).unwrap();
        assert_eq!(old.sheets[1].value(0, 1), Value::Number(73.0));
        old.sheets.remove(1);
        xlsx::save_atomic(&legacy, &old).unwrap();
        xlsx::verify_saved_package(&legacy).unwrap();
        assert!(fixups::read_part_file(&legacy, added_part).is_none());
        assert!(!read(&legacy, CT).contains(added_part));
        assert!(!read(&legacy, rels::WORKBOOK).contains("rIdNativeSheet"));
        let again = xlsx::load(&legacy).unwrap();
        assert_eq!(again.sheets.len(), 1);
        assert_eq!(again.sheets[0].value(0, 0), Value::Number(41.0));
    }

    #[test]
    fn workbook_and_preview_bind_sheet_names_and_states_without_extension_attributes() {
        use crate::{SheetVisibility, backup::vault, fixups, xlsx, xml_scope};
        const BOOK: &str = "xl/workbook.xml";
        for foreign_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("qualified.xlsx");
            let mut seed = Workbook::new_blank();
            seed.sheets[0].name = "North".into();
            seed.sheets.push(Sheet::new("South"));
            for (sheet, amount) in seed.sheets.iter_mut().zip([41.0, 73.0]) {
                sheet.set(0, 0, Cell { value: Value::Number(amount), formula: None });
            }
            xlsx::save_atomic(&path, &seed).unwrap();
            let read = || String::from_utf8(fixups::read_part_file(&path, BOOK).unwrap()).unwrap();
            let book = read();
            let doc = roxmltree::Document::parse(&book).unwrap();
            let ids: Vec<_> = xml_scope::sheet_nodes(xml_scope::sheet_list(&doc).unwrap())
                .map(|node| xml_scope::sheet_rid(node).unwrap()).collect();
            let native = format!("name='North' sheetId='1' r:id='{}' state='visible'", ids[0]);
            let shadow = format!("v:name='Decoy' v:state='veryHidden' v:id='{}'", ids[1]);
            let attrs = if foreign_first { format!("{shadow} {native}") } else { format!("{native} {shadow}") };
            let xml = format!(
                "<workbook xmlns='http://schemas.openxmlformats.org/spreadsheetml/2006/main' xmlns:r='{}' xmlns:v='urn:vendor'>\
                <sheets><sheet {attrs}/><sheet name='South' sheetId='2' r:id='{}'/></sheets></workbook>",
                xml_scope::OFFICE_RELS, ids[1],
            );
            crate::patch::append_entry(&path, BOOK, xml.as_bytes()).unwrap();
            let preview = vault::preview_ooxml_file(&path, None, 6, 5).unwrap().unwrap();
            assert_eq!(preview.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["North", "South"]);
            assert_eq!(preview[0].rows[0][0], "41");
            assert_eq!(preview[1].rows[0][0], "73");
            let mut loaded = xlsx::load(&path).unwrap();
            assert_eq!(loaded.sheets.len(), 2);
            assert_eq!(loaded.sheets[0].name, "North");
            assert_eq!(loaded.sheets[0].visibility(), SheetVisibility::Visible);
            assert_eq!(loaded.sheets[0].value(0, 0), Value::Number(41.0));
            assert_eq!(loaded.sheets[1].value(0, 0), Value::Number(73.0));
            loaded.sheets[0].name = "Revised".into();
            loaded.sheets[0].set_visibility(SheetVisibility::Hidden);
            loaded.sheets.swap(0, 1);
            xlsx::save_atomic(&path, &loaded).unwrap();
            xlsx::verify_saved_package(&path).unwrap();
            let again = xlsx::load(&path).unwrap();
            assert_eq!(again.sheets[0].name, "South");
            assert_eq!(again.sheets[0].value(0, 0), Value::Number(73.0));
            assert_eq!(again.sheets[1].name, "Revised");
            assert_eq!(again.sheets[1].visibility(), SheetVisibility::Hidden);
            assert_eq!(again.sheets[1].value(0, 0), Value::Number(41.0));
            let saved = read();
            let doc = roxmltree::Document::parse(&saved).unwrap();
            let node = xml_scope::sheet_nodes(xml_scope::sheet_list(&doc).unwrap()).nth(1).unwrap();
            assert_eq!(node.attribute(("urn:vendor", "name")), Some("Decoy"));
            assert_eq!(node.attribute(("urn:vendor", "state")), Some("veryHidden"));
            assert_eq!(node.attribute(("urn:vendor", "id")), Some(ids[1]));
        }
    }

    #[test]
    fn workbook_relationship_attributes_are_qualified_at_their_owner() {
        use crate::package_rels;
        let xml = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships" xmlns:v="urn:vendor">
          <Relationship v:Id="idB" Id="idA" v:Type="other" Type="urn:office/worksheet"
             v:Target="worksheets/b.xml" Target="worksheets/a.xml" v:TargetMode="External"/>
          <Relationship Id="idB" Type="urn:office/worksheet" Target="worksheets/b.xml" v:Target="worksheets/a.xml"/>
        </Relationships>"#;
        let actual = package_rels::list(xml);
        assert_eq!(actual.len(), 2);
        assert_eq!(actual[0].id, "idA");
        assert!(actual[0].is("worksheet"));
        assert_eq!(actual[0].part(package_rels::WORKBOOK).as_deref(), Some("xl/worksheets/a.xml"));
        assert_eq!(actual[1].part(package_rels::WORKBOOK).as_deref(), Some("xl/worksheets/b.xml"));
        let wb = format!(r#"<workbook xmlns:r="{}"><sheets><sheet name="North" r:id="idA"/><sheet name="South" r:id="idB"/></sheets></workbook>"#, crate::xml_scope::OFFICE_RELS);
        let targets = crate::patch::sheet_targets_xml(Some(&wb), Some(xml));
        assert_eq!(targets["North"], "xl/worksheets/a.xml");
        assert_eq!(targets["South"], "xl/worksheets/b.xml");
    }

    #[test]
    fn sheet_ids_follow_parent_rebindings_and_verify_before_replacement() {
        use crate::{fixups, xlsx, xml_scope};
        const BOOK: &str = "xl/workbook.xml";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shadow.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(41.0), formula: None });
        xlsx::save_atomic(&path, &seed).unwrap();
        let read = || String::from_utf8(fixups::read_part_file(&path, BOOK).unwrap()).unwrap();
        let book = read();
        let doc = roxmltree::Document::parse(&book).unwrap();
        let parent = xml_scope::sheet_list(&doc).unwrap();
        let sheet = xml_scope::sheet_nodes(parent).next().unwrap();
        let first_id = xml_scope::sheet_rid(sheet).unwrap();
        let name = sheet.attribute("name").unwrap();
        let shadow = format!(concat!(
            "<workbook xmlns='http://schemas.openxmlformats.org/spreadsheetml/2006/main' xmlns:r='{0}'>",
            "<sheets xmlns:r='urn:other' xmlns:q='{0}'>",
            "<sheet name='{1}' sheetId='1' q:id='{2}'/><!-- marker -->",
            "</sheets></workbook>"
        ), xml_scope::OFFICE_RELS, name, first_id);
        crate::patch::append_entry(&path, BOOK, shadow.as_bytes()).unwrap();
        let mut loaded = xlsx::load(&path).unwrap();
        let mut second = Sheet::new("Added");
        second.set(0, 0, Cell { value: Value::Number(73.0), formula: None });
        loaded.sheets.push(second);
        xlsx::save_atomic(&path, &loaded).unwrap();
        let saved = read();
        assert!(saved.contains("<!-- marker -->"));
        assert!(saved.contains("q:id=\"rIdNativeSheet"), "{saved}");
        let mut again = xlsx::load(&path).unwrap();
        assert_eq!(again.sheets[0].value(0, 0), Value::Number(41.0));
        assert_eq!(again.sheets[1].value(0, 0), Value::Number(73.0));
        again.sheets.swap(0, 1);
        xlsx::save_atomic(&path, &again).unwrap();
        let final_book = xlsx::load(&path).unwrap();
        assert_eq!(final_book.sheets[0].value(0, 0), Value::Number(73.0));
        assert_eq!(final_book.sheets[1].value(0, 0), Value::Number(41.0));
        let corrupt = read().replace("q:id=\"rIdNativeSheet", "r:id=\"rIdNativeSheet");
        assert!(corrupt.contains("r:id=\"rIdNativeSheet"));
        crate::patch::append_entry(&path, BOOK, corrupt.as_bytes()).unwrap();
        assert!(xlsx::verify_saved_package(&path).is_err());
    }

    #[test]
    fn manifest_edits_ignore_nested_and_foreign_lookalikes() {
        use crate::{fixups, package_rels as rels};
        let shadow = "<v:Relationship Id='rId7' Type='r/calcChain' Target='other.xml'/>";
        let nested = "<r:Relationships><r:Relationship Id='rId7' Type='r/calcChain' Target='nested.xml'/></r:Relationships>";
        let old = "<r:Relationship Id='chain' Type='r/calcChain' Target='chain.xml'></r:Relationship>";
        let xml = format!("<r:Relationships xmlns:r='{}' xmlns:v='urn:other'>{shadow}{nested}{old}</r:Relationships>", rels::NS);
        let (stripped, removed, changed) = strip_calc_chain_rels(xml.as_bytes()).unwrap();
        assert!(changed);
        assert_eq!(removed, HashSet::from(["xl/chain.xml".to_owned()]));
        let clean = String::from_utf8(stripped).unwrap();
        assert_eq!(clean, xml.replace(old, ""));
        let new = rels::Rel::office("rId7", "worksheet", "worksheets/new.xml");
        let after = rels::append(&clean, std::slice::from_ref(&new)).unwrap();
        assert!(after.contains(nested) && after.contains(shadow));
        assert_eq!(rels::parse(&after).unwrap(), vec![new]);
        assert!(rels::append("<Relationships xmlns='urn:other'/>", &[]).is_err());
        let mixed = after.replace("</r:Relationships>", concat!(
            "<Relationship Id='rId7' Target='wrong.xml'/>",
            "<Relationship Id='old' Target='worksheets/native-sheet-old.xml'/></r:Relationships>"
        ));
        let links = rels::list(&mixed);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].target, "worksheets/new.xml");
        assert_eq!(links[1].target, "worksheets/native-sheet-old.xml");
        assert_eq!(rels::parse(&mixed).unwrap().len(), 1);
        let another = rels::Rel::office("fresh", "worksheet", "worksheets/next.xml");
        let extended = rels::append(&mixed, &[another]).unwrap();
        assert_eq!(rels::list(&extended).len(), 3);
        assert_eq!(rels::remove(&extended, |r| r.id == "fresh").unwrap().unwrap(), mixed);
        assert!(rels::append(&mixed, &[rels::Rel::office("old", "worksheet", "reused.xml")]).is_err());

        let foreign = "<v:Override PartName='/xl/chain.xml'/>";
        let nested = "<c:Types><c:Override PartName='/xl/chain.xml'/></c:Types>";
        let old = "<a:Override PartName='/xl/chain.xml'></a:Override>";
        let xml = format!("<c:Types xmlns:c='{0}' xmlns:a='{0}' xmlns:v='urn:other'>{foreign}{nested}{old}</c:Types>",
            fixups::TYPES_NS);
        let (clean, changed) = strip_calc_chain_overrides(xml.as_bytes(), &removed).unwrap();
        assert!(changed);
        let clean = String::from_utf8(clean).unwrap();
        assert_eq!(clean, xml.replace(old, ""));
        let add = [("xl/new.xml", "worksheet")];
        let after = fixups::append_content_types(&clean, None, add).unwrap().unwrap();
        assert!(after.contains(nested) && after.contains(foreign));
        assert_eq!(after.matches("<c:Override PartName=\"/xl/new.xml\"").count(), 1);
        assert!(fixups::append_content_types(&after, None, add).unwrap().is_none());
        assert!(fixups::append_content_types(&after, None, [("xl/new.xml", "conflict")]).is_err());
        let empty = format!("<c:Types xmlns:c='{}' />", fixups::TYPES_NS);
        let expanded = fixups::append_content_types(&empty, None, add).unwrap().unwrap();
        let parsed = roxmltree::Document::parse(&expanded).unwrap();
        assert!(parsed.root_element().children().any(|n| n.has_tag_name((fixups::TYPES_NS, "Override"))));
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
