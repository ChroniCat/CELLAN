//! Cross-workbook formula rewriting and staged external-link import/binding for paste paths.
//!
//! Pure M6 business module: accepts only read-only scalars, snapshots, and link metadata,
//! never holds mutable references to application, workbook, sheet, history, or network state.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use sheetcore::cell_images::Assets as CellImageAssets;
use sheetcore::refs::CrossBookQualifierTarget;
use sheetcore::xlinks::ExternalBook;

use crate::doc_io::xlinks::{
    fill_missing_link_targets, normalize_path_lexical, paths_match_for_xlink, xlink_file_targets,
};
use crate::doc_session::TabSlot;
use crate::office_clipboard::delayed::{CrossBookSourceMeta, Range};

/// Collect `(link_index, tab_uid)` and `(link_index, resolved_path)` bindings owned by a
/// workbook so a delayed clipboard snapshot preserves transitive open-tab links.
pub(super) fn capture_source_link_bindings(
    doc_uid: u64,
    links: &[ExternalBook],
    xlink_tab_uids: &HashMap<(u64, usize), u64>,
    xlink_resolved: &HashMap<(u64, usize), Option<PathBuf>>,
) -> (Vec<(usize, u64)>, Vec<(usize, PathBuf)>) {
    if links.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut tab_uids = Vec::new();
    let mut resolved = Vec::new();
    for link in links {
        let key = (doc_uid, link.index);
        if let Some(&uid) = xlink_tab_uids.get(&key) {
            tab_uids.push((link.index, uid));
        }
        if let Some(Some(p)) = xlink_resolved.get(&key) {
            resolved.push((link.index, p.clone()));
        }
    }
    (tab_uids, resolved)
}

/// Read-only view of the destination workbook context needed to stage cross-workbook links
/// and embedded `DISPIMG` cell images.
pub(crate) struct CrossBookTargetView<'a> {
    pub(crate) doc_uid: u64,
    pub(crate) path: Option<&'a Path>,
    pub(crate) title: String,
    pub(crate) links: &'a [ExternalBook],
    pub(crate) tabs: &'a [TabSlot],
    pub(crate) xlink_tab_uids: &'a HashMap<(u64, usize), u64>,
    pub(crate) xlink_resolved: &'a HashMap<(u64, usize), Option<PathBuf>>,
    pub(crate) cell_images: &'a CellImageAssets,
    pub(crate) cell_image_catalog: &'a BTreeSet<String>,
    pub(crate) retired_cell_images: &'a BTreeSet<String>,
}

/// Rollback record returned when staging imported `DISPIMG` assets into a destination workbook
/// prior to commit/recalc so NoOp or rejected pastes leave workbook image galleries untouched.
pub(crate) struct StagedCellImageRollback {
    pub(crate) added_images: CellImageAssets,
    pub(crate) added_catalog: Vec<String>,
    pub(crate) removed_retired: Vec<String>,
    pub(crate) changed: bool,
}

struct CellImageStager {
    source_images: CellImageAssets,
    dst_images: CellImageAssets,
    used_ids: HashSet<String>,
    remap: HashMap<String, String>,
    staged_assets: CellImageAssets,
    staged_all_dynamic: bool,
}

impl CellImageStager {
    fn empty() -> Self {
        Self {
            source_images: CellImageAssets::new(),
            dst_images: CellImageAssets::new(),
            used_ids: HashSet::new(),
            remap: HashMap::new(),
            staged_assets: CellImageAssets::new(),
            staged_all_dynamic: false,
        }
    }

    fn new(
        source_images: &CellImageAssets,
        dst_images: &CellImageAssets,
        dst_catalog: &BTreeSet<String>,
        dst_retired: &BTreeSet<String>,
    ) -> Self {
        if source_images.is_empty() {
            return Self::empty();
        }
        let used_ids: HashSet<String> = dst_images
            .keys()
            .chain(dst_catalog.iter())
            .chain(dst_retired.iter())
            .chain(source_images.keys())
            .cloned()
            .collect();
        Self {
            source_images: source_images.clone(),
            dst_images: dst_images.clone(),
            used_ids,
            remap: HashMap::new(),
            staged_assets: CellImageAssets::new(),
            staged_all_dynamic: false,
        }
    }

    fn stage_id(&mut self, id: &str) {
        if self.remap.contains_key(id) || self.staged_assets.contains_key(id) {
            return;
        }
        let Some(asset) = self.source_images.get(id).cloned() else {
            return;
        };
        match self.dst_images.get(id) {
            Some(existing) if *existing == asset => {
                self.staged_assets.insert(id.to_owned(), asset);
            }
            Some(_) => {
                let new_id = sheetcore::cell_images::allocate_non_colliding_id(id, &self.used_ids);
                self.used_ids.insert(new_id.clone());
                self.dst_images.insert(new_id.clone(), asset.clone());
                self.staged_assets.insert(new_id.clone(), asset);
                self.remap.insert(id.to_owned(), new_id);
            }
            None => {
                self.used_ids.insert(id.to_owned());
                self.dst_images.insert(id.to_owned(), asset.clone());
                self.staged_assets.insert(id.to_owned(), asset);
            }
        }
    }

    fn stage_all_remaining(&mut self) {
        if self.staged_all_dynamic {
            return;
        }
        self.staged_all_dynamic = true;
        let all_ids: Vec<String> = self.source_images.keys().cloned().collect();
        for id in all_ids {
            self.stage_id(&id);
        }
    }

