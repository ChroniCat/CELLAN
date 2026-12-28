//! Patch ordinary cell edits against the exact worksheet captured during load
//! or save. Unsupported cell representations use the full serializer.
use crate::model::{Cell, CellRef, Sheet, Value, Workbook};
use crate::store::{CellStyles, Store};
use crate::style::StyleTable;
#[path = "xlsx_font_delta.rs"]
mod font_delta;
#[path = "xlsx_stream_delta.rs"]
pub(super) mod stream;
use anyhow::{Context, Result};
use quick_xml::{
    Reader,
    events::{BytesStart, Event},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{BufWriter, Read, Seek, Write},
    path::Path,
    sync::Arc,
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

#[derive(Clone, Debug)]
pub(crate) struct SourceCells {
    pub(crate) layout: crate::patch::layout_xml::Baseline,
    pub(super) store: Arc<Store>,
    signature: (u32, u64),
    strings: Option<(u32, u64)>,
    style_part: Option<(u32, u64)>,
    style_map: Option<Arc<StyleMap>>,
    notes: Option<NoteSource>,
    pub(super) styles: CellStyles,
    pub(super) row_styles: crate::model::AxisStyles,
    pub(super) col_styles: crate::model::AxisStyles,
    pub(super) rich: crate::model::CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>,
    pub(crate) rich_vm: crate::model::CellMetadata<CellRef, u32>,
    pub(super) arrays: Arc<Vec<(CellRef, Rect)>>,
    pub(super) spill_shapes: crate::model::CellMetadata<CellRef, (u32, u32)>,
    pub(super) spilled: crate::model::CellSet<CellRef>,
    clean_shell: Option<Arc<str>>,
    sst_arcs: Option<Arc<[Arc<str>]>>,
    non_canonical_xfs: Option<Arc<CellStyles>>,
    sheet_name: String,
    manual_hidden_rows: crate::layout::HiddenIndices,
    filter_hidden_rows: crate::layout::HiddenIndices,
    has_filter: bool,
}

type Rect = (u32, u32, u32, u32);
#[cfg(test)]
pub(super) use stream::sst;

#[cfg(test)]
pub(super) fn split_grid(
    input: impl std::io::Read,
    part: &str,
    shell: &mut dyn Write,
    grid: Option<&mut dyn Write>,
) -> Result<(bool, Option<String>)> {
    let mut result = None;
    stream::xml_input(input, part, |xml| {
        result = Some(stream::split_grid(xml, shell, grid)?);
        Ok(true)
    })?;
    result.context("无法读取工作表数据")
}

#[derive(Default)]
struct StyleChanges {
    updates: HashMap<CellRef, Option<u16>>,
    rows: BTreeMap<u32, Option<u16>>,
    cols: BTreeMap<u32, Option<u16>>,
    derived_axis: bool,
    dynamic_index: Option<u32>,
    dynamic: HashMap<CellRef, (Option<Rect>, Option<Rect>)>,
    // A derived XF belongs to a specific pre-edit raw XF. Confirm that
    // original on the worksheet too, including model-default/ambiguous cells.
    sources: HashMap<CellRef, u16>,
    formula_names: crate::FormulaNames,
}

impl StyleChanges {
    fn matches(&self, key: CellRef, style: Option<u32>) -> bool {
        self.sources.get(&key).is_none_or(|&s| u32::from(s) == style.unwrap_or(0))
    }
}

#[derive(Clone, Debug)]
pub(super) struct StyleMap {
    // Only a unique original cellXf can be reused: distinct raw XFs may
    // collapse to one modeled style (e.g. unmodeled alignment properties).
    xfs: HashMap<u16, Option<u16>>,
    // Canonical (first/default) raw XF per modeled style ID, matching `SourceCells::non_canonical_xfs`.
    canonical_xfs: HashMap<u16, u16>,
    derived_from: HashMap<u16, Option<u16>>,
    // umya may materialize a default font/alignment. These XF numbers are
    // candidates only for editing the existing cell, never for assigning a
    // style elsewhere. The worksheet must still prove its original s attribute.
    origin_only: HashMap<u16, Option<u16>>,
    original: StyleTable,
}

impl StyleMap {
    pub(super) fn new(ids: &HashMap<u16, u16>, styles: &StyleTable) -> Arc<Self> {
        let mut canonical_xfs = HashMap::new();
        for (&xf, &id) in ids {
            canonical_xfs
                .entry(id)
                .and_modify(|cur: &mut u16| {
                    if xf < *cur {
                        *cur = xf;
                    }
                })
                .or_insert(xf);
        }
        Self::with_canonical(ids, canonical_xfs, styles)
    }

    pub(super) fn with_canonical(
        ids: &HashMap<u16, u16>,
        canonical_xfs: HashMap<u16, u16>,
        styles: &StyleTable,
    ) -> Arc<Self> {
        let mut xfs = HashMap::new();
        for (&xf, &id) in ids {
            xfs.entry(id)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(xf));
        }
        Arc::new(Self {
            xfs,
            canonical_xfs,
            derived_from: HashMap::new(),
            origin_only: HashMap::new(),
            original: styles.clone(),
        })
    }

    pub(super) fn has_only_direct_map(&self) -> bool {
        self.derived_from.is_empty() && self.origin_only.is_empty()
    }

    pub(super) fn is_derived(&self, id: u16) -> bool {
        self.derived_from.contains_key(&id)
    }

    pub(super) fn origin_only_conflicts_with(&self, id: u16) -> bool {
        match self.origin_only.get(&id) {
            None => false,
            Some(opt) => self.xfs.get(&id).copied().flatten() != *opt || opt.is_none(),
        }
    }

    pub(super) fn all_old_unchanged(&self, current: &StyleTable) -> bool {
        self.original.unchanged_prefix_len(current) >= self.original.len()
    }

    pub(super) fn with_appended_xfs(
        &self,
        appended: &HashMap<u16, u16>,
        current: &StyleTable,
    ) -> Option<Arc<Self>> {
        if !self.all_old_unchanged(current) {
            return None;
        }
        let mut xfs = self.xfs.clone();
        let mut canonical_xfs = self.canonical_xfs.clone();
        for (&id, &xf) in appended {
            xfs.entry(id)
                .and_modify(|entry| {
                    if *entry != Some(xf) {
                        *entry = None;
                    }
                })
                .or_insert(Some(xf));
            canonical_xfs
                .entry(id)
                .and_modify(|cur| {
                    if xf < *cur {
                        *cur = xf;
                    }
                })
                .or_insert(xf);
        }
        Some(Arc::new(Self {
            xfs,
            canonical_xfs,
            derived_from: self.derived_from.clone(),
            origin_only: self.origin_only.clone(),
            original: current.clone(),
        }))
    }

    pub(super) fn canonical_xf(&self, id: u16, current: &StyleTable) -> Option<u16> {
        self.unchanged(id, current)
            .then(|| self.canonical_xfs.get(&id).copied())
            .flatten()
    }

    pub(super) fn has_ambiguous_entries(&self) -> bool {
        !self.has_only_direct_map()
            || self.xfs.get(&0) != Some(&Some(0))
            || self.xfs.values().any(|v| v.is_none())
    }

    pub(super) fn recovered(
        ids: &HashMap<u16, u16>,
        defaults: HashMap<u16, Option<u16>>,
        styles: &StyleTable,
    ) -> Arc<Self> {
        let mut map = Self::new(ids, styles);
        Arc::make_mut(&mut map).origin_only = defaults;
        map
    }

    fn editing_origin(&self, id: u16, styles: &StyleTable) -> Option<u16> {
        if self.xfs.contains_key(&id) {
            return self.xf(id, styles);
        }
        self.unchanged(id, styles)
            .then(|| self.origin_only.get(&id).copied().flatten())
            .flatten()
    }

    #[inline]
    fn unchanged(&self, id: u16, current: &StyleTable) -> bool {
        let idx = usize::from(id);
        let old = &self.original;
        if idx < old.unchanged_prefix_len(current) {
            return true;
        }
        self.unchanged_slow(id, current)
    }

    fn unchanged_slow(&self, id: u16, current: &StyleTable) -> bool {
        let old = &self.original;
        usize::from(id) < current.len()
            && usize::from(id) < old.len()
            && old.get(id) == current.get(id)
            && old.theme_of(id) == current.theme_of(id)
            && old.pattern_of(id) == current.pattern_of(id)
            && old.diag_of(id) == current.diag_of(id)
            && old.quote_of(id) == current.quote_of(id)
    }

    fn xf(&self, id: u16, current: &StyleTable) -> Option<u16> {
        self.unchanged(id, current).then(|| self.xfs.get(&id).copied().flatten()).flatten()
    }
}

pub(super) struct SavedStyles {
    signature: Signature,
    map: Arc<StyleMap>,
}

impl SavedStyles {
    pub(super) fn from_direct(
        signature: Signature,
        ids: &HashMap<u16, u16>,
        styles: &StyleTable,
    ) -> Self {
        Self {
            signature,
            map: StyleMap::new(ids, styles),
        }
    }

    pub(super) fn from_map(signature: Signature, map: Arc<StyleMap>) -> Self {
        Self { signature, map }
    }

    pub(super) fn attach_if_compatible(&self, source: &mut SourceCells, cell_xfs_preserved: bool) {
        if source.style_part == Some(self.signature) || cell_xfs_preserved {
            source.set_style_map(self.map.clone());
        }
    }
}

fn signature<R: std::io::Read + std::io::Seek>(
    zip: &mut ZipArchive<R>,
    part: &str,
) -> Option<(u32, u64)> {
    let entry = zip.by_index_raw(zip.index_for_name(part)?).ok()?;
    Some((entry.crc32(), entry.size()))
}

type Signature = (u32, u64);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NoteTarget {
    id: String,
    kind: String,
    path: String,
}

#[derive(Clone, Debug)]
struct NoteSource {
    rels: Option<Signature>,
    targets: Arc<Vec<NoteTarget>>,
    parts: Vec<(String, Signature)>,
}

impl NoteSource {
    fn matches_legacy_notes<R: std::io::Read + std::io::Seek>(
        &self,
        zip: &mut ZipArchive<R>,
        sheet: &Sheet,
    ) -> bool {
        let mut comments = self.targets.iter().filter(|t| t.kind != "vmlDrawing");
        let Some(target) = comments.next() else {
            return sheet.notes.is_empty();
        };
        if target.kind != "comments" || comments.next().is_some() {
            return false;
        }
        super::read_zip_text(zip, &target.path).is_ok_and(|xml| {
            let disk = crate::notes::parse_comments(&xml);
            disk.len() == sheet.notes.len()
                && disk
                    .iter()
                    .all(|n| sheet.notes.get(&CellRef::new(n.r, n.c)) == Some(n))
        })
    }

    fn capture<R: std::io::Read + std::io::Seek>(
        zip: &mut ZipArchive<R>,
        part: &str,
        prior: Option<&Self>,
    ) -> Result<Self> {
        let relname = crate::package_rels::part_for(part);
        let rels = signature(zip, &relname);
        // A save receipt normally only needs central-directory lookups. An
        // actual relationship change is the only reason to parse the XML again.
        let targets = if let Some(old) = prior.filter(|n| n.rels == rels) {
            old.targets.clone()
        } else if rels.is_some() {
            let xml = super::read_zip_text(zip, &relname)?;
            let doc = roxmltree::Document::parse(&xml)?;
            let root = doc.root_element();
            anyhow::ensure!(
                root.tag_name().name() == "Relationships",
                "工作表批注关系无效"
            );
            let mut links = Vec::new();
            for rel in root
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
            {
                let kind = rel
                    .attribute("Type")
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("");
                if !matches!(kind, "comments" | "threadedComment" | "vmlDrawing")
                    || rel
                        .attribute("TargetMode")
                        .is_some_and(|m| m.eq_ignore_ascii_case("External"))
                {
                    continue;
                }
                let raw = rel.attribute("Target").context("批注关系缺少目标")?;
                let path = if raw.starts_with("xl/") {
                    raw.to_string()
                } else {
                    crate::fixups::resolve_target(&relname, raw)
                };
                links.push(NoteTarget {
                    id: rel.attribute("Id").context("批注关系缺少标识")?.into(),
                    kind: kind.into(),
                    path,
                });
            }
            links.sort();
            Arc::new(links)
        } else {
            Arc::new(Vec::new())
        };
        let mut paths: BTreeSet<String> = targets.iter().map(|t| t.path.clone()).collect();
        if targets.iter().any(|t| t.kind == "threadedComment") {
            // This is also how notes::load_notes identifies the author tables.
            paths.extend(
                zip.file_names()
                    .flatten()
                    .filter(|p| p.starts_with("xl/persons/") && p.ends_with(".xml"))
                    .map(|n| n.into_owned()),
            );
        }
        let mut parts = Vec::with_capacity(paths.len());
        for path in paths {
            let stamp =
                signature(zip, &path).with_context(|| format!("批注关联部件不存在：{path}"))?;
            parts.push((path, stamp));
        }
        Ok(Self {
            rels,
            targets,
            parts,
        })
    }
}

fn note_edits_with_source(wb: &Workbook) -> impl Iterator<Item = (&Sheet, &str, &SourceCells)> {
    wb.sheets
        .iter()
        .filter(|s| s.notes_dirty && !wb.load_incomplete)
        .filter_map(|s| Some((s, s.source_part.as_deref()?, s.source_cells.as_ref()?)))
}

fn check_note_sources<R: Read + Seek>(zip: &mut ZipArchive<R>, wb: &Workbook) -> Result<()> {
    for (sheet, part, source) in note_edits_with_source(wb) {
        let prior = source.notes.as_ref().with_context(|| {
            format!(
                "未能核实工作表「{}」的原始批注部件，请重新打开工作簿",
                sheet.name
            )
        })?;
        let current = NoteSource::capture(zip, part, Some(prior))?;
        anyhow::ensure!(
            zip.index_for_name(part).is_some()
                && prior.parts == current.parts
                && prior.targets == current.targets,
            "工作表「{}」或其批注已被其他程序修改，原文件未被覆盖，请重新打开工作簿",
            sheet.name
        );
    }
    Ok(())
}

pub(super) fn verify_note_sources(path: &Path, wb: &Workbook) -> Result<()> {
    if note_edits_with_source(wb).next().is_none() {
        return Ok(());
    }
    let mut zip = ZipArchive::new(File::open(path).context("无法读取批注基准，原文件未被覆盖")?)?;
    check_note_sources(&mut zip, wb)
}

impl SourceCells {
    pub(super) fn same_cell(&self, sheet: &Sheet, key: CellRef) -> bool {
        self.store.get_view(key.row, key.col)
            .zip(sheet.get_view(key.row, key.col))
            .is_some_and(|(old, new)| old.same_cell(&new))
    }

    pub(super) fn reusable_grid(
        &self,
        zip: &mut ZipArchive<File>,
        part: &str,
        sheet: &Sheet,
    ) -> bool {
        self.styles == sheet.styles
            && self.rich == sheet.rich
            && self.rich_vm == sheet.rich_vm
            && self.arrays.as_ref() == &sheet.arrays
            && self.spill_shapes == sheet.saved_spill_shapes()
            && self.spilled == sheet.spilled
            && super::fresh::orphan_spills(sheet).is_empty()
            && signature(zip, part) == Some(self.signature)
            && signature(zip, "xl/styles.xml") == self.style_part
            && signature(zip, "xl/sharedStrings.xml") == self.strings
    }

    /// Stage supported value and formula-cache edits before umya handles comments
    /// or drawings. The private file is discarded immediately after splitting it.
    pub(super) fn stage_grid_edits(
        &self,
        zip: &mut ZipArchive<File>,
        part: &str,
        sheet: &Sheet,
        styles: &StyleTable,
        temp_dir: &Path,
    ) -> Result<Option<tempfile::NamedTempFile>> {
        let Some(changes) = coordinates(sheet, self, styles, None, |_, _, _| None) else {
            return Ok(None);
        };
        if changes.formula_changed {
            return Ok(None);
        }
        let mut staged = tempfile::NamedTempFile::new_in(temp_dir)?;
        let mut writer = BufWriter::new(staged.as_file_mut());
        let ok = stream_supported(stream::xml_input(zip.by_name(part)?, part, |input| {
            stream::worksheet(input, &mut writer, sheet, &self.store, changes, &mut false)
        }))?;
        writer.flush()?;
        drop(writer);
        Ok(ok.then_some(staged))
    }

    fn original_xf(&self, sheet: &Sheet, key: CellRef, styles: &StyleTable) -> Option<(u16, u16)> {
        let base_sid = self.styles.get(&key).copied();
        if let Some(nc) = self.non_canonical_xfs.as_deref()
            && let Some(&raw_xf) = nc.get(&key)
        {
            let id = base_sid.unwrap_or(0);
            if self.style_map.as_ref()?.unchanged(id, styles) {
                return Some((id, raw_xf));
            }
        }
        match base_sid {
            Some(id) => {
                let map = self.style_map.as_ref()?;
                let origin = map.editing_origin(id, styles).or_else(|| {
                    self.non_canonical_xfs
                        .is_some()
                        .then(|| map.canonical_xf(id, styles))
                        .flatten()
                })?;
                Some((id, origin))
            }
            None if !sheet.row_styles.contains_key(&key.row) && !sheet.col_styles.contains_key(&key.col) => {
                Some((0, 0))
            }
            None => None,
        }
    }

    pub(super) fn has_style_map(&self) -> bool { self.style_map.is_some() }

    pub(super) fn set_style_map(&mut self, styles: Arc<StyleMap>) {
        self.style_map = Some(styles);
    }

    pub(super) fn set_clean_fast_meta(
        &mut self,
        clean_shell: Option<Arc<str>>,
        sst_arcs: Option<Arc<[Arc<str>]>>,
        non_canonical_xfs: Option<Arc<CellStyles>>,
    ) {
        self.clean_shell = clean_shell;
        self.sst_arcs = sst_arcs;
        self.non_canonical_xfs = non_canonical_xfs;
    }

    pub(super) fn clean_shell(&self) -> Option<&str> {
        self.clean_shell.as_deref()
    }

    pub(super) fn non_canonical_xfs(&self) -> Option<&CellStyles> {
        self.non_canonical_xfs.as_deref()
    }

    pub(super) fn style_map_ref(&self) -> Option<&StyleMap> {
        self.style_map.as_deref()
    }

    pub(super) fn style_map_arc(&self) -> Option<Arc<StyleMap>> {
        self.style_map.clone()
    }

    pub(super) fn base_styles(&self) -> &CellStyles {
        &self.styles
    }

    pub(super) fn style_unchanged(&self, id: u16, current: &StyleTable) -> bool {
        self.style_map
            .as_ref()
            .is_none_or(|m| m.unchanged(id, current))
    }

    pub(super) fn existing_xf(&self, id: u16, current: &StyleTable) -> Option<u16> {
        let map = self.style_map.as_ref()?;
        if map.derived_from.contains_key(&id) {
            return None;
        }
        map.xf(id, current)
    }

    pub(super) fn trusted_signatures(
        &self,
    ) -> ((u32, u64), Option<(u32, u64)>, Option<(u32, u64)>) {
        (self.signature, self.strings, self.style_part)
    }

    pub(super) fn style_part_sig(&self) -> Option<(u32, u64)> {
        self.style_part
    }

    pub(super) fn manual_hidden_unchanged(&self, sheet: &Sheet) -> bool {
        self.sheet_name == sheet.name
            && self.manual_hidden_rows == sheet.hidden_rows_user
            && self.filter_hidden_rows == sheet.hidden_rows
            && self.has_filter == sheet.filter.is_some()
    }

    pub(super) fn capture<R: std::io::Read + std::io::Seek>(
        zip: &mut ZipArchive<R>,
        part: &str,
        sheet: &Sheet,
    ) -> Option<Self> {
        Self::capture_for_save(zip, part, sheet, false, None)
    }

    pub(super) fn capture_for_save<R: std::io::Read + std::io::Seek>(
        zip: &mut ZipArchive<R>,
        part: &str,
        sheet: &Sheet,
        cell_xfs_preserved: bool,
        updated_clean_shell: Option<&((u32, u64), Arc<str>)>,
    ) -> Option<Self> {
        let part_sig = signature(zip, part)?;
        let style_part = signature(zip, "xl/styles.xml");
        let prior = sheet.source_cells.as_ref();
        let style_map = prior
            .filter(|old| old.style_part == style_part || cell_xfs_preserved)
            .and_then(|old| old.style_map.clone());
        let store = prior
            .filter(|s| &s.store.version == sheet.cell_version())
            .map(|s| s.store.clone())
            .unwrap_or_else(|| Arc::new(sheet.cells().clone()));
        let notes = NoteSource::capture(zip, part, prior.and_then(|s| s.notes.as_ref()))
            .ok()
            .filter(|next| {
                // An unrelated save may have copied another editor's notes verbatim.
                // Only adopt the new note baseline if it still describes our model.
                sheet.notes_dirty
                    || prior.is_none_or(|s| {
                        s.notes.as_ref().is_some_and(|old| {
                            (old.parts == next.parts && old.targets == next.targets)
                                || next.matches_legacy_notes(zip, sheet)
                        })
                    })
            });
        let strings = signature(zip, "xl/sharedStrings.xml");
        let shell_meta_dirty = sheet.layout_dirty
            || sheet.freeze_dirty
            || sheet.filter_dirty
            || sheet.page_dirty
            || sheet.merges_dirty
            || sheet.col_styles_dirty
            || sheet.cf_dirty
            || sheet.dv_dirty
            || sheet.charts_dirty
            || !sheet.deleted_charts.is_empty()
            || sheet.tables_dirty
            || sheet.protect_dirty
            || sheet.protected_ranges_dirty
            || sheet.view_dirty
            || sheet.tab_color_dirty
            || sheet.outline_pr_dirty
            || sheet.scenarios_dirty
            || sheet.ignored_errors_dirty
            || sheet.sparklines_dirty
            || sheet.textboxes_dirty
            || sheet.foreign_anchors_dirty
            || sheet.pictures_dirty
            || sheet.hyperlinks_dirty
            || sheet.notes_dirty
            || sheet.threads_dirty;
        let keep_shell = prior.and_then(|old| {
            let existing = old.clean_shell.as_ref()?;
            if old.signature == part_sig || !shell_meta_dirty {
                Some(Arc::clone(existing))
            } else if let Some((shell_sig, shell)) = updated_clean_shell
                && *shell_sig == part_sig
                && sheet.source_part.as_deref() == Some(part)
                && !sheet.source_needs_dom_repair
            {
                Some(Arc::clone(shell))
            } else if sheet.source_part.as_deref() == Some(part) && !sheet.source_needs_dom_repair {
                extract_clean_shell_from_zip(zip, part)
            } else {
                None
            }
        });
        let keep_sst_arcs = prior
            .filter(|old| old.strings == strings)
            .and_then(|old| old.sst_arcs.clone());
        let keep_non_canonical_xfs = prior
            .filter(|old| {
                old.style_part == style_part
                    && !sheet.styles_dirty
                    && sheet.style_edits.is_empty()
                    && old.styles == sheet.styles
                    && old.row_styles == sheet.row_styles
                    && old.col_styles == sheet.col_styles
            })
            .and_then(|old| old.non_canonical_xfs.clone());
        Some(Self {
            layout: crate::patch::layout_xml::Baseline::capture(sheet),
            store,
            notes,
            signature: part_sig,
            strings,
            style_part,
            style_map,
            styles: sheet.styles.clone(),
            row_styles: sheet.row_styles.clone(),
            col_styles: sheet.col_styles.clone(),
            rich: sheet.rich.clone(),
            rich_vm: sheet.rich_vm.clone(),
            arrays: Arc::new(sheet.arrays.clone()),
            spill_shapes: sheet.saved_spill_shapes(),
            spilled: sheet.spilled.clone(),
            clean_shell: keep_shell,
            sst_arcs: keep_sst_arcs,
            non_canonical_xfs: keep_non_canonical_xfs,
            sheet_name: sheet.name.clone(),
            manual_hidden_rows: sheet.hidden_rows_user.clone(),
            filter_hidden_rows: sheet.hidden_rows.clone(),
            has_filter: sheet.filter.is_some(),
        })
    }

    pub(super) fn reconcile_non_canonical_xfs(
        &mut self,
        sheet: &Sheet,
        wb_styles: &StyleTable,
        used_delta: bool,
        cell_xfs_preserved: bool,
        style_xf_updates: Option<&HashMap<CellRef, Option<u16>>>,
        rebuilt_non_canonical_xfs: Option<&Arc<CellStyles>>,
    ) {
        if let Some(rebuilt) = rebuilt_non_canonical_xfs {
            self.non_canonical_xfs = Some(Arc::clone(rebuilt));
            return;
        }
        if self.non_canonical_xfs.is_some() {
            return;
        }
        let Some(old) = sheet.source_cells.as_ref() else {
            return;
        };
        let Some(old_ncx) = old.non_canonical_xfs.as_ref() else {
            return;
        };
        let same_style_part = old.style_part == self.style_part;
        let old_map_ok = old
            .style_map
            .as_ref()
            .is_some_and(|m| m.original.unchanged_prefix_len(wb_styles) >= m.original.len());
        let untouched_styles = !sheet.styles_dirty
            && sheet.style_edits.is_empty()
            && old.styles == sheet.styles
            && old.row_styles == sheet.row_styles
            && old.col_styles == sheet.col_styles;
        let prune_cleared = |base_ncx: &Arc<CellStyles>| -> Arc<CellStyles> {
            if base_ncx.is_empty() || sheet.cleared.is_empty() {
                return Arc::clone(base_ncx);
            }
            if !sheet.cleared.rects().is_empty() || base_ncx.len() < sheet.cleared.len() {
                if sheet.is_empty()
                    && sheet.styles.is_empty()
                    && sheet.cleared.rects().iter().any(|&(r1, c1, r2, c2)| {
                        r1 == 0
                            && c1 == 0
                            && r2 >= crate::sync::MAX_ROWS - 1
                            && c2 >= crate::sync::MAX_COLS - 1
                    })
                {
                    return Arc::new(CellStyles::default());
                }
                let mut to_remove: Vec<crate::model::CellRef> = Vec::new();
                for (key, _) in base_ncx.iter() {
                    if sheet.cleared.contains(&key)
                        && !sheet.contains(key.row, key.col)
                        && sheet.explicit_style_of(key.row, key.col).is_none()
                    {
                        to_remove.push(key);
                    }
                }
                if to_remove.is_empty() {
                    return Arc::clone(base_ncx);
                }
                let mut cloned = (**base_ncx).clone();
                for key in to_remove {
                    cloned.remove(&key);
                }
                return Arc::new(cloned);
            }
            let mut next_ncx: Option<CellStyles> = None;
            for key in sheet.cleared.iter() {
                if !sheet.contains(key.row, key.col)
                    && sheet.explicit_style_of(key.row, key.col).is_none()
                    && base_ncx.get(&key).is_some()
                {
                    next_ncx
                        .get_or_insert_with(|| (**base_ncx).clone())
                        .remove(&key);
                }
            }
            match next_ncx {
                Some(ncx) => Arc::new(ncx),
                None => Arc::clone(base_ncx),
            }
        };
        if untouched_styles && (same_style_part || (cell_xfs_preserved && old_map_ok)) {
            self.non_canonical_xfs = Some(prune_cleared(old_ncx));
            return;
        }
        if used_delta
            && cell_xfs_preserved
            && (same_style_part || old_map_ok)
            && (sheet.styles_dirty || !sheet.style_edits.is_empty() || old.styles == sheet.styles)
            && !sheet.row_styles_dirty
            && !sheet.col_styles_dirty
            && old.row_styles == sheet.row_styles
            && old.col_styles == sheet.col_styles
            && let Some(new_map) = self.style_map.as_ref()
        {
            let Some(updates) = style_xf_updates else {
                if old.styles == sheet.styles {
                    self.non_canonical_xfs = Some(prune_cleared(old_ncx));
                }
                return;
            };
            let mut next_ncx = (**old_ncx).clone();
            for (&key, &xf_opt) in updates {
                match sheet.explicit_style_of(key.row, key.col) {
                    Some(new_sid) => {
                        let written_xf = xf_opt.unwrap_or(0);
                        let canon = new_map
                            .canonical_xf(new_sid, wb_styles)
                            .or((new_sid == 0).then_some(0));
                        if canon == Some(written_xf) {
                            next_ncx.remove(&key);
                        } else {
                            next_ncx.insert(key, written_xf);
                        }
                    }
                    None => {
                        // Cells without an explicit cell style inherit their row/col axis
                        // style (if any) or implicit XF 0. Never store an inherited axis XF
                        // or cleared cell in `non_canonical_xfs`, because `original_xf`
                        // pairs `non_canonical_xfs` entries with `base_sid.unwrap_or(0)`.
                        next_ncx.remove(&key);
                    }
                }
            }
            if !next_ncx.is_empty() && !sheet.cleared.is_empty() {
                if !sheet.cleared.rects().is_empty() || next_ncx.len() < sheet.cleared.len() {
                    if sheet.is_empty()
                        && sheet.styles.is_empty()
                        && sheet.cleared.rects().iter().any(|&(r1, c1, r2, c2)| {
                            r1 == 0
                                && c1 == 0
                                && r2 >= crate::sync::MAX_ROWS - 1
                                && c2 >= crate::sync::MAX_COLS - 1
                        })
                    {
                        next_ncx = CellStyles::default();
                    } else {
                        let to_remove: Vec<crate::model::CellRef> = next_ncx
                            .iter()
                            .map(|(key, _)| key)
                            .filter(|key| {
                                sheet.cleared.contains(key)
                                    && !sheet.contains(key.row, key.col)
                                    && sheet.explicit_style_of(key.row, key.col).is_none()
                            })
                            .collect();
                        for key in to_remove {
                            next_ncx.remove(&key);
                        }
                    }
                } else {
                    for key in sheet.cleared.iter() {
                        if !sheet.contains(key.row, key.col)
                            && sheet.explicit_style_of(key.row, key.col).is_none()
                        {
                            next_ncx.remove(&key);
                        }
                    }
                }
            }
            self.non_canonical_xfs = Some(Arc::new(next_ncx));
        }
    }
}

fn trim_xml_ws(bytes: &[u8]) -> &[u8] {
    let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    let start = bytes.iter().position(|&b| !is_ws(b)).unwrap_or(bytes.len());
    let end = bytes[start..]
        .iter()
        .rposition(|&b| !is_ws(b))
        .map_or(start, |i| start + i + 1);
    &bytes[start..end]
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut pos = 0usize;
    let limit = haystack.len() - needle.len();
    while pos <= limit {
        let rel = super::sheets::stream::simd_memchr(first, &haystack[pos..=limit])?;
        let idx = pos + rel;
        if &haystack[idx..idx + needle.len()] == needle {
            return Some(idx);
        }
        pos = idx + 1;
    }
    None
}