    fn rewrite_formula(&mut self, formula: &str) -> String {
        if self.source_images.is_empty()
            || !formula
                .as_bytes()
                .windows(7)
                .any(|s| s.eq_ignore_ascii_case(b"DISPIMG"))
        {
            return formula.to_owned();
        }
        let mut ids = HashSet::new();
        let complete = sheetcore::cell_images::referenced_ids(formula, 0, 0, &mut ids);
        let sorted: BTreeSet<String> = ids.into_iter().collect();
        for id in sorted {
            self.stage_id(&id);
        }
        if !complete {
            self.stage_all_remaining();
        }
        if self.remap.is_empty() {
            formula.to_owned()
        } else {
            sheetcore::cell_images::rewrite_formula_image_ids(formula, &self.remap)
        }
    }
}

/// Pure staged external-link update produced by `CrossBookPasteSession::into_commit` and
/// applied by the transaction host only after all paste preflight and commit checks pass.
pub(crate) struct CrossBookLinkCommit {
    pub(crate) links: Vec<ExternalBook>,
    pub(crate) new_tab_uids: Vec<(usize, u64)>,
    pub(crate) new_resolved: Vec<(usize, PathBuf)>,
}

fn resolve_link_in_slice(links: &[ExternalBook], name: &str) -> Option<usize> {
    let n = name.trim();
    if let Ok(i) = n.parse::<usize>()
        && i >= 1
        && i <= links.len()
    {
        return Some(i - 1);
    }
    let want = n.rsplit(['/', '\\']).next().unwrap_or(n);
    links.iter().position(|l| {
        l.target.eq_ignore_ascii_case(n)
            || l.file_name().eq_ignore_ascii_case(want)
            || l.file_name().eq_ignore_ascii_case(n)
            || l.abs.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(n))
    })
}

fn candidate_path_for_external(
    wb_path: Option<&Path>,
    resolved_hint: Option<&Path>,
    link: &ExternalBook,
) -> Option<PathBuf> {
    if let Some(p) = resolved_hint {
        return Some(normalize_path_lexical(p));
    }
    let base = wb_path.and_then(Path::parent);
    if let Some(a) = link.abs.as_deref()
        && let Some(p) = sheetcore::xlinks::target_to_path(a, None)
    {
        return Some(normalize_path_lexical(&p));
    }
    sheetcore::xlinks::target_to_path(&link.target, base).map(|p| normalize_path_lexical(&p))
}

#[derive(Clone)]
struct OpenTabInfo {
    doc_uid: u64,
    path: Option<PathBuf>,
    title: String,
    sheets: Vec<String>,
    defined_names: Vec<(String, Option<usize>, String)>,
}

fn collect_parked_tabs(tabs: &[TabSlot]) -> Vec<OpenTabInfo> {
    let mut out = Vec::new();
    for slot in tabs {
        if let TabSlot::Parked(doc) = slot {
            if doc.core.tasks.open_rx.is_some() {
                continue;
            }
            out.push(OpenTabInfo {
                doc_uid: doc.core.doc_uid,
                path: doc.core.wb.path.clone(),
                title: doc.title.clone(),
                sheets: doc.core.wb.sheets.iter().map(|s| s.name.clone()).collect(),
                defined_names: doc.core.wb.names.clone(),
            });
        }
    }
    out
}

struct LinkStager {
    source_doc_uid: Option<u64>,
    dst_doc_uid: u64,
    dst_path: Option<PathBuf>,
    dst_title: String,
    parked_tabs: Vec<OpenTabInfo>,
    links: Vec<ExternalBook>,
    dst_tab_uids: HashMap<usize, u64>,
    dst_resolved: HashMap<usize, PathBuf>,
    src_book_target_idx: Option<usize>,
    ext_link_map: HashMap<usize, CrossBookQualifierTarget>,
    new_tab_uids: Vec<(usize, u64)>,
    new_resolved: Vec<(usize, PathBuf)>,
    touched_links: bool,
}