/// Stream a saved worksheet ZIP entry to capture its updated `<worksheet>` shell
/// (header + `<sheetData/>` + footer) without allocating `<sheetData>` rows in memory.
fn extract_clean_shell_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut ZipArchive<R>,
    part: &str,
) -> Option<Arc<str>> {
    const MAX_SHELL_BYTES: usize = 4 * 1024 * 1024;
    let mut entry = zip.by_name(part).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut header: Vec<u8> = Vec::with_capacity(4096);
    let mut footer: Vec<u8> = Vec::with_capacity(4096);
    let mut tail: Vec<u8> = Vec::new();
    let mut prefix: Option<String> = None;
    let mut open_tag: Vec<u8> = Vec::new();
    let mut close_tag: Vec<u8> = Vec::new();
    let mut empty_tag: String = String::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Header,
        SkipSheetData,
        Footer,
    }
    let mut phase = Phase::Header;

    let scan_skip = |chunk: &[u8],
                     close_tag: &[u8],
                     tail: &mut Vec<u8>,
                     footer: &mut Vec<u8>,
                     header_len: usize|
     -> Option<bool> {
        let overlap_len = close_tag.len().saturating_sub(1);
        if !tail.is_empty() {
            let tail_len = tail.len();
            let take = chunk.len().min(overlap_len);
            tail.extend_from_slice(&chunk[..take]);
            if let Some(pos) = find_subslice(tail, close_tag) {
                let close_end = pos + close_tag.len();
                let chunk_after = close_end.saturating_sub(tail_len);
                let rem = &chunk[chunk_after..];
                if header_len + rem.len() > MAX_SHELL_BYTES {
                    return None;
                }
                footer.extend_from_slice(rem);
                tail.clear();
                return Some(true);
            }
        }
        if let Some(pos) = find_subslice(chunk, close_tag) {
            let rem = &chunk[pos + close_tag.len()..];
            if header_len + rem.len() > MAX_SHELL_BYTES {
                return None;
            }
            footer.extend_from_slice(rem);
            tail.clear();
            return Some(true);
        }
        if chunk.len() >= overlap_len {
            tail.clear();
            tail.extend_from_slice(&chunk[chunk.len() - overlap_len..]);
        } else if tail.is_empty() {
            tail.extend_from_slice(chunk);
        } else if tail.len() > overlap_len {
            let drop_n = tail.len() - overlap_len;
            tail.drain(..drop_n);
        }
        Some(false)
    };

    loop {
        let n = entry.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        match phase {
            Phase::Header => {
                if header.len() + chunk.len() > MAX_SHELL_BYTES {
                    return None;
                }
                header.extend_from_slice(chunk);
                if prefix.is_none() {
                    if header.len() >= 2 && super::sheets::utf16_encoding(&header).is_some() {
                        return None;
                    }
                    let probe = String::from_utf8_lossy(&header);
                    if let Some((_, p)) = extract_ws_prefix(&probe) {
                        open_tag = format!("<{p}sheetData").into_bytes();
                        close_tag = format!("</{p}sheetData>").into_bytes();
                        empty_tag = format!("<{p}sheetData/>");
                        prefix = Some(p);
                    }
                }
                if prefix.is_some() {
                    let mut search_from = 0usize;
                    while let Some(rel) = find_subslice(&header[search_from..], &open_tag) {
                        let pos = search_from + rel;
                        let after_start = pos + open_tag.len();
                        let Some(&next_b) = header.get(after_start) else {
                            break;
                        };
                        if !(matches!(next_b, b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')) {
                            search_from = pos + 1;
                            continue;
                        }
                        let Some(gt_rel) = super::sheets::stream::simd_memchr(
                            b'>',
                            &header[after_start..],
                        ) else {
                            break;
                        };
                        let attrs = trim_xml_ws(&header[after_start..after_start + gt_rel]);
                        let after_tag = after_start + gt_rel + 1;
                        if attrs == b"/" {
                            footer.extend_from_slice(&header[after_tag..]);
                            header.truncate(pos);
                            phase = Phase::Footer;
                        } else if attrs.is_empty() {
                            let rem = header[after_tag..].to_vec();
                            header.truncate(pos);
                            phase = Phase::SkipSheetData;
                            if !rem.is_empty()
                                && scan_skip(&rem, &close_tag, &mut tail, &mut footer, header.len())?
                            {
                                phase = Phase::Footer;
                            }
                        } else {
                            return None;
                        }
                        break;
                    }
                }
            }
            Phase::SkipSheetData => {
                if scan_skip(chunk, &close_tag, &mut tail, &mut footer, header.len())? {
                    phase = Phase::Footer;
                }
            }
            Phase::Footer => {
                if header.len() + footer.len() + chunk.len() > MAX_SHELL_BYTES {
                    return None;
                }
                footer.extend_from_slice(chunk);
            }
        }
    }

    if phase != Phase::Footer || empty_tag.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(header.len() + empty_tag.len() + footer.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(empty_tag.as_bytes());
    out.extend_from_slice(&footer);
    let shell = String::from_utf8(out).ok()?;
    extract_ws_prefix(&shell)?;
    shell.contains(&empty_tag).then(|| Arc::from(shell))
}

/// Extract `<worksheet>` shell (header + `<sheetData/>` + footer) directly from in-memory
/// worksheet bytes in O(header + footer) time without scanning `<sheetData>` rows.
pub(super) fn extract_clean_shell_from_bytes(bytes: &[u8]) -> Option<Arc<str>> {
    const MAX_SHELL_BYTES: usize = 4 * 1024 * 1024;
    if bytes.is_empty()
        || (bytes.len() >= 2 && super::sheets::utf16_encoding(bytes).is_some())
    {
        return None;
    }
    let probe_len = bytes.len().min(64 * 1024);
    let probe = std::str::from_utf8(&bytes[..probe_len])
        .ok()
        .or_else(|| {
            // Back off at most 3 bytes if `probe_len` split a UTF-8 codepoint.
            for k in 1..=3 {
                if probe_len > k
                    && let Ok(s) = std::str::from_utf8(&bytes[..probe_len - k])
                {
                    return Some(s);
                }
            }
            None
        })?;
    let (_, prefix) = extract_ws_prefix(probe)?;
    let open_tag = format!("<{prefix}sheetData");
    let close_tag = format!("</{prefix}sheetData>");
    let empty_tag = format!("<{prefix}sheetData/>");
    let head_limit = bytes.len().min(MAX_SHELL_BYTES);
    let head_slice = &bytes[..head_limit];
    let mut search = 0usize;
    let mut sd_pos = None;
    while let Some(rel) = find_subslice(&head_slice[search..], open_tag.as_bytes()) {
        let pos = search + rel;
        let after = pos + open_tag.len();
        if let Some(&b) = head_slice.get(after)
            && (b == b'>' || b == b'/' || b.is_ascii_whitespace())
        {
            sd_pos = Some(pos);
            break;
        }
        search = pos + 1;
    }
    let sd_pos = sd_pos?;
    let header = &bytes[..sd_pos];
    if find_subslice(header, b"<!--").is_some() || find_subslice(header, b"<![").is_some() {
        return None;
    }
    let gt_rel = super::sheets::stream::simd_memchr(b'>', &head_slice[sd_pos..])?;
    let gt = sd_pos + gt_rel;
    let footer = if gt > sd_pos && bytes[gt - 1] == b'/' {
        &bytes[gt + 1..]
    } else {
        let tail_start = bytes.len().saturating_sub(MAX_SHELL_BYTES).max(gt + 1);
        let tail_slice = &bytes[tail_start..];
        let close_bytes = close_tag.as_bytes();
        // Reverse scan for `</{prefix}sheetData>` inside the bounded tail.
        let mut last_rel = None;
        let mut pos = 0usize;
        while let Some(rel) = find_subslice(&tail_slice[pos..], close_bytes) {
            last_rel = Some(pos + rel);
            pos += rel + 1;
        }
        let close_abs = tail_start + last_rel?;
        &bytes[close_abs + close_bytes.len()..]
    };
    if header.len() + empty_tag.len() + footer.len() > MAX_SHELL_BYTES {
        return None;
    }
    if find_subslice(footer, b"<!--").is_some()
        || find_subslice(footer, b"<![").is_some()
        || find_subslice(footer, open_tag.as_bytes()).is_some()
    {
        return None;
    }
    let mut out = Vec::with_capacity(header.len() + empty_tag.len() + footer.len());
    out.extend_from_slice(header);
    out.extend_from_slice(empty_tag.as_bytes());
    out.extend_from_slice(footer);
    let shell = String::from_utf8(out).ok()?;
    extract_ws_prefix(&shell)?;
    shell.contains(&empty_tag).then(|| Arc::from(shell))
}

#[derive(Clone, Debug, Default)]
pub(super) struct DeltaSummary {
    pub patched: bool,
    pub handled_layout: bool,
    pub handled_freeze: bool,
    pub handled_filter: bool,
    pub handled_page: bool,
    pub handled_audit: bool,
    pub handled_workbook_calc_props: bool,
    pub handled_note_sheets: HashSet<u64>,
    pub handled_cf_sheets: HashSet<u64>,
    pub handled_dv_sheets: HashSet<u64>,
    pub trusted_parts: HashMap<String, (u32, u64)>,
    pub style_xf_updates: HashMap<u64, HashMap<CellRef, Option<u16>>>,
    pub updated_clean_shells: HashMap<u64, ((u32, u64), Arc<str>)>,
}

#[derive(Default)]
struct SharedFormulaState {
    promote_master: HashMap<CellRef, (u32, Rect)>,
    unshare: HashSet<CellRef>,
}

fn formula_range_rect(s: &str) -> Option<Rect> {
    let (a, b) = s.split_once(':').unwrap_or((s, s));
    let coord = |tok: &str| {
        let clean = if tok.contains('$') {
            std::borrow::Cow::Owned(tok.replace('$', ""))
        } else {
            std::borrow::Cow::Borrowed(tok)
        };
        crate::sparse::parse_ref(&clean)
            .filter(|&(r, c)| r < crate::sync::MAX_ROWS && c < crate::sync::MAX_COLS)
    };
    let (r1, c1) = coord(a)?;
    let (r2, c2) = coord(b)?;
    Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
}

struct Changes {
    keys: BTreeSet<CellRef>,
    bulk_dirty_count: usize,
    any_text_changed: bool,
    styles: StyleChanges,
    formula_changed: bool,
    layout: Option<crate::patch::layout_xml::Changes>,
    freeze_edit: bool,
    filter_xml: Option<String>,
    page_edit: bool,
    cf_xml: Option<String>,
    dv_xml: Option<String>,
}

impl Default for Changes {
    fn default() -> Self {
        Self {
            keys: BTreeSet::new(),
            bulk_dirty_count: 0,
            any_text_changed: false,
            styles: StyleChanges::default(),
            formula_changed: false,
            layout: None,
            freeze_edit: false,
            filter_xml: None,
            page_edit: false,
            cf_xml: None,
            dv_xml: None,
        }
    }
}

impl Changes {
    #[inline]
    fn dirty_count(&self) -> usize {
        self.bulk_dirty_count.max(self.keys.len())
    }

    fn ensure_keys_populated(
        &mut self,
        sheet: &Sheet,
        source: &SourceCells,
        styles: &StyleTable,
    ) {
        let base = &source.store;
        if self.bulk_dirty_count > 0 && self.keys.is_empty() {
            let mut raw = Vec::with_capacity(self.bulk_dirty_count);
            raw.extend(sheet.cells().changed_keys(base));
            raw.extend(
                base.changed_keys(sheet.cells())
                    .filter(|k| !sheet.contains(k.row, k.col)),
            );
            raw.sort_unstable();
            self.keys = raw.into_iter().collect();
            if !sheet.row_styles.is_empty() || !sheet.col_styles.is_empty() {
                for &key in &self.keys {
                    if !sheet.contains(key.row, key.col)
                        || sheet.explicit_style_of(key.row, key.col).is_some()
                    {
                        continue;
                    }
                    if let Some(&id) = sheet
                        .row_styles
                        .get(&key.row)
                        .or_else(|| sheet.col_styles.get(&key.col))
                        && let Some(xf) = source.existing_xf(id, styles)
                    {
                        self.styles.updates.insert(key, Some(xf));
                    }
                }
            }
        }
    }
}

fn rich_changed(sheet: &Sheet, key: CellRef) -> bool {
    let k = (key.row, key.col);
    sheet.rich_dirty && sheet.source_cells.as_ref().is_some_and(|s| s.rich.get(&k) != sheet.rich.get(&k))
}

/// Excel's fixed array definition and footprint stay in the source XML.
/// A value in a tail is replaceable only while the evaluator owns it. Typing
/// over the same address removes that ownership, even for an equal number.
fn cache_only_arrays(sheet: &Sheet, source: &SourceCells, keys: &BTreeSet<CellRef>, editable_dynamic: bool) -> bool {
    if sheet.arrays != *source.arrays { return false; }
    let shapes = sheet.saved_spill_shapes();
    if sheet.arrays.is_empty() && (editable_dynamic || (sheet.spilled.is_empty() && source.spilled.is_empty()
        && shapes.is_empty() && source.spill_shapes.is_empty())) { return true; }
    let mut restricted = BTreeSet::new();
    if !editable_dynamic {
        restricted.extend(sheet.spilled.symmetric_difference(&source.spilled).copied());
        restricted.extend(keys.iter().filter(|k| sheet.spilled.contains(k) || shapes.contains_key(k)).copied());
        for key in shapes.keys().chain(source.spill_shapes.keys()) {
            if shapes.get(key) != source.spill_shapes.get(key) { restricted.insert(*key); }
        }
    }
    for &(anchor,(top,left,bottom,right)) in &sheet.arrays {
        if top > bottom || left > right || bottom >= crate::sync::MAX_ROWS || right >= crate::sync::MAX_COLS || anchor != CellRef::new(top,left) { return false; }
        let rows = CellRef::new(top,0)..=CellRef::new(bottom,u32::MAX);
        let inside = |k: &&CellRef| (left..=right).contains(&k.col);
        let cache = |key: &CellRef| {
            let before_f = source.store.formula_of(key.row, key.col);
            let after_f = sheet.formula_of(key.row, key.col);
            if rich_changed(sheet,*key) { return false; }
            if *key == anchor {
                return before_f.is_some_and(|f| Some(f) == after_f);
            }
            sheet.spilled.contains(key) && before_f.is_none() && after_f.is_none()
        };
        let mut changed = keys.range(rows.clone()).filter(inside).peekable();
        let ownership: Vec<_> = restricted.range(rows).filter(inside).copied().collect();
        let old_shape = source.spill_shapes.get(&anchor);
        let shape = shapes.get(&anchor);
        if changed.peek().is_none() && ownership.is_empty() && old_shape == shape { continue; }
        let expected = (bottom-top+1,right-left+1);
        if old_shape.is_some_and(|s| *s != expected) || shape.is_some_and(|s| *s != expected)
            || !cache(&anchor) || !changed.all(cache) || !ownership.iter().all(cache) {
            return false;
        }
        for k in ownership { restricted.remove(&k); }
    }
    restricted.is_empty()
}

#[inline]
fn same_opt_str(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => (x.as_ptr() == y.as_ptr() && x.len() == y.len()) || x == y,
        _ => false,
    }
}

fn coordinates(
    sheet: &Sheet,
    source: &SourceCells,
    styles: &StyleTable,
    dynamic_index: Option<u32>,
    mut derive_xf: impl FnMut(u16, u16, u16) -> Option<u16>,
) -> Option<Changes> {
    if !super::fresh::orphan_spills(sheet).is_empty() {
        return None;
    }
    let editable_dynamic = dynamic_index.is_some();
    let base = &source.store;
    let axis_styles_direct_for_bulk = (sheet.row_styles.is_empty() && sheet.col_styles.is_empty())
        || sheet
            .row_styles
            .span_style_ids()
            .chain(sheet.col_styles.span_style_ids())
            .all(|sid| source.existing_xf(sid, styles).is_some());
    let can_bulk_fast = source.clean_shell.is_some()
        && !editable_dynamic
        && sheet.len() >= 32_768
        && !sheet.source_needs_dom_repair
        && !sheet.styles_dirty
        && sheet.style_edits.is_empty()
        && !sheet.row_styles_dirty
        && !sheet.col_styles_dirty
        && axis_styles_direct_for_bulk
        && !sheet.merges_dirty
        && !sheet.rich_dirty
        && !sheet.layout_dirty
        && !sheet.freeze_dirty
        && !sheet.filter_dirty
        && !sheet.page_dirty
        && sheet.arrays.is_empty()
        && source.arrays.is_empty()
        && sheet.declared_dynamic_formulas.is_empty()
        && sheet.spill_shapes.is_empty()
        && source.spill_shapes.is_empty()
        && sheet.spilled.is_empty()
        && source.spilled.is_empty()
        && sheet.rich.is_empty()
        && source.rich.is_empty();
    let mut raw_keys = Vec::new();
    let mut bulk_dirty_count = 0usize;
    let mut formula_changed = false;
    let mut any_text_changed = false;
    let track_text = source.sst_arcs.is_some();
    for key in sheet.cells().changed_keys(base) {
        if !formula_changed {
            let bf = base.formula_ref_of(key.row, key.col);
            let sf = sheet.formula_ref_of(key.row, key.col);
            formula_changed |= !match (bf, sf) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_formula(&b),
                _ => false,
            };
        }
        if track_text && !any_text_changed {
            any_text_changed = matches!(
                sheet.get_view(key.row, key.col),
                Some(
                    crate::store::CellView::Value(Value::Text(_))
                        | crate::store::CellView::Cell(Cell {
                            value: Value::Text(_),
                            ..
                        })
                        | crate::store::CellView::Shared {
                            value: crate::store::SharedCellValue::Value(Value::Text(_)),
                            ..
                        }
                )
            ) || matches!(
                base.get_view(key.row, key.col),
                Some(
                    crate::store::CellView::Value(Value::Text(_))
                        | crate::store::CellView::Cell(Cell {
                            value: Value::Text(_),
                            ..
                        })
                        | crate::store::CellView::Shared {
                            value: crate::store::SharedCellValue::Value(Value::Text(_)),
                            ..
                        }
                )
            );
        }
        if can_bulk_fast && raw_keys.len() > 4_096 {
            if bulk_dirty_count == 0 {
                bulk_dirty_count = raw_keys.len() + 1;
                raw_keys.clear();
                raw_keys.shrink_to_fit();
            } else {
                bulk_dirty_count += 1;
            }
        } else if bulk_dirty_count > 0 {
            bulk_dirty_count += 1;
        } else {
            raw_keys.push(key);
        }
    }
    for key in base
        .changed_keys(sheet.cells())
        .filter(|k| !sheet.contains(k.row, k.col))
    {
        formula_changed |= base.formula_ref_of(key.row, key.col).is_some();
        if track_text && !any_text_changed {
            any_text_changed = matches!(
                base.get_view(key.row, key.col),
                Some(
                    crate::store::CellView::Value(Value::Text(_))
                        | crate::store::CellView::Cell(Cell {
                            value: Value::Text(_),
                            ..
                        })
                        | crate::store::CellView::Shared {
                            value: crate::store::SharedCellValue::Value(Value::Text(_)),
                            ..
                        }
                )
            );
        }
        if bulk_dirty_count > 0 {
            bulk_dirty_count += 1;
        } else if can_bulk_fast && raw_keys.len() > 4_096 {
            bulk_dirty_count = raw_keys.len() + 1;
            raw_keys.clear();
            raw_keys.shrink_to_fit();
        } else {
            raw_keys.push(key);
        }
    }
    let mut keys: BTreeSet<CellRef> = if bulk_dirty_count > 0 {
        BTreeSet::new()
    } else {
        raw_keys.sort_unstable();
        raw_keys.into_iter().collect()
    };
    if sheet.rich_dirty {
        for &(row, col) in sheet.rich.keys().chain(source.rich.keys()) {
            let key = CellRef::new(row, col);
            if rich_changed(sheet, key) { keys.insert(key); }
        }
    }
    if !cache_only_arrays(sheet,source,&keys,editable_dynamic) { return None; }
    let mut changed_styles = StyleChanges {dynamic_index,..Default::default()};
    if sheet.styles_dirty || !sheet.style_edits.is_empty() {
        for key in sheet
            .styles
            .changed_keys(&source.styles)
            .chain(source.styles.changed_keys(&sheet.styles))
        {
            let value = match sheet.explicit_style_of(key.row, key.col) {
                Some(id) => {
                    let map = source.style_map.as_ref()?;
                    if let Some(xf) = map.xf(id, styles) {
                        if let Some(origin) = map.derived_from.get(&id) {
                            let (_, raw) = source.original_xf(sheet, key, styles)?;
                            if *origin != Some(raw) && raw != xf {
                                return None;
                            }
                            changed_styles.sources.insert(key, raw);
                        }
                        Some(xf)
                    }
                    else {
                        if map.xfs.contains_key(&id) { return None; }
                        let (old, raw) = source.original_xf(sheet, key, styles)?;
                        if !map.unchanged(old, styles)
                            || styles.diag_of(id) != styles.diag_of(old)
                            || styles.quote_of(id) != styles.quote_of(old) { return None; }
                        let xf = derive_xf(raw, old, id)?;
                        changed_styles.sources.insert(key, raw);
                        Some(xf)
                    }
                }
                None => None,
            };
            changed_styles.updates.insert(key, value);
            keys.insert(key);
        }
    }
    // Axis defaults need package XF numbers, not CELLAN's interned IDs.
    // Keep the model sparse; only occupied inheriting cells also receive an s.
    // Diff via run-length spans in O(spans) instead of expanding 1M-row keys,
    // and bail out of delta mode if >65k rows actually changed style.
    const MAX_DELTA_AXIS_DIFF_ROWS: usize = 65_536;
    for (is_rows, dirty, prior, current, axis) in [
        (true, sheet.row_styles_dirty, &source.row_styles, &sheet.row_styles, &mut changed_styles.rows),
        (false, sheet.col_styles_dirty, &source.col_styles, &sheet.col_styles, &mut changed_styles.cols),
    ] {
        if !dirty || prior.ptr_eq(current) { continue; }
        let mut diff_spans: Vec<(u32, u32, Option<u16>, Option<u16>)> = Vec::new();
        let mut total_diff: usize = 0;
        let mut overflow = false;
        prior.visit_diff_spans(current, |lo, hi, old, new| {
            let count = (hi - lo) as usize + 1;
            total_diff = total_diff.saturating_add(count);
            if is_rows && total_diff > MAX_DELTA_AXIS_DIFF_ROWS {
                overflow = true;
                return std::ops::ControlFlow::Break(());
            }
            diff_spans.push((lo, hi, old, new));
            std::ops::ControlFlow::Continue(())
        });
        if overflow { return None; }
        for (lo, hi, old, new) in diff_spans {
            let xf = match new {
                None => None,
                Some(id) => {
                    let map = source.style_map.as_ref()?;
                    let original = || match old {
                        Some(old) => map.xf(old,styles),
                        None if map.xfs.get(&0).is_none_or(|v| *v == Some(0)) => Some(0),
                        None => None,
                    };
                    if let Some(xf) = map.xf(id,styles) {
                        if let Some(origin) = map.derived_from.get(&id) {
                            let base = original()?;
                            if *origin != Some(base) && xf != base { return None; }
                        }
                        Some(xf)
                    } else {
                        if map.xfs.contains_key(&id) { return None; }
                        let raw = original()?;
                        let old = old.unwrap_or(0);
                        if !map.unchanged(old,styles)
                            || styles.diag_of(id) != styles.diag_of(old)
                            || styles.quote_of(id) != styles.quote_of(old) { return None; }
                        changed_styles.derived_axis = true;
                        Some(derive_xf(raw,old,id)?)
                    }
                }
            };
            for pos in lo..=hi {
                axis.insert(pos, xf);
            }
        }
    }
    if !changed_styles.rows.is_empty() || !changed_styles.cols.is_empty() {
        keys.extend(sheet.iter_views().filter_map(|(key,_)| {
            (sheet.explicit_style_of(key.row,key.col).is_none() &&
                (changed_styles.rows.contains_key(&key.row) || changed_styles.cols.contains_key(&key.col)))
                .then_some(key)
        }));
    }
    for &key in &keys {
        if !sheet.contains(key.row,key.col) || sheet.explicit_style_of(key.row,key.col).is_some() { continue; }
        let inherited = if let Some(&id) = sheet.row_styles.get(&key.row) {
            Some((id,changed_styles.rows.get(&key.row)))
        } else { sheet.col_styles.get(&key.col).map(|&id| (id,changed_styles.cols.get(&key.col))) };
        if let Some((id,update)) = inherited {
            let xf = match update { Some(Some(xf)) => *xf, _ => source.style_map.as_ref()?.xf(id,styles)? };
            changed_styles.updates.insert(key,Some(xf));
        } else if changed_styles.rows.contains_key(&key.row) || changed_styles.cols.contains_key(&key.col) {
            changed_styles.updates.insert(key,None);
        }
    }
    if editable_dynamic {
        let shapes = sheet.saved_spill_shapes();
        let fixed: HashSet<_> = sheet.arrays.iter().map(|(k, _)| *k).collect();
        let mut dyn_candidates: BTreeSet<CellRef> = source
            .spill_shapes
            .keys()
            .chain(shapes.keys())
            .copied()
            .collect();
        for &k in &keys {
            if !fixed.contains(&k)
                && sheet
                    .formula_of(k.row, k.col)
                    .is_some_and(crate::formula_needs_dynamic_meta)
            {
                dyn_candidates.insert(k);
            }
        }
        for key in dyn_candidates {
            if fixed.contains(&key) {
                continue;
            }
            let before = source.spill_shapes.get(&key).copied();
            let after = shapes.get(&key).copied().or_else(|| {
                sheet
                    .formula_of(key.row, key.col)
                    .filter(|f| crate::formula_needs_dynamic_meta(f))
                    .map(|_| (1, 1))
            });
            if before != after || keys.contains(&key) {
                keys.insert(key);
                let rect = |shape: Option<(u32, u32)>| match shape {
                    Some(s) => Some(Some(super::dynamic::area(key, s)?)),
                    None => Some(None),
                };
                changed_styles.dynamic.insert(key, (rect(before)?, rect(after)?));
            }
        }
    }
    Some(Changes {
        keys,
        bulk_dirty_count,
        any_text_changed,
        styles: changed_styles,
        formula_changed,
        ..Default::default()
    })
}

fn attr<'a>(e: &'a BytesStart<'a>, key: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == key)
        .map(|a| a.value.into_owned())
}

pub(super) fn safe_xml_text(text: &str) -> bool {
    !(text.chars().any(|c| c < ' ' && c != '\t' && c != '\n')
        // A literal _xHHHH_ requires SpreadsheetML-specific escaping; ordinary
        // identifiers such as _xlfn.XLOOKUP contain no encoded character.
        || text.as_bytes().windows(7).any(|w| w.starts_with(b"_x") && w[6] == b'_' && w[2..6].iter().all(u8::is_ascii_hexdigit))
        || text.contains('\u{fffe}')
        || text.contains('\u{ffff}'))
}

fn xml_text(text: &str) -> Option<String> {
    safe_xml_text(text).then(|| quick_xml::escape::escape(text).into_owned())
}