impl LinkStager {
    fn is_destination_book(
        &self,
        uid_hint: Option<u64>,
        path_hint: Option<&Path>,
        name_hint: &str,
    ) -> bool {
        if uid_hint == Some(self.dst_doc_uid) {
            return true;
        }
        if let (Some(dp), Some(hp)) = (self.dst_path.as_deref(), path_hint)
            && paths_match_for_xlink(dp, hp)
        {
            return true;
        }
        if let Some(dp) = self.dst_path.as_deref()
            && !name_hint.is_empty()
        {
            let want = name_hint.rsplit(['/', '\\']).next().unwrap_or(name_hint);
            if dp.to_string_lossy().eq_ignore_ascii_case(name_hint)
                || dp
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(want))
            {
                return true;
            }
        }
        false
    }

    fn find_existing_dst_link(
        &self,
        uid_hint: Option<u64>,
        path_hint: Option<&Path>,
        name_hint: &str,
    ) -> Option<usize> {
        if let Some(suid) = uid_hint
            && let Some(li) = self
                .links
                .iter()
                .position(|l| self.dst_tab_uids.get(&l.index) == Some(&suid))
        {
            return Some(li);
        }
        if let Some(want_path) = path_hint
            && let Some(li) = self.links.iter().position(|l| {
                let resolved = self.dst_resolved.get(&l.index).map(PathBuf::as_path);
                candidate_path_for_external(self.dst_path.as_deref(), resolved, l)
                    .is_some_and(|cand| paths_match_for_xlink(&cand, want_path))
            })
        {
            return Some(li);
        }
        if !name_hint.is_empty() && path_hint.is_none() && uid_hint.is_none() {
            return resolve_link_in_slice(&self.links, name_hint);
        }
        None
    }

    fn ensure_source_book_link(
        &mut self,
        source_meta: Option<&CrossBookSourceMeta>,
    ) -> CrossBookQualifierTarget {
        if let Some(idx) = self.src_book_target_idx {
            self.touched_links = true;
            return CrossBookQualifierTarget::ExternalIndex(idx);
        }
        let Some(meta) = source_meta else {
            return CrossBookQualifierTarget::KeepOriginal;
        };
        let src_uid = self.source_doc_uid;
        let src_path = meta.path.as_deref();
        if let Some(li) = self.find_existing_dst_link(src_uid, src_path, "") {
            let idx = self.links[li].index;
            if self.links[li].sheets.is_empty() && !meta.sheets.is_empty() {
                self.links[li].sheets = meta.sheets.clone();
            }
            if self.links[li].defined_names.is_empty() && !meta.defined_names.is_empty() {
                self.links[li].defined_names = meta.defined_names.clone();
            }
            if let Some(suid) = src_uid {
                self.dst_tab_uids.insert(idx, suid);
                self.new_tab_uids.push((idx, suid));
            }
            if let Some(p) = src_path {
                let norm = normalize_path_lexical(p);
                self.dst_resolved.insert(idx, norm.clone());
                self.new_resolved.push((idx, norm));
                fill_missing_link_targets(&mut self.links[li], self.dst_path.as_deref(), p);
            }
            self.src_book_target_idx = Some(idx);
            self.touched_links = true;
            return CrossBookQualifierTarget::ExternalIndex(idx);
        }

        let new_idx = self.links.len() + 1;
        let (target, abs) = if let Some(p) = src_path {
            let norm = normalize_path_lexical(p);
            self.dst_resolved.insert(new_idx, norm.clone());
            self.new_resolved.push((new_idx, norm));
            xlink_file_targets(self.dst_path.as_deref(), p)
                .map(|(t, a)| (t, Some(a)))
                .unwrap_or_else(|| {
                    let fnm = p
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| meta.title.clone());
                    (fnm, None)
                })
        } else {
            let title = if meta.title.is_empty() {
                "未命名".to_owned()
            } else {
                meta.title.clone()
            };
            (title, None)
        };
        if let Some(suid) = src_uid {
            self.dst_tab_uids.insert(new_idx, suid);
            self.new_tab_uids.push((new_idx, suid));
        }
        self.links.push(ExternalBook {
            index: new_idx,
            part: String::new(),
            target,
            abs,
            sheets: meta.sheets.clone(),
            defined_names: meta.defined_names.clone(),
            ..Default::default()
        });
        self.src_book_target_idx = Some(new_idx);
        self.touched_links = true;
        CrossBookQualifierTarget::ExternalIndex(new_idx)
    }

    fn map_source_external_book(
        &mut self,
        source_meta: Option<&CrossBookSourceMeta>,
        book_tok: &str,
    ) -> CrossBookQualifierTarget {
        let Some(meta) = source_meta else {
            return self.map_xmlss_book_token(book_tok);
        };
        let Some(sli) = resolve_link_in_slice(&meta.links, book_tok) else {
            if book_tok.chars().all(|c| c.is_ascii_digit()) {
                return CrossBookQualifierTarget::KeepOriginal;
            }
            return self.map_xmlss_book_token(book_tok);
        };
        let src_link = &meta.links[sli];
        let src_idx = src_link.index;
        if let Some(cached) = self.ext_link_map.get(&src_idx) {
            self.touched_links = true;
            return cached.clone();
        }
        let uid_hint = meta
            .link_tab_uids
            .iter()
            .find(|&&(i, _)| i == src_idx)
            .map(|&(_, u)| u);
        let resolved_hint = meta
            .link_resolved
            .iter()
            .find(|&&(i, _)| i == src_idx)
            .map(|(_, p)| p.as_path());
        let cand_path = candidate_path_for_external(meta.path.as_deref(), resolved_hint, src_link);
        let label_name = sheetcore::xlinks::label(src_link);

        // If the source external link actually targets the destination workbook itself,
        // unqualify it back into a local sheet reference (matching Excel/WPS).
        if self.is_destination_book(uid_hint, cand_path.as_deref(), "") {
            self.ext_link_map
                .insert(src_idx, CrossBookQualifierTarget::LocalSheet);
            return CrossBookQualifierTarget::LocalSheet;
        }

        let existing = self
            .find_existing_dst_link(uid_hint, cand_path.as_deref(), &label_name)
            .or_else(|| {
                (uid_hint.is_none() && cand_path.is_none())
                    .then(|| resolve_link_in_slice(&self.links, &label_name))
                    .flatten()
            });
        if let Some(li) = existing {
            let idx = self.links[li].index;
            if self.links[li].sheets.is_empty() && !src_link.sheets.is_empty() {
                self.links[li].sheets = src_link.sheets.clone();
            }
            if self.links[li].defined_names.is_empty() && !src_link.defined_names.is_empty() {
                self.links[li].defined_names = src_link.defined_names.clone();
            }
            if self.links[li].cache.is_empty() && !src_link.cache.is_empty() {
                self.links[li].cache = src_link.cache.clone();
                self.links[li].refreshed = true;
            }
            if let Some(uid) = uid_hint {
                self.dst_tab_uids.insert(idx, uid);
                self.new_tab_uids.push((idx, uid));
            }
            if let Some(ref p) = cand_path {
                self.dst_resolved.insert(idx, p.clone());
                self.new_resolved.push((idx, p.clone()));
            }
            let out = CrossBookQualifierTarget::ExternalIndex(idx);
            self.ext_link_map.insert(src_idx, out.clone());
            self.touched_links = true;
            return out;
        }

        let new_idx = self.links.len() + 1;
        let mut imported = src_link.clone();
        imported.index = new_idx;
        // Clear package part name so saving the destination workbook creates a fresh
        // `xl/externalLinks/externalLinkN.xml` part instead of assuming one already exists.
        imported.part.clear();
        if let Some(ref p) = cand_path {
            if let Some((target, abs)) = xlink_file_targets(self.dst_path.as_deref(), p) {
                imported.target = target;
                imported.abs = Some(abs);
            }
            self.dst_resolved.insert(new_idx, p.clone());
            self.new_resolved.push((new_idx, p.clone()));
        }
        if !imported.cache.is_empty() {
            imported.refreshed = true;
        }
        if let Some(uid) = uid_hint {
            self.dst_tab_uids.insert(new_idx, uid);
            self.new_tab_uids.push((new_idx, uid));
        }
        self.links.push(imported);
        let out = CrossBookQualifierTarget::ExternalIndex(new_idx);
        self.ext_link_map.insert(src_idx, out.clone());
        self.touched_links = true;
        out
    }



    fn map_xmlss_book_token(&mut self, book_tok: &str) -> CrossBookQualifierTarget {
        let trimmed = book_tok.trim();
        if trimmed.is_empty() || trimmed.chars().all(|c| c.is_ascii_digit()) {
            return CrossBookQualifierTarget::KeepOriginal;
        }
        if trimmed.contains(['/', '\\']) {
            let Some(path) = sheetcore::xlinks::target_to_path(trimmed,self.dst_path.as_deref().and_then(Path::parent)) else {
                return CrossBookQualifierTarget::KeepOriginal;
            };
            let path = normalize_path_lexical(&path);
            if self.dst_path.as_deref().is_some_and(|p| paths_match_for_xlink(p,&path)) {
                return CrossBookQualifierTarget::LocalSheet;
            }
            let tab = self.parked_tabs.iter().find(|t| t.path.as_deref()
                .is_some_and(|p| paths_match_for_xlink(p,&path))).cloned();
            let existing = self.find_existing_dst_link(tab.as_ref().map(|t| t.doc_uid),Some(&path),"");
            let index = if let Some(pos) = existing {
                self.links[pos].index
            } else {
                let Some((target,abs)) = xlink_file_targets(self.dst_path.as_deref(),&path) else {
                    return CrossBookQualifierTarget::KeepOriginal;
                };
                let index = self.links.len()+1;
                self.links.push(ExternalBook { index,target,abs:Some(abs),
                    sheets:tab.as_ref().map(|t| t.sheets.clone()).unwrap_or_default(),
                    defined_names:tab.as_ref().map(|t| t.defined_names.clone()).unwrap_or_default(),
                    ..Default::default() });
                index
            };
            self.dst_resolved.insert(index,path.clone());
            self.new_resolved.push((index,path));
            if let Some(t) = tab {
                self.dst_tab_uids.insert(index,t.doc_uid);
                self.new_tab_uids.push((index,t.doc_uid));
            }
            self.touched_links = true;
            return CrossBookQualifierTarget::ExternalIndex(index);
        }
        let want_fname = trimmed
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(trimmed)
            .to_lowercase();
        if self.is_destination_book(None, None, trimmed) {
            return CrossBookQualifierTarget::LocalSheet;
        }
        let matched_tab = self
            .parked_tabs
            .iter()
            .find(|tab| {
                if let Some(ref p) = tab.path {
                    if p.to_string_lossy().eq_ignore_ascii_case(trimmed) {
                        return true;
                    }
                    if let Some(fnm) = p.file_name()
                        && fnm.to_string_lossy().to_lowercase() == want_fname
                    {
                        return true;
                    }
                }
                let t = tab.title.to_lowercase();
                t == want_fname || format!("{t}.xlsx") == want_fname
            })
            .cloned();
        let tab_uid = matched_tab.as_ref().map(|t| t.doc_uid);
        let tab_path = matched_tab.as_ref().and_then(|t| t.path.as_deref());
        // A file name alone must not rebind an existing index to a parked
        // workbook with the same name in another folder. Only attach a tab
        // when its identity or path matches the registered source.
        let exact = self.find_existing_dst_link(tab_uid, tab_path, "");
        if let Some(li) = resolve_link_in_slice(&self.links, trimmed)
            && exact != Some(li)
        {
            return CrossBookQualifierTarget::ExternalIndex(self.links[li].index);
        }
        if let Some(li) = exact {
            let idx = self.links[li].index;
            if let Some(ref tab) = matched_tab {
                self.dst_tab_uids.insert(idx, tab.doc_uid);
                self.new_tab_uids.push((idx, tab.doc_uid));
                if self.links[li].sheets.is_empty() {
                    self.links[li].sheets = tab.sheets.clone();
                }
                if let Some(ref p) = tab.path {
                    let norm = normalize_path_lexical(p);
                    self.dst_resolved.insert(idx, norm.clone());
                    self.new_resolved.push((idx, norm));
                    fill_missing_link_targets(&mut self.links[li], self.dst_path.as_deref(), p);
                }
            }
            self.touched_links = true;
            return CrossBookQualifierTarget::ExternalIndex(idx);
        }

        let new_idx = self.links.len() + 1;
        if let Some(tab) = matched_tab {
            let (target, abs) = if let Some(ref p) = tab.path {
                let norm = normalize_path_lexical(p);
                self.dst_resolved.insert(new_idx, norm.clone());
                self.new_resolved.push((new_idx, norm));
                xlink_file_targets(self.dst_path.as_deref(), p)
                    .map(|(t, a)| (t, Some(a)))
                    .unwrap_or_else(|| {
                        let fnm = p
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| trimmed.to_owned());
                        (fnm, None)
                    })
            } else {
                (tab.title.clone(), None)
            };
            self.dst_tab_uids.insert(new_idx, tab.doc_uid);
            self.new_tab_uids.push((new_idx, tab.doc_uid));
            self.links.push(ExternalBook {
                index: new_idx,
                part: String::new(),
                target,
                abs,
                sheets: tab.sheets,
                defined_names: tab.defined_names,
                ..Default::default()
            });
            self.touched_links = true;
            CrossBookQualifierTarget::ExternalIndex(new_idx)
        } else {
            let fname = trimmed
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(trimmed)
                .to_string();
            if fname.is_empty() || fname.eq_ignore_ascii_case(&self.dst_title) {
                return CrossBookQualifierTarget::KeepOriginal;
            }
            self.links.push(ExternalBook {
                index: new_idx,
                part: String::new(),
                target: sheetcore::xlinks::encode_ooxml_relative_segment(&fname),
                ..Default::default()
            });
            self.touched_links = true;
            CrossBookQualifierTarget::ExternalIndex(new_idx)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedA1Token {
    start: usize,
    end: usize,
    row: u32,
    col: u32,
    row_abs: bool,
    col_abs: bool,
}

/// Cached cross-workbook qualifier template: splits a formula into static literal segments
/// (both source and qualifier-rewritten) around plain A1 cell tokens so repeated cross-sheet
/// formulas (`=VLOOKUP(A2, Sheet2!$A$2:$D$50000, 2, FALSE)`) translate without re-lexing or
/// re-scanning workbook qualifiers per cell.
struct CrossBookFormulaTemplate {
    src_literals: Vec<String>,
    dst_literals: Vec<String>,
}

fn parse_a1_cell_token(s: &str) -> Option<(u32, u32, bool, bool)> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let col_abs = b.get(i) == Some(&b'$');
    if col_abs {
        i += 1;
    }
    let c_start = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let c_len = i - c_start;
    if c_len == 0 || c_len > 3 {
        return None;
    }
    let mut col: u32 = 0;
    for &ch in &b[c_start..i] {
        col = col * 26 + u32::from(ch.to_ascii_uppercase() - b'A') + 1;
    }
    col -= 1;
    if col >= sheetcore::sync::MAX_COLS {
        return None;
    }
    let row_abs = b.get(i) == Some(&b'$');
    if row_abs {
        i += 1;
    }
    let r_start = i;
    if r_start >= b.len() || b[r_start] == b'0' {
        return None;
    }
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i != b.len() || i - r_start > 7 {
        return None;
    }
    let row: u32 = s[r_start..i].parse::<u32>().ok()?.checked_sub(1)?;
    if row >= sheetcore::sync::MAX_ROWS {
        return None;
    }
    Some((row, col, row_abs, col_abs))
}