/// Leave Excel's formula definition intact on cache-only writes, including
/// shared formula anchors and derived cells. Preserve the explicit style ID.
#[allow(clippy::too_many_arguments)]
fn replacement(
    key: CellRef,
    start: &BytesStart<'_>,
    body: &str,
    old: Option<&Cell>,
    new: Option<&Cell>,
    styles: &StyleChanges,
    sheet: &Sheet,
    base: &Store,
    shared_state: &mut SharedFormulaState,
    extra_keys: &mut Vec<CellRef>,
) -> Option<String> {
    let mut style = None;
    let shapes = styles.dynamic.get(&key);
    let mut cm = None;
    for a in start.attributes() {
        let a = a.ok()?;
        match a.key.as_ref() {
            "r" | "t" => {}
            "s" => style = Some(a.value.parse::<u32>().ok()?),
            "cm" => cm = Some(a.value.parse::<u32>().ok()?),
            // Value metadata is reconciled against the edited value and source
            // record after the package writer finishes.
            "vm" => {
                a.value.parse::<u32>().ok()?;
            }
            _ => return None,
        }
    }
    if cm != shapes.and_then(|(old,_)| old.and(styles.dynamic_index)) { return None; }
    if !styles.matches(key, style) { return None; }
    if let Some(&xf) = styles.updates.get(&key) {
        style = xf.map(u32::from);
    }
    let same_formula = old.and_then(|c| c.formula.as_ref()) == new.and_then(|c| c.formula.as_ref());
    let mut definition: Option<std::borrow::Cow<'_, str>> = None;
    let mut saw_formula_tag = false;
    let body_bytes = body.as_bytes();
    let v_tail_ok = |after_f: &[u8]| -> bool {
        after_f.is_empty()
            || (after_f.starts_with(b"<v>")
                && after_f.ends_with(b"</v>")
                && after_f.len() >= 7
                && super::sheets::stream::simd_memchr(b'<', &after_f[3..after_f.len() - 4])
                    .is_none())
    };
    let fast_body_ok = if body_bytes.is_empty() {
        true
    } else if body_bytes.starts_with(b"<v>") && body_bytes.ends_with(b"</v>") && body_bytes.len() >= 7 {
        super::sheets::stream::simd_memchr(b'<', &body_bytes[3..body_bytes.len() - 4]).is_none()
    } else if body_bytes.starts_with(b"<f>") && shapes.is_none() {
        if let Some(rel) = super::sheets::stream::simd_memchr(b'<', &body_bytes[3..]) {
            let f_close = 3 + rel;
            if body_bytes[f_close..].starts_with(b"</f>") && v_tail_ok(&body_bytes[f_close + 4..]) {
                if old.and_then(|c| c.formula.as_ref()).is_none() {
                    return None;
                }
                saw_formula_tag = true;
                if same_formula {
                    definition = Some(std::borrow::Cow::Borrowed(&body[..f_close + 4]));
                }
                true
            } else {
                false
            }
        } else {
            false
        }
    } else if body_bytes.starts_with(b"<f t=\"shared\" si=\"")
        && shapes.is_none()
        && !shared_state.promote_master.contains_key(&key)
        && !shared_state.unshare.contains(&key)
    {
        let prefix_len = b"<f t=\"shared\" si=\"".len();
        let mut p = prefix_len;
        while p < body_bytes.len() && body_bytes[p].is_ascii_digit() {
            p += 1;
        }
        if p > prefix_len
            && body_bytes[p..].starts_with(b"\"/>")
            && std::str::from_utf8(&body_bytes[prefix_len..p])
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some()
            && v_tail_ok(&body_bytes[p + 3..])
        {
            if old.and_then(|c| c.formula.as_ref()).is_none() {
                return None;
            }
            saw_formula_tag = true;
            if same_formula {
                definition = Some(std::borrow::Cow::Borrowed(&body[..p + 3]));
            }
            true
        } else {
            false
        }
    } else if same_formula
        && body_bytes.starts_with(b"<f t=\"shared\" ref=\"")
        && shapes.is_none()
        && !shared_state.promote_master.contains_key(&key)
        && !shared_state.unshare.contains(&key)
    {
        let ref_start = b"<f t=\"shared\" ref=\"".len();
        if let Some(q_rel) = super::sheets::stream::simd_memchr(b'"', &body_bytes[ref_start..]) {
            let after_ref = ref_start + q_rel + 1;
            if body_bytes[after_ref..].starts_with(b" si=\"") {
                let si_start = after_ref + b" si=\"".len();
                let mut p = si_start;
                while p < body_bytes.len() && body_bytes[p].is_ascii_digit() {
                    p += 1;
                }
                if p > si_start
                    && body_bytes[p..].starts_with(b"\">")
                    && std::str::from_utf8(&body_bytes[si_start..p])
                        .ok()
                        .and_then(|s| s.parse::<u32>().ok())
                        .is_some()
                    && let Some(lt_rel) =
                        super::sheets::stream::simd_memchr(b'<', &body_bytes[p + 2..])
                {
                    let f_close = p + 2 + lt_rel;
                    if body_bytes[f_close..].starts_with(b"</f>")
                        && v_tail_ok(&body_bytes[f_close + 4..])
                    {
                        if old.and_then(|c| c.formula.as_ref()).is_none() {
                            return None;
                        }
                        saw_formula_tag = true;
                        definition = Some(std::borrow::Cow::Borrowed(&body[..f_close + 4]));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    if !fast_body_ok {
        let mut xml = Reader::from_str(body);
        loop {
            let offset = xml.buffer_position() as usize;
            let event = xml.read_event().ok()?;
            match event {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    let tag = e.name();
                    if !matches!(tag.as_ref(), "f" | "v" | "is") {
                        return None;
                    }
                    if matches!(event, Event::Start(_)) {
                        xml.read_to_end(tag).ok()?;
                    }
                    if tag.as_ref() == "f" {
                        saw_formula_tag = true;
                        let raw_def = &body[offset..xml.buffer_position() as usize];
                        // A what-if table anchor, for example, has an OOXML formula
                        // definition even though the model only knows its cached number.
                        if old.and_then(|c| c.formula.as_ref()).is_none() {
                            return None;
                        }
                        if let Some((Some(rect),_)) = shapes {
                            if attr(e,"t").as_deref() != Some("array") || crate::arr::parse_a1_range(&attr(e,"ref")?)? != *rect
                                || e.attributes().count() != 2 { return None; }
                            definition = Some(std::borrow::Cow::Borrowed(raw_def));
                        } else if shapes.is_none() && attr(e, "t").as_deref() == Some("shared") {
                            for a in e.attributes() {
                                let a = a.ok()?;
                                if !matches!(a.key.as_ref(), "t" | "si" | "ref") {
                                    return None;
                                }
                            }
                            let si: u32 = attr(e, "si")?.parse().ok()?;
                            if let Some(ref_str) = attr(e, "ref") {
                                if same_formula {
                                    definition = Some(std::borrow::Cow::Borrowed(raw_def));
                                } else {
                                    let rect = formula_range_rect(&ref_str)?;
                                    if (rect.0, rect.1) != (key.row, key.col) {
                                        return None;
                                    }
                                    if rect.0 == rect.2 || rect.1 == rect.3 {
                                        // 1D shared formula range: promote the next untouched child in `rect` to master.
                                        let mut promoted = None;
                                        for rr in rect.0..=rect.2 {
                                            for cc in rect.1..=rect.3 {
                                                if (rr, cc) <= (key.row, key.col) {
                                                    continue;
                                                }
                                                let b_f = base.formula_of(rr, cc);
                                                let s_f = sheet.formula_of(rr, cc);
                                                if b_f.is_some() && b_f == s_f {
                                                    promoted = Some(CellRef::new(rr, cc));
                                                    break;
                                                }
                                            }
                                            if promoted.is_some() {
                                                break;
                                            }
                                        }
                                        if let Some(nk) = promoted {
                                            shared_state
                                                .promote_master
                                                .insert(nk, (si, (nk.row, nk.col, rect.2, rect.3)));
                                            extra_keys.push(nk);
                                        }
                                    } else {
                                        let area = u64::from(rect.2 - rect.0 + 1)
                                            .saturating_mul(u64::from(rect.3 - rect.1 + 1));
                                        if area > 16_384 {
                                            return None;
                                        }
                                        for rr in rect.0..=rect.2 {
                                            for cc in rect.1..=rect.3 {
                                                if (rr, cc) <= (key.row, key.col) {
                                                    continue;
                                                }
                                                let b_f = base.formula_of(rr, cc);
                                                let s_f = sheet.formula_of(rr, cc);
                                                if b_f.is_some() && b_f == s_f {
                                                    let ck = CellRef::new(rr, cc);
                                                    shared_state.unshare.insert(ck);
                                                    extra_keys.push(ck);
                                                }
                                            }
                                        }
                                    }
                                    definition = None;
                                }
                            } else if let Some((want_si, new_rect)) = shared_state.promote_master.remove(&key) {
                                if si != want_si || !same_formula {
                                    return None;
                                }
                                let formula = new?.formula.as_deref()?;
                                let f = crate::add_fn_prefixes_with_names_cow(
                                    formula.strip_prefix('=').unwrap_or(formula),
                                    &styles.formula_names,
                                );
                                definition = Some(std::borrow::Cow::Owned(format!(
                                    "<f t=\"shared\" ref=\"{}\" si=\"{si}\">{}</f>",
                                    super::dynamic::reference(new_rect),
                                    xml_text(&f)?
                                )));
                            } else if shared_state.unshare.remove(&key) {
                                if !same_formula {
                                    return None;
                                }
                                definition = None;
                            } else if same_formula {
                                definition = Some(std::borrow::Cow::Borrowed(raw_def));
                            } else {
                                // Child shared formula edited or cleared: standalone replacement needs no master rewrite.
                                definition = None;
                            }
                        } else if (shapes.is_some() || !same_formula)
                            && e.attributes().next().is_some()
                        {
                            return None;
                        } else if same_formula {
                            definition = Some(std::borrow::Cow::Borrowed(raw_def));
                        }
                    }
                }
                Event::Text(t) if t.as_ref().trim().is_empty() => {}
                Event::Eof => break,
                _ => return None,
            }
        }
    }
    if shared_state.promote_master.contains_key(&key) || shared_state.unshare.contains(&key) {
        return None;
    }
    let mut ref_buf = [0u8; 16];
    let reference = super::fresh::format_a1_buf(key.row, key.col, &mut ref_buf);
    let mut out = String::with_capacity(64);
    out.push_str("<c r=\"");
    out.push_str(reference);
    out.push('"');
    if let Some(style) = style {
        use std::fmt::Write as _;
        let _ = write!(out, " s=\"{style}\"");
    }

    let Some(cell) = new else {
        return Some(if style.is_some() {
            format!("{out}/>")
        } else {
            String::new()
        });
    };
    if let Some((old,new)) = shapes {
        if old.is_some() && !saw_formula_tag { return None; }
        if let Some(rect) = new {
            out.push_str(&format!(" cm=\"{}\"", styles.dynamic_index?));
            let formula = cell.formula.as_deref()?;
            let f = crate::add_fn_prefixes_with_names_cow(
                formula.strip_prefix('=').unwrap_or(formula),
                &styles.formula_names,
            );
            let f = format!("<f t=\"array\" ref=\"{}\">{}</f>",super::dynamic::reference(*rect),xml_text(&f)?);
            if cell.value == Value::Error(crate::formula::ErrKind::Spill) {
                return Some(format!("{out} t=\"e\">{f}<v>#SPILL!</v></c>"));
            }
            return model_cell_xml(out, cell, Some(&f), &styles.formula_names);
        }
        return cell_with_runs(out, cell, None, sheet.rich.get(&(key.row,key.col)).map(Vec::as_slice), &styles.formula_names);
    }
    if same_formula && cell.formula.is_some() && !saw_formula_tag {
        return None;
    }
    cell_with_runs(out, cell, definition.as_deref(), sheet.rich.get(&(key.row, key.col)).map(Vec::as_slice), &styles.formula_names)
}

pub(super) fn supports_runs(cell: &Cell, runs: &[crate::richtext::RichRun]) -> bool {
    let Value::Text(text) = &cell.value else { return false; };
    cell.formula.is_none() && runs.iter().flat_map(|r| r.text.bytes()).eq(text.bytes())
        && runs.iter().all(|r| safe_xml_text(&r.text) && r.font.as_ref().is_none_or(|f| safe_xml_text(f))
            && r.size.is_none_or(|v| v.is_finite() && v > 0.0))
}

pub(super) fn cell_with_runs(
    out: String,
    cell: &Cell,
    original_formula: Option<&str>,
    runs: Option<&[crate::richtext::RichRun]>,
    formula_names: &crate::FormulaNames,
) -> Option<String> {
    let Some(runs) = runs.filter(|r| !r.is_empty()) else {
        return model_cell_xml(out, cell, original_formula, formula_names);
    };
    if !supports_runs(cell,runs) { return None; }
    Some(format!("{out} t=\"inlineStr\">{}</c>", crate::richtext::runs_to_inline(runs)))
}

pub(super) fn model_cell_xml(
    mut out: String,
    cell: &Cell,
    original_formula: Option<&str>,
    formula_names: &crate::FormulaNames,
) -> Option<String> {
    match &cell.value {
        Value::Empty => {}
        Value::Number(n) if n.is_finite() => {}
        Value::Number(_) => return None,
        Value::Bool(_) => out.push_str(" t=\"b\""),
        Value::Error(crate::formula::ErrKind::Spill) => return None,
        Value::Error(_) => out.push_str(" t=\"e\""),
        Value::Text(s) if cell.formula.is_some() || s.unpaired_units().is_some() => {
            if !safe_xml_text(s) {
                return None;
            }
            out.push_str(" t=\"str\"");
        }
        Value::Text(s) => {
            if !safe_xml_text(s) {
                return None;
            }
            out.push_str(" t=\"inlineStr\"");
        }
    }
    out.push('>');
    if let Some(f) = &cell.formula {
        if let Some(definition) = original_formula {
            if definition.is_empty() {
                return None;
            }
            out.push_str(definition);
        } else {
            let f = crate::add_fn_prefixes_with_names_cow(f.strip_prefix('=').unwrap_or(f), formula_names);
            let esc = xml_text(&f)?;
            out.push_str("<f>");
            out.push_str(&esc);
            out.push_str("</f>");
        }
    }
    match &cell.value {
        Value::Empty => {}
        Value::Number(n) => {
            out.push_str("<v>");
            // SAFETY: `push_f64_xml` only appends valid ASCII decimal bytes.
            super::fresh::push_f64_xml(unsafe { out.as_mut_vec() }, *n);
            out.push_str("</v>");
        }
        Value::Bool(b) => {
            out.push_str(if *b { "<v>1</v>" } else { "<v>0</v>" });
        }
        Value::Error(e) => {
            out.push_str("<v>");
            out.push_str(e.text());
            out.push_str("</v>");
        }
        Value::Text(s) if cell.formula.is_some() || s.unpaired_units().is_some() => {
            out.push_str("<v>");
            out.push_str(&super::fresh::encode_cell_text_xml(s));
            out.push_str("</v>");
        }
        Value::Text(s) => {
            out.push_str("<is><t xml:space=\"preserve\">");
            out.push_str(&super::fresh::encode_cell_text_xml(s));
            out.push_str("</t></is>");
        }
    }
    out.push_str("</c>");
    Some(out)
}

/// Keep unchanged XML as borrowed slices so even a large edited sheet only
/// needs one decompressed representation in memory.
struct Edit {
    from: usize,
    to: usize,
    text: String,
}

fn new_cell(key: CellRef, sheet: &Sheet, base: &Store, styles: &StyleChanges) -> Option<String> {
    if base.get(key.row, key.col).is_some() {
        return None;
    }
    let mut dummy_shared = SharedFormulaState::default();
    let mut dummy_extra = Vec::new();
    let cur = sheet.get(key.row, key.col);
    replacement(
        key,
        &BytesStart::new("c"),
        "",
        None,
        cur.as_deref(),
        styles,
        sheet,
        base,
        &mut dummy_shared,
        &mut dummy_extra,
    )
}

fn expanded_tag(tag: &BytesStart<'_>, omit: &str) -> Option<String> {
    let mut root = BytesStart::new(tag.name().as_ref().to_owned());
    for a in tag.attributes() {
        let a = a.ok()?;
        if a.key.as_ref() != omit {
            root.push_attribute(a);
        }
    }
    let mut w = quick_xml::Writer::new(Vec::new());
    w.write_event(Event::Start(root)).ok()?;
    String::from_utf8(w.into_inner()).ok()
}

#[allow(clippy::too_many_arguments)]
fn row_edits(
    xml: &str,
    sheet: &Sheet,
    base: &Store,
    mut keys: BTreeSet<CellRef>,
    styles: &StyleChanges,
    changed_sst: &mut bool,
    shared_state: &mut SharedFormulaState,
    future_keys: &mut BTreeSet<CellRef>,
) -> Option<Vec<Edit>> {
    let mut reader = Reader::from_str(xml);
    let mut edits = Vec::new();
    let mut row = None;
    loop {
        let from = reader.buffer_position() as usize;
        let event = reader.read_event().ok()?;
        let to = reader.buffer_position() as usize;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref() == "row" => {
                let r = attr(e, "r")?.parse::<u32>().ok()?.checked_sub(1)?;
                if keys.first().is_none_or(|key| key.row != r) { return None; }
                if matches!(event, Event::Empty(_)) {
                    let mut text = expanded_tag(e, "spans")?;
                    while let Some(k) = keys.first().copied().filter(|k| k.row == r) {
                        if shared_state.promote_master.contains_key(&k) || shared_state.unshare.contains(&k) {
                            return None;
                        }
                        text.push_str(&new_cell(k, sheet, base, styles)?);
                        keys.pop_first();
                    }
                    text.push_str("</row>");
                    edits.push(Edit { from, to, text });
                } else {
                    if attr(e, "spans").is_some() {
                        edits.push(Edit {
                            from,
                            to,
                            text: expanded_tag(e, "spans")?,
                        });
                    }
                    row = Some(r);
                }
            }
            Event::End(e) if row.is_some() && e.name().as_ref() == "row" => {
                let mut text = String::new();
                while let Some(k) = keys.first().copied().filter(|k| Some(k.row) == row) {
                    if shared_state.promote_master.contains_key(&k) || shared_state.unshare.contains(&k) {
                        return None;
                    }
                    text.push_str(&new_cell(k, sheet, base, styles)?);
                    keys.pop_first();
                }
                if !text.is_empty() {
                    edits.push(Edit {
                        from,
                        to: from,
                        text,
                    });
                }
                row = None;
            }
            Event::Start(ref e) | Event::Empty(ref e)
                if row.is_some() && e.name().as_ref() == "c" =>
            {
                let (r, c) = crate::sparse::parse_ref(&attr(e, "r")?)?;
                if Some(r) != row {
                    return None;
                }
                let mut text = String::new();
                let key = CellRef::new(r, c);
                while let Some(k) = keys.first().copied().filter(|k| *k < key) {
                    if shared_state.promote_master.contains_key(&k) || shared_state.unshare.contains(&k) {
                        return None;
                    }
                    text.push_str(&new_cell(k, sheet, base, styles)?);
                    keys.pop_first();
                }
                if !text.is_empty() {
                    edits.push(Edit {
                        from,
                        to: from,
                        text,
                    });
                }
                let body = if matches!(event, Event::Start(_)) {
                    let range = reader.read_to_end(e.name()).ok()?;
                    &xml[range.start as usize..range.end as usize]
                } else {
                    ""
                };
                if keys.remove(&key) {
                    let old = base.get(r, c);
                    let new = sheet.get(r, c);
                    let needs_shared_rewrite = shared_state.promote_master.contains_key(&key)
                        || shared_state.unshare.contains(&key);
                    let text = if let Some(xf) = styles
                        .updates
                        .get(&key)
                        .filter(|_| !needs_shared_rewrite && old == new && !rich_changed(sheet, key))
                    {
                        let old_style = attr(e, "s").map(|value| value.parse::<u32>()).transpose().ok()?;
                        if !styles.matches(key, old_style) { return None; }
                        // Style-only changes leave rich strings, metadata, shared formulas
                        // and unknown children of the original cell byte-for-byte intact.
                        let mut tag = expanded_tag(e, "s")?;
                        tag.pop();
                        if let Some(xf) = xf {
                            tag.push_str(&format!(" s=\"{xf}\""));
                        }
                        if matches!(event, Event::Empty(_)) {
                            tag.push_str("/>");
                        } else {
                            tag.push('>');
                            tag.push_str(body);
                            tag.push_str("</c>");
                        }
                        tag
                    } else {
                        *changed_sst |= attr(e, "t").as_deref() == Some("s");
                        let mut extra = Vec::new();
                        let rep = replacement(
                            key,
                            e,
                            body,
                            old.as_deref(),
                            new.as_deref(),
                            styles,
                            sheet,
                            base,
                            shared_state,
                            &mut extra,
                        )?;
                        for nk in extra {
                            if nk.row == r {
                                if nk <= key {
                                    return None;
                                }
                                keys.insert(nk);
                            } else if nk.row > r {
                                future_keys.insert(nk);
                            } else {
                                return None;
                            }
                        }
                        rep
                    };
                    let to = reader.buffer_position() as usize;
                    if let Some(previous) = edits.last_mut().filter(|e| e.to == from) {
                        previous.text.push_str(&text);
                        previous.to = to;
                    } else {
                        edits.push(Edit { from, to, text });
                    }
                }
            }
            // Unknown row/sheetData children have their own ordering rules.
            Event::Start(_) | Event::Empty(_) => return None,
            Event::Eof => break,
            _ => {}
        }
        if keys.is_empty() {
            break;
        }
    }
    keys.is_empty().then_some(edits)
}

fn write_spans(out: &mut impl Write, xml: &str, edits: &[Edit]) -> Result<()> {
    let mut copied = 0;
    for e in edits {
        out.write_all(&xml.as_bytes()[copied..e.from])?;
        out.write_all(e.text.as_bytes())?;
        copied = e.to;
    }
    out.write_all(&xml.as_bytes()[copied..])?;
    Ok(())
}

/// Direct children and their original XML byte spans. Keep markup outside a
/// replacement unchanged, including namespaces, extension lists and comments.
struct Child<'a> {
    tag: BytesStart<'a>,
    from: usize,
    to: usize,
}

fn children<'a>(xml: &'a str, root_name: &str) -> Option<(Vec<Child<'a>>, usize)> {
    let mut reader = Reader::from_str(xml);
    let mut root = None;
    let mut parts = Vec::new();
    loop {
        let from = reader.buffer_position() as usize;
        match reader.read_event().ok()? {
            Event::Start(e) if root.is_none() => {
                if e.local_name().as_ref() != root_name {
                    return None;
                }
                root = Some(e.name().as_ref().to_string());
            }
            ev @ (Event::Start(_) | Event::Empty(_)) if root.is_some() => {
                let empty = matches!(&ev, Event::Empty(_));
                let tag = match ev {
                    Event::Empty(tag) | Event::Start(tag) => tag,
                    _ => unreachable!(),
                };
                if !empty {
                    reader.read_to_end(tag.name()).ok()?;
                }
                parts.push(Child {
                    tag,
                    from,
                    to: reader.buffer_position() as usize,
                });
            }
            Event::End(e) if root.as_deref() == Some(e.name().as_ref()) => {
                return Some((parts, from));
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

fn merge_edit(xml: &str, sheet: &Sheet) -> Option<Edit> {
    let (parts, end) = children(xml, "worksheet")?;
    // We emit unprefixed worksheet children only in an unprefixed worksheet.
    let sheet_data = parts
        .iter()
        .position(|e| e.tag.name().as_ref() == "sheetData")?;
    let mut ranges: BTreeSet<_> = sheet.merges.iter().copied().collect();
    if ranges.len() != sheet.merges.len()
        || ranges
            .iter()
            .any(|&(r, c, z, d)| r > z || c > d || z >= 1_048_576 || d >= 16_384)
    {
        return None;
    }
    let mut merged = String::new();
    let mut span = None;
    if let Some(existing) = parts
        .iter()
        .find(|e| e.tag.local_name().as_ref() == "mergeCells")
    {
        if existing.tag.name().as_ref() != "mergeCells"
            || existing
                .tag
                .attributes()
                .any(|a| a.map_or(true, |a| a.key.as_ref() != "count"))
        {
            return None;
        }
        span = Some((existing.from, existing.to));
        if !xml[existing.from..existing.to].trim_end().ends_with("/>") {
            let source = &xml[existing.from..existing.to];
            for el in children(source, "mergeCells")?.0 {
                if el.tag.name().as_ref() != "mergeCell" {
                    return None;
                }
                let rect = crate::arr::parse_a1_range(&attr(&el.tag, "ref")?)?;
                if ranges.remove(&rect) {
                    merged.push_str(&source[el.from..el.to]);
                }
            }
        }
    }
    // Every dynamic spill cell produced by formula evaluation is covered by its
    // anchor's `spill_shapes` rectangle; only scan `sheet.spilled` if orphan
    // spilled entries exist without a matching `spill_shapes` entry.
    let orphan_spilled = sheet.spill_shapes.is_empty() && !sheet.spilled.is_empty();
    for rect in ranges {
        let overlaps =
            |(r, c, z, d): Rect| r <= rect.2 && rect.0 <= z && c <= rect.3 && rect.1 <= d;
        // Excel cannot merge a portion of an array or its dynamic spill.
        if sheet.arrays.iter().any(|(_, area)| overlaps(*area))
            || sheet.spill_shapes.iter().any(|(k, &(h, w))| {
                overlaps((
                    k.row,
                    k.col,
                    k.row.saturating_add(h.saturating_sub(1)),
                    k.col.saturating_add(w.saturating_sub(1)),
                ))
            })
            || (orphan_spilled
                && sheet
                    .spilled
                    .iter()
                    .any(|k| overlaps((k.row, k.col, k.row, k.col))))
        {
            return None;
        }
        merged.push_str(&format!(
            "<mergeCell ref=\"{}\"/>",
            crate::arr::a1_range(rect)
        ));
    }
    if !merged.is_empty() {
        merged = format!(
            "<mergeCells count=\"{}\">{merged}</mergeCells>",
            sheet.merges.len()
        );
    }
    let (from, to) = span.unwrap_or_else(|| {
        // CT_Worksheet: mergeCells follows customSheetViews and precedes phoneticPr.
        let before = parts
            .iter()
            .skip(sheet_data + 1)
            .find(|e| {
                !matches!(
                    e.tag.local_name().as_ref(),
                    "sheetCalcPr"
                        | "sheetProtection"
                        | "protectedRanges"
                        | "scenarios"
                        | "autoFilter"
                        | "sortState"
                        | "dataConsolidate"
                        | "customSheetViews"
                )
            })
            .map_or(end, |e| e.from);
        (before, before)
    });
    Some(Edit {
        from,
        to,
        text: merged,
    })
}

fn replace_spans(xml: &str, edits: impl IntoIterator<Item = Edit>) -> Vec<u8> {
    let mut out = Vec::with_capacity(xml.len());
    let mut last = 0;
    for edit in edits {
        out.extend_from_slice(&xml.as_bytes()[last..edit.from]);
        out.extend_from_slice(edit.text.as_bytes());
        last = edit.to;
    }
    out.extend_from_slice(&xml.as_bytes()[last..]);
    out
}

type PackageParts = HashMap<String, Vec<u8>>;

pub(super) fn invalidate_chain<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    manual: bool,
) -> Result<Option<(PackageParts, HashSet<String>)>> {
    const RELS: &str = "xl/_rels/workbook.xml.rels";
    const TYPES: &str = "[Content_Types].xml";
    const BOOK: &str = "xl/workbook.xml";
    let rels = super::read_zip_text(zip, RELS)?;
    let Some((children_rels, _)) = children(&rels, "Relationships") else {
        return Ok(None);
    };
    let mut deleted = HashSet::new();
    let mut replacements = PackageParts::new();
    let mut edits = vec![];
    for c in children_rels {
        if c.tag.local_name().as_ref() == "Relationship"
            && attr(&c.tag, "Type").is_some_and(|s| s.ends_with("/calcChain"))
        {
            let Some(target) = attr(&c.tag, "Target").filter(|t| !t.contains('&')) else {
                return Ok(None);
            };
            if attr(&c.tag, "TargetMode").is_some_and(|m| m != "Internal") {
                return Ok(None);
            }
            let part = crate::fixups::resolve_target(RELS, &target);
            if zip.index_for_name(&part).is_none() {
                return Ok(None);
            }
            deleted.insert(part);
            edits.push(Edit {
                from: c.from,
                to: c.to,
                text: String::new(),
            });
        }
    }
    if zip.index_for_name("xl/calcChain.xml").is_some() && !deleted.contains("xl/calcChain.xml") {
        return Ok(None);
    }
    if !edits.is_empty() {
        replacements.insert(RELS.into(), replace_spans(&rels, edits));
        let xml = super::read_zip_text(zip, TYPES)?;
        let Some((entries, _)) = children(&xml, "Types") else {
            return Ok(None);
        };
        let mut removed = HashSet::new();
        let mut edits = Vec::new();
        for c in entries {
            if c.tag.local_name().as_ref() == "Override"
                && let Some(part) = attr(&c.tag, "PartName")
            {
                let part = part.trim_start_matches('/');
                if deleted.contains(part) {
                    if !attr(&c.tag, "ContentType").is_some_and(|s| s.ends_with(".calcChain+xml")) {
                        return Ok(None);
                    }
                    removed.insert(part.to_string());
                    edits.push(Edit {
                        from: c.from,
                        to: c.to,
                        text: String::new(),
                    });
                }
            }
        }
        if removed != deleted {
            return Ok(None);
        }
        replacements.insert(TYPES.into(), replace_spans(&xml, edits));
    }
    let xml = super::read_zip_text(zip, BOOK)?;
    let Some(updated) = recalc_on_open(&xml,manual)? else { return Ok(None); };
    replacements.insert(BOOK.into(), updated);
    Ok(Some((replacements, deleted)))
}

/// Mark the persisted caches for Excel without discarding a still-valid dependency chain.
pub(super) fn recalc_on_open(xml: &str, manual: bool) -> Result<Option<Vec<u8>>> {
    let Some((parts, close)) = children(&xml, "workbook") else {
        return Ok(None);
    };
    let mut tag = BytesStart::new("calcPr");
    let mut empty = true;
    let mut from = close;
    let mut to = close;
    if let Some(e) = parts
        .iter()
        .find(|p| p.tag.local_name().as_ref() == "calcPr")
    {
        tag = BytesStart::new(e.tag.name().as_ref().to_owned());
        for a in e.tag.attributes() {
            let a = a?;
            if a.key.as_ref() != "calcId" && (manual || a.key.as_ref() != "fullCalcOnLoad") {
                tag.push_attribute(a);
            }
        }
        let mut reader = Reader::from_str(&xml[e.from..e.to]);
        empty = matches!(reader.read_event()?, Event::Empty(_));
        from = e.from;
        to = e.from + reader.buffer_position() as usize;
    } else {
        let Some(sheets) = parts
            .iter()
            .find(|p| p.tag.local_name().as_ref() == "sheets")
        else {
            return Ok(None);
        };
        if let Some((prefix, _)) = sheets.tag.name().as_ref().split_once(':') {
            tag = BytesStart::new(format!("{prefix}:calcPr"));
        }
        if let Some(next) = parts.iter().find(|p| {
            matches!(
                p.tag.local_name().as_ref(),
                "oleSize"
                    | "customWorkbookViews"
                    | "pivotCaches"
                    | "smartTagPr"
                    | "smartTagTypes"
                    | "webPublishing"
                    | "fileRecoveryPr"
                    | "webPublishObjects"
                    | "extLst"
            )
        }) {
            from = next.from;
            to = from;
        }
        if manual {
            tag.push_attribute(("calcMode", "manual"));
        }
    }
    tag.push_attribute(("calcId", "0"));
    if !manual {
        tag.push_attribute(("fullCalcOnLoad", "1"));
    }
    let mut w = quick_xml::Writer::new(Vec::new());
    w.write_event(if empty {
        Event::Empty(tag)
    } else {
        Event::Start(tag)
    })?;
    Ok(Some(replace_spans(
            &xml,
            [Edit {
                from,
                to,
                text: String::from_utf8(w.into_inner())?,
            }],
        )))

}

#[cfg(test)]
pub(super) fn write_if_supported(base: &Path, target: &Path, wb: &Workbook) -> Result<bool> {
    Ok(write_with_style_receipt(base, target, wb, &mut None)?.patched)
}

/// Parser limitations decline this private attempt. Source ZIP, destination IO
/// and CRC failures must still abort the save and preserve the original file.
fn stream_supported(result: Result<bool>) -> Result<bool> {
    match result {
        Err(error) if error.chain().any(|e| e.is::<quick_xml::Error>() || e.is::<std::str::Utf8Error>())
            && !error.chain().any(|e| e.is::<std::io::Error>() ||
                matches!(e.downcast_ref::<quick_xml::Error>(),Some(quick_xml::Error::Io(_)))) => Ok(false),
        other => other,
    }
}

fn plain_new_sheet_supported(sheet: &Sheet) -> bool {
    sheet.declared_dynamic_formulas.is_empty()
        && sheet.styles.is_empty()
        && sheet.row_styles.is_empty()
        && sheet.col_styles.is_empty()
        && sheet.merges.is_empty()
        && sheet.notes.is_empty()
        && sheet.charts.is_empty()
        && sheet.pictures.is_empty()
        && sheet.tables.is_empty()
        && sheet.cf.blocks.is_empty()
        && sheet.dv.is_empty()
        && sheet.rich.is_empty()
        && sheet.arrays.is_empty()
        && sheet.spill_shapes.is_empty()
        && !super::fresh::has_dynamic(sheet)
        && sheet.hyperlinks.is_empty()
        && sheet.textboxes.is_empty()
        && sheet.sparklines.is_empty()
        && sheet.scenarios.is_empty()
        && sheet.ignored_errors.is_empty()
        && sheet.protection.is_none()
        && sheet.tab_color.is_none()
        && sheet.freeze.is_none()
        && sheet.filter.is_none()
        && sheet.cols.is_empty()
        && sheet.rows.is_empty()
        && sheet.hidden_cols.is_empty()
        && sheet.hidden_rows.is_empty()
        && sheet.hidden_rows_user.is_empty()
        && sheet.row_levels.is_empty()
        && sheet.col_levels.is_empty()
        && !sheet.layout_dirty
        && !sheet.freeze_dirty
        && !sheet.filter_dirty
        && !sheet.page_dirty
        && !sheet.merges_dirty
        && !sheet.notes_dirty
        && sheet.iter().all(|(key, cell)| {
            key.row < crate::sync::MAX_ROWS
                && key.col < crate::sync::MAX_COLS
                && cell.formula.as_ref().is_none_or(|f| safe_xml_text(f))
                && match &cell.value {
                    Value::Number(n) => n.is_finite(),
                    Value::Text(s) => safe_xml_text(s),
                    Value::Error(crate::formula::ErrKind::Spill) => false,
                    _ => true,
                }
        })
}

fn contains_subslice_fast(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut pos = 0usize;
    while pos <= last_start {
        let Some(rel) = super::sheets::stream::simd_memchr(first, &haystack[pos..=last_start])
        else {
            return false;
        };
        let i = pos + rel;
        if &haystack[i..i + needle.len()] == needle {
            return true;
        }
        pos = i + 1;
    }
    false
}

fn sst_root_has_count_attrs(input: impl std::io::Read) -> Result<Option<bool>> {
    use std::io::Read as _;
    let mut head = Vec::with_capacity(1024);
    input.take(1024).read_to_end(&mut head)?;
    if super::sheets::utf16_encoding(&head).is_some() {
        return Ok(None);
    }
    let body = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&head);
    let Ok(s) = std::str::from_utf8(body) else {
        // Truncated multi-byte UTF-8 only happens after `<sst ...>`, trim trailing incomplete UTF-8.
        let valid_up_to = match std::str::from_utf8(body) {
            Ok(_) => body.len(),
            Err(e) => e.valid_up_to(),
        };
        if valid_up_to == 0 {
            return Ok(None);
        }
        let prefix = std::str::from_utf8(&body[..valid_up_to]).ok();
        let Some(prefix) = prefix else {
            return Ok(None);
        };
        return parse_sst_root_counts(prefix);
    };
    parse_sst_root_counts(s)
}

fn parse_sst_root_counts(prefix: &str) -> Result<Option<bool>> {
    let mut reader = Reader::from_str(prefix);
    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e) | Event::Empty(ref e)) => {
                if e.local_name().as_ref() != "sst" {
                    return Ok(None);
                }
                for a in e.attributes() {
                    let Ok(a) = a else {
                        return Ok(None);
                    };
                    if matches!(a.key.as_ref(), "count" | "uniqueCount") {
                        return Ok(Some(true));
                    }
                }
                return Ok(Some(false));
            }
            Ok(Event::Decl(_) | Event::Comment(_) | Event::PI(_) | Event::Text(_)) => {}
            _ => return Ok(None),
        }
    }
}

/// Reserve the model-based parallel rewrite for large batches of changed cells
/// (e.g. a formula chain or a bulk fill). A cached shell alone says nothing about
/// how many rows actually changed. Sparse edits preserve the original row XML.
fn use_parallel_rewrite(changes: &Changes, sheet: &Sheet) -> bool {
    let dirty = changes.dirty_count();
    if sheet.len() < 32_768 {
        dirty > 4_096
    } else {
        dirty.saturating_mul(10) >= sheet.len()
            || (dirty >= 16_384
                && super::save_parallelism(2) >= 4
                && sheet
                    .source_cells
                    .as_ref()
                    .is_some_and(|s| s.clean_shell.is_some()))
    }
}

fn extract_root_open_tag<'a>(header: &'a str, root_qname: &str) -> Option<&'a str> {
    let needle = format!("<{root_qname}");
    let bytes = header.as_bytes();
    let nb = needle.as_bytes();
    let mut pos = 0usize;
    while pos + nb.len() <= bytes.len() {
        let rel = super::sheets::stream::simd_memchr(b'<', &bytes[pos..])?;
        let start = pos + rel;
        if bytes[start..].starts_with(nb)
            && bytes
                .get(start + nb.len())
                .is_some_and(|b| *b == b'>' || b.is_ascii_whitespace())
        {
            let gt_rel = super::sheets::stream::simd_memchr(b'>', &bytes[start + nb.len()..])?;
            return Some(&header[start..=start + nb.len() + gt_rel]);
        }
        pos = start + 1;
    }
    None
}

fn patch_footer_cf_dv<'a>(
    header: &str,
    footer: &'a str,
    root_qname: &str,
    prefix: &str,
    cf_xml: Option<&str>,
    dv_xml: Option<&str>,
) -> Option<std::borrow::Cow<'a, str>> {
    if cf_xml.is_none() && dv_xml.is_none() {
        return Some(std::borrow::Cow::Borrowed(footer));
    }
    let root_open = extract_root_open_tag(header, root_qname)?;
    let mut cur = footer.to_owned();
    if let Some(cf) = cf_xml {
        cur = super::fresh::patch_footer_with(root_open, &cur, prefix, |xml| {
            crate::patch::insert_cf(xml, cf)
        })?;
    }
    if let Some(dv) = dv_xml {
        cur = super::fresh::patch_footer_with(root_open, &cur, prefix, |xml| {
            crate::patch::insert_dv(xml, dv)
        })?;
    }
    Some(std::borrow::Cow::Owned(cur))
}

struct SplicedSheetShell {
    header: Vec<u8>,
    footer: Vec<u8>,
    prefix: String,
    sheet_id: u64,
    next_shell: Arc<str>,
}

fn split_verified_shell(shell: &str, expected_prefix: Option<&str>) -> Option<(Vec<u8>, Vec<u8>, String)> {
    let (_, prefix) = extract_ws_prefix(shell)?;
    if let Some(exp) = expected_prefix
        && prefix != exp
    {
        return None;
    }
    if prefix.len() > 16 {
        return None;
    }
    let sd_empty = format!("<{prefix}sheetData/>");
    let sd_pos = shell.find(&sd_empty)?;
    if !super::fresh::verify_xml_document(shell.as_bytes(), Some("worksheet")) {
        return None;
    }
    Some((
        shell[..sd_pos].as_bytes().to_vec(),
        shell[sd_pos + sd_empty.len()..].as_bytes().to_vec(),
        prefix,
    ))
}

fn patch_shell_cf_dv(
    shell: &str,
    sheet_id: u64,
    cf_xml: Option<&str>,
    dv_xml: Option<&str>,
) -> Option<(SplicedSheetShell, Arc<str>)> {
    let (root_qname, prefix) = extract_ws_prefix(shell)?;
    if prefix.len() > 16 {
        return None;
    }
    let sd_empty = format!("<{prefix}sheetData/>");
    let sd_pos = shell.find(&sd_empty)?;
    let header = &shell[..sd_pos];
    let footer = &shell[sd_pos + sd_empty.len()..];
    let patched_footer = patch_footer_cf_dv(header, footer, root_qname, &prefix, cf_xml, dv_xml)?;
    let mut updated = String::with_capacity(header.len() + sd_empty.len() + patched_footer.len());
    updated.push_str(header);
    updated.push_str(&sd_empty);
    updated.push_str(&patched_footer);
    if !super::fresh::verify_xml_document(updated.as_bytes(), Some("worksheet")) {
        return None;
    }
    let next_shell: Arc<str> = Arc::from(updated);
    let splice = SplicedSheetShell {
        header: header.as_bytes().to_vec(),
        footer: patched_footer.as_bytes().to_vec(),
        prefix,
        sheet_id,
        next_shell: Arc::clone(&next_shell),
    };
    Some((splice, next_shell))
}

/// Replace `<worksheet>` header and footer while copying `<sheetData>...</sheetData>`
/// raw bytes verbatim in a single streaming pass (0 DOM parse, 0 full-sheet RAM buffer).
fn stream_splice_sheet_shell<R: Read, W: Write>(
    mut input: R,
    splice: &SplicedSheetShell,
    out: &mut W,
) -> Result<bool> {
    const MAX_HEADER_BYTES: usize = 4 * 1024 * 1024;
    let open_pat = format!("<{}sheetData", splice.prefix);
    let open_bytes = open_pat.as_bytes();
    let close_pat = format!("</{}sheetData>", splice.prefix);
    let close_bytes = close_pat.as_bytes();
    let keep_tail = close_bytes.len().saturating_sub(1);

    let mut read_buf = vec![0u8; 64 * 1024];
    let mut hdr_buf: Vec<u8> = Vec::with_capacity(8 * 1024);
    let mut tail: Vec<u8> = Vec::with_capacity(close_bytes.len() * 2);
    let mut checked_utf16 = false;

    #[derive(PartialEq, Eq)]
    enum Phase {
        FindOpen,
        CopyBody,
        Done,
    }
    let mut phase = Phase::FindOpen;

    let feed_body = |chunk: &[u8], tail: &mut Vec<u8>, out: &mut W| -> std::io::Result<bool> {
        if chunk.is_empty() {
            return Ok(false);
        }
        if chunk.len() < keep_tail {
            tail.extend_from_slice(chunk);
            if let Some(pos) = find_subslice(tail, close_bytes) {
                out.write_all(&tail[..pos + close_bytes.len()])?;
                tail.clear();
                return Ok(true);
            }
            if tail.len() > keep_tail {
                let emit = tail.len() - keep_tail;
                out.write_all(&tail[..emit])?;
                tail.drain(..emit);
            }
            return Ok(false);
        }
        if !tail.is_empty() {
            let mut bridge = [0u8; 64];
            let tlen = tail.len();
            let blen = tlen + keep_tail;
            if blen <= bridge.len() {
                bridge[..tlen].copy_from_slice(tail);
                bridge[tlen..blen].copy_from_slice(&chunk[..keep_tail]);
                if let Some(bpos) = find_subslice(&bridge[..blen], close_bytes) {
                    let end_in_chunk = bpos + close_bytes.len() - tlen;
                    out.write_all(tail)?;
                    out.write_all(&chunk[..end_in_chunk])?;
                    tail.clear();
                    return Ok(true);
                }
            }
            out.write_all(tail)?;
            tail.clear();
        }
        if let Some(pos) = find_subslice(chunk, close_bytes) {
            out.write_all(&chunk[..pos + close_bytes.len()])?;
            return Ok(true);
        }
        let emit = chunk.len() - keep_tail;
        out.write_all(&chunk[..emit])?;
        tail.extend_from_slice(&chunk[emit..]);
        Ok(false)
    };

    loop {
        let n = input.read(&mut read_buf)?;
        if n == 0 {
            break;
        }
        let chunk = &read_buf[..n];
        match phase {
            Phase::FindOpen => {
                if hdr_buf.len() + chunk.len() > MAX_HEADER_BYTES {
                    return Ok(false);
                }
                hdr_buf.extend_from_slice(chunk);
                if !checked_utf16 && hdr_buf.len() >= 2 {
                    checked_utf16 = true;
                    if super::sheets::utf16_encoding(&hdr_buf).is_some() {
                        return Ok(false);
                    }
                }
                let mut search = 0usize;
                while search + open_bytes.len() < hdr_buf.len() {
                    let Some(rel) = super::sheets::stream::simd_memchr(b'<', &hdr_buf[search..])
                    else {
                        break;
                    };
                    let pos = search + rel;
                    if hdr_buf[pos..].starts_with(b"<!--") {
                        if let Some(end_rel) = find_subslice(&hdr_buf[pos + 4..], b"-->") {
                            search = pos + 4 + end_rel + 3;
                            continue;
                        } else {
                            break;
                        }
                    }
                    if hdr_buf[pos..].starts_with(b"<![") {
                        return Ok(false);
                    }
                    if hdr_buf[pos..].starts_with(open_bytes)
                        && hdr_buf
                            .get(pos + open_bytes.len())
                            .is_some_and(|b| *b == b'>' || *b == b'/' || b.is_ascii_whitespace())
                    {
                        if let Some(gt_rel) =
                            super::sheets::stream::simd_memchr(b'>', &hdr_buf[pos + open_bytes.len()..])
                        {
                            let gt = pos + open_bytes.len() + gt_rel;
                            out.write_all(&splice.header)?;
                            out.write_all(&hdr_buf[pos..=gt])?;
                            if hdr_buf[gt - 1] == b'/' {
                                out.write_all(&splice.footer)?;
                                phase = Phase::Done;
                            } else {
                                let rem = &hdr_buf[gt + 1..];
                                if feed_body(rem, &mut tail, out)? {
                                    out.write_all(&splice.footer)?;
                                    phase = Phase::Done;
                                } else {
                                    phase = Phase::CopyBody;
                                }
                            }
                            hdr_buf.clear();
                            break;
                        } else {
                            break;
                        }
                    }
                    search = pos + 1;
                }
            }
            Phase::CopyBody => {
                if feed_body(chunk, &mut tail, out)? {
                    out.write_all(&splice.footer)?;
                    phase = Phase::Done;
                }
            }
            Phase::Done => break,
        }
    }
    Ok(phase == Phase::Done)
}

#[derive(PartialEq, Eq)]
enum FooterPatchPhase {
    Header,
    Body,
    Footer,
    Overflow,
}

/// Streaming passthrough wrapper that forwards `<worksheet>...<sheetData>...</sheetData>`
/// straight to `inner` without buffering `<sheetData>`, then patches CF/DV in the tiny footer.
struct FooterPatchWriter<'a, W: Write> {
    inner: &'a mut W,
    cf_xml: Option<&'a str>,
    dv_xml: Option<&'a str>,
    capture_header: bool,
    phase: FooterPatchPhase,
    hdr_buf: Vec<u8>,
    captured_header: Option<Vec<u8>>,
    root_qname: String,
    root_open_tag: String,
    prefix: String,
    close_pat: Vec<u8>,
    tail: Vec<u8>,
    footer_buf: Vec<u8>,
}

impl<'a, W: Write> FooterPatchWriter<'a, W> {
    const MAX_HEADER_BYTES: usize = 4 * 1024 * 1024;
    const MAX_FOOTER_BYTES: usize = 4 * 1024 * 1024;

    fn new(
        inner: &'a mut W,
        cf_xml: Option<&'a str>,
        dv_xml: Option<&'a str>,
        capture_header: bool,
    ) -> Self {
        Self {
            inner,
            cf_xml,
            dv_xml,
            capture_header,
            phase: FooterPatchPhase::Header,
            hdr_buf: Vec::with_capacity(4 * 1024),
            captured_header: None,
            root_qname: String::new(),
            root_open_tag: String::new(),
            prefix: String::new(),
            close_pat: Vec::new(),
            tail: Vec::new(),
            footer_buf: Vec::with_capacity(4 * 1024),
        }
    }

    fn feed_body_slice(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        if chunk.is_empty() || self.phase == FooterPatchPhase::Overflow {
            return Ok(());
        }
        let close_bytes = self.close_pat.as_slice();
        let keep_tail = close_bytes.len().saturating_sub(1);
        if chunk.len() < keep_tail {
            self.tail.extend_from_slice(chunk);
            if let Some(pos) = find_subslice(&self.tail, close_bytes) {
                let end = pos + close_bytes.len();
                self.inner.write_all(&self.tail[..end])?;
                self.push_footer(&self.tail[end..].to_vec());
                self.tail.clear();
                self.phase = FooterPatchPhase::Footer;
                return Ok(());
            }
            if self.tail.len() > keep_tail {
                let emit = self.tail.len() - keep_tail;
                self.inner.write_all(&self.tail[..emit])?;
                self.tail.drain(..emit);
            }
            return Ok(());
        }
        if !self.tail.is_empty() {
            let mut bridge = [0u8; 64];
            let tlen = self.tail.len();
            let blen = tlen + keep_tail;
            if blen <= bridge.len() {
                bridge[..tlen].copy_from_slice(&self.tail);
                bridge[tlen..blen].copy_from_slice(&chunk[..keep_tail]);
                if let Some(bpos) = find_subslice(&bridge[..blen], close_bytes) {
                    let end_in_chunk = bpos + close_bytes.len() - tlen;
                    self.inner.write_all(&self.tail)?;
                    self.inner.write_all(&chunk[..end_in_chunk])?;
                    self.tail.clear();
                    self.phase = FooterPatchPhase::Footer;
                    self.push_footer(&chunk[end_in_chunk..]);
                    return Ok(());
                }
            }
            self.inner.write_all(&self.tail)?;
            self.tail.clear();
        }
        if let Some(pos) = find_subslice(chunk, close_bytes) {
            let end = pos + close_bytes.len();
            self.inner.write_all(&chunk[..end])?;
            self.phase = FooterPatchPhase::Footer;
            self.push_footer(&chunk[end..]);
            return Ok(());
        }
        let emit = chunk.len() - keep_tail;
        self.inner.write_all(&chunk[..emit])?;
        self.tail.extend_from_slice(&chunk[emit..]);
        Ok(())
    }

    fn push_footer(&mut self, bytes: &[u8]) {
        if self.footer_buf.len() + bytes.len() > Self::MAX_FOOTER_BYTES {
            self.phase = FooterPatchPhase::Overflow;
            return;
        }
        self.footer_buf.extend_from_slice(bytes);
    }

    fn finish(self) -> Result<(bool, Option<Arc<str>>)> {
        if self.phase != FooterPatchPhase::Footer {
            return Ok((false, None));
        }
        let Ok(footer_str) = std::str::from_utf8(&self.footer_buf) else {
            return Ok((false, None));
        };
        let Some(patched_footer) = patch_footer_cf_dv(
            &self.root_open_tag,
            footer_str,
            &self.root_qname,
            &self.prefix,
            self.cf_xml,
            self.dv_xml,
        ) else {
            return Ok((false, None));
        };
        let sd_empty = format!("<{}sheetData/>", self.prefix);
        let updated_shell = if let Some(hdr_bytes) = self.captured_header
            && let Ok(hdr_str) = String::from_utf8(hdr_bytes)
        {
            let mut full =
                String::with_capacity(hdr_str.len() + sd_empty.len() + patched_footer.len());
            full.push_str(&hdr_str);
            full.push_str(&sd_empty);
            full.push_str(&patched_footer);
            if !super::fresh::verify_xml_document(full.as_bytes(), Some("worksheet")) {
                return Ok((false, None));
            }
            Some(Arc::from(full))
        } else {
            let mut mini = String::with_capacity(
                self.root_open_tag.len() + sd_empty.len() + patched_footer.len(),
            );
            mini.push_str(&self.root_open_tag);
            mini.push_str(&sd_empty);
            mini.push_str(&patched_footer);
            if !super::fresh::verify_xml_document(mini.as_bytes(), Some("worksheet")) {
                return Ok((false, None));
            }
            None
        };
        self.inner.write_all(patched_footer.as_bytes())?;
        Ok((true, updated_shell))
    }
}