fn append_a1_col(out: &mut String, mut col: u32) {
    let mut buf = [0u8; 4];
    let mut n = 0usize;
    loop {
        buf[n] = b'A' + (col % 26) as u8;
        n += 1;
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    for i in (0..n).rev() {
        out.push(buf[i] as char);
    }
}

/// Extract plain A1 cell tokens outside quotes/brackets, returning `None` if the formula
/// contains colon ranges whose sides are not plain A1 tokens (e.g. `A:B` / `1:5` whole-axis refs)
/// or ambiguous constructs.
fn extract_cross_book_a1_tokens(s: &str) -> Option<Vec<ParsedA1Token>> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'"' {
                        i += 1;
                        if b.get(i) == Some(&b'"') {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        i += 1;
                        if b.get(i) == Some(&b'\'') {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                let mut depth = 1usize;
                i += 1;
                while i < b.len() && depth > 0 {
                    match b[i] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            c if c.is_ascii_alphabetic() || c == b'$' => {
                let start = i;
                let prev_ident = start > 0
                    && (!b[start - 1].is_ascii()
                        || b[start - 1].is_ascii_alphanumeric()
                        || matches!(b[start - 1], b'_' | b'.'));
                i += 1;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'$' | b'_' | b'.'))
                {
                    i += 1;
                }
                let next_ch = b.get(i).copied();
                let next_ident_or_call = next_ch.is_some_and(|ch| {
                    !ch.is_ascii() || matches!(ch, b'(' | b'!')
                });
                if !prev_ident
                    && !next_ident_or_call
                    && let Some((row, col, row_abs, col_abs)) = parse_a1_cell_token(&s[start..i])
                {
                    out.push(ParsedA1Token {
                        start,
                        end: i,
                        row,
                        col,
                        row_abs,
                        col_abs,
                    });
                }
            }
            _ => i += 1,
        }
    }
    if out.is_empty() {
        return None;
    }
    // Reject if any unquoted `:` is not directly bounded by extracted A1 tokens (e.g. `A:A`, `1:5`, `Sheet1:Sheet3!`).
    let mut in_dq = false;
    let mut in_sq = false;
    let mut bracket_depth = 0usize;
    let mut idx = 0usize;
    while idx < b.len() {
        match b[idx] {
            b'"' if !in_sq && bracket_depth == 0 => {
                in_dq = !in_dq;
                idx += 1;
            }
            b'\'' if !in_dq && bracket_depth == 0 => {
                in_sq = !in_sq;
                idx += 1;
            }
            b'[' if !in_dq && !in_sq => {
                bracket_depth += 1;
                idx += 1;
            }
            b']' if !in_dq && !in_sq && bracket_depth > 0 => {
                bracket_depth -= 1;
                idx += 1;
            }
            b':' if !in_dq && !in_sq && bracket_depth == 0 => {
                let left_ok = out.iter().any(|t| t.end == idx);
                let right_ok = out.iter().any(|t| t.start == idx + 1);
                if !left_ok || !right_ok {
                    return None;
                }
                idx += 1;
            }
            _ => idx += 1,
        }
    }
    Some(out)
}