impl<W: Write> Write for FooterPatchWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.phase {
            FooterPatchPhase::Header => {
                if self.hdr_buf.len() + buf.len() > Self::MAX_HEADER_BYTES {
                    self.phase = FooterPatchPhase::Overflow;
                    return Ok(buf.len());
                }
                self.hdr_buf.extend_from_slice(buf);
                if self.root_open_tag.is_empty() {
                    let prefix_str = match std::str::from_utf8(&self.hdr_buf) {
                        Ok(s) => s,
                        Err(e) if e.error_len().is_none() => {
                            match std::str::from_utf8(&self.hdr_buf[..e.valid_up_to()]) {
                                Ok(s) => s,
                                Err(_) => {
                                    self.phase = FooterPatchPhase::Overflow;
                                    return Ok(buf.len());
                                }
                            }
                        }
                        Err(_) => {
                            self.phase = FooterPatchPhase::Overflow;
                            return Ok(buf.len());
                        }
                    };
                    if let Some((rq, pref)) = extract_ws_prefix(prefix_str)
                        && pref.len() <= 16
                        && let Some(open_tag) = extract_root_open_tag(prefix_str, rq)
                    {
                        self.root_qname = rq.to_owned();
                        self.root_open_tag = open_tag.to_owned();
                        self.prefix = pref;
                        self.close_pat = format!("</{}sheetData>", self.prefix).into_bytes();
                    } else {
                        return Ok(buf.len());
                    }
                }
                let open_pat = format!("<{}sheetData", self.prefix);
                let open_bytes = open_pat.as_bytes();
                let mut search = 0usize;
                while search + open_bytes.len() < self.hdr_buf.len() {
                    let Some(rel) = super::sheets::stream::simd_memchr(b'<', &self.hdr_buf[search..])
                    else {
                        break;
                    };
                    let pos = search + rel;
                    if self.hdr_buf[pos..].starts_with(b"<!--") {
                        if let Some(end_rel) = find_subslice(&self.hdr_buf[pos + 4..], b"-->") {
                            search = pos + 4 + end_rel + 3;
                            continue;
                        } else {
                            break;
                        }
                    }
                    if self.hdr_buf[pos..].starts_with(b"<![") {
                        self.phase = FooterPatchPhase::Overflow;
                        return Ok(buf.len());
                    }
                    if self.hdr_buf[pos..].starts_with(open_bytes)
                        && self.hdr_buf
                            .get(pos + open_bytes.len())
                            .is_some_and(|b| *b == b'>' || *b == b'/' || b.is_ascii_whitespace())
                    {
                        if let Some(gt_rel) = super::sheets::stream::simd_memchr(
                            b'>',
                            &self.hdr_buf[pos + open_bytes.len()..],
                        ) {
                            let gt = pos + open_bytes.len() + gt_rel;
                            let hdr = std::mem::take(&mut self.hdr_buf);
                            if self.capture_header {
                                self.captured_header = Some(hdr[..pos].to_vec());
                            }
                            self.inner.write_all(&hdr[..=gt])?;
                            if hdr[gt - 1] == b'/' {
                                self.phase = FooterPatchPhase::Footer;
                                self.push_footer(&hdr[gt + 1..]);
                            } else {
                                self.phase = FooterPatchPhase::Body;
                                self.feed_body_slice(&hdr[gt + 1..])?;
                            }
                            break;
                        } else {
                            break;
                        }
                    }
                    search = pos + 1;
                }
            }
            FooterPatchPhase::Body => {
                self.feed_body_slice(buf)?;
            }
            FooterPatchPhase::Footer => {
                self.push_footer(buf);
            }
            FooterPatchPhase::Overflow => {}
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[allow(clippy::too_many_arguments)]
fn run_stream_worksheet_with_optional_footer<R: Read, W: Write>(
    entry: R,
    part: &str,
    out: &mut W,
    sheet: &Sheet,
    store: &Store,
    mut changes: Changes,
    changed_sst: &mut bool,
    verified_mode: bool,
    emitted_ok: &mut bool,
    capture_clean_shell: bool,
    updated_shell_out: &mut Option<Arc<str>>,
) -> Result<bool> {
    let cf_xml = changes.cf_xml.take();
    let dv_xml = changes.dv_xml.take();
    if cf_xml.is_none() && dv_xml.is_none() {
        return stream_supported(stream::xml_input(entry, part, |input| {
            if verified_mode {
                stream::worksheet_verified(input, out, sheet, store, changes, changed_sst, emitted_ok)
            } else {
                stream::worksheet(input, out, sheet, store, changes, changed_sst)
            }
        }));
    }
    let mut fpw = FooterPatchWriter::new(
        out,
        cf_xml.as_deref(),
        dv_xml.as_deref(),
        capture_clean_shell,
    );
    let supported = stream_supported(stream::xml_input(entry, part, |input| {
        if verified_mode {
            stream::worksheet_verified(
                input,
                &mut fpw,
                sheet,
                store,
                changes,
                changed_sst,
                emitted_ok,
            )
        } else {
            stream::worksheet(input, &mut fpw, sheet, store, changes, changed_sst)
        }
    }))?;
    if !supported {
        return Ok(false);
    }
    let (footer_ok, shell_opt) = fpw.finish()?;
    if !footer_ok {
        return Ok(false);
    }
    *updated_shell_out = shell_opt;
    Ok(true)
}

fn extract_ws_prefix(xml: &str) -> Option<(&str, String)> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim_start();
    let after_decl = if let Some(rest) = trimmed.strip_prefix("<?xml") {
        let end_decl = rest.find("?>")?;
        rest[end_decl + 2..].trim_start()
    } else {
        trimmed
    };
    let rest = after_decl.strip_prefix('<')?;
    let name_end = rest
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/')?;
    let root_qname = &rest[..name_end];
    if !rest
        .as_bytes()
        .get(name_end)
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
    {
        return None;
    }
    match root_qname.split_once(':') {
        Some((p, "worksheet")) if !p.is_empty() => Some((root_qname, format!("{p}:"))),
        None if root_qname == "worksheet" => Some((root_qname, String::new())),
        _ => None,
    }
}

fn is_non_canonical_numeric_v(v: &[u8]) -> bool {
    if v.is_empty() {
        return false;
    }
    let body = v.strip_prefix(b"-").unwrap_or(v);
    if body.is_empty() {
        return true;
    }
    if body[0] == b'+' {
        return true;
    }
    if body.len() >= 2 && body[0] == b'0' && body[1].is_ascii_digit() {
        return true;
    }
    if body.contains(&b'.')
        && !body.contains(&b'e')
        && !body.contains(&b'E')
        && matches!(body.last().copied(), Some(b'0' | b'.'))
    {
        return true;
    }
    false
}

/// For large canonical clean-shell sheets (`>= 4 MiB` uncompressed), regenerating
/// `<sheetData>` from the complete in-memory store across parallel bands eliminates
/// single-threaded full-file inflate + stream patching while preserving the exact
/// `<worksheet>` header/footer (`clean_shell`), SST `t="s"` indices, and original XFs.
/// Non-canonical row XML (single-quoted attributes, explicit `t="n"`, comments/CDATA,
/// trailing-zero numeric literals like `3.00`/`02.0`, missing `<?xml` or `<dimension`)
/// stays on the verbatim surgical stream-patch path.
fn can_parallel_rewrite_sparse_clean_sheet<R: std::io::Read + std::io::Seek>(
    zip: &mut ZipArchive<R>,
    part: &str,
    raw_uncomp: u64,
    sheet: &Sheet,
    sst_exists: bool,
) -> Result<bool> {
    // Full-grid parallel regeneration only beats 2-thread pipelined `stream::worksheet_verified`
    // when >= 4 worker threads are available (manual Ctrl+S); under bounded 2-thread autosave,
    // surgical stream-patch passthrough avoids regenerating & XML-checking 1M+ untouched cells.
    if super::save_parallelism(2) < 4 || raw_uncomp < 4 * 1024 * 1024 || sheet.len() < 32_768 {
        return Ok(false);
    }
    let Some(source) = sheet.source_cells.as_ref() else {
        return Ok(false);
    };
    let Some(cached_shell) = source.clean_shell.as_deref() else {
        return Ok(false);
    };
    if sst_exists && source.sst_arcs.is_none() {
        return Ok(false);
    }
    let trimmed = cached_shell.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with("<?xml") {
        return Ok(false);
    }
    let Some((_, prefix)) = extract_ws_prefix(cached_shell) else {
        return Ok(false);
    };
    let dim_needle = format!("<{prefix}dimension ");
    if !cached_shell.contains(&dim_needle) {
        return Ok(false);
    }
    let sd_empty = format!("<{prefix}sheetData/>");
    let Some(sd_shell_pos) = cached_shell.find(&sd_empty) else {
        return Ok(false);
    };
    // Peek only the header + first ~4 KiB of `<sheetData>` (~0.02 ms) without inflating
    // the full 45+ MiB worksheet stream.
    let peek_len = sd_shell_pos.saturating_add(4096).min(64 * 1024);
    let mut head = Vec::with_capacity(peek_len);
    {
        let entry = zip.by_name(part)?;
        entry.take(peek_len as u64).read_to_end(&mut head)?;
    }
    if super::sheets::utf16_encoding(&head).is_some() {
        return Ok(false);
    }
    let sd_open = format!("<{prefix}sheetData>");
    let Some(sd_pos) = head
        .windows(sd_open.len())
        .position(|w| w == sd_open.as_bytes())
    else {
        return Ok(false);
    };
    let sample = &head[sd_pos + sd_open.len()..];
    if sample.is_empty() {
        return Ok(false);
    }
    if contains_subslice_fast(sample, b"='")
        || contains_subslice_fast(sample, b"t=\"n\"")
        || contains_subslice_fast(sample, b"<!--")
        || contains_subslice_fast(sample, b"<![")
    {
        return Ok(false);
    }
    let v_open = format!("<{prefix}v>");
    let v_close = format!("</{prefix}v>");
    let c_open = format!("<{prefix}c ");
    let mut pos = 0usize;
    while let Some(rel) = sample[pos..]
        .windows(c_open.len())
        .position(|w| w == c_open.as_bytes())
    {
        let cs = pos + rel;
        let Some(gt_rel) = sample[cs..].iter().position(|&b| b == b'>') else {
            break;
        };
        let open_tag = &sample[cs..cs + gt_rel + 1];
        let next_pos = cs + gt_rel + 1;
        if open_tag.ends_with(b"/>") {
            pos = next_pos;
            continue;
        }
        if !contains_subslice_fast(open_tag, b" t=\"")
            && sample[next_pos..].starts_with(v_open.as_bytes())
        {
            let vs = next_pos + v_open.len();
            if let Some(ve_rel) = sample[vs..]
                .windows(v_close.len())
                .position(|w| w == v_close.as_bytes())
            {
                let v = &sample[vs..vs + ve_rel];
                if is_non_canonical_numeric_v(v) {
                    return Ok(false);
                }
                pos = vs + ve_rel + v_close.len();
                continue;
            }
        }
        pos = next_pos;
    }
    Ok(true)
}

/// Rewrite dense changes (or large canonical clean-shell sheets) in parallel,
/// preserving base `<worksheet>` header/footer verbatim while generating & deflating `<sheetData>`
/// across CPU cores via `fresh::write_sheet_parallel_zip_bands_with_orig_xf`.
#[allow(clippy::too_many_arguments)]
fn try_parallel_high_dirty_sheet<R: std::io::Read + std::io::Seek>(
    zip: &mut ZipArchive<R>,
    part: &str,
    raw_uncomp: u64,
    wb: &Workbook,
    sheet: &Sheet,
    changes: &Changes,
    sst_exists: bool,
    formula_names: &crate::FormulaNames,
    max_bands: usize,
) -> Result<Option<(super::fresh::PrecompressedEntry, Option<(u32, u64)>, bool, Option<Arc<str>>)>> {
    if wb.load_incomplete
        || sheet.source_needs_dom_repair
        || sheet.merges_dirty
        || sheet.rich_dirty
        || !changes.styles.rows.is_empty()
        || !changes.styles.cols.is_empty()
        || !changes.styles.dynamic.is_empty()
        || changes.layout.is_some()
        || changes.freeze_edit
        || changes.filter_xml.is_some()
        || changes.page_edit
        || !sheet.arrays.is_empty()
        || !sheet.declared_dynamic_formulas.is_empty()
        || !sheet.spill_shapes.is_empty()
        || !sheet.spilled.is_empty()
        || !sheet.rich.is_empty()
    {
        return Ok(None);
    }
    let dense = use_parallel_rewrite(changes, sheet);
    let sparse_clean = if dense {
        false
    } else {
        can_parallel_rewrite_sparse_clean_sheet(zip, part, raw_uncomp, sheet, sst_exists)?
    };
    if !dense && !sparse_clean || super::fresh::has_dynamic(sheet) {
        return Ok(None);
    }
    if sheet.has_formulas()
        && sheet.formula_cells().any(|(_, c)| {
            c.formula_ref().is_some_and(|fr| {
                let probe: &str = match fr {
                    crate::store::FormulaRef::Arc(a) => a.as_ref(),
                    crate::store::FormulaRef::Shared { template, .. } => template.master_arc().as_ref(),
                };
                super::fresh::xml_contains_group_function(probe)
            })
        })
    {
        return Ok(None);
    }

    let mut direct_xf: Vec<Option<u16>> = vec![Some(0)];
    let mut canonical_xf_vec: Vec<Option<u16>> = Vec::new();
    let mut style_unchanged_vec: Vec<bool> = Vec::new();
    let mut use_orig_xf_ctx = false;
    let has_any_styles = !sheet.styles.is_empty()
        || !sheet.row_styles.is_empty()
        || !sheet.col_styles.is_empty()
        || !changes.styles.updates.is_empty()
        || sheet
            .source_cells
            .as_ref()
            .is_some_and(|s| !s.styles.is_empty() || !s.row_styles.is_empty() || !s.col_styles.is_empty());
    if has_any_styles {
        let Some(source) = sheet.source_cells.as_ref() else {
            return Ok(None);
        };
        let Some(map) = source.style_map.as_ref() else {
            return Ok(None);
        };
        let n_styles = wb.styles.len().max(1);
        let unchanged_prefix = map.original.unchanged_prefix_len(&wb.styles);
        let all_old_unchanged = unchanged_prefix >= map.original.len();
        let is_sid_unchanged = |sid: u16| -> bool {
            let idx = usize::from(sid);
            if idx < unchanged_prefix {
                true
            } else if all_old_unchanged || idx >= map.original.len() {
                false
            } else {
                map.unchanged_slow(sid, &wb.styles)
            }
        };
        direct_xf.resize(n_styles, None);
        direct_xf[0] = Some(0);
        let mut any_ambiguous = false;
        let mut zero_ambiguous = false;
        for (&sid, &opt) in &map.origin_only {
            if map.xfs.get(&sid).copied().flatten() != opt || opt.is_none() {
                if sid == 0 {
                    zero_ambiguous = true;
                }
                any_ambiguous = true;
            }
        }
        for (&sid, &opt) in &map.xfs {
            if map.origin_only_conflicts_with(sid) || map.is_derived(sid) {
                if sid == 0 {
                    zero_ambiguous = true;
                }
                any_ambiguous = true;
                continue;
            }
            let Some(xf) = opt else {
                if sid == 0 {
                    zero_ambiguous = true;
                }
                any_ambiguous = true;
                continue;
            };
            if !is_sid_unchanged(sid) {
                if sid == 0 {
                    zero_ambiguous = true;
                }
                any_ambiguous = true;
                continue;
            }
            let idx = usize::from(sid);
            if idx >= direct_xf.len() {
                direct_xf.resize(idx + 1, None);
            }
            direct_xf[idx] = Some(xf);
        }
        if zero_ambiguous {
            direct_xf[0] = None;
        }
        let all_style_edits_covered = sheet
            .style_edits
            .iter()
            .all(|key| changes.styles.updates.contains_key(&key));
        let styles_consistent = if changes.styles.updates.is_empty() {
            sheet.styles == source.styles
        } else {
            sheet.styles_dirty || !sheet.style_edits.is_empty()
        };
        let axis_styles_direct = sheet
            .row_styles
            .span_style_ids()
            .chain(sheet.col_styles.span_style_ids())
            .all(|sid| direct_xf.get(usize::from(sid)).copied().flatten().is_some());
        let can_orig_xf = source.non_canonical_xfs.is_some()
            && axis_styles_direct
            && all_style_edits_covered
            && styles_consistent;
        if !changes.styles.updates.is_empty() {
            if !can_orig_xf {
                return Ok(None);
            }
            use_orig_xf_ctx = true;
        }
        if zero_ambiguous || direct_xf[0] != Some(0) {
            if !can_orig_xf {
                return Ok(None);
            }
            use_orig_xf_ctx = true;
        }
        if use_orig_xf_ctx || any_ambiguous || map.xfs.len() < wb.styles.len() {
            if can_orig_xf {
                canonical_xf_vec.resize(n_styles, None);
                style_unchanged_vec.resize(n_styles, false);
                for sid in 0..n_styles as u16 {
                    let unch = is_sid_unchanged(sid) && !map.origin_only_conflicts_with(sid);
                    style_unchanged_vec[usize::from(sid)] = unch;
                    canonical_xf_vec[usize::from(sid)] =
                        unch.then(|| map.canonical_xfs.get(&sid).copied()).flatten();
                }
                let mut missing = false;
                for (key, &sid) in sheet.styles.iter() {
                    let idx = usize::from(sid);
                    let ok = direct_xf.get(idx).copied().flatten().is_some()
                        || (style_unchanged_vec.get(idx).copied().unwrap_or(false)
                            && (sid == 0
                                || canonical_xf_vec.get(idx).copied().flatten().is_some()))
                        || changes.styles.updates.contains_key(&key);
                    if !ok {
                        missing = true;
                        break;
                    }
                }
                if missing {
                    return Ok(None);
                }
                use_orig_xf_ctx = true;
            } else {
                // Only decline if THIS sheet actually references an ambiguous/unmapped style ID.
                for sid in sheet
                    .row_styles
                    .span_style_ids()
                    .chain(sheet.col_styles.span_style_ids())
                {
                    if direct_xf.get(usize::from(sid)).copied().flatten().is_none() {
                        return Ok(None);
                    }
                }
                for (_, &sid) in sheet.styles.iter() {
                    if direct_xf.get(usize::from(sid)).copied().flatten().is_none() {
                        return Ok(None);
                    }
                }
            }
        }
    }
    let orig_xf_ctx = if use_orig_xf_ctx {
        let source = sheet.source_cells.as_ref().unwrap();
        Some(super::fresh::OrigXfContext {
            base_styles: &source.styles,
            non_canonical_xfs: source.non_canonical_xfs.as_deref().unwrap(),
            canonical_xf: &canonical_xf_vec,
            style_unchanged: &style_unchanged_vec,
            style_edits: &sheet.style_edits,
            xf_overrides: (!changes.styles.updates.is_empty()).then_some(&changes.styles.updates),
        })
    } else {
        None
    };

    // Build SST reverse-lookup once when `source.sst_arcs` is available so both the
    // zero-decompression `clean_shell` path and the decompressed fallback path keep
    // unchanged text cells as compact `<c t="s"><v>idx</v></c>` instead of bloating
    // into `<is><t>...</t></is>`.
    let mut str_map: super::fresh::FxHashMap<&str, u32> = super::fresh::FxHashMap::default();
    let mut ptr_map: super::fresh::FxHashMap<(usize, usize), u32> =
        super::fresh::FxHashMap::default();
    let sst_arcs = sheet
        .source_cells
        .as_ref()
        .and_then(|s| s.sst_arcs.as_deref());
    let sst_lookup = if let Some(arcs) = sst_arcs {
        str_map.reserve(arcs.len());
        ptr_map.reserve(arcs.len());
        for (idx, arc) in arcs.iter().enumerate() {
            let id = idx as u32;
            ptr_map.insert((arc.as_ptr() as usize, arc.len()), id);
            str_map.entry(arc.as_ref()).or_insert(id);
        }
        Some(super::fresh::SheetSstLookup::from_fx_maps(&str_map, &ptr_map))
    } else {
        None
    };

    // Zero-decompression fast path when `load_diag` captured a verified clean `<worksheet>` shell!
    if let Some(source) = sheet.source_cells.as_ref()
        && let Some(cached_shell) = source.clean_shell.as_deref()
        && let Some((root_qname, prefix)) = extract_ws_prefix(cached_shell)
    {
        let sd_empty = format!("<{prefix}sheetData/>");
        if let Some(sd_pos) = cached_shell.find(&sd_empty) {
            let header = &cached_shell[..sd_pos];
            let raw_footer = &cached_shell[sd_pos + sd_empty.len()..];
            let Some(footer) = patch_footer_cf_dv(
                header,
                raw_footer,
                root_qname,
                &prefix,
                changes.cf_xml.as_deref(),
                changes.dv_xml.as_deref(),
            ) else {
                return Ok(None);
            };
            let updated_header = super::fresh::update_dimension_in_header(
                header,
                root_qname,
                super::fresh::sheet_styled_bounds(sheet),
            );
            let mut shell =
                String::with_capacity(updated_header.len() + sd_empty.len() + footer.len());
            shell.push_str(&updated_header);
            shell.push_str(&sd_empty);
            shell.push_str(&footer);

            let used_sst_before = sst_exists
                && if sst_arcs.is_some() {
                    changes.any_text_changed
                } else {
                    true
                };
            let Some((entry, sig)) = super::fresh::write_sheet_parallel_zip_bands_with_orig_xf(
                part,
                &shell,
                sheet,
                sst_lookup,
                &direct_xf,
                orig_xf_ctx.as_ref(),
                formula_names,
                max_bands,
                None,
                sheet.col_styles_dirty,
            )?
            else {
                return Ok(None);
            };
            let updated_shell = (sig.is_some()
                && (changes.cf_xml.is_some() || changes.dv_xml.is_some())
                && !(sheet.col_styles_dirty && !sheet.col_styles.is_empty()))
                .then(|| Arc::from(shell));
            return Ok(Some((entry, sig, used_sst_before, updated_shell)));
        }
    }

    if sparse_clean {
        // Sparse edits must never fall through to full-file base XML decompression.
        return Ok(None);
    }

    let base_xml = super::read_zip_text(zip, part)?;
    let Some((root_qname, prefix)) = extract_ws_prefix(&base_xml) else {
        return Ok(None);
    };
    let sd_open = format!("<{prefix}sheetData");
    let sd_open_bytes = sd_open.as_bytes();
    let sd_empty = format!("<{prefix}sheetData/>");
    let sd_close = format!("</{prefix}sheetData>");

    let bytes = base_xml.as_bytes();
    let Some(sd_rel) = ({
        let mut search = 0usize;
        let mut found = None;
        while search + sd_open_bytes.len() <= bytes.len() {
            let Some(rel) = super::sheets::stream::simd_memchr(b'<', &bytes[search..]) else {
                break;
            };
            let pos = search + rel;
            if bytes[pos..].starts_with(sd_open_bytes)
                && bytes
                    .get(pos + sd_open_bytes.len())
                    .is_some_and(|b| *b == b'>' || *b == b'/' || b.is_ascii_whitespace())
            {
                found = Some(pos);
                break;
            }
            search = pos + 1;
        }
        found
    }) else {
        return Ok(None);
    };
    let Some(gt_rel) = super::sheets::stream::simd_memchr(b'>', &bytes[sd_rel + sd_open_bytes.len()..]) else {
        return Ok(None);
    };
    let sd_gt = sd_rel + sd_open_bytes.len() + gt_rel;
    let header = &base_xml[..sd_rel];
    let (data_inner, footer) = if bytes[sd_gt - 1] == b'/' {
        (&[][..], &base_xml[sd_gt + 1..])
    } else {
        let Some(close_pos) = base_xml.rfind(&sd_close) else {
            return Ok(None);
        };
        if close_pos < sd_gt + 1 {
            return Ok(None);
        }
        (
            &bytes[sd_gt + 1..close_pos],
            &base_xml[close_pos + sd_close.len()..],
        )
    };

    // Reject unmodeled `<row>` / `<c>` attributes if present in base `<sheetData>`.
    if contains_subslice_fast(data_inner, b"dataTable")
        || contains_subslice_fast(data_inner, b"vm=")
        || contains_subslice_fast(data_inner, b"cm=")
        || contains_subslice_fast(data_inner, b"ph=")
        || contains_subslice_fast(data_inner, b"collapsed=")
        || contains_subslice_fast(data_inner, b"thickTop=")
        || contains_subslice_fast(data_inner, b"thickBot=")
        || (sheet.rows.is_empty() && contains_subslice_fast(data_inner, b"ht="))
        || (sheet.hidden_rows.is_empty() && contains_subslice_fast(data_inner, b"hidden="))
        || (sheet.row_levels.is_empty() && contains_subslice_fast(data_inner, b"outlineLevel="))
    {
        return Ok(None);
    }

    let used_sst_before = sst_exists
        && if sst_arcs.is_some() {
            changes.any_text_changed || contains_subslice_fast(data_inner, b"inlineStr")
        } else {
            contains_subslice_fast(data_inner, b"t=\"s\"")
        };
    let Some(patched_footer) = patch_footer_cf_dv(
        header,
        footer,
        root_qname,
        &prefix,
        changes.cf_xml.as_deref(),
        changes.dv_xml.as_deref(),
    ) else {
        return Ok(None);
    };
    let updated_header = super::fresh::update_dimension_in_header(
        header,
        root_qname,
        super::fresh::sheet_styled_bounds(sheet),
    );
    let mut shell =
        String::with_capacity(updated_header.len() + sd_empty.len() + patched_footer.len());
    shell.push_str(&updated_header);
    shell.push_str(&sd_empty);
    shell.push_str(&patched_footer);

    let Some((entry, sig)) = super::fresh::write_sheet_parallel_zip_bands_with_orig_xf(
        part,
        &shell,
        sheet,
        sst_lookup,
        &direct_xf,
        orig_xf_ctx.as_ref(),
        formula_names,
        max_bands,
        None,
        sheet.col_styles_dirty,
    )?
    else {
        return Ok(None);
    };
    Ok(Some((entry, sig, used_sst_before, None)))
}

pub(super) fn write_with_style_receipt(
    base: &Path, target: &Path, wb: &Workbook, saved_styles: &mut Option<SavedStyles>,
) -> Result<DeltaSummary> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    write_delta_core(
        || Ok(ZipArchive::new(File::open(base)?)?),
        |zip, part, sheet| crate::notes::edited_parts(zip, part, sheet),
        Some(base),
        Some(dir),
        wb,
        saved_styles,
        || {
            let (file, tp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
            Ok((BufWriter::with_capacity(256 * 1024, file), tp))
        },
        |mut writer, tp| {
            writer.flush()?;
            drop(writer);
            crate::patch::persist_staged(tp, target)?;
            Ok(())
        },
    )
}

/// Apply a worksheet/style delta directly from in-memory base ZIP bytes into an in-memory ZIP buffer,
/// eliminating plaintext temp-file writes and antivirus re-scans during encrypted workbook saves.
pub(super) fn write_to_memory(
    base_bytes: &[u8],
    wb: &Workbook,
    saved_styles: &mut Option<SavedStyles>,
    out_bytes: &mut Vec<u8>,
) -> Result<DeltaSummary> {
    let cap = base_bytes.len().saturating_add(4096);
    write_delta_core(
        || Ok(ZipArchive::new(std::io::Cursor::new(base_bytes))?),
        |_, _, _| Ok(None),
        None,
        None,
        wb,
        saved_styles,
        || Ok((std::io::Cursor::new(Vec::with_capacity(cap)), ())),
        |cursor, ()| {
            *out_bytes = cursor.into_inner();
            Ok(())
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn write_delta_core<R, W, S, FOpen, FNotes, FMake, FFinish>(
    open_zip: FOpen,
    mut edit_notes: FNotes,
    base_path: Option<&Path>,
    temp_dir: Option<&Path>,
    wb: &Workbook,
    saved_styles: &mut Option<SavedStyles>,
    make_writer: FMake,
    finish_writer: FFinish,
) -> Result<DeltaSummary>
where
    R: Read + Seek,
    W: Write + Seek,
    FOpen: Fn() -> Result<ZipArchive<R>> + Sync,
    FNotes: FnMut(&mut ZipArchive<R>, &str, &Sheet) -> Result<Option<HashMap<String, Vec<u8>>>>,
    FMake: FnOnce() -> Result<(W, S)>,
    FFinish: FnOnce(W, S) -> Result<()>,
{
    let mut zip = open_zip()?;
    check_note_sources(&mut zip, wb)?;
    let mut sheets: HashMap<String, (&Sheet, &SourceCells, Changes)> = HashMap::new();
    let mut new_plain_sheets: HashMap<String, &Sheet> = HashMap::new();
    let mut parts = PackageParts::new();
    let mut extra_new_parts: HashMap<String, Vec<u8>> = HashMap::new();
    let mut patched_sheet_bytes: HashMap<String, (Vec<u8>, Option<(u64, Arc<str>)>)> =
        HashMap::new();
    let mut updated_clean_shells: HashMap<u64, ((u32, u64), Arc<str>)> = HashMap::new();
    let mut cf_dv_only_sheets: Vec<(&Sheet, String)> = Vec::new();
    let mut fallback_note_sheets: Vec<(&Sheet, String)> = Vec::new();
    let mut formula_changed = false;
    let mut need_new_metadata = false;
    let mut patched_metadata: Option<(String, u32, String, bool)> = None;
    let mut need_patched_metadata = false;
    let mut any_layout = false;
    let mut any_freeze = false;
    let mut any_filter = false;
    let mut any_page = false;
    let mut handled_note_sheets: HashSet<u64> = HashSet::new();
    let mut handled_cf_sheets: HashSet<u64> = HashSet::new();
    let mut handled_dv_sheets: HashSet<u64> = HashSet::new();
    let mut style_xf_updates: HashMap<u64, HashMap<CellRef, Option<u16>>> = HashMap::new();
    let sst = signature(&mut zip, "xl/sharedStrings.xml");
    let style_part = signature(&mut zip, "xl/styles.xml");
    let formula_names = crate::collect_formula_names(wb);
    if crate::workbook_has_rewritten_table_formulas(wb, &formula_names) {
        return Ok(DeltaSummary::default());
    }
    let style_xml = std::cell::OnceCell::new();
    let dynamic = std::cell::OnceCell::new();
    let mut base_targets: Option<HashMap<String, String>> = None;
    let mut changed_xfs = None;
    let mut base_map = None;
    for sheet in &wb.sheets {
        let cell_or_meta_dirty = sheet.cell_data_needs_save()
            || sheet.styles_dirty
            || sheet.row_styles_dirty
            || sheet.col_styles_dirty
            || !sheet.style_edits.is_empty()
            || sheet.merges_dirty
            || sheet.notes_dirty
            || sheet.rich_dirty;
        let aux_dirty = sheet.layout_dirty
            || sheet.freeze_dirty
            || sheet.filter_dirty
            || sheet.page_dirty
            || sheet.cf_dirty
            || sheet.dv_dirty;
        if !cell_or_meta_dirty && !aux_dirty {
            continue;
        }
        let (Some(part), Some(source)) = (&sheet.source_part, &sheet.source_cells) else {
            if sheet.source_part.is_none()
                && sheet.source_cells.is_none()
                && !wb.pivots.iter().any(|p| p.modified || p.imported_part.is_none())
                && wb.pivots_removed_parts.is_empty()
                && plain_new_sheet_supported(sheet)
            {
                let targets = match &base_targets {
                    Some(t) => t,
                    None => {
                        let book = super::read_zip_text(&mut zip, "xl/workbook.xml").ok();
                        let rels = super::read_zip_text(&mut zip, "xl/_rels/workbook.xml.rels").ok();
                        let map = crate::patch::sheet_targets_xml(book.as_deref(), rels.as_deref());
                        base_targets.insert(map)
                    }
                };
                let Some(part) = targets.get(&sheet.name).cloned() else {
                    return Ok(DeltaSummary::default());
                };
                let placeholder = super::read_zip_text(&mut zip, &part).ok();
                if placeholder
                    .as_deref()
                    .is_some_and(|xml| xml.ends_with("<sheetData/></worksheet>"))
                {
                    formula_changed |= sheet.has_formulas();
                    if new_plain_sheets.insert(part, sheet).is_some() {
                        return Ok(DeltaSummary::default());
                    }
                    continue;
                }
            }
            return Ok(DeltaSummary::default());
        };
        if sheet.source_needs_dom_repair
            && (sheet.row_styles_dirty || sheet.col_styles_dirty || sheet.layout_dirty || sheet.filter_dirty)
        {
            return Ok(DeltaSummary::default());
        }
        if signature(&mut zip, part) != Some(source.signature)
            || source.strings != sst
            || ((sheet.styles_dirty || sheet.row_styles_dirty || sheet.col_styles_dirty || !sheet.row_styles.is_empty() || !sheet.col_styles.is_empty() || !sheet.style_edits.is_empty())
                && source.style_part != style_part)
        {
            return Ok(DeltaSummary::default());
        }
        let has_live_dynamic = super::fresh::has_dynamic(sheet);
        let mut sheet_wants_new_meta = false;
        let mut sheet_wants_patched_meta = false;
        let edit_dynamic = if source.spill_shapes.is_empty() && !has_live_dynamic {
            None
        } else {
            match *dynamic.get_or_init(|| super::dynamic::editable(&mut zip)) {
                Some(cm) => Some(cm),
                None if source.spill_shapes.is_empty() && has_live_dynamic => {
                    let rels_xml = super::read_zip_text(&mut zip, super::dynamic::RELS).ok();
                    let rel_meta_part = rels_xml
                        .as_deref()
                        .and_then(super::dynamic::part_path_from_rels);
                    let existing_meta_part = rel_meta_part.clone().or_else(|| {
                        (zip.index_for_name(super::dynamic::PART).is_some())
                            .then(|| super::dynamic::PART.to_owned())
                    });
                    if let Some(meta_part) = existing_meta_part {
                        if patched_metadata.is_none()
                            && let Ok(mut meta_xml) = super::read_zip_text(&mut zip, &meta_part)
                            && let Ok(cm) = super::dynamic::ensure_dynamic_metadata(&mut meta_xml)
                        {
                            let declare_rel = meta_part == super::dynamic::PART
                                && rel_meta_part.is_none();
                            patched_metadata = Some((meta_part, cm, meta_xml, declare_rel));
                        }
                        if let Some((_, cm, _, _)) = patched_metadata.as_ref() {
                            sheet_wants_patched_meta = true;
                            Some(*cm)
                        } else {
                            None
                        }
                    } else {
                        sheet_wants_new_meta = true;
                        Some(1)
                    }
                }
                None => None,
            }
        };
        let Some(mut changes) = coordinates(sheet, source, &wb.styles, edit_dynamic, |raw, old, id| {
            if changed_xfs.is_none() {
                let xml = style_xml.get_or_init(|| super::read_zip_text(&mut zip, "xl/styles.xml").ok());
                changed_xfs = Some(font_delta::Styles::new(xml.as_deref()?)?);
            }
            changed_xfs.as_mut()?.resolve(raw, old, id, &wb.styles)
        }) else {
            return Ok(DeltaSummary::default());
        };
        changes.styles.formula_names = formula_names.clone();
        if sheet_wants_new_meta
            && changes.styles.dynamic.values().any(|(_, after)| after.is_some())
        {
            need_new_metadata = true;
        }
        if sheet_wants_patched_meta
            && changes.styles.dynamic.values().any(|(_, after)| after.is_some())
        {
            need_patched_metadata = true;
        }
        if sheet.layout_dirty || sheet.filter_dirty {
            let diff = crate::patch::layout_xml::Changes::diff_from_sheet(sheet, &source.layout);
            if !diff.rows.is_empty() || !diff.cols.is_empty() {
                changes.layout = Some(diff);
            }
            if sheet.layout_dirty {
                any_layout = true;
            }
        }
        if sheet.freeze_dirty {
            changes.freeze_edit = true;
            any_freeze = true;
        }
        if sheet.filter_dirty && super::worksheet_filter(sheet).is_none_or(|f| !f.has_any_color_filter()) {
            changes.filter_xml = Some(super::filter_xml_for_sheet(sheet));
            any_filter = true;
        }
        if sheet.page_dirty {
            changes.page_edit = true;
            any_page = true;
        }
        if !changes.styles.sources.is_empty() || changes.styles.derived_axis {
            let Some(map) = &source.style_map else { return Ok(DeltaSummary::default()); };
            if let Some(prior) = &base_map {
                if !Arc::ptr_eq(prior, map) { return Ok(DeltaSummary::default()); }
            } else { base_map = Some(map.clone()); }
        }
        let mut note_fallback_needed = false;
        if sheet.notes_dirty {
            if let Some(notes) = edit_notes(&mut zip, part, sheet)? {
                for (name, data) in notes {
                    if parts.insert(name, data).is_some() {
                        return Ok(DeltaSummary::default());
                    }
                }
                handled_note_sheets.insert(sheet.identity);
            } else {
                note_fallback_needed = true;
            }
        }
        formula_changed |= changes.formula_changed;
        let has_sheet_work = changes.dirty_count() > 0
            || sheet.merges_dirty
            || !changes.styles.rows.is_empty()
            || !changes.styles.cols.is_empty()
            || changes.layout.is_some()
            || changes.freeze_edit
            || changes.filter_xml.is_some()
            || changes.page_edit;
        if has_sheet_work {
            if note_fallback_needed {
                return Ok(DeltaSummary::default());
            }
            if source.non_canonical_xfs.is_some()
                && !changes.styles.updates.is_empty()
                && changes.styles.rows.is_empty()
                && changes.styles.cols.is_empty()
            {
                style_xf_updates.insert(sheet.identity, changes.styles.updates.clone());
            }
            if sheets
                .insert(part.clone(), (sheet, source, changes))
                .is_some()
            {
                return Ok(DeltaSummary::default());
            }
        } else {
            if (sheet.cf_dirty || sheet.dv_dirty) && base_path.is_some() {
                cf_dv_only_sheets.push((sheet, part.clone()));
            }
            if note_fallback_needed
                && base_path.is_some()
                && !sheet.threads_dirty
                && sheet.threads.is_empty()
            {
                fallback_note_sheets.push((sheet, part.clone()));
            }
        }
    }
    let mut trusted_parts: HashMap<String, (u32, u64)> = HashMap::new();
    let mut updated_map = None;
    let mut updated_styles_sig: Option<Signature> = None;
    if let Some((xml, additions)) = changed_xfs.and_then(font_delta::Styles::finish) {
        let Some(old) = base_map else { return Ok(DeltaSummary::default()); };
        let prefix = old.original.unchanged_prefix_len(&wb.styles);
        let old_len = old.original.len();
        let all_old_unchanged = prefix >= old_len;
        let mut mapped = old.xfs.clone();
        let mut derived_from = old.derived_from.clone();
        let mut canonical_xfs = old.canonical_xfs.clone();
        let origin_only;
        if all_old_unchanged && old.canonical_xfs.len() >= old.xfs.len() {
            // Fast path: all prior styles are unchanged; skip O(N) retain/re-hash scans
            // across thousands of untouched styles and update only the appended additions.
            let mut added_ids: Vec<u16> = Vec::with_capacity(additions.len());
            for (base, id, xf) in additions {
                derived_from
                    .entry(id)
                    .and_modify(|origin| {
                        if *origin != Some(base) {
                            *origin = None;
                        }
                    })
                    .or_insert(Some(base));
                mapped
                    .entry(id)
                    .and_modify(|entry| {
                        if *entry != Some(xf) {
                            *entry = None;
                        }
                    })
                    .or_insert(Some(xf));
                added_ids.push(id);
            }
            for id in added_ids {
                if let Some(Some(xf)) = mapped.get(&id).copied() {
                    canonical_xfs.entry(id).or_insert(xf);
                }
            }
            origin_only = old.origin_only.clone();
        } else {
            let mut unchanged_cache: Vec<u8> = if all_old_unchanged {
                Vec::new()
            } else {
                vec![0; old_len]
            };
            let mut is_unchanged = |id: u16| -> bool {
                let idx = usize::from(id);
                if idx < prefix {
                    return true;
                }
                if all_old_unchanged || idx >= old_len {
                    return false;
                }
                let slot = &mut unchanged_cache[idx];
                if *slot == 0 {
                    *slot = if old.unchanged_slow(id, &wb.styles) { 2 } else { 1 };
                }
                *slot == 2
            };
            if !all_old_unchanged {
                mapped.retain(|&id, value| value.is_none() || is_unchanged(id));
            }
            for (base, id, xf) in additions {
                derived_from
                    .entry(id)
                    .and_modify(|origin| {
                        if *origin != Some(base) {
                            *origin = None;
                        }
                    })
                    .or_insert(Some(base));
                mapped
                    .entry(id)
                    .and_modify(|entry| {
                        if *entry != Some(xf) {
                            *entry = None;
                        }
                    })
                    .or_insert(Some(xf));
            }
            origin_only = if all_old_unchanged {
                old.origin_only.clone()
            } else {
                old.origin_only
                    .iter()
                    .filter(|(id, _)| is_unchanged(**id))
                    .map(|(&id, &origin)| (id, origin))
                    .collect()
            };
            if !all_old_unchanged {
                canonical_xfs.retain(|&id, _| is_unchanged(id));
            }
            for (&id, &opt) in &mapped {
                if let Some(xf) = opt {
                    canonical_xfs.entry(id).or_insert(xf);
                }
            }
        }
        updated_map = Some(Arc::new(StyleMap { xfs: mapped, canonical_xfs, derived_from, origin_only, original: wb.styles.clone() }));
        let style_bytes = xml.into_bytes();
        let mut crc = flate2::Crc::new();
        crc.update(&style_bytes);
        let sig = (crc.sum(), style_bytes.len() as u64);
        updated_styles_sig = Some(sig);
        trusted_parts.insert("xl/styles.xml".to_owned(), sig);
        parts.insert("xl/styles.xml".to_owned(), style_bytes);
    }
    let mut deleted = HashSet::new();
    let mut spliced_sheet_shells: HashMap<String, SplicedSheetShell> = HashMap::new();
    // Unified single-pass CF / DV metadata folding for BOTH unmodified-grid sheets (`cf_dv_only_sheets`)
    // AND edited sheets (`sheets`, e.g. mixed cell/layout + CF/DV saves like `InsertRows` on a CF sheet!).
    let any_sheet_cf_dv = !cf_dv_only_sheets.is_empty()
        || sheets.values().any(|(s, _, _)| s.cf_dirty || s.dv_dirty);
    if any_sheet_cf_dv
        && let Some(base) = base_path
    {
        let has_table_color_filter = wb.sheets.iter().any(|s| {
            (s.tables_dirty || s.filter_dirty)
                && s.tables.iter().any(|t| {
                    t.filter_range()
                        .and_then(|r| s.filter_for_range(r))
                        .is_some_and(|f| f.has_any_color_filter())
                })
        });
        let cf_dirty_total = wb.sheets.iter().filter(|s| s.cf_dirty).count();
        let cf_covered_count = cf_dv_only_sheets.iter().filter(|(s, _)| s.cf_dirty).count()
            + sheets.values().filter(|(s, _, _)| s.cf_dirty).count();
        let can_do_cf = cf_covered_count > 0
            && cf_covered_count == cf_dirty_total
            && !has_table_color_filter
            && zip.index_for_name("xl/styles.xml").is_some();
        let mut dxfs = Vec::new();
        let mut saved_dxfs = 0usize;
        let mut dxf_maps: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut styles_xml_for_dxf: Option<String> = None;
        let mut cf_ready = false;
        if can_do_cf {
            let s_bytes = match parts.get("xl/styles.xml") {
                Some(b) => Some(b.clone()),
                None => zip.by_name("xl/styles.xml").ok().and_then(|mut e| {
                    crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_META_PART_BYTES).ok()
                }),
            };
            if let Some(sb) = s_bytes
                && let Ok(s_xml) = super::patch_xml_text(&sb, "xl/styles.xml")
            {
                let theme = crate::style_theme::load(base, &[]);
                dxfs = crate::cf::parse_dxfs_with_theme(&s_xml, &theme);
                saved_dxfs = dxfs.len();
                for sheet in cf_dv_only_sheets
                    .iter()
                    .map(|(s, _)| *s)
                    .chain(sheets.values().map(|(s, _, _)| *s))
                {
                    if !sheet.cf_dirty {
                        continue;
                    }
                    let mut map = Vec::with_capacity(sheet.cf.dxfs.len());
                    for (i, d) in sheet.cf.dxfs.iter().enumerate() {
                        if dxfs.get(i) == Some(d) {
                            map.push(i);
                        } else if let Some(pos) = dxfs.iter().position(|x| x == d) {
                            map.push(pos);
                        } else {
                            let pos = dxfs.len();
                            dxfs.push(d.clone());
                            map.push(pos);
                        }
                    }
                    dxf_maps.insert(sheet.identity, map);
                }
                styles_xml_for_dxf = Some(s_xml.into_owned());
                cf_ready = true;
            }
        }
        let mut styles_dxf_ok = true;
        if cf_ready && dxfs.len() > saved_dxfs {
            if let Some(s_xml) = styles_xml_for_dxf.as_deref() {
                let edited_res = if saved_dxfs == 0 {
                    Ok(crate::patch::replace_dxfs(s_xml, &dxfs))
                } else {
                    crate::patch::append_dxfs(s_xml, saved_dxfs, &dxfs[saved_dxfs..])
                };
                match edited_res {
                    Ok(edited) if edited != s_xml => {
                        let style_bytes = edited.into_bytes();
                        let mut crc = flate2::Crc::new();
                        crc.update(&style_bytes);
                        let sig = (crc.sum(), style_bytes.len() as u64);
                        if updated_map.is_some() {
                            updated_styles_sig = Some(sig);
                        }
                        trusted_parts.insert("xl/styles.xml".to_owned(), sig);
                        parts.insert("xl/styles.xml".to_owned(), style_bytes);
                    }
                    Ok(_) => {}
                    Err(_) => {
                        styles_dxf_ok = false;
                    }
                }
            }
        }
        if styles_dxf_ok {
            let build_cf_xml = |sheet: &Sheet| -> String {
                let map = &dxf_maps[&sheet.identity];
                let identity = map.iter().enumerate().all(|(i, &m)| i == m);
                if identity {
                    crate::patch::cf_blocks_xml_with_tables(&sheet.cf.blocks, &formula_names)
                } else {
                    let mut remapped = sheet.cf.blocks.clone();
                    for blk in &mut remapped {
                        for rule in &mut blk.rules {
                            rule.kind.remap_dxf(map);
                        }
                    }
                    crate::patch::cf_blocks_xml_with_tables(&remapped, &formula_names)
                }
            };
            // 1) Edited sheets (`has_sheet_work`): fold CF/DV directly into delta footer emission.
            for (sheet, _, changes) in sheets.values_mut() {
                let do_cf = cf_ready && sheet.cf_dirty;
                let do_dv = sheet.dv_dirty;
                if do_cf {
                    changes.cf_xml = Some(build_cf_xml(sheet));
                    handled_cf_sheets.insert(sheet.identity);
                }
                if do_dv {
                    changes.dv_xml = Some(crate::patch::dv_xml_with_tables(&sheet.dv, &formula_names));
                    handled_dv_sheets.insert(sheet.identity);
                }
            }
            // 2) Unmodified-grid CF/DV-only sheets: prefer zero-parse `clean_shell` footer splice,
            //    falling back to in-memory `transform_worksheet` for small / non-clean-shell sheets.
            for &(sheet, ref part) in &cf_dv_only_sheets {
                let do_cf = cf_ready && sheet.cf_dirty;
                let do_dv = sheet.dv_dirty;
                if !do_cf && !do_dv {
                    continue;
                }
                let cf_xml = do_cf.then(|| build_cf_xml(sheet));
                let dv_xml = do_dv.then(|| crate::patch::dv_xml_with_tables(&sheet.dv, &formula_names));
                if let Some(shell_str) = sheet.source_cells.as_ref().and_then(|s| s.clean_shell())
                    && let Some((splice, next_shell)) = patch_shell_cf_dv(
                        shell_str,
                        sheet.identity,
                        cf_xml.as_deref(),
                        dv_xml.as_deref(),
                    )
                {
                    if next_shell.as_ref() != shell_str {
                        spliced_sheet_shells.insert(part.clone(), splice);
                    }
                    if do_cf {
                        handled_cf_sheets.insert(sheet.identity);
                    }
                    if do_dv {
                        handled_dv_sheets.insert(sheet.identity);
                    }
                    continue;
                }
                let Ok(mut entry) = zip.by_name(part) else {
                    continue;
                };
                let Ok(raw) = crate::fixups::read_zip_entry_limited(
                    &mut entry,
                    crate::fixups::MAX_SHEET_PART_BYTES,
                ) else {
                    continue;
                };
                drop(entry);
                let patched_opt = crate::patch::transform_worksheet(part, &raw, true, |xml| {
                    let mut x = xml.to_owned();
                    if let Some(ref cf) = cf_xml {
                        x = crate::patch::insert_cf(&x, cf);
                    }
                    if let Some(ref dv) = dv_xml {
                        x = crate::patch::insert_dv(&x, dv);
                    }
                    Ok(x)
                })?;
                if let Some(updated_bytes) = patched_opt {
                    let next_sh = extract_clean_shell_from_bytes(&updated_bytes)
                        .map(|sh| (sheet.identity, sh));
                    patched_sheet_bytes.insert(part.clone(), (updated_bytes, next_sh));
                }
                if do_cf {
                    handled_cf_sheets.insert(sheet.identity);
                }
                if do_dv {
                    handled_dv_sheets.insert(sheet.identity);
                }
            }
        }
    }
    // Single-pass note add/clear for a single unmodified-grid sheet (e.g. adding/deleting a comment
    // without touching 100k rows!). Uses thread-local staging on `base` without modifying `base`.
    // When `clean_shell` is available, pre-stage ONLY the ~2 KiB shell under `part` so
    // `notes::write_sheet_notes` / `clear_sheet_notes` runs `set_legacy_drawing` in ~0.02ms:
    // - If `<legacyDrawing>` was already present and unchanged, `sheet1.xml` is `raw_copy_file`d in O(1)!
    // - If `<legacyDrawing>` was added/removed, splice the updated header/footer around raw `<sheetData>`!
    if fallback_note_sheets.len() == 1
        && let Some(base) = base_path
    {
        let (sheet, part) = &fallback_note_sheets[0];
        if !patched_sheet_bytes.contains_key(part)
            && !spliced_sheet_shells.contains_key(part)
            && !sheets.contains_key(part)
        {
            struct ClearStageGuard;
            impl Drop for ClearStageGuard {
                fn drop(&mut self) {
                    crate::patch::clear_stage();
                }
            }
            let try_stage_notes = |prestage_shell: Option<&str>| -> Option<(
                Vec<(String, Vec<u8>)>,
                HashSet<String>,
                Option<(SplicedSheetShell, Arc<str>)>,
                bool,
            )> {
                crate::patch::clear_stage();
                crate::patch::begin_stage_for(base);
                let _guard = ClearStageGuard;
                let expected_prefix = if let Some(shell_str) = prestage_shell {
                    let (_, pref) = extract_ws_prefix(shell_str)?;
                    if pref.len() > 16 || !shell_str.contains(&format!("<{pref}sheetData/>")) {
                        return None;
                    }
                    crate::patch::append_entry(base, part, shell_str.as_bytes()).ok()?;
                    Some(pref)
                } else {
                    None
                };
                let note_res = if sheet.notes.is_empty() {
                    crate::notes::clear_sheet_notes(base, &sheet.name)
                } else {
                    crate::notes::write_sheet_notes(base, &sheet.name, &sheet.notes)
                };
                if note_res.is_err() {
                    return None;
                }
                let staged_names = crate::patch::staged_names_at(base);
                let staged_deleted = crate::patch::staged_deleted_at(base);
                let collision = staged_names.iter().any(|n| {
                    parts.contains_key(n)
                        || sheets.contains_key(n)
                        || patched_sheet_bytes.contains_key(n)
                        || spliced_sheet_shells.contains_key(n)
                        || extra_new_parts.contains_key(n)
                        || deleted.contains(n)
                }) || staged_deleted.iter().any(|n| {
                    parts.contains_key(n)
                        || sheets.contains_key(n)
                        || patched_sheet_bytes.contains_key(n)
                        || spliced_sheet_shells.contains_key(n)
                });
                if collision {
                    return None;
                }
                let mut staged_items: Vec<(String, Vec<u8>)> =
                    Vec::with_capacity(staged_names.len());
                let mut spliced: Option<(SplicedSheetShell, Arc<str>)> = None;
                let mut sheet_replaced = false;
                for n in staged_names {
                    let Some(Some(body)) = crate::patch::staged_at(base, &n) else {
                        return None;
                    };
                    if let Some(shell_str) = prestage_shell
                        && &n == part
                    {
                        if body.as_slice() == shell_str.as_bytes() {
                            // `<worksheet>` shell did not change (e.g. `<legacyDrawing>` already
                            // existed with the same r:id): skip rewriting `sheet1.xml` completely!
                            continue;
                        }
                        let updated_shell = String::from_utf8(body).ok()?;
                        let (hdr, ftr, pref) =
                            split_verified_shell(&updated_shell, expected_prefix.as_deref())?;
                        let updated_arc: Arc<str> = Arc::from(updated_shell);
                        spliced = Some((
                            SplicedSheetShell {
                                header: hdr,
                                footer: ftr,
                                prefix: pref,
                                sheet_id: sheet.identity,
                                next_shell: Arc::clone(&updated_arc),
                            },
                            updated_arc,
                        ));
                        sheet_replaced = true;
                        continue;
                    }
                    if &n == part {
                        sheet_replaced = true;
                    }
                    staged_items.push((n, body));
                }
                Some((staged_items, staged_deleted, spliced, sheet_replaced))
            };

            let shell_opt = sheet.source_cells.as_ref().and_then(|s| s.clean_shell());
            let staged_plan = shell_opt
                .and_then(|sh| try_stage_notes(Some(sh)))
                .or_else(|| try_stage_notes(None));
            if let Some((staged_items, staged_deleted, spliced, _)) = staged_plan {
                if let Some((splice, _)) = spliced {
                    spliced_sheet_shells.insert(part.clone(), splice);
                }
                for (n, body) in staged_items {
                    if &n == part {
                        let next_sh =
                            extract_clean_shell_from_bytes(&body).map(|sh| (sheet.identity, sh));
                        patched_sheet_bytes.insert(n, (body, next_sh));
                    } else if zip.index_for_name(&n).is_some() {
                        parts.insert(n, body);
                    } else {
                        extra_new_parts.insert(n, body);
                    }
                }
                deleted.extend(staged_deleted);
                handled_note_sheets.insert(sheet.identity);
            }
        }
    }
    if formula_changed {
        let Some((chain, remove)) = invalidate_chain(&mut zip, wb.calc_manual)? else {
            return Ok(DeltaSummary::default());
        };
        deleted.extend(remove);
        for (name, data) in chain {
            if parts.insert(name, data).is_some() {
                return Ok(DeltaSummary::default());
            }
        }
    }
    // Fold calcMode / calcIteration / displayedPrecision / compatibilityVersion / print_names /
    // recalc_on_open into xl/workbook.xml during this single ZIP write so save_plain_at does not
    // reopen or perform a 2nd full-ZIP copy in Stage Window #3.
    let mut handled_workbook_calc_props = false;
    if !wb.names_dirty && zip.index_for_name("xl/workbook.xml").is_some() {
        let wb_bytes = match parts.get("xl/workbook.xml") {
            Some(b) => Some(b.clone()),
            None => zip
                .by_name("xl/workbook.xml")
                .ok()
                .and_then(|mut e| {
                    crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_META_PART_BYTES).ok()
                }),
        };
        if let Some(wb_bytes) = wb_bytes
            && let Ok(wb_xml) = super::patch_xml_text(&wb_bytes, "xl/workbook.xml")
        {
            let mode_xml = if crate::patch::calc_manual_xml(&wb_xml) == wb.calc_manual {
                std::borrow::Cow::Borrowed(wb_xml.as_ref())
            } else {
                std::borrow::Cow::Owned(crate::patch::set_calc_mode(&wb_xml, wb.calc_manual))
            };
            let mut next_xml = crate::patch::set_calc_iteration(
                &mode_xml,
                wb.calc_iterate,
                wb.calc_max_iterations,
                wb.calc_max_change,
            );
            crate::patch::set_displayed_precision(&mut next_xml, wb.precision_as_displayed)?;
            crate::patch::set_compatibility_version(&mut next_xml, wb.compatibility_version)?;
            if any_page {
                for (idx, sheet) in wb.sheets.iter().enumerate() {
                    if sheet.page_dirty {
                        next_xml = crate::patch::set_print_names(
                            &next_xml,
                            idx as u32,
                            &sheet.name,
                            &sheet.page,
                        );
                    }
                }
            }
            let need_recalc = wb.needs_full_calc_on_load()
                && wb.sheets.iter().any(|s| s.cell_data_needs_save());
            let updated = if need_recalc {
                match recalc_on_open(&next_xml, false)? {
                    Some(bytes) => bytes,
                    None => return Ok(DeltaSummary::default()),
                }
            } else {
                next_xml.into_bytes()
            };
            if updated != wb_xml.as_bytes() {
                parts.insert("xl/workbook.xml".to_owned(), updated);
            }
            handled_workbook_calc_props = true;
        }
    }
    if need_patched_metadata
        && let Some((meta_part, _, meta_xml, declare_rel)) = patched_metadata.take()
    {
        if declare_rel {
            for rel_or_ct in [super::dynamic::RELS, super::dynamic::TYPES] {
                if zip.index_for_name(rel_or_ct).is_none() {
                    return Ok(DeltaSummary::default());
                }
                let mut xml = match parts.remove(rel_or_ct) {
                    Some(bytes) => super::patch_xml_text(&bytes, rel_or_ct)?.into_owned(),
                    None => super::read_zip_text(&mut zip, rel_or_ct)?,
                };
                let _ = super::dynamic::declare(&mut xml, rel_or_ct);
                parts.insert(rel_or_ct.to_owned(), xml.into_bytes());
            }
        }
        parts.insert(meta_part, meta_xml.into_bytes());
    }
    if need_new_metadata {
        for meta_part in [super::dynamic::RELS, super::dynamic::TYPES] {
            if zip.index_for_name(meta_part).is_none() {
                return Ok(DeltaSummary::default());
            }
            let mut xml = match parts.remove(meta_part) {
                Some(bytes) => super::patch_xml_text(&bytes, meta_part)?.into_owned(),
                None => super::read_zip_text(&mut zip, meta_part)?,
            };
            if super::dynamic::declare(&mut xml, meta_part).is_err() {
                return Ok(DeltaSummary::default());
            }
            parts.insert(meta_part.to_owned(), xml.into_bytes());
        }
    }
    let mut audit_new_parts: HashMap<String, Vec<u8>> = HashMap::new();
    let handled_audit = crate::audit::plan_zip_audit_patch(
        &mut zip,
        wb,
        &mut parts,
        &mut audit_new_parts,
        &mut deleted,
    )?;
    if parts.keys().any(|name| {
        sheets.contains_key(name)
            || new_plain_sheets.contains_key(name)
            || patched_sheet_bytes.contains_key(name)
            || spliced_sheet_shells.contains_key(name)
            || deleted.contains(name)
    }) {
        return Ok(DeltaSummary::default());
    }
    if sheets.is_empty()
        && new_plain_sheets.is_empty()
        && patched_sheet_bytes.is_empty()
        && spliced_sheet_shells.is_empty()
        && parts.is_empty()
        && extra_new_parts.is_empty()
        && audit_new_parts.is_empty()
        && deleted.is_empty()
        && !need_new_metadata
        && !formula_changed
        && !any_layout
        && !any_freeze
        && !any_filter
        && !any_page
        && !handled_audit
        && handled_note_sheets.is_empty()
        && handled_cf_sheets.is_empty()
        && handled_dv_sheets.is_empty()
    {
        return Ok(DeltaSummary::default());
    }

    // Parallelize multiple dirty worksheets across CPU cores into precompressed chunks / temp ZIPs,
    // then splice via O(1) `raw_copy_file`.
    enum ParallelDeltaPart {
        Precomp(super::fresh::PrecompressedEntry),
        Mini(Vec<u8>),
        Temp(tempfile::TempPath),
    }
    let mut parallel_sheets: HashMap<String, ParallelDeltaPart> = HashMap::new();
    let mut changed_sst = false;
    let sst_exists = sst.is_some();
    let is_autosave = super::AUTOSAVE.get();
    let delta_avail = super::save_parallelism(2).min(8);
    if sheets.len() >= 2 && delta_avail >= 2 {
        let mut jobs: Vec<(String, usize, &Sheet, &SourceCells, Changes)> =
            Vec::with_capacity(sheets.len());
        for (part, (sheet, source, changes)) in sheets.drain() {
            let Some(idx) = zip.index_for_name(&part) else {
                return Ok(DeltaSummary::default());
            };
            jobs.push((part, idx, sheet, source, changes));
        }
        let avail = delta_avail;
        let job_count = jobs.len();
        let workers = avail.min(job_count);
        let inner_bands = (avail / job_count).max(1);
        let inner_deflate_workers = if is_autosave {
            inner_bands
        } else {
            inner_bands.max(2)
        };
        let formula_names_ref = &formula_names;
        let open_zip_ref = &open_zip;
        let job_queue = std::sync::Mutex::new(jobs.into_iter());
        let results: std::sync::Mutex<
            Vec<
                Result<
                    Option<(
                        String,
                        u64,
                        ParallelDeltaPart,
                        bool,
                        Option<(u32, u64)>,
                        Option<Arc<str>>,
                    )>,
                >,
            >,
        > = std::sync::Mutex::new(Vec::new());
        crate::formula::pool::run_parallel(workers, |_| {
            super::with_autosave_flag(is_autosave, || {
            let q = &job_queue;
            let res = &results;
            loop {
                let next = { q.lock().unwrap().next() };
                let Some((part, idx, sheet, source, mut changes)) = next else {
                    break;
                };
                let store = &source.store;
                let capture_shell = source.clean_shell.is_some();
                let one = (|| -> Result<
                    Option<(
                        String,
                        u64,
                        ParallelDeltaPart,
                        bool,
                        Option<(u32, u64)>,
                        Option<Arc<str>>,
                    )>,
                > {
                    let mut z = open_zip_ref()?;
                    let raw_uncomp = z.by_index_raw(idx)?.size();
                    if let Some((entry, sig, used_sst_before, updated_shell)) =
                        try_parallel_high_dirty_sheet(
                            &mut z,
                            &part,
                            raw_uncomp,
                            wb,
                            sheet,
                            &changes,
                            sst_exists,
                            formula_names_ref,
                            inner_bands,
                        )?
                    {
                        return Ok(Some((
                            part,
                            sheet.identity,
                            ParallelDeltaPart::Precomp(entry),
                            used_sst_before,
                            sig,
                            updated_shell,
                        )));
                    }
                    changes.ensure_keys_populated(sheet, source, &wb.styles);
                    // Match `xlsx_fresh` level 2: avoids level 1 fixed-Huffman bloat while keeping
                    // fast parallel compression and Excel/zlib-equivalent file sizes.
                    let deflate_opts = SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .compression_level(Some(2));
                    let mut updated_shell: Option<Arc<str>> = None;
                    if raw_uncomp >= 1024 * 1024 && raw_uncomp <= 64 * 1024 * 1024 {
                        let mut zw = ZipWriter::new(std::io::Cursor::new(Vec::with_capacity(
                            (raw_uncomp as usize / 6).max(64 * 1024),
                        )));
                        let mut local_sst = false;
                        let entry = z.by_index(idx)?;
                        let sig = if !wb.load_incomplete {
                            let mut emitted_ok = true;
                            let Some(s) = super::fresh::write_parallel_deflate_entry_passthrough(
                                &mut zw,
                                &part,
                                2,
                                Some(raw_uncomp),
                                Some(inner_deflate_workers),
                                |mut w| {
                                    run_stream_worksheet_with_optional_footer(
                                        entry,
                                        &part,
                                        &mut w,
                                        sheet,
                                        store,
                                        changes,
                                        &mut local_sst,
                                        true,
                                        &mut emitted_ok,
                                        capture_shell,
                                        &mut updated_shell,
                                    )
                                },
                            )? else {
                                return Ok(None);
                            };
                            s.filter(|_| emitted_ok)
                        } else {
                            let mut unused_ok = true;
                            let Some(s) = super::fresh::write_parallel_deflate_entry_hinted(
                                &mut zw,
                                &part,
                                2,
                                Some("worksheet"),
                                Some(raw_uncomp),
                                Some(inner_deflate_workers),
                                |mut w| {
                                    run_stream_worksheet_with_optional_footer(
                                        entry,
                                        &part,
                                        &mut w,
                                        sheet,
                                        store,
                                        changes,
                                        &mut local_sst,
                                        false,
                                        &mut unused_ok,
                                        capture_shell,
                                        &mut updated_shell,
                                    )
                                },
                            )? else {
                                return Ok(None);
                            };
                            s
                        };
                        let mini = zw.finish()?.into_inner();
                        Ok(Some((
                            part,
                            sheet.identity,
                            ParallelDeltaPart::Mini(mini),
                            local_sst,
                            sig,
                            updated_shell,
                        )))
                    } else if raw_uncomp <= 64 * 1024 * 1024 {
                        let mut zw = ZipWriter::new(std::io::Cursor::new(Vec::with_capacity(
                            (raw_uncomp as usize / 6).max(64 * 1024),
                        )));
                        zw.start_file(part.as_str(), deflate_opts)?;
                        let mut local_sst = false;
                        let mut unused_ok = true;
                        let mut vw = super::fresh::VerifiedXmlWriter::new(&mut zw);
                        let supported = run_stream_worksheet_with_optional_footer(
                            z.by_index(idx)?,
                            &part,
                            &mut vw,
                            sheet,
                            store,
                            changes,
                            &mut local_sst,
                            false,
                            &mut unused_ok,
                            capture_shell,
                            &mut updated_shell,
                        )?;
                        if !supported {
                            return Ok(None);
                        }
                        let sig = vw.finish(Some("worksheet"))?;
                        let mini = zw.finish()?.into_inner();
                        Ok(Some((
                            part,
                            sheet.identity,
                            ParallelDeltaPart::Mini(mini),
                            local_sst,
                            sig,
                            updated_shell,
                        )))
                    } else if let Some(dir) = temp_dir {
                        let (f, tp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
                        let mut zw = ZipWriter::new(BufWriter::with_capacity(128 * 1024, f));
                        let mut local_sst = false;
                        let entry = z.by_index(idx)?;
                        let sig = if !wb.load_incomplete {
                            let mut emitted_ok = true;
                            let Some(s) = super::fresh::write_parallel_deflate_entry_passthrough(
                                &mut zw,
                                &part,
                                2,
                                Some(raw_uncomp),
                                Some(inner_deflate_workers),
                                |mut w| {
                                    run_stream_worksheet_with_optional_footer(
                                        entry,
                                        &part,
                                        &mut w,
                                        sheet,
                                        store,
                                        changes,
                                        &mut local_sst,
                                        true,
                                        &mut emitted_ok,
                                        capture_shell,
                                        &mut updated_shell,
                                    )
                                },
                            )? else {
                                return Ok(None);
                            };
                            s.filter(|_| emitted_ok)
                        } else {
                            let mut unused_ok = true;
                            let Some(s) = super::fresh::write_parallel_deflate_entry_hinted(
                                &mut zw,
                                &part,
                                2,
                                Some("worksheet"),
                                Some(raw_uncomp),
                                Some(inner_deflate_workers),
                                |mut w| {
                                    run_stream_worksheet_with_optional_footer(
                                        entry,
                                        &part,
                                        &mut w,
                                        sheet,
                                        store,
                                        changes,
                                        &mut local_sst,
                                        false,
                                        &mut unused_ok,
                                        capture_shell,
                                        &mut updated_shell,
                                    )
                                },
                            )? else {
                                return Ok(None);
                            };
                            s
                        };
                        zw.finish()?.flush()?;
                        Ok(Some((
                            part,
                            sheet.identity,
                            ParallelDeltaPart::Temp(tp),
                            local_sst,
                            sig,
                            updated_shell,
                        )))
                    } else {
                        return Ok(None);
                    }
                })();
                res.lock().unwrap().push(one);
            }
            });
        });
        for item in results.into_inner().unwrap() {
            let Some((part, identity, pp, local_sst, sig, updated_shell)) = item? else {
                return Ok(DeltaSummary::default());
            };
            changed_sst |= local_sst;
            if let Some(s) = sig {
                trusted_parts.insert(part.clone(), s);
                if let Some(sh) = updated_shell {
                    updated_clean_shells.insert(identity, (s, sh));
                }
            }
            parallel_sheets.insert(part, pp);
        }
    }

    let (writer, writer_state) = make_writer()?;
    let mut out = ZipWriter::new(writer);
    for index in 0..zip.len() {
        let part = zip
            .name_for_index(index)
            .context("缺少 ZIP 条目名")??
            .into_owned();
        if deleted.contains(&part) || part == "xl/sharedStrings.xml" {
            continue;
        }
        if let Some(data) = parts.remove(&part) {
            out.start_file(&part, crate::patch::zip_options_for_part(&part, Some(2)))?;
            out.write_all(&data)?;
        } else if let Some(pp) = parallel_sheets.remove(&part) {
            match pp {
                ParallelDeltaPart::Precomp(entry) => {
                    entry.write_to(&mut out, &part)?;
                }
                ParallelDeltaPart::Mini(mini) => {
                    let mut mini_zip = ZipArchive::new(std::io::Cursor::new(mini))?;
                    out.raw_copy_file(mini_zip.by_index_raw(0)?)?;
                }
                ParallelDeltaPart::Temp(tp) => {
                    let mut part_zip = ZipArchive::new(File::open(&tp)?)?;
                    out.raw_copy_file(part_zip.by_index_raw(0)?)?;
                }
            }
        } else if let Some(splice) = spliced_sheet_shells.remove(&part) {
            let raw_size = zip.by_index_raw(index)?.size();
            let entry = zip.by_index(index)?;
            let sig_opt = if !wb.load_incomplete {
                let Some(s) = super::fresh::write_parallel_deflate_entry_passthrough(
                    &mut out,
                    &part,
                    2,
                    Some(raw_size),
                    None,
                    |mut w| stream_splice_sheet_shell(entry, &splice, &mut w),
                )? else {
                    return Ok(DeltaSummary::default());
                };
                s
            } else {
                let Some(s) = super::fresh::write_parallel_deflate_entry_hinted(
                    &mut out,
                    &part,
                    2,
                    Some("worksheet"),
                    Some(raw_size),
                    None,
                    |mut w| stream_splice_sheet_shell(entry, &splice, &mut w),
                )? else {
                    return Ok(DeltaSummary::default());
                };
                s
            };
            if let Some(s) = sig_opt {
                trusted_parts.insert(part, s);
                updated_clean_shells.insert(splice.sheet_id, (s, splice.next_shell));
            }
        } else if let Some((sheet_bytes, next_shell_opt)) = patched_sheet_bytes.remove(&part) {
            if let Some(sig) = super::fresh::write_parallel_deflate_slice(
                &mut out,
                &part,
                2,
                Some("worksheet"),
                &sheet_bytes,
            )? {
                if !wb.load_incomplete {
                    trusted_parts.insert(part, sig);
                }
                if let Some((sid, sh)) = next_shell_opt {
                    updated_clean_shells.insert(sid, (sig, sh));
                }
            }
        } else if let Some((sheet, source, mut changes)) = sheets.remove(&part) {
            let store = &source.store;
            let raw_size = zip.by_index_raw(index)?.size();
            let capture_shell = source.clean_shell.is_some();
            if let Some((entry, sig, used_sst_before, updated_shell)) = try_parallel_high_dirty_sheet(
                &mut zip,
                &part,
                raw_size,
                wb,
                sheet,
                &changes,
                sst_exists,
                &formula_names,
                16,
            )? {
                changed_sst |= used_sst_before;
                entry.write_to(&mut out, &part)?;
                if let Some(s) = sig {
                    trusted_parts.insert(part, s);
                    if let Some(sh) = updated_shell {
                        updated_clean_shells.insert(sheet.identity, (s, sh));
                    }
                }
            } else {
                changes.ensure_keys_populated(sheet, source, &wb.styles);
                let entry = zip.by_index(index)?;
                let mut updated_shell: Option<Arc<str>> = None;
                let sig_opt = if !wb.load_incomplete {
                    let mut emitted_ok = true;
                    let Some(s) = super::fresh::write_parallel_deflate_entry_passthrough(
                        &mut out,
                        &part,
                        2,
                        Some(raw_size),
                        None,
                        |mut w| {
                            run_stream_worksheet_with_optional_footer(
                                entry,
                                &part,
                                &mut w,
                                sheet,
                                store,
                                changes,
                                &mut changed_sst,
                                true,
                                &mut emitted_ok,
                                capture_shell,
                                &mut updated_shell,
                            )
                        },
                    )? else {
                        return Ok(DeltaSummary::default());
                    };
                    s.filter(|_| emitted_ok)
                } else {
                    let mut unused_ok = true;
                    let Some(s) = super::fresh::write_parallel_deflate_entry_hinted(
                        &mut out,
                        &part,
                        2,
                        Some("worksheet"),
                        Some(raw_size),
                        None,
                        |mut w| {
                            run_stream_worksheet_with_optional_footer(
                                entry,
                                &part,
                                &mut w,
                                sheet,
                                store,
                                changes,
                                &mut changed_sst,
                                false,
                                &mut unused_ok,
                                capture_shell,
                                &mut updated_shell,
                            )
                        },
                    )? else {
                        return Ok(DeltaSummary::default());
                    };
                    s
                };
                if let Some(s) = sig_opt {
                    trusted_parts.insert(part, s);
                    if let Some(sh) = updated_shell {
                        updated_clean_shells.insert(sheet.identity, (s, sh));
                    }
                }
            }
        } else if let Some(sheet) = new_plain_sheets.remove(&part) {
            out.start_file(
                &part,
                SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated)
                    .compression_level(Some(2)),
            )?;
            if let Some(s) = super::fresh::write_plain_new_sheet(sheet, &formula_names, &mut out)? {
                trusted_parts.insert(part, s);
            }
        } else {
            let raw = zip.by_index_raw(index)?;
            if !wb.load_incomplete && (raw.size() == 0 || raw.compressed_size() > 0) {
                trusted_parts.insert(part, (raw.crc32(), raw.size()));
            }
            out.raw_copy_file(raw)?;
        }
    }
    if !sheets.is_empty()
        || !parallel_sheets.is_empty()
        || !new_plain_sheets.is_empty()
        || !patched_sheet_bytes.is_empty()
        || !spliced_sheet_shells.is_empty()
        || !parts.is_empty()
    {
        return Ok(DeltaSummary::default());
    }
    if !extra_new_parts.is_empty() {
        let mut keys: Vec<String> = extra_new_parts.keys().cloned().collect();
        keys.sort_unstable();
        for name in keys {
            if let Some(bytes) = extra_new_parts.remove(&name) {
                out.start_file(&name, crate::patch::zip_options_for_part(&name, Some(2)))?;
                out.write_all(&bytes)?;
            }
        }
    }
    if need_new_metadata {
        out.start_file(
            super::dynamic::PART,
            SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .compression_level(Some(2)),
        )?;
        out.write_all(super::dynamic::METADATA.as_bytes())?;
    }
    if !audit_new_parts.is_empty() {
        let mut keys: Vec<String> = audit_new_parts.keys().cloned().collect();
        keys.sort_unstable();
        for name in keys {
            if let Some(bytes) = audit_new_parts.remove(&name) {
                out.start_file(&name, crate::patch::zip_options_for_part(&name, Some(2)))?;
                out.write_all(&bytes)?;
            }
        }
    }
    if let Some(i) = zip.index_for_name("xl/sharedStrings.xml") {
        let need_strip_counts = if changed_sst {
            match sst_root_has_count_attrs(zip.by_index(i)?)? {
                Some(false) => false,
                _ => true,
            }
        } else {
            false
        };
        if need_strip_counts {
            // Some indexed references became inline strings. Both counters are
            // optional; preserve indices, rich runs and every original <si>.
            let raw_size = zip.by_index_raw(i)?.size();
            if raw_size >= 1024 * 1024 {
                let entry = zip.by_index(i)?;
                let sig_opt = if !wb.load_incomplete {
                    let Some(s) = super::fresh::write_parallel_deflate_entry_passthrough(
                        &mut out,
                        "xl/sharedStrings.xml",
                        2,
                        Some(raw_size),
                        None,
                        |mut w| {
                            stream_supported(stream::xml_input(entry, "xl/sharedStrings.xml", |input| {
                                stream::shared_strings(input, &mut w)
                            }))
                        },
                    )?
                    else {
                        return Ok(DeltaSummary::default());
                    };
                    s
                } else {
                    let Some(s) = super::fresh::write_parallel_deflate_entry_hinted(
                        &mut out,
                        "xl/sharedStrings.xml",
                        2,
                        Some("sst"),
                        Some(raw_size),
                        None,
                        |mut w| {
                            stream_supported(stream::xml_input(entry, "xl/sharedStrings.xml", |input| {
                                stream::shared_strings(input, &mut w)
                            }))
                        },
                    )?
                    else {
                        return Ok(DeltaSummary::default());
                    };
                    s
                };
                if let Some(s) = sig_opt {
                    trusted_parts.insert("xl/sharedStrings.xml".to_owned(), s);
                }
            } else {
                out.start_file(
                    "xl/sharedStrings.xml",
                    SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .compression_level(Some(2)),
                )?;
                let mut vw = super::fresh::VerifiedXmlWriter::new(&mut out);
                if !stream_supported(stream::xml_input(
                    zip.by_index(i)?,
                    "xl/sharedStrings.xml",
                    |input| stream::shared_strings(input, &mut vw),
                ))? {
                    return Ok(DeltaSummary::default());
                }
                if let Some(s) = vw.finish(Some("sst"))? {
                    trusted_parts.insert("xl/sharedStrings.xml".to_owned(), s);
                }
            }
        } else {
            let raw = zip.by_index_raw(i)?;
            if !wb.load_incomplete && (raw.size() == 0 || raw.compressed_size() > 0) {
                trusted_parts.insert("xl/sharedStrings.xml".to_owned(), (raw.crc32(), raw.size()));
            }
            out.raw_copy_file(raw)?;
        }
    }
    let finished_writer = out.finish()?;
    drop(zip);
    if let Some(map) = updated_map {
        let signature = updated_styles_sig.context("缺少更新的样式表")?;
        *saved_styles = Some(SavedStyles { signature, map });
    }
    finish_writer(finished_writer, writer_state)?;
    let any_color_filter_dirty = wb.sheets.iter().any(|s| {
        s.filter_dirty && super::worksheet_filter(s).is_some_and(|f| f.has_any_color_filter())
    });
    Ok(DeltaSummary {
        patched: true,
        handled_layout: any_layout,
        handled_freeze: any_freeze,
        handled_filter: any_filter && !any_color_filter_dirty,
        handled_page: any_page,
        handled_audit,
        handled_workbook_calc_props,
        handled_note_sheets,
        handled_cf_sheets,
        handled_dv_sheets,
        trusted_parts,
        style_xf_updates,
        updated_clean_shells,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::xlsx::{load_diag, read_part, save, save_atomic_with_receipt};

    fn fixture(rows: &str, dimension: &str) -> (tempfile::TempDir, std::path::PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.xlsx");
        save(&path, &Workbook::new_blank()).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let xml = format!(
            "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{dimension}<sheetData>{rows}</sheetData></worksheet>"
        );
        crate::fixups::write_parts(&path, &[(part.clone(), xml.into_bytes())]).unwrap();
        (dir, path, part)
    }

    fn num(v: f64) -> Cell {
        Cell {
            value: Value::Number(v),
            formula: None,
        }
    }

    #[test]
    fn sparse_edit_of_large_sheet_preserves_untouched_row_xml_verbatim() {
        use std::fmt::Write;
        let mut rows = String::new();
        for row in 1..=131_073 {
            write!(rows, "<row r='{row}'><c r='A{row}'><v>3.00</v></c></row>").unwrap();
        }
        let (_dir, path, part) = fixture(&rows, "");
        drop(rows);
        let (mut wb, _) = load_diag(&path).unwrap();
        wb.sheets[0].set(65_536, 0, num(8.0));
        assert!(save_atomic_with_receipt(&path, &wb).unwrap().used_cell_delta);
        let mut archive = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name(&part).unwrap(), &mut xml).unwrap();
        for row in [1, 65_536, 65_538, 131_073] {
            assert!(xml.contains(&format!("<row r='{row}'><c r='A{row}'><v>3.00</v></c></row>")));
        }
        let (loaded, _) = load_diag(&path).unwrap();
        assert_eq!(loaded.sheets[0].value(65_536, 0), Value::Number(8.0));
    }

    #[test]
    fn malformed_stream_declines_without_masking_an_io_error() {
        let mut reader = quick_xml::Reader::from_str("<x></y>");
        reader.read_event().unwrap();
        let malformed = reader.read_event().unwrap_err();
        assert!(!stream_supported(Err(malformed.into())).unwrap());
        let io = std::io::Error::other("write failed");
        assert!(stream_supported(Err(quick_xml::Error::from(io).into())).is_err());
    }

    #[test]
    fn value_only_edits_request_excel_recalculation_only_for_automatic_books() {
        for manual in [false,true] {
            let (_dir,path,_) = fixture("<row r='1'><c r='A1'><v>2</v></c><c r='B1'><f>A1*2</f><v>4</v></c></row>","");
            let (mut wb,_) = load_diag(&path).unwrap();
            wb.calc_manual = manual;
            wb.sheets[0].set(0,0,num(9.));
            assert!(save_atomic_with_receipt(&path,&wb).unwrap().used_cell_delta);
            let xml = String::from_utf8(read_part(&path,"xl/workbook.xml").unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let calc = doc.descendants().find(|n| n.tag_name().name()=="calcPr").unwrap();
            assert_eq!(calc.attribute("fullCalcOnLoad")==Some("1"),!manual);
            assert_eq!(calc.attribute("calcMode")==Some("manual"),manual);
        }
    }

    #[test]
    fn fallback_style_receipt_allows_a_second_edit_without_reopening() {
        let (dir, path, part) = fixture("<row r='1'><c r='A1'><v>2</v></c></row>", "");
        let (mut wb, _) = load_diag(&path).unwrap();
        let mut style = wb.styles.get(wb.sheets[0].style_of(0, 0)).clone();
        style.locked = false;
        let unlocked = wb.styles.intern(style.clone());
        // Force initial full-DOM save via unmodeled quotePrefix so we exercise StyleMap recovery.
        wb.styles.set_quote(unlocked, true);
        wb.sheets[0].set_style(0, 0, unlocked);
        let first = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(!first.used_cell_delta);
        first.adopt_document(&mut wb, &path, true);
        style.italic = true;
        style.valign = 1;
        let italic = wb.styles.intern(style);
        wb.styles.set_quote(italic, true);
        // Even a signed package with the same style table can contain a cell
        // whose actual XF does not agree with the recovered default alias.
        let other = dir.path().join("different-origin.xlsx");
        std::fs::copy(&path, &other).unwrap();
        let mut xml = String::from_utf8(read_part(&other, &part).unwrap()).unwrap();
        let span = roxmltree::Document::parse(&xml)
            .unwrap()
            .descendants()
            .find(|c| c.attribute("r") == Some("A1"))
            .unwrap()
            .attribute_node("s")
            .unwrap()
            .range_value();
        xml.replace_range(span, "0");
        crate::fixups::write_parts(&other, &[(part.clone(), xml.into_bytes())]).unwrap();
        let mut divergent = wb.clone();
        let mut zip = ZipArchive::new(File::open(&other).unwrap()).unwrap();
        divergent.sheets[0].source_cells =
            SourceCells::capture(&mut zip, &part, &divergent.sheets[0]);
        drop(zip);
        divergent.sheets[0].set_style(0, 0, italic);
        assert!(!write_if_supported(&other, &dir.path().join("guard.xlsx"), &divergent).unwrap());
        wb.sheets[0].set_style(0, 0, italic);
        assert!(
            save_atomic_with_receipt(&path, &wb)
                .unwrap()
                .used_cell_delta
        );
        let (saved, _) = load_diag(&path).unwrap();
        let style = saved.styles.get(saved.sheets[0].style_of(0, 0));
        assert!(style.italic && !style.locked);
        assert_eq!(style.valign, 1);
    }

    #[test]
    fn existing_xf_zero_and_new_inherited_values_survive_streaming_and_dom_saves() {
        for force_dom in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mixed.xlsx");
            let mut wb = Workbook::new_blank();
            let normal = wb.styles.get(0).clone();
            let bold = wb.styles.intern(crate::style::CellStyle {
                bold: true,
                ..normal.clone()
            });
            let italic = wb.styles.intern(crate::style::CellStyle {
                italic: true,
                ..normal
            });
            let sheet = wb.sheet_mut(0);
            sheet.set_row_style(0, bold);
            sheet.set_col_style(1, italic);
            sheet.set(0, 0, num(1.));
            sheet.set(1, 1, num(2.));
            save(&path, &wb).unwrap();
            let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
            let original = String::from_utf8(read_part(&path, &part).unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&original).unwrap();
            let mut xml = original.clone();
            for cell in doc
                .descendants()
                .filter(|n| n.tag_name().name() == "c")
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                let range = cell.attribute_node("s").unwrap().range();
                let extra = if force_dom && cell.attribute("r") == Some("A1") {
                    "ph=\"1\""
                } else {
                    ""
                };
                xml.replace_range(range, extra);
            }
            crate::fixups::write_parts(&path, &[(part.clone(), xml.into_bytes())]).unwrap();
            let (mut wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete());
            let sheet = wb.sheet_mut(0);
            sheet.set(0, 0, num(10.));
            sheet.set(0, 1, num(20.)); // Both defaults apply; the row takes precedence.
            sheet.set(2, 1, num(30.));
            let check = |wb: &Workbook, stage: &str| {
                let style = |r, c| wb.styles.get(wb.sheets[0].style_of(r, c));
                assert!(!style(0, 0).bold && !style(1, 1).italic);
                assert_eq!(
                    (style(0, 1).bold, style(0, 1).italic, style(2, 1).italic),
                    (true, false, true),
                    "{stage} force_dom={force_dom} sheet={:?} {:?}",
                    wb.sheets[0].row_styles,
                    wb.sheets[0].col_styles
                );
            };
            check(&wb, "before");
            let receipt = save_atomic_with_receipt(&path, &wb).unwrap();
            assert_eq!(receipt.used_cell_delta, !force_dom);
            let xml = String::from_utf8(read_part(&path, &part).unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let xf = |address| {
                doc.descendants()
                    .find(|n| n.attribute("r") == Some(address))
                    .unwrap()
                    .attribute("s")
                    .unwrap_or("0")
            };
            assert_eq!((xf("A1"), xf("B2")), ("0", "0"));
            assert_ne!(xf("B1"), "0");
            assert_ne!(xf("B3"), "0");
            let saved = load_diag(&path).unwrap().0;
            check(&saved, "after");
            assert_eq!(saved.sheets[0].value(2, 1), Value::Number(30.));
        }
    }

    #[test]
    fn unsupported_axis_xml_uses_the_dom_save_and_keeps_neighbor_values() {
        for (column, columns, row) in [
            (false, "", "<row>"),
            (
                true,
                "<cols><col min='1' max='3'><extLst/></col></cols>",
                "<row r='1'>",
            ),
            (
                true,
                "<cols><col min='2'/><col max='3'/><col min='invalid' max='4'/></cols>",
                "<row r='1'>",
            ),
            (
                false,
                "<cols><col min='16383' max='4294967295' width='24' customWidth='1'/></cols>",
                "<row r='1'>",
            ),
        ] {
            let rows = if row == "<row>" {
                "<row><c><v>7</v></c><c><v>8</v></c></row>".to_owned()
            } else {
                format!("{row}<c r='A1'><v>7</v></c><c r='B1'><v>8</v></c></row>")
            };
            let (_dir, path, part) = fixture(&rows, columns);
            let (mut wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete(), "{:?}", diag.problems);
            let bold = wb.styles.intern(crate::style::CellStyle {
                bold: true,
                ..wb.styles.get(0).clone()
            });
            if column {
                wb.sheets[0].set_col_style(1, bold);
            } else {
                wb.sheets[0].set_row_style(0, bold);
            }
            let receipt = save_atomic_with_receipt(&path, &wb).unwrap();
            assert!(!receipt.used_cell_delta);
            let saved = load_diag(&path).unwrap().0;
            assert!(!saved.sheets[0].source_needs_dom_repair, "{columns} {row}: {}", String::from_utf8_lossy(&read_part(&path,&part).unwrap()));
            assert_eq!(
                saved.sheets[0].value(0, 0),
                Value::Number(7.),
                "{columns} {row}"
            );
            assert_eq!(saved.sheets[0].value(0, 1), Value::Number(8.));
            assert!(
                saved.styles.get(saved.sheets[0].style_of(0, 1)).bold,
                "{part}"
            );
            assert_eq!(
                saved.styles.get(saved.sheets[0].style_of(0, 0)).bold,
                !column
            );
            if columns.contains("4294967295") {
                assert!(saved.sheets[0].cols.size(16383) > 100.);
            }
        }
    }

    #[test]
    fn saves_axis_defaults_and_materializes_inherited_xfs_on_populated_cells() {
        let (_dir, source, part) = fixture(
            "<row r='3'><c r='B3'><v>3</v></c></row>",
            "<dimension ref='B3'/>",
        );
        let mut wb = load_diag(&source).unwrap().0;
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..wb.styles.get(0).clone()
        });
        let sheet = wb.sheet_mut(0);
        sheet.set_col_style(1, bold);
        sheet.set_row_style(4, bold);
        sheet.set(4, 0, num(5.));
        let target = source.with_file_name("axes.xlsx");
        assert!(write_with_style_receipt(&source, &target, &wb, &mut None).unwrap().patched);
        let mut wb = load_diag(&target).unwrap().0;
        let xml = String::from_utf8(read_part(&target, &part).unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let raw = |kind, attr, id, style| {
            doc.descendants()
                .find(|n| n.tag_name().name() == kind && n.attribute(attr) == Some(id))
                .unwrap()
                .attribute(style)
                .unwrap()
        };
        let xf = raw("col", "min", "2", "style");
        assert_ne!(xf, "0");
        assert_eq!(raw("row", "r", "5", "s"), xf);
        assert_eq!(raw("c", "r", "B3", "s"), xf);
        assert_eq!(raw("c", "r", "A5", "s"), xf);
        wb.sheets[0].set(8, 1, num(42.));
        let path = source.with_file_name("new-value.xlsx");
        assert!(write_with_style_receipt(&target, &path, &wb, &mut None).unwrap().patched);
        let xml = String::from_utf8(read_part(&path, &part).unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        assert_eq!(
            doc.descendants()
                .find(|n| n.attribute("r") == Some("B9"))
                .unwrap()
                .attribute("s"),
            Some(xf)
        );
        wb.sheets[0].set_col_style(1, 0);
        wb.sheets[0].set_row_style(4, 0);
        assert!(write_with_style_receipt(&target, &path, &wb, &mut None).unwrap().patched);
        let back = load_diag(&path).unwrap().0;
        assert!(back.sheets[0].row_styles.is_empty() && back.sheets[0].col_styles.is_empty());
    }

    #[test]
    fn stream_missing_dimension_and_expand_shared_formulas() {
        let rows = r#"<row r="1"><c r="A1"><f t="shared" si="2" ref="A1:A2">IF(B1&gt;0,$C$1,0)+'A1'!B1+T[B2]</f><v>12</v></c></row><row r="2"><c r="A2"><f t="shared" si="2"/><v>4</v></c></row><row r="1048576"><c r="XFD1048576"><v>42</v></c></row>"#;
        let (_dir, path, _) = fixture(rows, "");
        let (wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        let sheet = &wb.sheets[0];
        assert_eq!(sheet.len(), 3);
        assert_eq!(sheet.value(1_048_575, 16_383), Value::Number(42.0));
        assert_eq!(
            sheet.get(1, 0).unwrap().formula.as_deref(),
            Some("=IF(B2>0,$C$1,0)+'A1'!B2+T[B2]")
        );
    }

    #[test]
    fn edits_existing_values_and_inserts_missing_rows_without_rebuilding_neighbors() {
        let kept = r#"<c r="D2" s="0" t="n"><v>03.00</v></c>"#;
        let rows = format!(
            r#"<row r="2" spans="1:4"><c r="A2" s="0"><v>1</v></c>{kept}</row><row r="5"/>"#
        );
        let (dir, path, part) = fixture(&rows, r#"<dimension ref="A2:D2"></dimension>"#);
        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        let sheet = &mut wb.sheets[0];
        sheet.remove(1, 0);
        sheet.set(0, 1, num(5.0));
        sheet.set(
            1,
            2,
            Cell {
                value: Value::Text(" 甲<&乙 ".into()),
                formula: None,
            },
        );
        sheet.set(4, 0, num(7.0));
        sheet.set(5, 0, num(8.0));
        let copy = dir.path().join("edited.xlsx");
        assert!(write_if_supported(&path, &copy, &wb).unwrap());
        let receipt = save_atomic_with_receipt(&copy, &wb).unwrap();
        receipt.adopt_document(&mut wb, &copy, true);
        let xml = String::from_utf8(read_part(&copy, &part).unwrap()).unwrap();
        assert!(xml.contains(kept) && xml.contains(r#"<c r="A2" s="0"/>"#));
        assert!(xml.contains(r#"ref="A1:D6""#));
        let (loaded, diag) = load_diag(&copy).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        for (r, c) in [(1, 0), (0, 1), (1, 2), (1, 3), (4, 0), (5, 0)] {
            assert_eq!(loaded.sheets[0].value(r, c), wb.sheets[0].value(r, c));
        }

        wb.sheets[0].set(0, 1, num(15.0));
        let next = dir.path().join("next.xlsx");
        assert!(write_if_supported(&copy, &next, &wb).unwrap());
        assert!(
            !write_if_supported(&path, &next, &wb).unwrap(),
            "an old snapshot cannot patch a different XML part"
        );
    }

    #[test]
    fn clearing_a_value_preserves_the_explicit_style_with_an_edited_merge() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("formatted.xlsx");
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set(0, 0, num(10.0));
        wb.sheets[0].set_style(0, 0, bold);
        save(&file, &wb).unwrap();
        let (mut wb, _) = load_diag(&file).unwrap();
        assert!(
            wb.styles.get(wb.sheets[0].style_of(0, 0)).bold,
            "baseline style missing"
        );
        wb.sheets[0].remove(0, 0);
        wb.sheets[0].merge_range(2, 1, 2, 2);
        let out = dir.path().join("cleared.xlsx");
        assert!(write_if_supported(&file, &out, &wb).unwrap());
        save(&out, &wb).unwrap();
        let (loaded, diag) = load_diag(&out).unwrap();
        assert!(diag.is_complete());
        let sheet = &loaded.sheets[0];
        assert_eq!(sheet.value(0, 0), Value::Empty);
        assert!(
            loaded.styles.get(sheet.style_of(0, 0)).bold,
            "sheet XML: {}",
            String::from_utf8(read_part(&out, sheet.source_part.as_deref().unwrap()).unwrap())
                .unwrap()
        );
    }

    #[test]
    fn editing_an_indexed_string_retains_other_indices_and_rich_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strings.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("first".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("second".into()),
                formula: None,
            },
        );
        save(&path, &wb).unwrap();
        let sst = String::from_utf8(read_part(&path, "xl/sharedStrings.xml").unwrap()).unwrap();
        let rich = "<r><rPr><b/></rPr><t>second</t></r>";
        let xml = sst.replace("<t>second</t>", rich);
        assert!(xml.contains(rich));
        crate::fixups::write_parts(&path, &[("xl/sharedStrings.xml".into(), xml.into_bytes())])
            .unwrap();
        let (mut wb, _) = load_diag(&path).unwrap();
        wb.sheets[0].set(0, 0, num(5.0));
        let out = dir.path().join("indexed.xlsx");
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        let xml = String::from_utf8(read_part(&out, "xl/sharedStrings.xml").unwrap()).unwrap();
        assert!(xml.contains(rich) && !xml.contains("uniqueCount="));
        let (loaded, diag) = load_diag(&out).unwrap();
        assert!(diag.is_complete());
        assert_eq!(loaded.sheets[0].value(0, 1), Value::Text("second".into()));
        assert!(loaded.sheets[0].rich[&(0, 1)][0].bold);
    }

    #[test]
    fn reuse_verified_cell_xf_including_style_only_blanks_and_repeat_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("styles.xlsx");
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set(0, 0, num(2.0));
        wb.sheets[0].set_style(0, 0, bold);
        save(&file, &wb).unwrap();
        let (mut wb, d) = load_diag(&file).unwrap();
        assert!(d.is_complete());
        let part = wb.sheets[0].source_part.clone().unwrap();
        let prior = read_part(&file, "xl/styles.xml").unwrap();
        let base_store = wb.sheets[0].source_cells.as_ref().unwrap().store.clone();
        let bold = wb.sheets[0].style_of(0, 0);
        wb.sheets[0].set_style(345, 3, bold);
        wb.sheets[0].merge_range(500, 1, 501, 2);
        let copy = dir.path().join("one.xlsx");
        assert!(write_if_supported(&file, &copy, &wb).unwrap());
        let receipt = save_atomic_with_receipt(&file, &wb).unwrap();
        receipt.adopt_document(&mut wb, &file, true);
        assert!(Arc::ptr_eq(
            &wb.sheets[0].source_cells.as_ref().unwrap().store,
            &base_store
        ));
        let (first, _) = load_diag(&file).unwrap();
        assert!(first.styles.get(first.sheets[0].style_of(345, 3)).bold);
        assert_eq!(first.sheets[0].merges, vec![(500, 1, 501, 2)]);
        wb.sheets[0].set_style(0, 0, 0);
        wb.sheets[0].set_style(346, 3, bold);
        wb.sheets[0].unmerge_range(500, 1, 501, 2);
        assert!(write_if_supported(&file, &copy, &wb).unwrap());
        assert_eq!(read_part(&copy, "xl/styles.xml").unwrap(), prior);
        let xml = String::from_utf8(read_part(&copy, &part).unwrap()).unwrap();
        assert!(!xml.contains("<mergeCells"));
        let (second, _) = load_diag(&copy).unwrap();
        assert!(!second.styles.get(second.sheets[0].style_of(0, 0)).bold);
        assert!(second.styles.get(second.sheets[0].style_of(346, 3)).bold);
        assert_eq!(second.sheets[0].value(0, 0), Value::Number(2.0));
        let custom = wb.styles.intern(crate::style::CellStyle {
            rotation: 39,
            ..Default::default()
        });
        wb.sheets[0].set_style(0, 1, custom);
        assert!(!write_if_supported(&file, &copy, &wb).unwrap());
    }

    #[test]
    fn new_font_xfs_survive_two_atomic_saves_and_preserve_raw_properties() {
        let (dir, file, part) = fixture(r#"<row r="1"><c r="A1"><v>42</v></c></row>"#, "");
        let styles = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:e="urn:test">
<fonts count="1"><font><sz val="11"/><name val="Calibri"/><family val="2"/></font></fonts>
<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
<cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" e:keep="yes"><alignment readingOrder="2"/></xf></cellXfs>
<cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#;
        crate::fixups::write_parts(&file, &[("xl/styles.xml".into(), styles.as_bytes().into())]).unwrap();
        let (mut wb, d) = load_diag(&file).unwrap();
        assert!(d.is_complete(), "{:?}", d.problems);
        let mut style = wb.styles.get(wb.sheets[0].style_of(0, 0)).clone();
        style.bold = true;
        style.italic = true;
        style.underline = true;
        style.wrap = true;
        style.indent = 2;
        style.halign = 2;
        style.size = 15.0;
        let first = wb.styles.intern(style.clone());
        wb.sheets[0].set_style(0, 0, first);
        let probe = dir.path().join("delta.xlsx");
        for pass in 1..=2 {
            if pass == 2 {
                wb.sheets[0].set_style(100, 2, first);
                style.italic = false;
                style.double_underline = true;
                style.wrap = false;
                style.shrink_to_fit = true;
                style.indent = 1;
                style.halign = 3;
                style.size = 16.0;
                let second = wb.styles.intern(style.clone());
                wb.sheets[0].set_style(0, 0, second);
            }
            assert!(write_if_supported(&file, &probe, &wb).unwrap(), "delta pass {pass}");
            let receipt = save_atomic_with_receipt(&file, &wb).unwrap();
            assert!(receipt.used_cell_delta);
            receipt.adopt_document(&mut wb, &file, true);
            let raw = String::from_utf8(read_part(&file, "xl/styles.xml").unwrap()).unwrap();
            assert_eq!(raw.matches(r#"e:keep="yes""#).count(), pass + 1);
            assert_eq!(raw.matches(r#"readingOrder="2""#).count(), pass + 1);
            assert_eq!(raw.matches(r#"<family val="2"/>"#).count(), pass + 1);
            assert!(raw.contains(&format!(r#"<cellXfs count="{}">"#, pass + 1)));
            let sheet = String::from_utf8(read_part(&file, &part).unwrap()).unwrap();
            assert!(sheet.contains(&format!(r#"<c r="A1" s="{pass}"><v>42</v></c>"#)));
            let (loaded, diag) = load_diag(&file).unwrap();
            assert!(diag.is_complete(), "{:?}", diag.problems);
            let view = &loaded.sheets[0];
            let saved = loaded.styles.get(view.style_of(0, 0));
            assert!(saved.underline);
            assert_eq!(saved.double_underline, pass == 2);
            assert_eq!(view.value(0, 0), Value::Number(42.0));
            assert!(saved.bold);
            assert_eq!(saved.italic, pass == 1);
            assert_eq!(saved.size, style.size);
            assert_eq!((saved.wrap,saved.shrink_to_fit,saved.indent,saved.halign),
                       (style.wrap,style.shrink_to_fit,style.indent,style.halign));
            if pass == 2 {
                let copied = loaded.styles.get(view.style_of(100, 2));
                assert!(copied.bold && copied.italic);
                assert_eq!(copied.size, 15.0);
            }
        }
    }

    #[test]
    fn fill_font_and_number_edits_reopen_without_losing_raw_xf_fields() {
        let (dir, file, _) = fixture(r#"<row r="1"><c r="A1"><v>42</v></c><c r="B1"><v>17</v></c></row>"#, "");
        let base = r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" e:keep="yes"><alignment readingOrder="2"/></xf>"#;
        let template = format!(r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:e="urn:keep"><fonts count="1"><font><name val="Calibri"/><sz val="11"/><family val="2"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf fontId="0" fillId="0" numFmtId="0"/></cellStyleXfs><cellXfs count="1">{base}</cellXfs></styleSheet>"#);
        for (kind, styles_xml) in [("missing", template.clone()), ("empty", template.replace("<fonts ", "<numFmts count=\"0\"/><fonts "))] {
            let path = dir.path().join(format!("derived-{kind}.xlsx"));
            std::fs::copy(&file, &path).unwrap();
            crate::fixups::write_parts(&path, &[("xl/styles.xml".into(), styles_xml.as_bytes().into())]).unwrap();
            let (mut wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete());
            let custom = "0.000\" & units\"";
            for (fill, color, strike, format) in [
                (Some([12,34,56]), [21,43,65], true, custom),
                (None, [0,0,0], false, "0.00%"),
            ] {
                let mut s = wb.styles.get(wb.sheets[0].style_of(0,0)).clone();
                s.fill = fill;
                s.color = color;
                s.strikethrough = strike;
                s.format = format.into();
                let id = wb.styles.intern(s);
                wb.sheets[0].set_style(0,0,id);
                let receipt = save_atomic_with_receipt(&path, &wb).unwrap();
                assert!(receipt.used_cell_delta, "{kind}: {format}");
                receipt.adopt_document(&mut wb, &path, true);
                let raw = String::from_utf8(read_part(&path,"xl/styles.xml").unwrap()).unwrap();
                assert!(raw.contains(base));
                let doc = roxmltree::Document::parse(&raw).unwrap();
                let xfs = doc.descendants().find(|n| n.tag_name().name() == "cellXfs").unwrap();
                assert!(xfs.children().filter(|n| n.is_element()).all(|xf|
                    xf.attribute(("urn:keep","keep")) == Some("yes") &&
                    xf.children().any(|n| n.attribute("readingOrder") == Some("2"))));
                assert_eq!(doc.descendants().filter(|n| n.attribute("formatCode") == Some(custom)).count(), 1);
                let (view, diag) = load_diag(&path).unwrap();
                assert!(diag.is_complete(), "{:?}", diag.problems);
                let style = view.styles.get(view.sheets[0].style_of(0,0));
                assert_eq!((style.fill,style.color,style.strikethrough,style.format.as_str()), (fill,color,strike,format));
                assert_eq!(view.sheets[0].value(0,1), Value::Number(17.0));
                assert_eq!(view.styles.get(view.sheets[0].style_of(0,1)).fill, None);
                if kind == "empty" {
                    // The next edit starts from the actual file's style map.
                    wb = view;
                }
            }
        }
    }

    #[test]
    fn derived_xfs_preserve_border_extensions_and_theme_pattern_colors() {
        use crate::style_ext::FillPattern;
        use crate::style_theme::{ThemeRef, XfTheme};
        let (dir, path, part) = fixture(r#"<row r="1"><c r="A1" s="0"><v>3</v></c></row>"#, "");
        let seed = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:e="urn:vendor">
<fonts count="1"><font><name val="Calibri"/><family val="2"/><color theme="1"/><sz val="11"/><scheme val="minor"/></font></fonts>
<fills count="1"><fill><patternFill patternType="none"/></fill></fills>
<borders count="1"><border outline="0"><right e:keep="yes"/><diagonal/></border></borders>
<cellStyleXfs count="1"><xf/></cellStyleXfs><cellXfs count="1"><xf fontId="0" fillId="0" borderId="0" numFmtId="0" xfId="0" e:vendor="v"><alignment readingOrder="2"/></xf></cellXfs>
</styleSheet>"#;
        crate::fixups::write_parts(&path, &[("xl/styles.xml".into(), seed.as_bytes().to_vec())])
            .unwrap();
        let mut wb = load_diag(&path).unwrap().0;
        let base = wb.sheets[0].style_of(0, 0);
        let mut style = wb.styles.get(base).clone();
        style.font = "A & B".into();
        style.valign = 2;
        style.rotation = -30;
        style.border[0] = crate::style::Border {
            style: 1,
            color: [10, 20, 30],
        };
        style.fill = Some([31, 41, 51]);
        let id = wb.styles.intern(style);
        let font = ThemeRef { idx: 4, tint: 0.25 };
        wb.styles.set_theme(
            id,
            XfTheme {
                font: Some(font),
                fill: None,
            },
        );
        wb.styles.set_pattern(
            id,
            FillPattern {
                kind: "darkTrellis".into(),
                fg: Some([31, 41, 51]),
                fg_theme: None,
                fg_indexed: None,
                bg: None,
                bg_theme: Some((5, -0.25)),
                bg_indexed: None,
            },
        );
        wb.sheets[0].set_style(0, 0, id);
        let target = dir.path().join("styled.xlsx");
        assert!(write_if_supported(&path, &target, &wb).unwrap());
        let encoded = String::from_utf8(read_part(&target, "xl/styles.xml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&encoded).unwrap();
        let last = |family| {
            doc.root_element()
                .children()
                .find(|e| e.tag_name().name() == family)
                .unwrap()
                .last_element_child()
                .unwrap()
        };
        let new_border = last("borders");
        assert_eq!(new_border.attribute("outline"), Some("0"));
        assert_eq!(
            new_border
                .children()
                .find(|e| e.tag_name().name() == "right")
                .unwrap()
                .attribute(("urn:vendor", "keep")),
            Some("yes")
        );
        let left = new_border.first_element_child().unwrap();
        assert_eq!(left.tag_name().name(), "left");
        assert_eq!(left.attribute("style"), Some("thin"));
        assert_eq!(
            left.first_element_child().unwrap().attribute("rgb"),
            Some("FF0A141E")
        );
        assert_eq!(
            last("cellXfs").attribute(("urn:vendor", "vendor")),
            Some("v")
        );
        assert_eq!(
            last("cellXfs")
                .first_element_child()
                .unwrap()
                .attribute("readingOrder"),
            Some("2")
        );
        assert_eq!(
            last("cellXfs")
                .first_element_child()
                .unwrap()
                .attribute("textRotation"),
            Some("120")
        );
        let xml = String::from_utf8(read_part(&target, &part).unwrap()).unwrap();
        assert!(xml.contains(r#"s="1""#));
        let back = load_diag(&target).unwrap().0;
        let sid = back.sheets[0].style_of(0, 0);
        assert_eq!(
            (
                back.styles.get(sid).font.as_str(),
                back.styles.get(sid).rotation,
                back.styles.get(sid).valign
            ),
            ("A & B", -30, 2)
        );
        assert_eq!(back.styles.theme_of(sid).font, Some(font));
        assert_eq!(back.styles.pattern_of(sid), wb.styles.pattern_of(id));
    }

    #[test]
    fn format_of_a_fresh_default_cell_can_be_changed_after_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("default-format.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0,0,num(42.0));
        save(&file, &wb).unwrap();
        for (fill, code) in [(Some([12,34,56]), "0.000"), (None, "0.00%")] {
            let mut wb = load_diag(&file).unwrap().0;
            let original = wb.sheets[0].style_of(0,0);
            let mut style = wb.styles.get(original).clone();
            style.fill = fill;
            style.format = code.into();
            let id = wb.styles.intern(style);
            wb.sheets[0].set_style(0,0,id);
            // Explicitly removing the original theme-backed font is a different edit.
            let theme = wb.styles.theme_of(original);
            if theme != wb.styles.theme_of(id) {
                assert!(write_if_supported(&file, &dir.path().join("fixed-color.xlsx"), &wb).unwrap());
                wb.styles.set_theme(id, theme);
            }
            assert!(save_atomic_with_receipt(&file, &wb).unwrap().used_cell_delta, "{code}");
            let wb = load_diag(&file).unwrap().0;
            let saved = wb.styles.get(wb.sheets[0].style_of(0,0));
            assert_eq!((saved.fill,saved.format.as_str()),(fill,code));
        }
    }

    #[test]
    fn first_save_receipt_supports_font_change_without_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("created.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, num(13.0));
        save_atomic_with_receipt(&file, &wb).unwrap().adopt_document(&mut wb, &file, true);
        let mut style = wb.styles.get(0).clone();
        style.bold = true;
        let id = wb.styles.intern(style);
        wb.sheets[0].set_style(0, 0, id);
        let receipt = save_atomic_with_receipt(&file, &wb).unwrap();
        assert!(receipt.used_cell_delta);
        let (back, diag) = load_diag(&file).unwrap();
        assert!(diag.is_complete());
        assert!(back.styles.get(back.sheets[0].style_of(0, 0)).bold);
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(13.0));
    }

    #[test]
    fn generated_xf_is_reused_only_on_its_verified_source() {
        let rows = r#"<row r="1"><c r="A1"><v>1</v></c><c r="B1" s="1"><v>2</v></c></row>"#;
        let (dir, file, _) = fixture(rows, "");
        let raw = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:e="urn:test">
<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
<cellStyleXfs count="1"><xf fontId="0"/></cellStyleXfs>
<cellXfs count="2"><xf fontId="0"/><xf fontId="0" e:keep="other"/></cellXfs></styleSheet>"#;
        crate::fixups::write_parts(&file, &[("xl/styles.xml".into(), raw.as_bytes().into())]).unwrap();
        let (mut wb, d) = load_diag(&file).unwrap();
        assert!(d.is_complete());
        let mut style = wb.styles.get(wb.sheets[0].style_of(0, 0)).clone();
        style.bold = true;
        let id = wb.styles.intern(style);
        wb.sheets[0].set_style(0, 0, id);
        let receipt = save_atomic_with_receipt(&file, &wb).unwrap();
        assert!(receipt.used_cell_delta);
        receipt.adopt_document(&mut wb, &file, true);
        wb.sheets[0].set_style(0, 1, id);
        let target = dir.path().join("different-source.xlsx");
        assert!(!write_if_supported(&file, &target, &wb).unwrap());
        assert!(!target.exists());
    }

    #[test]
    fn new_font_xf_rejects_ambiguous_raw_sources() {
        let rows = r#"<row r="1"><c r="A1" s="1"><v>1</v></c><c r="B1" s="2"><v>2</v></c></row>"#;
        let (dir, file, _) = fixture(rows, "");
        let style = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:e="urn:test">
<fonts count="1"><font><name val="Calibri"/><sz val="11"/></font></fonts>
<fills count="1"><fill><patternFill patternType="none"/></fill></fills>
<borders count="1"><border/></borders>
<cellStyleXfs count="1"><xf fontId="0"/></cellStyleXfs>
<cellXfs count="3"><xf fontId="0"/><xf fontId="0" e:tag="left"/><xf fontId="0" e:tag="right"/></cellXfs></styleSheet>"#;
        crate::fixups::write_parts(&file, &[("xl/styles.xml".into(), style.as_bytes().into())]).unwrap();
        let (mut wb, d) = load_diag(&file).unwrap();
        assert!(d.is_complete());
        let source = wb.sheets[0].style_of(0, 0);
        assert_eq!(wb.sheets[0].style_of(0, 1), source);
        let mut style = wb.styles.get(source).clone();
        style.italic = true;
        let id = wb.styles.intern(style);
        wb.sheets[0].set_style(0, 0, id);
        let target = dir.path().join("resolved-via-non-canonical.xlsx");
        assert!(
            write_if_supported(&file, &target, &wb).unwrap(),
            "exact per-cell non_canonical_xfs resolves A1's raw XF 1 safely"
        );
        let styles_out = crate::xlsx::read_zip_text(
            &mut zip::ZipArchive::new(File::open(&target).unwrap()).unwrap(),
            "xl/styles.xml",
        )
        .unwrap();
        assert!(
            styles_out.matches(r#"e:tag="left""#).count() == 2,
            "derived XF for A1 must clone e:tag=\"left\" from raw XF 1: {styles_out}"
        );
        assert!(
            styles_out.matches(r#"e:tag="right""#).count() == 1,
            "B1's e:tag=\"right\" must remain untouched: {styles_out}"
        );
        let (reloaded, diag_re) = load_diag(&target).unwrap();
        assert!(diag_re.is_complete());
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(0, 0)).italic);
        assert!(!reloaded.styles.get(reloaded.sheets[0].style_of(0, 1)).italic);

        // Without per-cell non_canonical_xfs, raw XF 1 vs 2 is genuinely ambiguous and must reject.
        wb.sheets[0].source_cells.as_mut().unwrap().non_canonical_xfs = None;
        let target = dir.path().join("ambiguous.xlsx");
        assert!(!write_if_supported(&file, &target, &wb).unwrap());
        assert!(!target.exists());

        // With no cell style attribute the model uses its own default. A
        // workbook can assign different font properties to raw XF zero.
        let (dir, file, _) = fixture(r#"<row r="1"><c r="A1"><v>3</v></c></row>"#, "");
        let raw = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<fonts count="1"><font><sz val="25"/><i/></font></fonts>
<cellStyleXfs count="1"><xf fontId="0"/></cellStyleXfs>
<cellXfs count="1"><xf fontId="0"/></cellXfs></styleSheet>"#;
        crate::fixups::write_parts(&file, &[("xl/styles.xml".into(), raw.as_bytes().into())]).unwrap();
        let (mut wb, d) = load_diag(&file).unwrap();
        assert!(d.is_complete());
        let mut style = wb.styles.get(wb.sheets[0].style_of(0, 0)).clone();
        assert_ne!(style.size, 25.0);
        style.bold = true;
        let id = wb.styles.intern(style);
        wb.sheets[0].set_style(0, 0, id);
        let target = dir.path().join("wrong-default.xlsx");
        assert!(!write_if_supported(&file, &target, &wb).unwrap());
        assert!(!target.exists());
    }

    #[test]
    fn array_and_spill_regions_protect_only_affected_coordinates_and_shape_changes() {
        let rows = r#"<row r="1"><c r="A1"><f t="array" ref="A1:A2">ROW(A1:A2)</f><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row>"#;
        let (dir, path, part) = fixture(rows, "");
        let (mut wb, _) = load_diag(&path).unwrap();
        assert_eq!(wb.sheets[0].arrays.len(), 1);
        let out = dir.path().join("array.xlsx");
        wb.sheets[0].set(25, 2, num(23.0));
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        let xml = String::from_utf8(read_part(&out, &part).unwrap()).unwrap();
        assert!(xml.contains(rows));
        wb.sheets[0].merge_range(1, 0, 1, 1);
        assert!(!write_if_supported(&path, &out, &wb).unwrap());
        wb.sheets[0].unmerge_range(1, 0, 1, 1);
        wb.sheets[0].set(1, 0, num(8.0));
        assert!(!write_if_supported(&path, &out, &wb).unwrap());
        wb.sheets[0].set(1, 0, num(2.0));
        wb.sheets[0].spill_shapes.insert(CellRef::new(8, 3), (2, 1));
        wb.sheets[0].spilled.insert(CellRef::new(9, 3));
        assert!(!write_if_supported(&path, &out, &wb).unwrap());
        let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
        wb.sheets[0].source_cells = SourceCells::capture(&mut zip, &part, &wb.sheets[0]);
        wb.sheets[0].set(26, 2, num(24.0));
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        wb.sheets[0].set(9, 3, num(8.0));
        assert!(!write_if_supported(&path, &out, &wb).unwrap());
    }

    #[test]
    fn large_edit_above_old_cell_limit_uses_delta() {
        let (dir, path, _) = fixture("", "");
        let (mut wb, _) = load_diag(&path).unwrap();
        for r in 0..20_000 {
            wb.sheets[0].set(r, 1, num(r as f64));
        }
        let out = dir.path().join("many.xlsx");
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        let (wb, d) = load_diag(&out).unwrap();
        assert!(d.is_complete());
        assert_eq!(wb.sheets[0].len(), 20_000);
        assert_eq!(wb.sheets[0].value(19_999, 1), Value::Number(19_999.0));
    }

    #[test]
    fn formula_edit_drops_actual_calc_chain_and_preserves_unrelated_relationships() {
        let (dir, path, part) = fixture(r#"<row r="1"><c r="A1"><f>1+1</f><v>2</v></c></row>"#, "");
        let rels_name = "xl/_rels/workbook.xml.rels";
        let ct = "[Content_Types].xml";
        let chain = "xl/calculation/custom.xml";
        let rels=String::from_utf8(read_part(&path,rels_name).unwrap()).unwrap().replace("</Relationships>",
            r#"<Relationship Id="rIdCalc" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/calcChain" Target="calculation/custom.xml"/></Relationships>"#);
        let types=String::from_utf8(read_part(&path,ct).unwrap()).unwrap().replace("</Types>",
            r#"<Override PartName="/xl/calculation/custom.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml"/></Types>"#);
        crate::fixups::write_parts(&path,&[(rels_name.into(),rels.into_bytes()),(ct.into(),types.into_bytes()),(chain.into(),br#"<calcChain xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><c r="A1" i="1"/></calcChain>"#.to_vec())]).unwrap();
        let (mut wb, d) = load_diag(&path).unwrap();
        assert!(d.is_complete());
        let out = dir.path().join("edited.xlsx");
        wb.sheets[0].set_formula_cache(0, 0, Value::Number(3.0));
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        assert_eq!(
            read_part(&path, chain).unwrap(),
            read_part(&out, chain).unwrap()
        );
        wb.sheets[0].set(
            0,
            0,
            Cell {
                formula: Some("=1+3".into()),
                value: Value::Number(4.0),
            },
        );
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        save_atomic_with_receipt(&out, &wb).unwrap();
        let norel = String::from_utf8(read_part(&out, rels_name).unwrap()).unwrap();
        let noct = String::from_utf8(read_part(&out, ct).unwrap()).unwrap();
        assert!(
            read_part(&out, chain).is_none()
                && !norel.contains("/calcChain")
                && !noct.contains("calcChain+xml")
        );
        assert!(norel.contains("/worksheet") && noct.contains("/xl/workbook.xml"));
        let workbook = String::from_utf8(read_part(&out, "xl/workbook.xml").unwrap()).unwrap();
        assert!(
            workbook.contains("calcId=\"0\"") && workbook.contains("fullCalcOnLoad=\"1\""),
            "{workbook}"
        );
        let (wb, _) = load_diag(&out).unwrap();
        assert_eq!(
            wb.sheets[0].get(0, 0).unwrap().formula.as_deref(),
            Some("=1+3")
        );
        assert!(
            String::from_utf8(read_part(&out, &part).unwrap())
                .unwrap()
                .contains("<f>1+3</f>")
        );
    }

    #[test]
    fn modern_formula_prefix_is_not_an_encoded_character() {
        assert!(xml_text("_x000D_").is_none());
        let (dir, path, part) = fixture("", "");
        let (mut wb, _) = load_diag(&path).unwrap();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                formula: Some("=XLOOKUP(1,B1:B3,C1:C3)".into()),
                value: Value::Number(4.0),
            },
        );
        let out = dir.path().join("modern.xlsx");
        assert!(write_if_supported(&path, &out, &wb).unwrap());
        let xml = String::from_utf8(read_part(&out, &part).unwrap()).unwrap();
        assert!(xml.contains("<f>_xlfn.XLOOKUP(1,B1:B3,C1:C3)</f>"), "{xml}");
    }

    #[test]
    fn prefixed_worksheet_cell_changes_use_original_namespace_and_keep_extension_bytes() {
        let (dir,path,part) = fixture("", "");
        let extension = r#"<x:extLst><x:ext uri="test"><setting xmlns="urn:vendor"><x:label>xx</x:label></setting></x:ext></x:extLst>"#;
        let xml = format!(r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns="urn:default"><x:dimension ref="A1"/><x:sheetData><x:row r='1'><x:c r="A1"><x:v>2</x:v></x:c></x:row></x:sheetData>{extension}</x:worksheet>"#);
        crate::patch::append_entry(&path,&part,xml.as_bytes()).unwrap();
        let (mut wb,diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        wb.sheets[0].set(0,0,num(5.));
        wb.sheets[0].set(2,1,Cell { value: Value::Text("x:c".into()), formula:None });
        let out = dir.path().join("prefixed.xlsx");
        let receipt = save_atomic_with_receipt(&out,&wb).unwrap();
        assert!(receipt.used_cell_delta);
        let saved = String::from_utf8(read_part(&out,&part).unwrap()).unwrap();
        assert!(saved.contains(extension));
        let doc = roxmltree::Document::parse(&saved).unwrap();
        let cells: Vec<_> = doc.descendants().filter(|e| e.tag_name().name()=="c").collect();
        assert_eq!(cells.len(),2);
        assert!(cells.iter().flat_map(|c| c.descendants()).filter(|n| n.is_element())
            .all(|n| n.tag_name().namespace()==Some("http://schemas.openxmlformats.org/spreadsheetml/2006/main")));
        let back = load_diag(&out).unwrap().0;
        assert_eq!(back.sheets[0].value(0,0),Value::Number(5.));
        assert_eq!(back.sheets[0].value(2,1),Value::Text("x:c".into()));
    }

    #[test]
    fn fixed_array_cache_edits_preserve_definition_and_decline_tail_input() {
        let rows = r#"<row r="1"><c r="A1"><f t="array" ref="A1:A2" aca="1">B1:B2*2</f><v>4</v></c><c r="B1"><v>2</v></c></row><row r="2"><c r="A2"><v>6</v></c><c r="B2"><v>3</v></c></row>"#;
        let (dir,path,part) = fixture(rows,"");
        let (mut wb,diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        wb.sheets[0].set(0,1,num(5.));
        wb.sheets[0].set(1,1,num(7.));
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(1,0),Value::Number(14.));
        let out = dir.path().join("fixed-cache.xlsx");
        let receipt = save_atomic_with_receipt(&out,&wb).unwrap();
        assert!(receipt.used_cell_delta);
        let xml = String::from_utf8(read_part(&out,&part).unwrap()).unwrap();
        assert!(xml.contains(r#"<f t="array" ref="A1:A2" aca="1">B1:B2*2</f><v>10</v>"#));
        let reopened = load_diag(&out).unwrap().0;
        assert_eq!(reopened.sheets[0].value(1,0),Value::Number(14.));
        assert_eq!(reopened.sheets[0].arrays,wb.sheets[0].arrays);
        receipt.adopt_document(&mut wb,&out,true);
        wb.sheets[0].set(1,0,num(99.));
        assert!(!write_if_supported(&out,&dir.path().join("override.xlsx"),&wb).unwrap());
    }

    #[test]
    fn changing_a_shared_formula_master_or_child_uses_delta_and_promotes_next_child() {
        let rows = r#"<row r="1"><c r="A1"><f t="shared" si="0" ref="A1:A3">B1+1</f><v>2</v></c></row><row r="2"><c r="A2"><f t="shared" si="0"/><v>3</v></c></row><row r="3"><c r="A3"><f t="shared" si="0"/><v>4</v></c></row>"#;
        let (dir, path, part) = fixture(rows, "");
        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        wb.sheets[0].set_formula_cache(0, 0, Value::Number(11.0));
        let target = dir.path().join("cache.xlsx");
        assert!(write_if_supported(&path, &target, &wb).unwrap());
        let xml = String::from_utf8(read_part(&target, &part).unwrap()).unwrap();
        assert!(xml.contains(r#"<f t="shared" si="0" ref="A1:A3">B1+1</f><v>11</v>"#));
        wb.sheets[0].set_formula_cache(1, 0, Value::Number(18.0));
        assert!(write_if_supported(&path, &target, &wb).unwrap());
        let xml = String::from_utf8(read_part(&target, &part).unwrap()).unwrap();
        assert!(xml.contains(r#"<f t="shared" si="0"/><v>18</v>"#));

        // Overwrite child A2 with a literal -> A2 becomes normal cell via delta!
        wb.sheets[0].set(1, 0, num(99.0));
        let child_out = dir.path().join("child-edit.xlsx");
        assert!(write_if_supported(&path, &child_out, &wb).unwrap());
        let back_child = load_diag(&child_out).unwrap().0;
        assert_eq!(back_child.sheets[0].value(1, 0), Value::Number(99.0));
        assert_eq!(back_child.sheets[0].get(2, 0).unwrap().formula.as_deref(), Some("=B3+1"));

        // Overwrite master A1 while A2 is literal -> A3 is promoted to master!
        wb.sheets[0].set(0, 0, num(4.0));
        assert!(write_if_supported(&path, &target, &wb).unwrap());
        let xml = String::from_utf8(read_part(&target, &part).unwrap()).unwrap();
        assert!(xml.contains(r#"<f t="shared" ref="A3" si="0">B3+1</f>"#), "{xml}");
        let reopened = load_diag(&target).unwrap().0;
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(4.0));
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(99.0));
        assert_eq!(reopened.sheets[0].get(2, 0).unwrap().formula.as_deref(), Some("=B3+1"));
    }

    #[test]
    fn cell_protection_new_dynamic_spill_and_layout_aux_edits_use_delta() {
        let (dir, path, _) = fixture("<row r='1'><c r='A1'><v>10</v></c></row>", "");
        let (mut wb, _) = load_diag(&path).unwrap();
        // 1. Cell protection (locked=false, hidden=true) uses font_delta + xlsx_delta
        let mut st = wb.styles.get(wb.sheets[0].style_of(0, 0)).clone();
        st.locked = false;
        st.hidden = true;
        let sid = wb.styles.intern(st);
        wb.sheets[0].set_style(0, 0, sid);
        // 2. Brand-new dynamic array formula injects xl/metadata.xml in delta path
        wb.sheets[0].set(
            0,
            1,
            Cell {
                formula: Some("=SEQUENCE(3)".into()),
                value: Value::Empty,
            },
        );
        crate::formula::recalc_all(&mut wb);
        // 3. Layout, freeze, filter, and page setup dirty flags stream in delta path
        wb.sheets[0].rows.set(0, 40.0);
        wb.sheets[0].cols.set(1, 120.0);
        wb.sheets[0].layout_dirty = true;
        wb.sheets[0].freeze = Some((1, 1));
        wb.sheets[0].freeze_dirty = true;
        wb.sheets[0].filter = Some(crate::sort_filter::Filter::new(0, 0, 2, 1));
        wb.sheets[0].filter_dirty = true;
        wb.sheets[0].page.landscape = true;
        wb.sheets[0].page.print_area = Some((0, 0, 2, 1));
        wb.sheets[0].page_dirty = true;

        let out = dir.path().join("all-delta.xlsx");
        let receipt = save_atomic_with_receipt(&out, &wb).unwrap();
        assert!(receipt.used_cell_delta);
        let (back, diag) = load_diag(&out).unwrap();
        assert!(diag.is_complete());
        let s0 = &back.sheets[0];
        let back_st = back.styles.get(s0.style_of(0, 0));
        assert!(!back_st.locked && back_st.hidden);
        assert_eq!(s0.spill_shapes.get(&CellRef::new(0, 1)), Some(&(3, 1)));
        assert_eq!(s0.value(2, 1), Value::Number(3.0));
        assert_eq!(s0.rows.size(0), 40.0);
        assert!((s0.cols.size(1) - 120.0).abs() < 1.0);
        assert_eq!(s0.freeze, Some((1, 1)));
        assert_eq!(s0.filter.as_ref().unwrap().range, (0, 0, 2, 1));
        assert!(s0.page.landscape);
        assert_eq!(s0.page.print_area, Some((0, 0, 2, 1)));
    }

    #[test]
    fn high_dirty_parallel_rewrite_sst_header_precheck_and_trusted_parts_roundtrip() {
        // 1. SST root count attribute header precheck
        assert_eq!(
            sst_root_has_count_attrs(
                b"<?xml version=\"1.0\"?><sst xmlns=\"u\" count=\"5\" uniqueCount=\"3\"><si><t>a</t></si></sst>"
                    .as_slice()
            )
            .unwrap(),
            Some(true)
        );
        assert_eq!(
            sst_root_has_count_attrs(
                b"<?xml version=\"1.0\"?><sst xmlns=\"u\"><si><t>a</t></si></sst>".as_slice()
            )
            .unwrap(),
            Some(false)
        );

        // 2. High-dirty sheet (>= 16,384 dirty cells) triggers parallel rewrite inside xlsx_delta
        // while preserving `<extLst>` outside `<sheetData>` and raw-copying untouched Sheet2.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("high-dirty-chain.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, num(1.0));
        for r in 1..20_000u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(f64::from(r + 1)),
                    formula: Some(format!("=A{r}+1").into()),
                },
            );
        }
        let mut sh2 = Sheet::new("Sheet2");
        sh2.set(
            0,
            0,
            Cell {
                value: Value::Text("保留不变".into()),
                formula: None,
            },
        );
        wb.sheets.push(sh2);
        save(&path, &wb).unwrap();

        // Inject an unmodeled `<extLst>` footer into sheet1.xml to prove shell preservation.
        let s1_part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let mut raw_s1 = String::from_utf8(read_part(&path, &s1_part).unwrap()).unwrap();
        let close = raw_s1.rfind("</worksheet>").unwrap();
        raw_s1.insert_str(close, "<extLst><ext uri=\"{12345678-1234-1234-1234-1234567890AB}\"/></extLst>");
        crate::fixups::write_parts(&path, &[(s1_part.clone(), raw_s1.into_bytes())]).unwrap();

        let (mut loaded, _) = load_diag(&path).unwrap();
        loaded.sheets[0].set(0, 0, num(100.0));
        crate::formula::recalc_all(&mut loaded);

        let out = dir.path().join("high-dirty-saved.xlsx");
        let receipt = save_atomic_with_receipt(&out, &loaded).unwrap();
        assert!(receipt.used_cell_delta);

        let saved_s1 = String::from_utf8(read_part(&out, &s1_part).unwrap()).unwrap();
        assert!(saved_s1.contains("{12345678-1234-1234-1234-1234567890AB}"));

        let (back, diag) = load_diag(&out).unwrap();
        assert!(diag.is_complete());
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(100.0));
        assert_eq!(back.sheets[0].value(19_999, 0), Value::Number(20_099.0));
        assert_eq!(back.sheets[1].value(0, 0), Value::Text("保留不变".into()));
    }

    #[test]
    fn high_dirty_shared_formula_sheet_preserves_sst_and_clean_shell() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared-sst-high-dirty.xlsx");
        let mut wb = Workbook::new_blank();
        for r in 0..20_000u32 {
            let row1 = r + 1;
            wb.sheets[0].set(r, 0, num(f64::from(row1)));
            wb.sheets[0].set(
                r,
                1,
                Cell {
                    value: Value::Text(format!("部门-{:03}", r % 100).into()),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Text(if row1 > 10 { "A&B<C" } else { "ok" }.into()),
                    formula: Some(format!("=IF(A{row1}>10,\"A&B<C\",\"ok\")").into()),
                },
            );
        }
        save(&path, &wb).unwrap();

        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(
            loaded.sheets[0]
                .source_cells
                .as_ref()
                .is_some_and(|sc| sc.clean_shell.is_some()),
            "shared-formula sheet with clean rows should retain clean_shell"
        );
        assert!(
            loaded.sheets[0]
                .source_cells
                .as_ref()
                .is_some_and(|sc| sc.sst_arcs.is_some()),
            "sheet with clean SST should retain sst_arcs"
        );

        // Mutate >= 16,384 numeric cells without touching any text cells.
        for r in 0..17_000u32 {
            loaded.sheets[0].set(r, 0, num(f64::from(r + 100)));
        }

        let out = dir.path().join("shared-sst-high-dirty-out.xlsx");
        let receipt = save_atomic_with_receipt(&out, &loaded).unwrap();
        assert!(receipt.used_cell_delta);

        let s1_part = crate::patch::sheet_targets(&out).unwrap()["Sheet1"].clone();
        let saved_s1 = String::from_utf8(read_part(&out, &s1_part).unwrap()).unwrap();
        assert!(
            saved_s1.contains("t=\"s\""),
            "high-dirty rewrite must emit SST indices (t=\"s\") instead of inlineStr"
        );
        assert!(
            !saved_s1.contains("inlineStr"),
            "high-dirty numeric edit must not bloat text cells into inlineStr"
        );
        assert_eq!(
            read_part(&out, "xl/sharedStrings.xml"),
            read_part(&path, "xl/sharedStrings.xml"),
            "untouched sharedStrings.xml should be raw-copied without rewrite"
        );

        let (back, diag2) = load_diag(&out).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(100.0));
        assert_eq!(back.sheets[0].value(16_999, 0), Value::Number(17_099.0));
        assert_eq!(back.sheets[0].value(19_999, 0), Value::Number(20_000.0));
        assert_eq!(back.sheets[0].value(42, 1), Value::Text("部门-042".into()));
        assert_eq!(
            back.sheets[0].get(4, 2).unwrap().formula.as_deref(),
            Some("=IF(A5>10,\"A&B<C\",\"ok\")")
        );
        assert_eq!(
            back.sheets[0].get(19_999, 2).unwrap().formula.as_deref(),
            Some("=IF(A20000>10,\"A&B<C\",\"ok\")")
        );
    }

    #[test]
    fn uncustom_row_height_fast_decodes_and_disables_clean_shell() {
        let rows = r#"<row r="1" ht="18"><c r="A1"><v>42</v></c></row>"#;
        let (_dir, path, _part) = fixture(rows, "");
        let (wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(42.0));
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .is_none_or(|sc| sc.clean_shell.is_none()),
            "uncustom ht attribute must keep clean_shell disabled for OOXML fidelity"
        );
    }

    #[test]
    fn patch_dirty_preserves_shared_formulas_and_compact_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared-dirty.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, num(2.0));
        for r in 0..6_000u32 {
            let row1 = r + 1;
            wb.sheets[0].set(r, 1, num(f64::from(row1)));
            wb.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Number(f64::from(row1) * 2.0),
                    formula: Some(format!("=B{row1}*$A$1+1").into()),
                },
            );
        }
        save(&path, &wb).unwrap();
        let orig_size = std::fs::metadata(&path).unwrap().len();

        // Path 1: high-dirty patch_dirty (triggers try_parallel_high_dirty_sheet -> SharedFormulaPlan).
        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        loaded.sheets[0].set(0, 0, num(5.0));
        for r in 0..6_000u32 {
            loaded.sheets[0].set_formula_cache(r, 2, Value::Number(f64::from(r + 1) * 5.0 + 1.0));
        }
        let out_high = dir.path().join("shared-dirty-high.xlsx");
        let receipt_high = save_atomic_with_receipt(&out_high, &loaded).unwrap();
        assert!(receipt_high.used_cell_delta);
        let s1_part = crate::patch::sheet_targets(&out_high).unwrap()["Sheet1"].clone();
        let xml_high = String::from_utf8(read_part(&out_high, &s1_part).unwrap()).unwrap();
        assert!(
            xml_high.contains("t=\"shared\""),
            "high-dirty patch_dirty must preserve <f t=\"shared\"> groups"
        );
        let high_size = std::fs::metadata(&out_high).unwrap().len();
        assert!(
            high_size <= orig_size + orig_size / 4 + 8192,
            "high-dirty patch_dirty must not bloat size: orig={orig_size}, high={high_size}"
        );
        let (back_high, diag_high) = load_diag(&out_high).unwrap();
        assert!(diag_high.is_complete());
        assert_eq!(back_high.sheets[0].value(5_999, 2), Value::Number(30_001.0));
        assert_eq!(back_high.sheets[0].formula_of(5_999, 2), Some("=B6000*$A$1+1"));

        // Path 2: medium-dirty stream::worksheet delta patch (below parallel rewrite threshold).
        let (mut loaded_med, diag_m) = load_diag(&path).unwrap();
        assert!(diag_m.is_complete());
        for r in 0..300u32 {
            loaded_med.sheets[0].set_formula_cache(r, 2, Value::Number(f64::from(r + 1) * 3.0 + 1.0));
        }
        let out_med = dir.path().join("shared-dirty-med.xlsx");
        let receipt_med = save_atomic_with_receipt(&out_med, &loaded_med).unwrap();
        assert!(receipt_med.used_cell_delta);
        let xml_med = String::from_utf8(read_part(&out_med, &s1_part).unwrap()).unwrap();
        assert!(
            xml_med.contains("t=\"shared\" si=\""),
            "stream delta patch must keep <f t=\"shared\" si=\"...\"/> intact"
        );
        let med_size = std::fs::metadata(&out_med).unwrap().len();
        assert!(
            med_size <= orig_size + orig_size / 4 + 8192,
            "stream delta patch must not bloat size via fixed Huffman: orig={orig_size}, med={med_size}"
        );

        // Path 3: rebuild_from_base (write_rebuilt_sheet) must also emit shared formulas.
        let (mut loaded_reb, diag_r) = load_diag(&path).unwrap();
        assert!(diag_r.is_complete());
        loaded_reb.sheets[0].merges.push((0, 4, 0, 5));
        loaded_reb.sheets[0].merges_dirty = true;
        loaded_reb.sheets[0].set(0, 0, num(7.0));
        for r in 0..6_000u32 {
            loaded_reb.sheets[0].set_formula_cache(r, 2, Value::Number(f64::from(r + 1) * 7.0 + 1.0));
        }
        let out_reb = dir.path().join("shared-dirty-rebuild.xlsx");
        save_atomic_with_receipt(&out_reb, &loaded_reb).unwrap();
        let xml_reb = String::from_utf8(read_part(&out_reb, &s1_part).unwrap()).unwrap();
        assert!(
            xml_reb.contains("t=\"shared\""),
            "rebuilt sheet must emit <f t=\"shared\"> instead of expanding every formula"
        );
        let (back_reb, diag_rb) = load_diag(&out_reb).unwrap();
        assert!(diag_rb.is_complete());
        assert_eq!(back_reb.sheets[0].value(5_999, 2), Value::Number(42_001.0));
        assert_eq!(back_reb.sheets[0].formula_of(5_999, 2), Some("=B6000*$A$1+1"));
    }

    #[test]
    fn high_dirty_parallel_declines_ambiguous_default_style_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ambiguous-s0.xlsx");
        let mut wb = Workbook::new_blank();
        let bold_sid = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set_style(0, 1, bold_sid);
        for r in 0..5_000u32 {
            wb.sheets[0].set(r, 0, num(f64::from(r)));
        }
        save(&path, &wb).unwrap();

        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        // Simulate two distinct raw XFs mapping to sid=0 (map.xfs[0] = None).
        if let Some(sc) = loaded.sheets[0].source_cells.as_mut() {
            if let Some(sm) = sc.style_map.as_mut() {
                std::sync::Arc::make_mut(sm).xfs.insert(0, None);
            }
        }
        for r in 0..5_000u32 {
            loaded.sheets[0].set(r, 0, num(f64::from(r + 10)));
        }
        let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let s1_part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let source = loaded.sheets[0].source_cells.as_ref().unwrap();
        let changes = coordinates(&loaded.sheets[0], source, &loaded.styles, None, |_, _, _| None)
            .unwrap();
        let raw_uncomp = zip.by_name(&s1_part).unwrap().size();
        let parallel = try_parallel_high_dirty_sheet(
            &mut zip,
            &s1_part,
            raw_uncomp,
            &loaded,
            &loaded.sheets[0],
            &changes,
            false,
            &crate::FormulaNames::default(),
            4,
        )
        .unwrap();
        assert!(
            parallel.is_none(),
            "ambiguous sid=0 must decline parallel high-dirty rewrite so raw XFs are preserved"
        );
    }

    #[test]
    fn large_canonical_clean_shell_sparse_delta_routes_to_parallel_and_preserves_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large-clean-sparse.xlsx");
        let num = |n| Cell { value: Value::Number(n), formula: None };
        let txt = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let rows = 85_000u32;

        let mut wb = Workbook::new_blank();
        let bold_sid = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..wb.styles.get(0).clone()
        });
        {
            let sh = wb.sheet_mut(0);
            for r in 0..rows {
                sh.set(r, 0, txt(if r % 2 == 0 { "DeptA" } else { "DeptB" }));
                sh.set(r, 1, num(f64::from(r)));
                sh.set(r, 2, num(f64::from(r * 2)));
                if r < 500 {
                    sh.set(
                        r,
                        3,
                        Cell {
                            value: Value::Number(f64::from(r * 3)),
                            formula: Some(format!("=B{}+C{}", r + 1, r + 1).into()),
                        },
                    );
                }
            }
            sh.set_style(0, 0, bold_sid);
            sh.merges.push((0, 4, 0, 5));
            sh.freeze = Some((1, 0));
        }
        save_atomic_with_receipt(&path, &wb).unwrap();

        // Inject an unknown OOXML extension into the worksheet footer to verify zero loss.
        let read_sheet_xml = |p: &Path| -> String {
            let mut z = ZipArchive::new(File::open(p).unwrap()).unwrap();
            let mut s = String::new();
            z.by_name("xl/worksheets/sheet1.xml")
                .unwrap()
                .read_to_string(&mut s)
                .unwrap();
            s
        };
        let ext_marker = r#"<extLst><ext uri="{12345678-1234-1234-1234-1234567890AB}"><keepMe val="ok"/></ext></extLst>"#;
        let orig_xml = read_sheet_xml(&path);
        assert!(
            orig_xml.len() >= 4 * 1024 * 1024,
            "test sheet must exceed 4 MiB threshold, got {} bytes",
            orig_xml.len()
        );
        let patched_xml = orig_xml.replacen("</worksheet>", &format!("{ext_marker}</worksheet>"), 1);
        crate::fixups::write_parts(
            &path,
            &[("xl/worksheets/sheet1.xml".to_owned(), patched_xml.into_bytes())],
        )
        .unwrap();

        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(
            loaded.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some(),
            "canonical large sheet with footer extLst must still capture clean_shell"
        );

        // Single-cell sparse edit (`dirty == 1`).
        loaded.sheets[0].set(42_000, 1, num(987_654.25));
        {
            let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
            let s1_part = "xl/worksheets/sheet1.xml";
            let raw_uncomp = zip.by_name(s1_part).unwrap().size();
            let source = loaded.sheets[0].source_cells.as_ref().unwrap();
            let changes = coordinates(&loaded.sheets[0], source, &loaded.styles, None, |_, _, _| None)
                .unwrap();
            assert!(!use_parallel_rewrite(&changes, &loaded.sheets[0]));
            assert!(
                can_parallel_rewrite_sparse_clean_sheet(&mut zip, s1_part, raw_uncomp, &loaded.sheets[0], true)
                    .unwrap(),
                "canonical >=4 MiB clean-shell sheet should route to parallel band rewrite"
            );
            let parallel = try_parallel_high_dirty_sheet(
                &mut zip,
                s1_part,
                raw_uncomp,
                &loaded,
                &loaded.sheets[0],
                &changes,
                true,
                &crate::FormulaNames::default(),
                8,
            )
            .unwrap();
            assert!(parallel.is_some(), "parallel rewrite must succeed for large canonical clean-shell");
        }

        let receipt = save_atomic_with_receipt(&path, &loaded).unwrap();
        assert!(receipt.used_cell_delta);
        let saved_xml = read_sheet_xml(&path);
        assert!(saved_xml.contains(ext_marker), "unknown footer extLst must be preserved verbatim");
        assert!(saved_xml.contains("t=\"s\""), "SST references must remain compact t=\"s\"");
        assert!(saved_xml.contains("<mergeCells"), "merges must be preserved");

        let (reopened, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(reopened.sheets[0].value(42_000, 1), Value::Number(987_654.25));
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Text("DeptA".into()));
        assert_eq!(reopened.sheets[0].value(100, 3), Value::Number(300.0));
        assert_eq!(reopened.sheets[0].formula_of(100, 3), Some("=B101+C101"));
        assert_eq!(reopened.sheets[0].merges, vec![(0, 4, 0, 5)]);
        assert_eq!(reopened.sheets[0].freeze, Some((1, 0)));
    }

    #[test]
    fn non_canonical_large_clean_shell_declines_parallel_and_passthrough_preserves_raw_xml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("non-canonical-large.xlsx");
        let wb = Workbook::new_blank();
        save(&path, &wb).unwrap();

        // Construct a >4 MiB worksheet with XML declaration, `<dimension>`, AND non-canonical
        // numeric literal (`3.00`) + explicit `t="n"` so `clean_shell` is captured on load,
        // while `can_parallel_rewrite_sparse_clean_sheet` MUST decline and route to surgical
        // stream-patch passthrough!
        let rows = 85_000u32;
        let mut raw = String::with_capacity(5 * 1024 * 1024);
        raw.push_str(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<dimension ref=\"A1:A85000\"/><sheetData>",
        );
        for r in 1..=rows {
            use std::fmt::Write as _;
            let _ = write!(raw, "<row r=\"{r}\"><c r=\"A{r}\" t=\"n\"><v>3.00</v></c></row>");
        }
        raw.push_str("</sheetData><extLst><ext uri=\"urn:keep\"/></extLst></worksheet>");
        assert!(raw.len() >= 4 * 1024 * 1024);
        crate::fixups::write_parts(&path, &[("xl/worksheets/sheet1.xml".to_owned(), raw.into_bytes())])
            .unwrap();

        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        loaded.sheets[0].set(0, 0, Cell { value: Value::Number(77.0), formula: None });
        {
            let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
            let raw_uncomp = zip.by_name("xl/worksheets/sheet1.xml").unwrap().size();
            assert!(
                !can_parallel_rewrite_sparse_clean_sheet(
                    &mut zip,
                    "xl/worksheets/sheet1.xml",
                    raw_uncomp,
                    &loaded.sheets[0],
                    false,
                )
                .unwrap(),
                "non-canonical t=\"n\" / 3.00 rows must stay on verbatim surgical stream-patch"
            );
        }
        let receipt = save_atomic_with_receipt(&path, &loaded).unwrap();
        assert!(receipt.used_cell_delta);
        let mut saved = String::new();
        ZipArchive::new(File::open(&path).unwrap())
            .unwrap()
            .by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut saved)
            .unwrap();
        assert!(saved.contains("<c r=\"A1\"><v>77</v></c>"));
        assert!(
            saved.contains("<row r=\"50000\"><c r=\"A50000\" t=\"n\"><v>3.00</v></c></row>"),
            "untouched non-canonical row XML must survive verbatim via passthrough stream-patch"
        );
        assert!(saved.contains("<extLst><ext uri=\"urn:keep\"/></extLst>"));
        let _ = wb.sheets.len();
    }

    #[test]
    fn default_uncustom_row_height_preserves_clean_shell_while_non_default_disables_it() {
        use std::fmt::Write as _;
        // Pad rows to >= 1 MiB XML so `load_diag` runs the real streaming loader (`xlsx_read_stream`),
        // which is where `clean_shell` and `try_fast_decode_row` operate.
        let build_big_rows = |first_row: &str| -> String {
            let mut rows = String::with_capacity(1_300_000);
            rows.push_str(first_row);
            for r in 3..=25_000u32 {
                let _ = write!(rows, "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c></row>");
            }
            rows
        };

        // Case A: default 15pt (omitted sheetFormatPr) + Excel auto-written `ht="15"` without customHeight="1".
        {
            let rows = build_big_rows(
                r#"<row r="1" ht="15"><c r="A1"><v>10</v></c></row><row r="2" ht="15.0"><c r="A2"><v>20</v></c></row>"#,
            );
            let (_dir, path, _) = fixture(&rows, "");
            let (mut wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete());
            assert!(
                wb.sheets[0]
                    .source_cells
                    .as_ref()
                    .and_then(|s| s.clean_shell())
                    .is_some(),
                "Excel default-height uncustom ht=\"15\" must preserve clean_shell"
            );
            wb.sheets[0].set(0, 0, num(42.0));
            let r = save_atomic_with_receipt(&path, &wb).unwrap();
            assert!(r.used_cell_delta);
            let (back, _) = load_diag(&path).unwrap();
            assert_eq!(back.sheets[0].value(0, 0), Value::Number(42.0));
            assert_eq!(back.sheets[0].value(1, 0), Value::Number(20.0));
        }

        // Case B: WPS / CJK Excel `<sheetFormatPr defaultRowHeight="13.5"/>` + uncustom `ht="13.5"`.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("wps-default-ht.xlsx");
            save(&path, &Workbook::new_blank()).unwrap();
            let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
            let rows = build_big_rows(
                r#"<row r="1" ht="13.5"><c r="A1"><v>7</v></c></row><row r="2"><c r="A2"><v>8</v></c></row>"#,
            );
            let xml = format!(
                "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<sheetFormatPr defaultRowHeight=\"13.5\"/>\
<sheetData>{rows}</sheetData></worksheet>"
            );
            crate::fixups::write_parts(&path, &[(part, xml.into_bytes())]).unwrap();
            let (wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete());
            assert!(
                wb.sheets[0]
                    .source_cells
                    .as_ref()
                    .and_then(|s| s.clean_shell())
                    .is_some(),
                "uncustom ht matching sheetFormatPr defaultRowHeight=13.5 must preserve clean_shell"
            );
        }

        // Case C: Non-default uncustom `ht="18"` against default 15pt still disables clean_shell
        // so untouched non-default row height is preserved verbatim.
        {
            let rows = build_big_rows(
                r#"<row r="1" ht="18"><c r="A1"><v>9</v></c></row><row r="2"><c r="A2"><v>11</v></c></row>"#,
            );
            let (_dir, path, _) = fixture(&rows, "");
            let (wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete());
            assert!(
                wb.sheets[0]
                    .source_cells
                    .as_ref()
                    .and_then(|s| s.clean_shell())
                    .is_none(),
                "non-default uncustom ht=\"18\" must disable clean_shell for exact roundtrip"
            );
        }

        // Case D: ECMA-376 §18.3.1.81 `<sheetFormatPr zeroHeight="1"/>`: rows without `ht`
        // default to 0pt (hidden), so uncustom `ht="15"` makes row 1 visible and MUST disable
        // clean_shell so `ht="15"` is preserved verbatim on save.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("zero-height-default.xlsx");
            save(&path, &Workbook::new_blank()).unwrap();
            let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
            let rows = build_big_rows(
                r#"<row r="1" ht="15"><c r="A1"><v>7</v></c></row><row r="2"><c r="A2"><v>8</v></c></row>"#,
            );
            let xml = format!(
                "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<sheetFormatPr defaultRowHeight=\"15\" zeroHeight=\"1\"/>\
<sheetData>{rows}</sheetData></worksheet>"
            );
            crate::fixups::write_parts(&path, &[(part.clone(), xml.into_bytes())]).unwrap();
            let (mut wb, diag) = load_diag(&path).unwrap();
            assert!(diag.is_complete());
            assert!(
                wb.sheets[0]
                    .source_cells
                    .as_ref()
                    .and_then(|s| s.clean_shell())
                    .is_none(),
                "zeroHeight=\"1\" + uncustom ht=\"15\" must disable clean_shell so row stays visible"
            );
            wb.sheets[0].set(1, 0, num(99.0));
            let r = save_atomic_with_receipt(&path, &wb).unwrap();
            assert!(r.used_cell_delta);
            let mut saved_xml = String::new();
            ZipArchive::new(File::open(&path).unwrap())
                .unwrap()
                .by_name(&part)
                .unwrap()
                .read_to_string(&mut saved_xml)
                .unwrap();
            assert!(
                saved_xml.contains("<row r=\"1\" ht=\"15\">"),
                "untouched visible row under zeroHeight=\"1\" must preserve ht=\"15\" verbatim"
            );
        }
    }

    #[test]
    fn derived_style_map_keeps_parallel_high_dirty_fast_path_and_vendor_xf_isolation() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("derived-parallel.xlsx");
        save(&path, &Workbook::new_blank()).unwrap();

        // Build a >= 1 MiB 16,000-row sheet (exercises real streaming loader -> `clean_shell` +
        // `non_canonical_xfs` AND `use_parallel_rewrite` when > 4,096 cells change).
        // XF 1 carries vendor attribute `e:vendor="v"` on A1 and C1; B1 and other cells use XF 0.
        let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:e="urn:test">
<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
<cellXfs count="2">
  <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
  <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" e:vendor="v"/>
</cellXfs>
</styleSheet>"#;
        let rows_count = 18_000u32;
        let mut sheet_xml = String::with_capacity(1_700_000);
        sheet_xml.push_str(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<dimension ref=\"A1:C18000\"/><sheetData>",
        );
        sheet_xml.push_str(
            "<row r=\"1\"><c r=\"A1\" s=\"1\"><v>10</v></c><c r=\"B1\"><v>20</v></c><c r=\"C1\" s=\"1\"><v>30</v></c></row>",
        );
        for r in 2..=rows_count {
            let _ = write!(
                sheet_xml,
                "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c><c r=\"B{r}\"><v>{}</v></c></row>",
                r * 2
            );
        }
        sheet_xml.push_str("</sheetData></worksheet>");
        assert!(sheet_xml.len() >= 1024 * 1024);
        crate::fixups::write_parts(
            &path,
            &[
                ("xl/styles.xml".to_owned(), styles_xml.as_bytes().to_vec()),
                ("xl/worksheets/sheet1.xml".to_owned(), sheet_xml.into_bytes()),
            ],
        )
        .unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        // Save 1: apply explicit bold style to A1 (origin XF 1 with `e:vendor="v"`), populating `derived_from`.
        let mut bold = wb.styles.get(wb.sheets[0].style_of(0, 0)).clone();
        bold.bold = true;
        let bold_id = wb.styles.intern(bold);
        wb.sheets[0].set_style(0, 0, bold_id);
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r1.used_cell_delta, "Save 1 explicit bold edit must use delta");
        r1.adopt_document(&mut wb, &path, true);
        let smap = wb.sheets[0]
            .source_cells
            .as_ref()
            .and_then(|s| s.style_map_ref())
            .expect("Save 1 must retain StyleMap");
        assert!(smap.is_derived(bold_id), "Save 1 must record derived_from for bold_id");

        // Save 2: bulk 6,000-cell value edit (> 4,096 / > 10% rows) — MUST route through
        // `try_parallel_high_dirty_sheet` even with non-empty `StyleMap.derived_from`!
        for r in 1..6_001u32 {
            wb.sheets[0].set(r, 0, num((r + 10_000) as f64));
        }
        {
            let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
            let raw_uncomp = zip.by_name("xl/worksheets/sheet1.xml").unwrap().size();
            let src = wb.sheets[0].source_cells.as_ref().unwrap();
            let changes = coordinates(&wb.sheets[0], src, &wb.styles, None, |_, _, _| None)
                .expect("bulk edit must produce delta Changes");
            let parallel = try_parallel_high_dirty_sheet(
                &mut zip,
                "xl/worksheets/sheet1.xml",
                raw_uncomp,
                &wb,
                &wb.sheets[0],
                &changes,
                false,
                &crate::FormulaNames::default(),
                4,
            )
            .unwrap();
            assert!(
                parallel.is_some(),
                "parallel high-dirty fast path must stay enabled when StyleMap.derived_from is non-empty"
            );

            // Guard check: if a row axis style references derived `bold_id`, parallel high-dirty
            // MUST decline (`axis_styles_direct` must reject derived IDs to prevent vendor XF leaks).
            let mut axis_wb = wb.clone();
            axis_wb.sheets[0].row_styles.insert(5, bold_id);
            let parallel_derived_axis = try_parallel_high_dirty_sheet(
                &mut zip,
                "xl/worksheets/sheet1.xml",
                raw_uncomp,
                &axis_wb,
                &axis_wb.sheets[0],
                &changes,
                false,
                &crate::FormulaNames::default(),
                4,
            )
            .unwrap();
            assert!(
                parallel_derived_axis.is_none(),
                "derived axis style must not be accepted as direct_xf in try_parallel_high_dirty_sheet"
            );
        }
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta, "Save 2 bulk edit after derived style must use delta");
        r2.adopt_document(&mut wb, &path, true);

        // Save 3: apply `bold_id` to C1 (same origin XF 1) and `italic_id` to B1 (clean origin XF 0).
        // Both stay on delta; A1 & C1 keep `e:vendor="v"`, while B1 does NOT inherit `e:vendor="v"`.
        let mut italic = wb.styles.get(0).clone();
        italic.italic = true;
        let italic_id = wb.styles.intern(italic);
        wb.sheets[0].set_style(0, 2, bold_id);
        wb.sheets[0].set_style(0, 1, italic_id);
        let r3 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r3.used_cell_delta, "Save 3 must stay on delta fast path");

        // Verify XML fidelity: A1 & C1 share the vendor-preserving bold XF; B1 has clean italic XF.
        let mut z = ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let mut sxml = String::new();
        z.by_name("xl/worksheets/sheet1.xml").unwrap().read_to_string(&mut sxml).unwrap();
        let mut stxml = String::new();
        z.by_name("xl/styles.xml").unwrap().read_to_string(&mut stxml).unwrap();
        let sdoc = roxmltree::Document::parse(&sxml).unwrap();
        let find_xf = |cell_ref: &str| -> usize {
            sdoc.descendants()
                .find(|n| n.has_tag_name("c") && n.attribute("r") == Some(cell_ref))
                .and_then(|n| n.attribute("s"))
                .unwrap()
                .parse()
                .unwrap()
        };
        let a1_xf = find_xf("A1");
        let b1_xf = find_xf("B1");
        let c1_xf = find_xf("C1");
        assert_eq!(a1_xf, c1_xf, "A1 and C1 share origin XF 1 and bold style");
        assert_ne!(a1_xf, b1_xf, "A1 (vendor origin) and B1 (clean origin) must have distinct XFs");
        let stdoc = roxmltree::Document::parse(&stxml).unwrap();
        let xfs: Vec<_> = stdoc
            .descendants()
            .find(|n| n.has_tag_name("cellXfs"))
            .unwrap()
            .children()
            .filter(|n| n.has_tag_name("xf"))
            .collect();
        assert_eq!(xfs[a1_xf].attribute(("urn:test", "vendor")), Some("v"));
        assert_eq!(xfs[b1_xf].attribute(("urn:test", "vendor")), None);

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete());
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(0, 0)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(0, 2)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(0, 1)).italic);
        assert_eq!(reloaded.sheets[0].value(500, 0), Value::Number(10_500.0));
    }

    #[test]
    fn mixed_cell_layout_and_cf_dv_edits_fold_in_single_pass_delta_both_stream_and_parallel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed-cell-layout-cf-dv.xlsx");
        let mut seed = Workbook::new_blank();
        {
            let sh = &mut seed.sheets[0];
            for r in 0..6_500u32 {
                for c in 0..6u32 {
                    sh.set(r, c, num((r * 10 + c) as f64));
                }
            }
            sh.cf.dxfs.push(crate::cf::Dxf {
                bold: true,
                ..Default::default()
            });
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(0, 0, 100, 0)],
                rules: vec![crate::cf::CfRule {
                    kind: crate::cf::CfKind::CellIs {
                        op: crate::cf::CfOp::Greater,
                        a: "50".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.cf_dirty = true;
        }
        save(&path, &seed).unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        // 1) Mixed cell + layout + CF (with new DXF) + DV -> exercises `FooterPatchWriter` on `stream::worksheet_verified`!
        wb.sheets[0].set(10, 0, num(7777.0));
        wb.sheets[0].rows.set(10, 26.0);
        wb.sheets[0].layout_dirty = true;
        wb.sheets[0].cf.dxfs.push(crate::cf::Dxf {
            italic: true,
            fill: Some([220, 245, 220]),
            ..Default::default()
        });
        wb.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 1, 500, 1)],
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::CellIs {
                    op: crate::cf::CfOp::Greater,
                    a: "100".into(),
                    b: String::new(),
                    dxf: 1,
                },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(0, 2, 500, 2)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Between,
            f1: "1".into(),
            f2: "99999".into(),
            ..Default::default()
        });
        wb.sheets[0].dv_dirty = true;

        // Verify `delta::write_with_style_receipt` itself folds BOTH CF and DV in a single pass (so `apply_cf_patch` does 0 work!).
        {
            let probe_out = dir.path().join("delta-probe-stream.xlsx");
            let mut saved_styles = None;
            let summary =
                write_with_style_receipt(&path, &probe_out, &wb, &mut saved_styles).unwrap();
            assert!(summary.patched, "mixed cell+layout+CF+DV must stay on delta");
            assert!(
                summary.handled_cf_sheets.contains(&wb.sheets[0].identity),
                "mixed cell+layout+CF edit must fold CF in write_delta_core (cf_patches=0)"
            );
            assert!(
                summary.handled_dv_sheets.contains(&wb.sheets[0].identity),
                "mixed cell+layout+DV edit must fold DV in write_delta_core"
            );
            assert!(
                summary.trusted_parts.contains_key("xl/worksheets/sheet1.xml"),
                "mixed stream FooterPatchWriter must populate verified trusted_parts"
            );
            assert!(
                summary
                    .updated_clean_shells
                    .get(&wb.sheets[0].identity)
                    .is_some_and(|(sig, sh)| {
                        summary.trusted_parts.get("xl/worksheets/sheet1.xml") == Some(sig)
                            && sh.contains("conditionalFormatting")
                            && sh.contains("dataValidations")
                    }),
                "FooterPatchWriter must return signature-bound updated clean_shell containing CF + DV"
            );
        }

        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r1.used_cell_delta);
        r1.adopt_document(&mut wb, &path, true);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());

        // 2) Mixed dense bulk edit (>10% rows) + CF/DV edit -> exercises `try_parallel_high_dirty_sheet` CF/DV footer folding!
        for r in 0..4_500u32 {
            wb.sheets[0].set(r, 3, num((r + 50_000) as f64));
        }
        wb.sheets[0].cf.blocks[0].ranges = vec![(0, 0, 200, 0)];
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv[0].f2 = "123456".into();
        wb.sheets[0].dv_dirty = true;

        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta, "dense bulk + CF/DV edit must stay on delta");
        r2.adopt_document(&mut wb, &path, true);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(reloaded.sheets[0].value(10, 0), Value::Number(7777.0));
        assert_eq!(reloaded.sheets[0].rows.size(10), 26.0);
        assert_eq!(reloaded.sheets[0].value(4_000, 3), Value::Number(54_000.0));
        assert_eq!(reloaded.sheets[0].cf.blocks.len(), 2);
        assert_eq!(reloaded.sheets[0].cf.blocks[0].ranges, vec![(0, 0, 200, 0)]);
        assert_eq!(reloaded.sheets[0].cf.dxfs.len(), 2);
        assert_eq!(reloaded.sheets[0].dv.len(), 1);
        assert_eq!(reloaded.sheets[0].dv[0].f2, "123456");

        // 3) Unit test `FooterPatchWriter` against tiny 3-byte chunk splits straddling `</sheetData>`.
        let sample = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c></row></sheetData></worksheet>";
        let cf_frag = "<conditionalFormatting sqref=\"A1:A1\"><cfRule type=\"cellIs\" dxfId=\"0\" priority=\"1\" operator=\"greaterThan\"><formula>0</formula></cfRule></conditionalFormatting>";
        let mut out_bytes = Vec::new();
        {
            let mut fpw = FooterPatchWriter::new(&mut out_bytes, Some(cf_frag), None, true);
            for chunk in sample.as_bytes().chunks(3) {
                fpw.write_all(chunk).unwrap();
            }
            let (ok, shell) = fpw.finish().unwrap();
            assert!(ok);
            assert!(shell.as_deref().is_some_and(|s| s.contains("conditionalFormatting")));
        }
        let out_str = String::from_utf8(out_bytes).unwrap();
        assert!(out_str.contains("<c r=\"A1\"><v>1</v></c>"));
        assert!(out_str.contains("conditionalFormatting"));
        assert!(crate::xlsx::fresh::verify_xml_document(out_str.as_bytes(), Some("worksheet")));

        // 4) `FooterPatchWriter` with CJK UTF-8 split mid-codepoint across chunks AND decoy
        // `<!-- 汉字 <sheetData/> 注释 -->` comment before real `<sheetData>`.
        let cjk_comment_sample = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<!-- 财务报表注释 <sheetData/> 忽略 --><sheetData><row r=\"1\"><c r=\"A1\"><v>9</v></c></row></sheetData></worksheet>";
        let mut cjk_out = Vec::new();
        {
            let mut fpw = FooterPatchWriter::new(&mut cjk_out, Some(cf_frag), None, true);
            // 2-byte chunks split every 3-byte CJK character mid-codepoint AND split `<sheetData>`.
            for chunk in cjk_comment_sample.as_bytes().chunks(2) {
                fpw.write_all(chunk).unwrap();
            }
            let (ok, shell) = fpw.finish().unwrap();
            assert!(ok, "FooterPatchWriter must handle mid-codepoint CJK split & decoy header comment");
            assert!(
                shell.as_deref().is_some_and(|s| s.contains("conditionalFormatting") && s.contains("<sheetData/>")),
                "captured clean_shell must contain real <sheetData/> + patched CF"
            );
        }
        let cjk_str = String::from_utf8(cjk_out).unwrap();
        assert!(cjk_str.contains("<!-- 财务报表注释 <sheetData/> 忽略 --><sheetData><row r=\"1\"><c r=\"A1\"><v>9</v></c></row></sheetData>"));
        assert!(cjk_str.contains("conditionalFormatting"));
        assert!(crate::xlsx::fresh::verify_xml_document(cjk_str.as_bytes(), Some("worksheet")));

        // Hard invalid UTF-8 in header must decline cleanly (never stall or corrupt).
        let mut bad_utf8_out = Vec::new();
        {
            let mut fpw = FooterPatchWriter::new(&mut bad_utf8_out, Some(cf_frag), None, true);
            fpw.write_all(b"\xff\xfe<worksheet><sheetData/></worksheet>").unwrap();
            let (ok, _) = fpw.finish().unwrap();
            assert!(!ok, "hard invalid UTF-8 header must decline cleanly");
        }

        // `stream_splice_sheet_shell` on 1-byte-at-a-time UTF-16LE input must decline cleanly.
        struct OneByteReader<'a>(&'a [u8]);
        impl Read for OneByteReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let utf16_bom = b"\xff\xfe<\x00w\x00o\x00r\x00k\x00s\x00h\x00e\x00e\x00t\x00/\x00>\x00";
        let dummy_splice = SplicedSheetShell {
            header: b"<worksheet>".to_vec(),
            footer: b"</worksheet>".to_vec(),
            prefix: String::new(),
            sheet_id: 1,
            next_shell: Arc::from("<worksheet><sheetData/></worksheet>"),
        };
        let mut splice_out = Vec::new();
        assert!(
            !stream_splice_sheet_shell(OneByteReader(utf16_bom), &dummy_splice, &mut splice_out).unwrap(),
            "UTF-16LE input read 1 byte at a time must decline stream_splice_sheet_shell"
        );
    }

    #[test]
    fn note_only_clean_shell_fast_path_raw_copies_unchanged_sheet_and_splices_legacy_drawing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note-clean-shell-fast.xlsx");
        let mut seed = Workbook::new_blank();
        for r in 0..6_500u32 {
            for c in 0..6u32 {
                seed.sheets[0].set(r, c, num((r * 10 + c) as f64));
            }
        }
        save(&path, &seed).unwrap();

        let sheet_sig = |p: &Path| -> (u32, u64) {
            let mut z = ZipArchive::new(File::open(p).unwrap()).unwrap();
            let idx = z.index_for_name("xl/worksheets/sheet1.xml").unwrap();
            let raw = z.by_index_raw(idx).unwrap();
            (raw.crc32(), raw.size())
        };

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        // 1) Add 1st note (no `<legacyDrawing>` yet): splices `<legacyDrawing>` via `stream_splice_sheet_shell`!
        wb.sheets[0].notes.insert(
            CellRef::new(1, 0),
            crate::notes::Note {
                r: 1,
                c: 0,
                author: "Alice".into(),
                text: "First note".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r1.used_cell_delta, "1st note add must use single-pass delta");
        r1.adopt_document(&mut wb, &path, true);
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| sh.contains("legacyDrawing")),
            "1st note add must refresh clean_shell with <legacyDrawing>"
        );

        let sig_with_notes = sheet_sig(&path);

        // 2) Add 2nd note (`<legacyDrawing>` ALREADY present, exact Round 2 `8_note_comment_edit` case!):
        // `sheet1.xml` MUST be raw_copy_filed verbatim (identical CRC32 + size, 0 decompress / 0 deflate)!
        wb.sheets[0].notes.insert(
            CellRef::new(500, 2),
            crate::notes::Note {
                r: 500,
                c: 2,
                author: "Bob".into(),
                text: "Second note".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta, "adding 2nd note must stay on single-pass delta");
        r2.adopt_document(&mut wb, &path, true);
        assert_eq!(
            sheet_sig(&path),
            sig_with_notes,
            "adding a note when <legacyDrawing> already exists must raw-copy sheet1.xml untouched!"
        );

        let (mid, diag_mid) = load_diag(&path).unwrap();
        assert!(diag_mid.is_complete());
        assert_eq!(mid.sheets[0].notes.len(), 2);
        assert_eq!(
            mid.sheets[0].notes.get(&CellRef::new(500, 2)).map(|n| n.text.as_str()),
            Some("Second note")
        );
        assert_eq!(mid.sheets[0].value(6_499, 5), Value::Number(64_995.0));

        // 3) Clear ALL notes: removes `<legacyDrawing>` via `stream_splice_sheet_shell` and refreshes clean_shell!
        wb.sheets[0].notes.clear();
        wb.sheets[0].notes_dirty = true;
        let r3 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r3.used_cell_delta, "clearing all notes must use single-pass delta");
        r3.adopt_document(&mut wb, &path, true);
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| !sh.contains("legacyDrawing")),
            "clearing all notes must strip <legacyDrawing> from clean_shell"
        );
        let (final_wb, diag_end) = load_diag(&path).unwrap();
        assert!(diag_end.is_complete());
        assert!(final_wb.sheets[0].notes.is_empty());
        assert_eq!(final_wb.sheets[0].value(6_499, 5), Value::Number(64_995.0));
    }

    #[test]
    fn autosave_budget_prefers_pipelined_stream_patch_for_sparse_clean_sheet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse-autosave-route.xlsx");
        let mut seed = Workbook::new_blank();
        for r in 0..38_000u32 {
            for c in 0..4u32 {
                seed.sheets[0].set(r, c, num((r * 10 + c) as f64));
            }
        }
        save(&path, &seed).unwrap();
        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        wb.sheets[0].set(10, 0, num(999.0));

        let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let raw_uncomp = zip.by_name("xl/worksheets/sheet1.xml").unwrap().size();
        assert!(raw_uncomp >= 4 * 1024 * 1024);

        let autosave_sparse = crate::xlsx::with_autosave_budget(|| {
            can_parallel_rewrite_sparse_clean_sheet(
                &mut zip,
                "xl/worksheets/sheet1.xml",
                raw_uncomp,
                &wb.sheets[0],
                false,
            )
            .unwrap()
        });
        assert!(
            !autosave_sparse,
            "2-thread autosave budget must route sparse 1-cell edits to pipelined stream-patch instead of full-grid regeneration"
        );
        if crate::xlsx::save_parallelism(2) >= 4 {
            let manual_sparse = can_parallel_rewrite_sparse_clean_sheet(
                &mut zip,
                "xl/worksheets/sheet1.xml",
                raw_uncomp,
                &wb.sheets[0],
                false,
            )
            .unwrap();
            assert!(
                manual_sparse,
                "manual save with >= 4 cores must keep full parallel sparse band rewrite"
            );
        }
    }

    #[test]
    fn delta_bails_out_cleanly_on_massive_row_style_diff_without_expanding_million_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("row-styles-delta.xlsx");
        let out = dir.path().join("row-styles-delta-out.xlsx");
        let mut seed = Workbook::new_blank();
        let mut st = crate::style::CellStyle::default();
        st.bold = true;
        let bold_id = seed.styles.intern(st);
        seed.sheets[0].set(0, 0, num(1.0));
        seed.sheets[0].set_style(0, 0, bold_id);
        save(&path, &seed).unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        let existing_bold = wb.sheets[0].style_of(0, 0);
        assert_ne!(existing_bold, 0);

        // Changing 70,000 rows' styles (> MAX_DELTA_AXIS_DIFF_ROWS = 65_536) must bail out
        // cleanly in O(spans) instead of building a 1M-entry BTreeMap.
        wb.sheets[0].row_styles.set_range(1, 900_000, existing_bold);
        wb.sheets[0].row_styles_dirty = true;
        let t0 = std::time::Instant::now();
        let patched = write_if_supported(&path, &out, &wb).unwrap();
        assert!(!patched, "massive >65k row_styles diff must cleanly bail out of delta path");
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(200),
            "bailout must be O(spans), took {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn auto_row_heights_roundtrip_ooxml_fresh_delta_and_structural_shift() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("auto-wrap-heights.xlsx");
        let fresh_out = dir.path().join("auto-wrap-heights-fresh.xlsx");

        // Seed with an Excel-style uncustom wrapped row (r=2, ht="42", no customHeight)
        // and a manually sized row (r=3, ht="36" customHeight="1").
        let mut seed = Workbook::new_blank();
        let wrap_sid = seed.styles.intern(crate::style::CellStyle {
            wrap: true,
            ..Default::default()
        });
        seed.sheets[0].set(1, 0, Cell { value: Value::Text("自动换行\n两行文本".into()), formula: None });
        seed.sheets[0].set_style(1, 0, wrap_sid);
        seed.sheets[0].set(2, 0, Cell { value: Value::Text("手动行高".into()), formula: None });
        save(&src, &seed).unwrap();
        let part = crate::patch::sheet_targets(&src).unwrap()["Sheet1"].clone();
        let orig_xml = {
            let f = std::fs::File::open(&src).unwrap();
            let mut z = zip::ZipArchive::new(f).unwrap();
            let mut s = String::new();
            z.by_name(&part).unwrap().read_to_string(&mut s).unwrap();
            s
        };
        let patched_xml = orig_xml
            .replace(r#"<row r="2">"#, r#"<row r="2" ht="42">"#)
            .replace(r#"<row r="3">"#, r#"<row r="3" ht="36" customHeight="1">"#);
        crate::fixups::write_parts(&src, &[(part.clone(), patched_xml.into_bytes())]).unwrap();

        let (mut wb, diag) = load_diag(&src).unwrap();
        assert!(diag.is_complete());
        assert!(
            (wb.sheets[0].rows.size(1) - 56.0).abs() < 0.2,
            "uncustom ht=42pt must load as ~56px, got {}",
            wb.sheets[0].rows.size(1)
        );
        assert!(
            wb.sheets[0].is_row_auto_height(1) && wb.sheets[0].auto_row_heights.contains(&1),
            "uncustom non-default row height must be marked auto"
        );
        assert!(
            (wb.sheets[0].rows.size(2) - 48.0).abs() < 0.2,
            "customHeight=1 ht=36pt must load as ~48px, got {}",
            wb.sheets[0].rows.size(2)
        );
        assert!(
            !wb.sheets[0].is_row_auto_height(2) && !wb.sheets[0].auto_row_heights.contains(&2),
            "customHeight=1 row must stay manual"
        );

        // Apply one auto-wrap row height on row 4 (Excel r="5") and one manual height on row 5 (Excel r="6").
        let changes = wb.apply_row_height_changes(0, &[(4, 45.0, true), (5, 50.0, false)]);
        assert_eq!(changes.len(), 2);
        wb.sheets[0].set(4, 0, Cell { value: Value::Text("新增自动行高".into()), formula: None });
        wb.sheets[0].set(5, 0, Cell { value: Value::Text("新增手动行高".into()), formula: None });

        // 1) Delta save preserves auto vs customHeight="1" distinction.
        let _ = save_atomic_with_receipt(&src, &wb).unwrap();
        let delta_xml = {
            let f = std::fs::File::open(&src).unwrap();
            let mut z = zip::ZipArchive::new(f).unwrap();
            let mut s = String::new();
            z.by_name(&part).unwrap().read_to_string(&mut s).unwrap();
            s
        };
        let row_tag = |xml: &str, r_one_based: u32| -> String {
            let needle = format!(r#"<row r="{r_one_based}""#);
            let start = xml.find(&needle).unwrap_or_else(|| panic!("missing {needle} in {xml}"));
            let end = xml[start..].find('>').unwrap() + start + 1;
            xml[start..end].to_string()
        };
        assert!(row_tag(&delta_xml, 2).contains("ht=") && !row_tag(&delta_xml, 2).contains("customHeight"));
        assert!(row_tag(&delta_xml, 3).contains("ht=") && row_tag(&delta_xml, 3).contains(r#"customHeight="1""#));
        assert!(row_tag(&delta_xml, 5).contains("ht=") && !row_tag(&delta_xml, 5).contains("customHeight"));
        assert!(row_tag(&delta_xml, 6).contains("ht=") && row_tag(&delta_xml, 6).contains(r#"customHeight="1""#));

        // 2) Fresh save writes the exact same customHeight distinction.
        save(&fresh_out, &wb).unwrap();
        let fresh_part = crate::patch::sheet_targets(&fresh_out).unwrap()["Sheet1"].clone();
        let fresh_xml = {
            let f = std::fs::File::open(&fresh_out).unwrap();
            let mut z = zip::ZipArchive::new(f).unwrap();
            let mut s = String::new();
            z.by_name(&fresh_part).unwrap().read_to_string(&mut s).unwrap();
            s
        };
        assert!(row_tag(&fresh_xml, 2).contains("ht=") && !row_tag(&fresh_xml, 2).contains("customHeight"));
        assert!(row_tag(&fresh_xml, 3).contains("ht=") && row_tag(&fresh_xml, 3).contains(r#"customHeight="1""#));
        assert!(row_tag(&fresh_xml, 5).contains("ht=") && !row_tag(&fresh_xml, 5).contains("customHeight"));
        assert!(row_tag(&fresh_xml, 6).contains("ht=") && row_tag(&fresh_xml, 6).contains(r#"customHeight="1""#));

        // 3) Reload both files and verify height + auto ownership match 1:1.
        for path in [&src, &fresh_out] {
            let (reopened, rdiag) = load_diag(path).unwrap();
            assert!(rdiag.is_complete());
            let sh = &reopened.sheets[0];
            assert!((sh.rows.size(1) - 56.0).abs() < 0.2 && sh.auto_row_heights.contains(&1));
            assert!((sh.rows.size(2) - 48.0).abs() < 0.2 && !sh.auto_row_heights.contains(&2));
            assert!((sh.rows.size(4) - 45.0).abs() < 0.2 && sh.auto_row_heights.contains(&4));
            assert!((sh.rows.size(5) - 50.0).abs() < 0.2 && !sh.auto_row_heights.contains(&5));
        }

        // 4) Structural insert/delete rows shifts auto_row_heights along with row heights.
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::InsertRows { at: 2, n: 3 },
        );
        assert!(wb.sheets[0].auto_row_heights.contains(&1), "row above insert stays at 1");
        assert!(!wb.sheets[0].auto_row_heights.contains(&4));
        assert!(wb.sheets[0].auto_row_heights.contains(&7), "row 4 shifts to 7 after inserting 3 rows at 2");
        assert!(!wb.sheets[0].auto_row_heights.contains(&8), "manual row 5->8 stays manual");
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::DeleteRows { at: 2, n: 3 },
        );
        assert!(wb.sheets[0].auto_row_heights.contains(&1));
        assert!(wb.sheets[0].auto_row_heights.contains(&4), "row 7 shifts back to 4");
        assert!(!wb.sheets[0].auto_row_heights.contains(&7));
    }

    #[test]
    fn c1_parallel_high_dirty_skips_legacy_dynamic_formula_without_dangling_cm() {
        // Legacy sheet WITHOUT xl/metadata.xml carrying an untouched legacy formula matching
        // `formula_needs_dynamic_meta` (`=_xlfn.SEQUENCE(5)`) plus a large grid so dense edits cross
        // `use_parallel_rewrite` / `sheet_estimated_work >= 32_768`.
        let mut rows =
            String::from(r#"<row r="1"><c r="A1"><f>_xlfn.SEQUENCE(5)</f><v>1</v></c></row>"#);
        for r in 2..=3_000u32 {
            rows.push_str(&format!(
                r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c><c r="B{r}"><v>{v}</v></c><c r="C{r}"><v>{w}</v></c><c r="D{r}"><v>{x}</v></c></row>"#,
                v = r * 2,
                w = r * 3,
                x = r * 4,
            ));
        }
        let (dir, src, part) = fixture(&rows, "");
        assert!(
            read_part(&src, "xl/metadata.xml").is_none(),
            "base fixture must not carry xl/metadata.xml"
        );

        let (mut wb, diag) = load_diag(&src).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert!(wb.sheets[0].declared_dynamic_formulas.is_empty());
        assert!(wb.sheets[0].spill_shapes.is_empty());
        assert!(wb.sheets[0].spilled.is_empty());
        assert!(
            crate::xlsx::fresh::has_dynamic(&wb.sheets[0]),
            "untouched legacy _xlfn.SEQUENCE(5) formula must trigger has_dynamic"
        );

        // Dense edit (>4_096 dirty cells so `use_parallel_rewrite` triggers) leaving A1 untouched.
        for r in 1..2_500u32 {
            wb.sheets[0].set(r, 1, num((r * 10) as f64));
            wb.sheets[0].set(r, 2, num((r * 20) as f64));
        }

        // Direct unit check: `try_parallel_high_dirty_sheet` must decline (return Ok(None)).
        let source = wb.sheets[0].source_cells.as_ref().unwrap();
        let changes =
            coordinates(&wb.sheets[0], source, &wb.styles, None, |_, _, _| None).unwrap();
        assert!(use_parallel_rewrite(&changes, &wb.sheets[0]));
        let fnames = crate::collect_formula_names(&wb);
        {
            let mut z = ZipArchive::new(File::open(&src).unwrap()).unwrap();
            let raw_uncomp = z.by_name(&part).unwrap().size();
            let parallel = try_parallel_high_dirty_sheet(
                &mut z,
                &part,
                raw_uncomp,
                &wb,
                &wb.sheets[0],
                &changes,
                false,
                &fnames,
                8,
            )
            .unwrap();
            assert!(
                parallel.is_none(),
                "try_parallel_high_dirty_sheet must return None when has_dynamic(sheet) is true"
            );
        }

        // Full save roundtrip must NEVER emit dangling cm="..." without xl/metadata.xml.
        let out = dir.path().join("c1_saved.xlsx");
        save_atomic_with_receipt(&out, &wb).unwrap();
        let out_xml = String::from_utf8(read_part(&out, &part).unwrap()).unwrap();
        let has_meta = read_part(&out, "xl/metadata.xml").is_some();
        if out_xml.contains("cm=") {
            assert!(
                has_meta,
                "worksheet XML emitted dangling cm= without xl/metadata.xml"
            );
        }
        let (reopened, rdiag) = load_diag(&out).unwrap();
        assert!(rdiag.is_complete(), "{:?}", rdiag.problems);
        assert_eq!(reopened.sheets[0].formula_of(0, 0), Some("=SEQUENCE(5)"));
        assert_eq!(reopened.sheets[0].value(1_500, 1), Value::Number(15_000.0));
    }

    #[test]
    fn h1_stage_grid_edits_writes_inside_caller_temp_dir_not_global_temp() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("机密工资".into()), formula: None });
        crate::xlsx::save_atomic(&base, &wb).unwrap();

        let mut loaded = crate::xlsx::load(&base).unwrap();
        loaded.sheets[0].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        let part = loaded.sheets[0].source_part.clone().unwrap();
        let src = loaded.sheets[0].source_cells.clone().unwrap();

        // Dedicated staging directory distinct from std::env::temp_dir().
        let private_dir = crate::xlsx::private_workbook_dir().unwrap();
        let mut zip = ZipArchive::new(File::open(&base).unwrap()).unwrap();
        let staged = src
            .stage_grid_edits(
                &mut zip,
                &part,
                &loaded.sheets[0],
                &loaded.styles,
                private_dir.path(),
            )
            .unwrap()
            .expect("value-only edit should stage grid edits");
        assert_eq!(
            staged.path().parent(),
            Some(private_dir.path()),
            "staged worksheet XML must live inside caller's private_dir, not raw %TEMP%"
        );
        assert_ne!(
            staged.path().parent(),
            Some(std::env::temp_dir().as_path()),
            "staged worksheet XML must never be placed directly in raw %TEMP%"
        );

        // End-to-end encrypted rebuild_from_base (triggered by adding a new sheet alongside a
        // value-only edited sheet) must roundtrip cleanly.
        let mut s2 = Sheet::new("Extra");
        s2.set(0, 0, Cell { value: Value::Text("added".into()), formula: None });
        loaded.sheets.push(s2);
        loaded.encryption = Some(crate::crypto::EncryptionSettings {
            password: "StagePass#1".into(),
            spin: 1000,
        });
        let enc_out = dir.path().join("enc_rebuilt.xlsx");
        crate::xlsx::save_atomic(&enc_out, &loaded).unwrap();
        assert!(crate::crypto::needs_password(&enc_out));
        let back = crate::xlsx::load_with_password(&enc_out, "StagePass#1").unwrap();
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(99.0));
        assert_eq!(back.sheets[1].value(0, 0), Value::Text("added".into()));
    }
}