impl CrossBookFormulaTemplate {
    fn try_compile(src: &str, rewritten: &str) -> Option<Self> {
        let src_toks = extract_cross_book_a1_tokens(src)?;
        let dst_toks = extract_cross_book_a1_tokens(rewritten)?;
        if src_toks.len() != dst_toks.len() {
            return None;
        }
        for (a, b) in src_toks.iter().zip(&dst_toks) {
            if (a.row, a.col, a.row_abs, a.col_abs) != (b.row, b.col, b.row_abs, b.col_abs) {
                return None;
            }
        }
        let mut src_literals = Vec::with_capacity(src_toks.len() + 1);
        let mut pos = 0usize;
        for t in &src_toks {
            src_literals.push(src[pos..t.start].to_owned());
            pos = t.end;
        }
        src_literals.push(src[pos..].to_owned());

        let mut dst_literals = Vec::with_capacity(dst_toks.len() + 1);
        pos = 0;
        for t in &dst_toks {
            dst_literals.push(rewritten[pos..t.start].to_owned());
            pos = t.end;
        }
        dst_literals.push(rewritten[pos..].to_owned());
        Some(Self {
            src_literals,
            dst_literals,
        })
    }

    fn try_apply(&self, src: &str, row_shift: i64, col_shift: i64) -> Option<String> {
        use std::fmt::Write;
        let first = &self.src_literals[0];
        if !src.starts_with(first.as_str()) {
            return None;
        }
        let mut pos = first.len();
        let n_refs = self.src_literals.len() - 1;
        let mut out = String::with_capacity(src.len() + 24);
        out.push_str(&self.dst_literals[0]);
        let sb = src.as_bytes();
        for k in 0..n_refs {
            let next_lit = &self.src_literals[k + 1];
            let tok_start = pos;
            while pos < sb.len() && (sb[pos].is_ascii_alphanumeric() || sb[pos] == b'$') {
                pos += 1;
            }
            if pos == tok_start {
                return None;
            }
            let (row, col, row_abs, col_abs) = parse_a1_cell_token(&src[tok_start..pos])?;
            if !src[pos..].starts_with(next_lit.as_str()) {
                return None;
            }
            pos += next_lit.len();
            let nr = if row_abs {
                i64::from(row)
            } else {
                i64::from(row) + row_shift
            };
            let nc = if col_abs {
                i64::from(col)
            } else {
                i64::from(col) + col_shift
            };
            if nr < 0
                || nr >= i64::from(sheetcore::sync::MAX_ROWS)
                || nc < 0
                || nc >= i64::from(sheetcore::sync::MAX_COLS)
            {
                return None;
            }
            if col_abs {
                out.push('$');
            }
            append_a1_col(&mut out, nc as u32);
            if row_abs {
                out.push('$');
            }
            let _ = write!(out, "{}", nr + 1);
            out.push_str(&self.dst_literals[k + 1]);
        }
        (pos == src.len()).then_some(out)
    }
}

/// Staged external-link and `DISPIMG` cell-image registry shared by deferred
/// cross-workbook paste and XMLSS paste.
pub(crate) struct CrossBookPasteSession {
    source_meta: Option<CrossBookSourceMeta>,
    stager: LinkStager,
    image_stager: CellImageStager,
    exact_rewrite_cache: HashMap<String, String>,
    templates: Vec<CrossBookFormulaTemplate>,
}

impl CrossBookPasteSession {
    /// Build a cross-workbook session for an internal deferred clipboard snapshot when the
    /// clipboard originates from a different workbook tab.
    pub(crate) fn for_deferred(
        target: CrossBookTargetView<'_>,
        source_doc_uid: Option<u64>,
        range: &Range,
    ) -> Option<Self> {
        if source_doc_uid.is_none_or(|suid| suid == target.doc_uid) {
            return None;
        }
        let mut source_meta = range.source_meta().clone();
        // Refresh metadata from the live parked source tab when still open.
        if let Some(suid) = source_doc_uid
            && let Some(TabSlot::Parked(doc)) = target
                .tabs
                .iter()
                .find(|t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == suid))
        {
            if let Some(ref p) = doc.core.wb.path {
                source_meta.path = Some(p.clone());
            }
            source_meta.draft_title = doc.core.wb.draft_title.clone();
            if !doc.title.is_empty() {
                source_meta.title = doc.title.clone();
            }
            if !doc.core.wb.sheets.is_empty() {
                source_meta.sheets = doc.core.wb.sheets.iter().map(|s| s.name.clone()).collect();
            }
            if !doc.core.wb.names.is_empty() {
                source_meta.defined_names = doc.core.wb.names.clone();
            }
        }
        let image_stager = CellImageStager::new(
            range.cell_images(),
            target.cell_images,
            target.cell_image_catalog,
            target.retired_cell_images,
        );
        Some(Self::new_inner(
            target,
            Some(source_meta),
            source_doc_uid,
            image_stager,
        ))
    }

    /// Build a session for normalizing `[Book.xlsx]Sheet!` external formulas arriving via XMLSS.
    pub(crate) fn for_xmlss(target: CrossBookTargetView<'_>) -> Self {
        Self::new_inner(target, None, None, CellImageStager::empty())
    }

    fn new_inner(
        target: CrossBookTargetView<'_>,
        source_meta: Option<CrossBookSourceMeta>,
        source_doc_uid: Option<u64>,
        image_stager: CellImageStager,
    ) -> Self {
        let mut dst_tab_uids = HashMap::new();
        let mut dst_resolved = HashMap::new();
        for link in target.links {
            let key = (target.doc_uid, link.index);
            if let Some(&uid) = target.xlink_tab_uids.get(&key) {
                dst_tab_uids.insert(link.index, uid);
            }
            if let Some(Some(p)) = target.xlink_resolved.get(&key) {
                dst_resolved.insert(link.index, p.clone());
            }
        }
        Self {
            source_meta,
            stager: LinkStager {
                source_doc_uid,
                dst_doc_uid: target.doc_uid,
                dst_path: target.path.map(Path::to_path_buf),
                dst_title: target.title,
                parked_tabs: collect_parked_tabs(target.tabs),
                links: target.links.to_vec(),
                dst_tab_uids,
                dst_resolved,
                src_book_target_idx: None,
                ext_link_map: HashMap::new(),
                new_tab_uids: Vec::new(),
                new_resolved: Vec::new(),
                touched_links: false,
            },
            image_stager,
            exact_rewrite_cache: HashMap::new(),
            templates: Vec::new(),
        }
    }

    /// Translate relative A1 references by `(row_shift, col_shift)`, rewrite any sheet or
    /// external-workbook qualifiers, and stage/remap any referenced `DISPIMG` cell images.
    pub(crate) fn translate_and_rewrite(
        &mut self,
        formula: &str,
        row_shift: i64,
        col_shift: i64,
        target_sheet: &str,
        fill_cache: &mut sheetcore::refs::FillFormulas,
    ) -> String {
        let translated = if !formula.as_bytes().contains(&b'!') {
            fill_cache.translate(formula, row_shift, col_shift)
        } else if row_shift == 0 && col_shift == 0 && self.exact_rewrite_cache.contains_key(formula)
        {
            self.exact_rewrite_cache[formula].clone()
        } else {
            let mut matched = None;
            for i in (0..self.templates.len()).rev() {
                if let Some(res) = self.templates[i].try_apply(formula, row_shift, col_shift) {
                    if i + 1 < self.templates.len() {
                        let last = self.templates.len() - 1;
                        self.templates.swap(i, last);
                    }
                    matched = Some(res);
                    break;
                }
            }
            if let Some(res) = matched {
                res
            } else {
                // Cache compiled template on the unshifted source formula so subsequent rows/cols
                // sharing the same cross-sheet formula skeleton skip lexing & qualifier rewriting.
                let rewritten_unshifted = self.rewrite_deferred_qualifiers(formula);
                if row_shift == 0 && col_shift == 0 {
                    if self.exact_rewrite_cache.len() < 2048 {
                        self.exact_rewrite_cache
                            .insert(formula.to_owned(), rewritten_unshifted.clone());
                    }
                    if let Some(tpl) =
                        CrossBookFormulaTemplate::try_compile(formula, &rewritten_unshifted)
                    {
                        if self.templates.len() >= 32 {
                            self.templates.remove(0);
                        }
                        self.templates.push(tpl);
                    }
                    rewritten_unshifted
                } else if let Some(tpl) =
                    CrossBookFormulaTemplate::try_compile(formula, &rewritten_unshifted)
                {
                    let applied = tpl.try_apply(formula, row_shift, col_shift);
                    if self.templates.len() >= 32 {
                        self.templates.remove(0);
                    }
                    self.templates.push(tpl);
                    applied.unwrap_or_else(|| {
                        let shifted =
                            sheetcore::refs::translate(formula, row_shift, col_shift, target_sheet);
                        self.rewrite_deferred_qualifiers(&shifted)
                    })
                } else {
                    let shifted =
                        sheetcore::refs::translate(formula, row_shift, col_shift, target_sheet);
                    self.rewrite_deferred_qualifiers(&shifted)
                }
            }
        };
        self.image_stager.rewrite_formula(&translated)
    }

    /// True if any pasted formula staged embedded `DISPIMG` assets for import into destination.
    pub(crate) fn has_staged_cell_images(&self) -> bool {
        !self.image_stager.staged_assets.is_empty()
    }

    /// Borrow the staged `(id, asset)` map collected during cross-workbook formula rewriting.
    pub(crate) fn staged_cell_images(&self) -> &CellImageAssets {
        &self.image_stager.staged_assets
    }

    /// Rewrite qualifiers on an already-translated formula from the copied source workbook.
    pub(crate) fn rewrite_deferred_qualifiers(&mut self, formula: &str) -> String {
        if !formula.as_bytes().contains(&b'!') {
            return formula.to_owned();
        }
        let meta = self.source_meta.as_ref();
        let source_sheets: &[String] = meta.map_or(&[], |m| m.sheets.as_slice());
        let source_links: &[ExternalBook] = meta.map_or(&[], |m| m.links.as_slice());
        let stager = &mut self.stager;
        sheetcore::refs::rewrite_cross_workbook_qualifiers(
            formula,
            source_sheets,
            |book| match book {
                None => stager.ensure_source_book_link(meta),
                Some(book_tok) => stager.map_source_external_book(meta, book_tok),
            },
            |unbracketed| resolve_link_in_slice(source_links, unbracketed).is_some(),
        )
    }

    /// User-entered A1 text keeps the editor's spelling. File paths and
    /// self-references need the full qualifier rewrite, including the sheet.
    pub(crate) fn normalize_input_formula(&mut self, formula: &str) -> String {
        if formula.contains('\\') || formula.contains("/[") {
            return self.normalize_xmlss_formula(formula);
        }
        let books = sheetcore::xlinks::books_in_formula(formula);
        if books.iter().any(|name| {
            name.contains('/') || self.stager.is_destination_book(None, None, name.trim())
        }) {
            return self.normalize_xmlss_formula(formula);
        }
        let bindings: Vec<_> = books.into_iter().filter_map(|name| {
            match self.stager.map_xmlss_book_token(&name) {
                CrossBookQualifierTarget::ExternalIndex(i) => Some((name, i - 1)),
                _ => None,
            }
        }).collect();
        sheetcore::xlinks::raw_formula_with_indices(formula, |tok| {
            bindings.iter().find(|(name, _)| sheetcore::path_norm::eq_nfc_case_insensitive(name, tok))
                .map(|(_, index)| *index)
        })
    }

    /// Normalize an A1 formula converted from XMLSS `ss:Formula`.
    pub(crate) fn normalize_xmlss_formula(&mut self, formula: &str) -> String {
        if !formula.as_bytes().contains(&b'!') || !sheetcore::xlinks::is_external_formula(formula) {
            return formula.to_owned();
        }
        let stager = &mut self.stager;
        sheetcore::refs::rewrite_cross_workbook_qualifiers(
            formula,
            &[],
            |book| match book {
                None => CrossBookQualifierTarget::KeepOriginal,
                Some(book_tok) => stager.map_xmlss_book_token(book_tok),
            },
            |_| false,
        )
    }

    pub(crate) fn adds_books(&self, previous: usize) -> bool {
        self.stager.links.len() > previous
    }

    pub(crate) fn has_staged_links(&self) -> bool {
        self.stager.touched_links
    }

    /// Extract staged link updates if any pasted formula referenced an external workbook.
    pub(crate) fn into_commit(self) -> Option<CrossBookLinkCommit> {
        self.stager.touched_links.then_some(CrossBookLinkCommit {
            links: self.stager.links,
            new_tab_uids: self.stager.new_tab_uids,
            new_resolved: self.stager.new_resolved,
        })
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;

    #[test]
    fn extract_cross_book_a1_tokens_skips_cjk_defined_names() {
        let toks = extract_cross_book_a1_tokens("=收入A1+A1总计+Sheet2!B1").expect("B1 extracted");
        assert_eq!(toks.len(), 1);
        assert_eq!(&"=收入A1+A1总计+Sheet2!B1"[toks[0].start..toks[0].end], "B1");
    }
}

#[cfg(test)]
mod source_identity {
    use super::*;
    #[test]
    fn xmlss_binding_distinguishes_explicit_paths_before_file_labels() {
        let env = crate::test_env::TestEnv::new("m3-xmlss-owner");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(),None);
        let north = env.path("north").join("Budget.xlsx");
        let south = env.path("south").join("Budget.xlsx");
        app.wb.path = Some(south.clone());
        let mut session = app.cross_book_session_for_xmlss();
        let f = |p: &Path| format!("='{}{}[Budget.xlsx]Fiscal'!$A$1",
            p.parent().unwrap().display(),std::path::MAIN_SEPARATOR);
        let external = session.normalize_xmlss_formula(&f(&north));
        assert!(external.contains("[1]Fiscal"),"{external}");
        assert!(!session.normalize_xmlss_formula(&f(&south)).contains('['));
        let staged = session.into_commit().unwrap();
        assert_eq!(staged.links.len(),1);
        assert!(staged.links[0].target.contains("north"),"{:?}",staged.links[0].target);
        assert!(staged.new_resolved.iter().any(|(i,p)| *i==1 && paths_match_for_xlink(p,&north)));
    }
}

#[cfg(test)]
mod asset_owner {
    #[test]
    fn computed_picture_id_requires_unambiguous_destination_before_paste() {
        use crate::test_env::{FixtureSheets,TestEnv};
        use sheetcore::{Cell,Value,cell_images::{CellImage,resolve}};
        let env=TestEnv::new("m3-clip-owner");
        env.sc("SC_AUTO_SHARE","0");
        let ctx=eframe::egui::Context::default();
        let asset=|value:u8| CellImage { data:std::sync::Arc::new(vec![value;10]),ext:"png".into(),width:1,height:1,alt:value.to_string() };
        for (lit,conflict) in [(false,true),(false,false),(true,true)] {
            let mut a=crate::SheetApp::new_with_context(&ctx,None);
            a.workspace.show_start=false;
            a.workspace.has_open_workbook=true;
            a.app.autosave=false;
            a.doc.collab.auto_share=false;
            a.wb.cell_images.insert("ID_A".into(),asset(11));
            a.wb.cell_image_catalog.insert("ID_A".into());
            let sh=a.wb.fixture_sheet_mut(0);
            sh.set(0,0,Cell { value:Value::text("ID_A"),formula:None });
            sh.set(0,1,Cell { value:Value::Empty,formula:Some(if lit {r#"=DISPIMG(("ID_A"),1)"#}else{"=DISPIMG(A1,1)"}.into()) });
            sheetcore::formula::recalc_all_force(&mut a.wb);
            a.sel=(0,0); a.sel_end=(0,1);
            a.clip_copy(false,&ctx);
            let old=a.doc_uid;
            a.open_new_tab_right_of(old);
            if conflict { a.wb.cell_images.insert("ID_A".into(),asset(93)); a.wb.cell_image_catalog.insert("ID_A".into()); }
            a.sel=(1,2); a.sel_end=a.sel;
            a.clip_paste(false,None);
            if !lit && conflict {
                assert_eq!(a.wb.cell_images.len(),1);
                assert_eq!(a.wb.sheet(0).value(1,2),Value::Empty);
                assert!(a.wb.sheet(0).formula_of(1,3).is_none());
                assert!(!a.undo.can_undo());
                assert!(a.status.contains("图片"));
            } else {
                sheetcore::formula::recalc_all_force(&mut a.wb);
                let f=a.wb.sheet(0).formula_of(1,3).unwrap();
                let image=resolve(&a.wb,0,1,3,f).unwrap();
                assert_eq!(a.wb.cell_images[&image.source],asset(11));
            }
        }
    }
}
