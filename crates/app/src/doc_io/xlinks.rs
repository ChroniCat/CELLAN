//! 外部链接内存标签同步、后台磁盘监控与不受信任链接横幅（M2-4b）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::doc_session::TabSlot;
use crate::recent;
use crate::{NoticeAction, NoticeBanner, NoticeLevel, XlinkWatchResult};

use super::{DocIoHost, save};

#[cfg(test)]
#[path = "xlinks_tests.rs"]
mod tests;

// The slab budget in sheetcore is per relationship. Bound its total cost even
// when a document contains many external books or their indices are recycled.
const MAX_TRACKED_OPEN_LINKS: usize = 16;

pub(crate) struct OpenTabSync {
    pub(crate) source_uid: u64,
    target: String,
    abs: Option<String>,
    state: Option<sheetcore::xlinks::OpenLinkSync>,
}

/// Discard a result if a relationship was repointed, reindexed, or the
/// destination was saved under another name while its XML was being read.
pub(crate) struct XlinkWatch {
    rx: std::sync::mpsc::Receiver<XlinkWatchResult>,
    path: Option<PathBuf>,
    manual: Option<ManualRefresh>,
    targets: Vec<(usize, usize, String, Option<String>)>,
}

impl XlinkWatch {
    pub(crate) fn is_manual(&self) -> bool { self.manual.is_some() }
}

struct ManualRefresh {
    only: Option<usize>,
    generation: u64,
    tabs: usize,
}


/// 收集可用于自动匹配外部链接源文件的候选路径（同窗口已打开标签页 + 最近打开记录）。
pub(crate) fn xlink_file_targets(
    workbook: Option<&Path>,
    source: &Path,
) -> Option<(String, String)> {
    let absolute = url::Url::from_file_path(source).ok()?;
    let relative = workbook
        .and_then(Path::parent)
        .filter(|parent| source.starts_with(parent))
        .and_then(|parent| url::Url::from_directory_path(parent).ok())
        .and_then(|base| base.make_relative(&absolute));
    Some((
        relative.unwrap_or_else(|| absolute.to_string()),
        absolute.to_string(),
    ))
}

pub(crate) fn xlink_hint_paths(host: &impl DocIoHost) -> Vec<PathBuf> {
    let (c, a) = host.io_ref();
    let mut out = Vec::new();
    for tab in &c.workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            if let Some(ref p) = doc.core.wb.path {
                out.push(p.clone());
            }
        }
    }
    if let Some(ref cached) = *a.recent_cache {
        for e in cached {
            if !out.contains(&e.path) {
                out.push(e.path.clone());
            }
        }
    } else {
        for p in recent::load() {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

pub(crate) fn paths_match_for_xlink(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        let sa = a.to_string_lossy().replace('/', "\\");
        let sb = b.to_string_lossy().replace('/', "\\");
        sa.eq_ignore_ascii_case(&sb)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub(crate) fn normalize_path_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn candidate_link_path_parts(
    doc_uid: u64,
    wb_path: Option<&Path>,
    xlink_resolved: &HashMap<(u64, usize), Option<PathBuf>>,
    link: &sheetcore::xlinks::ExternalBook,
) -> Option<PathBuf> {
    if let Some(p) = xlink_resolved
        .get(&(doc_uid, link.index))
        .and_then(|o| o.as_ref())
    {
        return Some(p.clone());
    }
    if let Some(a) = link.abs.as_deref() {
        if let Some(p) = url::Url::parse(a)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .or_else(|| {
                let p = Path::new(a);
                p.is_absolute().then(|| p.to_path_buf())
            })
        {
            return Some(normalize_path_lexical(&p));
        }
    }
    let raw_target = link.target.trim();
    if raw_target.is_empty() {
        return None;
    }
    if let Ok(u) = url::Url::parse(raw_target)
        && let Ok(p) = u.to_file_path()
    {
        return Some(normalize_path_lexical(&p));
    }
    let target_path = Path::new(raw_target);
    if target_path.is_absolute() {
        return Some(normalize_path_lexical(target_path));
    }
    wb_path
        .and_then(Path::parent)
        .map(|dir| normalize_path_lexical(&dir.join(target_path)))
}

fn find_open_tab_for_link_parts(
    doc_uid: u64,
    wb_path: Option<&Path>,
    tabs: &[TabSlot],
    xlink_tab_uids: &HashMap<(u64, usize), u64>,
    xlink_resolved: &HashMap<(u64, usize), Option<PathBuf>>,
    link: &sheetcore::xlinks::ExternalBook,
) -> Option<usize> {
    if let Some(&src_uid) = xlink_tab_uids.get(&(doc_uid, link.index)) {
        if let Some(ti) = tabs
            .iter()
            .position(|tab| matches!(tab, TabSlot::Parked(doc) if doc.core.doc_uid == src_uid && doc.core.tasks.open_rx.is_none()))
        {
            return Some(ti);
        }
    }
    if let Some(want_path) = candidate_link_path_parts(doc_uid, wb_path, xlink_resolved, link) {
        if let Some(ti) = tabs.iter().position(|tab| match tab {
            TabSlot::Parked(doc) => doc.core.tasks.open_rx.is_none() && doc
                .core
                .wb
                .path
                .as_deref()
                .is_some_and(|p| paths_match_for_xlink(p, &want_path)),
            _ => false,
        }) {
            return Some(ti);
        }
    }
    // An explicit source must never bind to a different open file just because
    // both directories contain a workbook with the same name.
    if link.abs.is_some() || link.target.contains(['/', '\\'])
        || xlink_resolved.get(&(doc_uid, link.index)).is_some_and(Option::is_some)
    {
        return None;
    }
    let want_name = link.file_name().to_lowercase();
    if want_name.is_empty() {
        return None;
    }
    for (ti, tab) in tabs.iter().enumerate() {
        let TabSlot::Parked(doc) = tab else { continue };
        if doc.core.tasks.open_rx.is_some() { continue; }
        let matches_name = doc
            .core
            .wb
            .path
            .as_ref()
            .or(doc.core.tasks.open_path.as_ref())
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_lowercase() == want_name)
            .unwrap_or_else(|| {
                let t = doc.title.to_lowercase();
                t == want_name || format!("{t}.xlsx") == want_name
            });
        if matches_name {
            return Some(ti);
        }
    }
    None
}

/// 查找同窗口其它已打开标签页中与某条外部链接匹配的文档下标（纯内存匹配，绝不在 UI 线程做 `Path::exists()`）。
pub(crate) fn find_open_tab_for_link(
    host: &impl DocIoHost,
    link: &sheetcore::xlinks::ExternalBook,
) -> Option<usize> {
    let (c, a) = host.io_ref();
    find_open_tab_for_link_parts(
        c.doc_uid,
        c.wb.path.as_deref(),
        &c.workspace.tabs,
        a.xlink_tab_uids,
        a.xlink_resolved,
        link,
    )
}

pub(crate) fn sync_xlinks_from_open_tabs_inline_with_filters(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
) -> Vec<String> {
    sync_open_sources(host, filters, None)
}

fn sync_open_sources(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
    only: Option<usize>,
) -> Vec<String> {
    let (c, a) = host.io_mut();
    if c.wb.links.is_empty() {
        return Vec::new();
    }
    let uid = *c.doc_uid;
    let wb_path = c.wb.path.clone();
    let mut changed_names = Vec::new();
    for li in 0..c.wb.links.len() {
        let Some(bf) = filters.get(li) else { continue };
        let link_idx = c.wb.links[li].index;
        if only.is_some_and(|idx| idx != link_idx) {
            continue;
        }
        let key = (uid, link_idx);
        let link = &c.wb.links[li];
        if a.xlink_tab_gens.get(&key).is_some_and(|old| old.target != link.target || old.abs != link.abs) {
            // A peer or undo can repoint a relationship in place. A binding
            // to its former tab must not win over the new explicit path.
            a.xlink_tab_gens.remove(&key);
            a.xlink_tab_uids.remove(&key);
            a.xlink_resolved.remove(&key);
            a.xlink_stamps.remove(&key);
        }
        let Some(ti) = find_open_tab_for_link_parts(
            uid,
            wb_path.as_deref(),
            &c.workspace.tabs,
            a.xlink_tab_uids,
            a.xlink_resolved,
            &c.wb.links[li],
        ) else {
            continue;
        };
        let TabSlot::Parked(ref src_doc) = c.workspace.tabs[ti] else {
            continue;
        };
        a.xlink_tab_uids.insert((uid, link_idx), src_doc.core.doc_uid);
        if let Some(ref p) = src_doc.core.wb.path {
            a.xlink_resolved.insert((uid, link_idx), Some(p.clone()));
            if c.wb.links[li].abs.is_none() || c.wb.links[li].target == "未命名" {
                if let Some((target, abs)) = xlink_file_targets(wb_path.as_deref(), p) {
                    c.wb.links[li].target = target;
                    c.wb.links[li].abs = Some(abs);
                }
            }
        }
        let link = &mut c.wb.links[li];
        if !bf.any_ref {
            a.xlink_tab_gens.remove(&key);
            if link.sheets.is_empty() {
                link.sheets = src_doc.core.wb.sheets.iter().map(|s| s.name.clone()).collect();
            }
            continue;
        }
        let changed = if a.xlink_tab_gens.len() < MAX_TRACKED_OPEN_LINKS || a.xlink_tab_gens.contains_key(&key) {
            let stamp = a.xlink_tab_gens.entry(key).or_insert_with(|| OpenTabSync {
                source_uid: src_doc.core.doc_uid,
                target: link.target.clone(),
                abs: link.abs.clone(),
                state: None,
            });
            if stamp.source_uid != src_doc.core.doc_uid {
                stamp.source_uid = src_doc.core.doc_uid;
                stamp.state = None;
            }
            sheetcore::xlinks::sync_open_link(link, &src_doc.core.wb, bf, &mut stamp.state)
        } else {
            sheetcore::xlinks::sync_link_from_workbook_filtered(link, &src_doc.core.wb, Some(bf))
        };
        if changed {
            changed_names.push(sheetcore::xlinks::label(link));
        }
    }
    changed_names
}

/// 仅从已打开标签页更新外部链接缓存（不触发异步后台重算，供 `fast_recalc_cells` 与公式首次写入前直接调用）。
pub(crate) fn sync_xlinks_from_open_tabs_inline(host: &mut impl DocIoHost) -> Vec<String> {
    let filters = {
        let (c, a) = host.io_ref();
        if c.wb.links.is_empty() {
            return Vec::new();
        }
        // `build_book_filters` rescans every formula of a sheet whose formula text changed, so
        // only pay for it when some external source workbook is actually open in another tab
        // (pure in-memory tab matching, no filesystem access).
        let any_open_source = c.workspace.tabs.iter().any(|t| matches!(t, TabSlot::Parked(_)))
            && c.wb.links.iter().any(|link| {
                find_open_tab_for_link_parts(
                    c.doc_uid,
                    c.wb.path.as_deref(),
                    &c.workspace.tabs,
                    a.xlink_tab_uids,
                    a.xlink_resolved,
                    link,
                )
                .is_some_and(|ti| matches!(c.workspace.tabs[ti], TabSlot::Parked(_)))
            });
        if !any_open_source {
            return Vec::new();
        }
        sheetcore::xlinks::build_book_filters(c.wb)
    };
    sync_xlinks_from_open_tabs_inline_with_filters(host, &filters)
}

/// 从同窗口其它已打开标签页的内存模型中实时同步外部链接（无需等待源标签页落盘保存）。
pub(crate) fn sync_xlinks_from_open_tabs(
    host: &mut impl DocIoHost,
    ctx: Option<&egui::Context>,
) -> Vec<String> {
    let was_shared = host.only_shared_cell_edits();
    let before = host.io_ref().0.wb.capture_external_links();
    let changed_names = sync_xlinks_from_open_tabs_inline(host);
    let out = apply_open_tab_xlink_changes(host, changed_names, ctx);
    host.sync_external_links_meta(before, was_shared);
    out
}

pub(crate) fn apply_open_tab_xlink_changes(
    host: &mut impl DocIoHost,
    changed_names: Vec<String>,
    ctx: Option<&egui::Context>,
) -> Vec<String> {
    if !changed_names.is_empty() {
        {
            let (c, _) = host.io_mut();
            *c.doc_gen = c.doc_gen.wrapping_add(1);
            c.tasks.last_edit = None;
            *c.status = format!("外部链接已自动从已打开标签页同步：{}", changed_names.join("、"));
        }
        host.invalidate_cf_stats();
        host.request_silent_bg_recalc();
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }
    changed_names
}

/// 登记公式里引用的外部工作簿：优先匹配同窗口已打开标签页（支持未保存工作簿、跨目录工作簿及未保存修改），
/// 返回本次新登记的外部工作簿数量。
pub(crate) fn register_external_books_for_formula(
    host: &mut impl DocIoHost,
    formula: &str,
) -> usize {
    let was_shared = host.only_shared_cell_edits();
    let before = host.io_ref().0.wb.capture_external_links();
    let mut added = 0usize;
    let books = sheetcore::xlinks::books_in_formula(formula);
    for name in books {
        if name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let name_lower = name.to_lowercase();
        let want_fname = name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&name)
            .to_lowercase();
        let picked_uid = host.edit_picked_book_uid(&name_lower);
        let (c, a) = host.io_mut();
        let uid = *c.doc_uid;
        let wb_path = c.wb.path.clone();
        let matched_tab = picked_uid
            .and_then(|suid| {
                c.workspace
                    .tabs
                    .iter()
                    .position(|tab| matches!(tab, TabSlot::Parked(d) if d.core.doc_uid == suid))
            })
            .or_else(|| {
                c.workspace.tabs.iter().position(|tab| {
                    let TabSlot::Parked(doc) = tab else {
                        return false;
                    };
                    if let Some(p) = doc.core.wb.path.as_ref().or(doc.core.tasks.open_path.as_ref())
                    {
                        if p.to_string_lossy().eq_ignore_ascii_case(&name) {
                            return true;
                        }
                        if let Some(fnm) = p.file_name()
                            && fnm.to_string_lossy().to_lowercase() == want_fname
                        {
                            return true;
                        }
                    }
                    let t = doc.title.to_lowercase();
                    t == want_fname || format!("{t}.xlsx") == want_fname
                })
            });
        let existing = matched_tab
            .and_then(|ti| match &c.workspace.tabs[ti] {
                TabSlot::Parked(d) => Some(d.core.doc_uid),
                _ => None,
            })
            .and_then(|suid| {
                c.wb.links
                    .iter()
                    .position(|l| a.xlink_tab_uids.get(&(uid, l.index)) == Some(&suid))
            })
            .or_else(|| sheetcore::xlinks::resolve_book(c.wb, &name));

        if let Some(li) = existing {
            if let Some(ti) = matched_tab
                && let TabSlot::Parked(ref src_doc) = c.workspace.tabs[ti]
            {
                let link_idx = c.wb.links[li].index;
                a.xlink_tab_uids.insert((uid, link_idx), src_doc.core.doc_uid);
                if c.wb.links[li].sheets.is_empty() {
                    c.wb.links[li].sheets =
                        src_doc.core.wb.sheets.iter().map(|s| s.name.clone()).collect();
                }
                if let Some(ref p) = src_doc.core.wb.path {
                    a.xlink_resolved.insert((uid, link_idx), Some(p.clone()));
                    if c.wb.links[li].abs.is_none() || c.wb.links[li].target == "未命名" {
                        if let Some((target, abs)) = xlink_file_targets(wb_path.as_deref(), p) {
                            c.wb.links[li].target = target;
                            c.wb.links[li].abs = Some(abs);
                        }
                    }
                }
            }
            continue;
        }

        let new_idx = c.wb.links.len() + 1;
        if let Some(ti) = matched_tab
            && let TabSlot::Parked(ref src_doc) = c.workspace.tabs[ti]
        {
            let (target, abs) = if let Some(ref p) = src_doc.core.wb.path {
                a.xlink_resolved.insert((uid, new_idx), Some(p.clone()));
                xlink_file_targets(wb_path.as_deref(), p)
                    .map(|(t, a)| (t, Some(a)))
                    .unwrap_or_else(|| {
                        let fnm = p
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| name.clone());
                        (fnm, None)
                    })
            } else {
                (src_doc.title.clone(), None)
            };
            let sheets = src_doc.core.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let defined_names = src_doc.core.wb.names.clone();
            a.xlink_tab_uids.insert((uid, new_idx), src_doc.core.doc_uid);
            c.wb.links.push(sheetcore::xlinks::ExternalBook {
                index: new_idx,
                target,
                abs,
                sheets,
                defined_names,
                ..Default::default()
            });
            added += 1;
        } else {
            let fname = name
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&name)
                .to_string();
            if fname.is_empty() {
                continue;
            }
            c.wb.links.push(sheetcore::xlinks::ExternalBook {
                index: new_idx,
                target: fname,
                ..Default::default()
            });
            added += 1;
        }
    }
    host.sync_external_links_meta(before, was_shared);
    added
}

/// 非阻塞收集当前内存中的候选路径（已打开标签页 + 已缓存的最近列表），绝不在 UI 线程同步读 `recent.txt`。
pub(crate) fn xlink_hint_paths_cached_only(host: &impl DocIoHost) -> (Vec<PathBuf>, bool) {
    let (c, a) = host.io_ref();
    let mut out = Vec::new();
    for tab in &c.workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            if let Some(ref p) = doc.core.wb.path {
                out.push(p.clone());
            }
        }
    }
    if let Some(ref cached) = *a.recent_cache {
        for e in cached {
            if !out.contains(&e.path) {
                out.push(e.path.clone());
            }
        }
        (out, false)
    } else {
        (out, true)
    }
}

pub(crate) fn spawn_xlink_bg_watch(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
    wake: Option<egui::Context>,
) {
    start_watch(host, filters, wake, None);
}

fn start_watch(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
    wake: Option<egui::Context>,
    manual: Option<ManualRefresh>,
) {
    let (mut hints, load_recent_in_bg) = {
        let (c, a) = host.io_ref();
        if c.wb.links.is_empty() {
            return;
        }
        let _ = a;
        xlink_hint_paths_cached_only(host)
    };
    let (c, a) = host.io_mut();
    if a.xlink_bg_rx.is_some() || c.wb.links.is_empty() {
        return;
    }
    let uid = *c.doc_uid;
    let forced = manual.is_some();
    let trusted = forced || a.xlinks_trusted_docs.contains(&uid);
    let base = c
        .wb
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    if !trusted {
        hints.clear();
    }
    let load_recent_in_bg = trusted && load_recent_in_bg;
    // 仅克隆轻量元数据与被引用范围（不克隆大体积 cache），每 1.5s 轮询开销接近零
    let mut targets = Vec::new();
    let metas: Vec<(
        usize,
        sheetcore::xlinks::ExternalBook,
        sheetcore::xlinks::BookFilter,
        Option<(PathBuf, u64, u128, u64)>,
        Option<PathBuf>,
    )> = c
        .wb
        .links
        .iter()
        .enumerate()
        .filter_map(|(li, l)| {
            let bf = filters.get(li)?;
            if let Some(command) = &manual {
                if command.only.is_some_and(|idx| idx != l.index) || !bf.any_ref
                    || find_open_tab_for_link_parts(
                        uid, c.wb.path.as_deref(), &c.workspace.tabs, a.xlink_tab_uids,
                        a.xlink_resolved, l,
                    ).is_some()
                {
                    return None;
                }
            }
            let slim = sheetcore::xlinks::ExternalBook {
                index: l.index,
                part: l.part.clone(),
                target: l.target.clone(),
                abs: l.abs.clone(),
                sheets: l.sheets.clone(),
                defined_names: Vec::new(),
                cache: sheetcore::xlinks::ExternalCache::default(),
                refreshed: l.refreshed,
            };
            let prev_stamp = a.xlink_stamps.get(&(uid, l.index)).cloned().flatten();
            let prev_res = a.xlink_resolved.get(&(uid, l.index)).cloned().flatten();
            targets.push((li, l.index, l.target.clone(), l.abs.clone()));
            Some((l.index, slim, bf.clone(), prev_stamp, prev_res))
        })
        .collect();

    let (tx, rx) = std::sync::mpsc::channel();
    *a.xlink_bg_rx = Some(XlinkWatch {
        rx,
        path: c.wb.path.clone(),
        manual,
        targets,
    });
    std::thread::spawn(move || {
        if load_recent_in_bg {
            for p in recent::load() {
                if !hints.contains(&p) {
                    hints.push(p);
                }
            }
        }
        let mut resolved = HashMap::new();
        let mut updates = Vec::new();
        let mut any_res_diff = false;
        let now = std::time::SystemTime::now();

        for (link_idx, slim, bf, prev_stamp, prev_res) in metas {
            let found = if trusted {
                sheetcore::xlinks::resolve_path_with_hints(&slim, &base, &hints)
            } else {
                sheetcore::xlinks::resolve_safe_local_path(&slim, &base)
            };
            if found != prev_res {
                any_res_diff = true;
            }
            if bf.any_ref {
                if let Some(ref p) = found {
                    if let Ok(md) = std::fs::metadata(p) {
                        let mtime = md.modified().ok();
                        // 若源文件刚在 120ms 内正在写入落盘，留待下一轮读取完整归档
                        let still_writing = mtime
                            .and_then(|t| now.duration_since(t).ok())
                            .is_some_and(|age| age < std::time::Duration::from_millis(120));
                        if forced || !still_writing {
                            let ns = mtime
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_nanos())
                                .unwrap_or(0);
                            let stamp = (p.clone(), md.len(), ns, bf.fingerprint());
                            if forced || prev_stamp.as_ref() != Some(&stamp) {
                                if let Ok(snap) = sheetcore::xlinks::load_link_snapshot_filtered(
                                    p,
                                    &slim.sheets,
                                    Some(&bf),
                                ) && std::fs::metadata(p).is_ok_and(|after| {
                                    after.len() == md.len() && after.modified().ok() == mtime
                                }) {
                                    updates.push((link_idx, stamp, snap));
                                }
                            }
                        }
                    }
                }
            }
            resolved.insert(link_idx, found);
        }

        let notify = forced || !updates.is_empty() || any_res_diff;
        let _ = tx.send(XlinkWatchResult {
            doc_uid: uid,
            resolved,
            updates,
        });
        if notify && let Some(wake) = wake {
            wake.request_repaint();
        }
    });
}

/// 公式写入单元格后、首次求值前，立即按最新被引用范围填充外部链接缓存：
/// 1) 已打开标签页直接从内存零延迟同步；
/// 2) 未打开的本地文件交由后台外部链接线程异步读取 ZIP/XML，绝不在提交热路径阻塞 UI 线程。
pub(crate) fn sync_external_links_after_formula_write(host: &mut impl DocIoHost) {
    let was_shared = host.only_shared_cell_edits();
    let (filters, before) = {
        let (c, _) = host.io_ref();
        if c.wb.links.is_empty() {
            return;
        }
        (
            sheetcore::xlinks::build_book_filters(c.wb),
            c.wb.capture_external_links(),
        )
    };
    let _ = sync_xlinks_from_open_tabs_inline_with_filters(host, &filters);
    host.sync_external_links_meta(before, was_shared);
    let (need_disk_load, has_bg, wake) = {
        let (c, a) = host.io_mut();
        let uid = *c.doc_uid;
        let wb_path = c.wb.path.as_deref();
        let need_disk_load = c.wb.links.iter().enumerate().any(|(li, link)| {
            let Some(bf) = filters.get(li) else {
                return false;
            };
            if !bf.any_ref
                || find_open_tab_for_link_parts(
                    uid,
                    wb_path,
                    &c.workspace.tabs,
                    a.xlink_tab_uids,
                    a.xlink_resolved,
                    link,
                )
                .is_some()
            {
                return false;
            }
            let filter_fp = bf.fingerprint();
            !(link.refreshed
                && a.xlink_stamps
                    .get(&(uid, link.index))
                    .and_then(|o| o.as_ref())
                    .is_some_and(|(_, _, _, fp)| *fp == filter_fp))
        });
        if need_disk_load && a.xlink_bg_rx.is_some() {
            // 已有后台探测在进行：清空节流时间戳，待本轮结束后立刻重新拉取新公式引用范围
            *a.xlink_last_check = None;
        }
        (need_disk_load, a.xlink_bg_rx.is_some(), c.doc.calc.bg_recalc_wake.clone())
    };
    if need_disk_load && !has_bg {
        spawn_xlink_bg_watch(host, &filters, wake);
    }
}

/// 后台无阻塞外部链接文件监控与自动热更新提示横幅。
pub(crate) fn maybe_show_untrusted_xlink_banner_with_hint(
    host: &mut impl DocIoHost,
    worker_hint: u8,
) {
    let banner = {
        let (c, a) = host.io_mut();
        if c.wb.links.is_empty() || a.xlinks_trusted_docs.contains(c.doc_uid) {
            return;
        }
        match worker_hint {
            // Open worker already verified no untrusted external links exist.
            1 => return,
            // Open worker already confirmed at least one referenced untrusted link exists.
            2 => {}
            _ => {
                // O(links.len()) pre-filter before calling full-workbook `has_untrusted_auto_links`:
                // if no link carries remote/network/out-of-tree path syntax, skip scanning 90k+ formulas.
                let link_has_external_path_syntax = |raw: &str| -> bool {
                    let t = raw.trim();
                    if t.is_empty() {
                        return false;
                    }
                    if sheetcore::xlinks::is_network_or_remote_target(t) {
                        return true;
                    }
                    if t.len() >= 5 && t[..5].eq_ignore_ascii_case("file:") {
                        return true;
                    }
                    let p = Path::new(t);
                    if p.is_absolute() {
                        return true;
                    }
                    let b = t.as_bytes();
                    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                        return true;
                    }
                    t.starts_with('/')
                        || t.starts_with('\\')
                        || p.components().any(|c| {
                            matches!(
                                c,
                                std::path::Component::ParentDir
                                    | std::path::Component::RootDir
                                    | std::path::Component::Prefix(_)
                            )
                        })
                };
                let base = c
                    .wb
                    .path
                    .as_ref()
                    .and_then(|p| p.parent())
                    .map(|p| p.to_path_buf())
                    .unwrap_or_default();
                let any_candidate_untrusted = c.wb.links.iter().any(|l| {
                    if sheetcore::xlinks::is_network_or_remote_target(&l.target)
                        || l.abs
                            .as_deref()
                            .is_some_and(sheetcore::xlinks::is_network_or_remote_target)
                    {
                        return true;
                    }
                    (link_has_external_path_syntax(&l.target)
                        || l.abs.as_deref().is_some_and(link_has_external_path_syntax))
                        && sheetcore::xlinks::resolve_safe_local_path(l, &base).is_none()
                });
                if !any_candidate_untrusted || !sheetcore::xlinks::has_untrusted_auto_links(c.wb) {
                    return;
                }
            }
        }
        let has_net = c.wb.links.iter().any(|l| {
            sheetcore::xlinks::is_network_or_remote_target(&l.target)
                || l.abs
                    .as_deref()
                    .is_some_and(sheetcore::xlinks::is_network_or_remote_target)
        });
        let title = if has_net {
            "已暂停自动读取网络/共享路径外部链接".to_string()
        } else {
            "已暂停自动读取目录外外部链接".to_string()
        };
        let detail = if has_net {
            "此工作簿包含指向网络/UNC 共享路径的外部链接。为防止未经授权的网络访问或凭据泄露，默认仅显示内嵌缓存值；确认来源可信后再启用。"
        } else {
            "此工作簿包含指向当前项目目录之外的外部链接。默认仅显示内嵌缓存值；确认来源可信后再启用自动更新。"
        };
        NoticeBanner {
            level: NoticeLevel::Warn,
            title,
            detail: detail.into(),
            actions: vec![("信任并更新外部链接".into(), NoticeAction::TrustExternalLinks)],
            tag: Some("xlink_trust"),
            target_doc_uid: Some(*c.doc_uid),
        }
    };
    host.set_notice(banner);
}

pub(crate) fn trust_and_refresh_xlinks(host: &mut impl DocIoHost, ctx: &egui::Context) {
    request_refresh(host, ctx, None);
}

/// A row click authorizes that source only. Only Update All or the trust banner
/// enables automatic reads outside the document directory for the whole book.
pub(crate) fn request_refresh(
    host: &mut impl DocIoHost,
    ctx: &egui::Context,
    only: Option<usize>,
) {
    let filters = {
        let (c, a) = host.io_mut();
        if c.wb.links.is_empty() || only.is_some_and(|idx| !c.wb.links.iter().any(|l| l.index == idx)) {
            return;
        }
        if a.xlink_bg_rx.as_ref().is_some_and(XlinkWatch::is_manual) {
            *c.status = crate::i18n::pick("正在同步外部链接，请稍候", "An update is already in progress").into();
            return;
        }
        // Supersede a periodic read. Its detached sender cannot publish to this receiver.
        *a.xlink_bg_rx = None;
        *a.xlink_last_check = Some(std::time::Instant::now());
        if only.is_none() {
            a.xlinks_trusted_docs.insert(*c.doc_uid);
            if c.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("xlink_trust")) {
                c.doc.load.notice = None;
            }
        }
        sheetcore::xlinks::build_book_filters(c.wb)
    };
    let was_shared = host.only_shared_cell_edits();
    let before_open = host.io_ref().0.wb.capture_external_links();
    let changed = sync_open_sources(host, &filters, only);
    if !changed.is_empty() {
        host.commit_link_cache_change();
        host.invalidate_cf_stats();
        host.request_silent_bg_recalc();
    }
    host.sync_external_links_meta(before_open, was_shared);
    let tabs = {
        let (c, _) = host.io_ref();
        c.wb.links.iter().zip(&filters).filter(|(l, bf)| {
            only.is_none_or(|idx| idx == l.index) && bf.any_ref && find_open_tab_for_link(host, l).is_some()
        }).count()
    };
    let (c, _) = host.io_mut();
    *c.status = crate::i18n::pick("正在同步外部链接…", "Updating external links…").into();
    let command = ManualRefresh { only, generation: *c.doc_gen, tabs };
    start_watch(host, &filters, Some(ctx.clone()), Some(command));
}

pub(crate) fn poll_auto_xlinks(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let mut updated_from_bg = false;
    let mut persist_refresh = false;
    let bg_was_shared = host.only_shared_cell_edits();
    let bg_before = host.io_ref().0.wb.capture_external_links();
    {
        let (c, a) = host.io_mut();
        let received = a.xlink_bg_rx.as_ref().map(|watch| watch.rx.try_recv());
        if let Some(rx_res) = received {
            match rx_res {
                Ok(res) => {
                    let watch = a.xlink_bg_rx.take().expect("received from active watcher");
                    let manual = watch.manual.is_some();
                    let current = res.doc_uid == *c.doc_uid
                        && watch.path == c.wb.path
                        && watch.manual.as_ref().is_none_or(|m| m.generation == *c.doc_gen)
                        && watch.targets.iter().all(|(pos, idx, target, abs)| {
                            c.wb.links.get(*pos)
                                .is_some_and(|l| l.index == *idx && l.target == *target && l.abs == *abs)
                        });
                    if !current {
                        *a.xlink_last_check = manual.then(std::time::Instant::now);
                        if manual && res.doc_uid == *c.doc_uid {
                            *c.status = crate::i18n::pick("工作簿已更改，请重新同步", "Workbook changed. Update links again.").into();
                        }
                    } else {
                        let mut successful = 0usize;
                        let uid = *c.doc_uid;
                        for (link_idx, path_opt) in res.resolved {
                            if path_opt.is_none() {
                                a.xlink_stamps.insert((uid, link_idx), None);
                            }
                            a.xlink_resolved.insert((uid, link_idx), path_opt);
                        }
                        let filters = if res.updates.is_empty() {
                            Vec::new()
                        } else {
                            sheetcore::xlinks::build_book_filters(c.wb)
                        };
                        let mut changed_names = Vec::new();
                        let wb_path = c.wb.path.clone();
                        for (link_idx, stamp, (new_sheets, new_cache, new_dnames)) in res.updates {
                            let Some(pos) = c.wb.links.iter().position(|l| l.index == link_idx)
                            else {
                                continue;
                            };
                            // 若该源文件正作为未保存脏标签页在本窗口编辑中，以内存实时版本为准，不被磁盘旧版倒灌
                            if let Some(ti) = find_open_tab_for_link_parts(
                                uid,
                                wb_path.as_deref(),
                                &c.workspace.tabs,
                                a.xlink_tab_uids,
                                a.xlink_resolved,
                                &c.wb.links[pos],
                            ) {
                                if manual || matches!(&c.workspace.tabs[ti], TabSlot::Parked(d) if d.core.wb.dirty)
                                {
                                    continue;
                                }
                            }
                            let bf = &filters[pos];
                            if bf.fingerprint() != stamp.3 {
                                *a.xlink_last_check = None;
                                continue;
                            }
                            a.xlink_stamps.insert((uid, link_idx), Some(stamp));
                            successful += 1;
                            let link = &mut c.wb.links[pos];
                            if sheetcore::xlinks::link_differs_on_filter(
                                link,
                                bf,
                                &new_sheets,
                                &new_cache,
                                &new_dnames,
                            ) || (manual && !link.refreshed) {
                                let lbl = sheetcore::xlinks::label(link);
                                link.sheets = new_sheets;
                                link.cache = sheetcore::xlinks::ExternalCache::from_map(new_cache);
                                if !new_dnames.is_empty() {
                                    link.defined_names = new_dnames;
                                }
                                link.refreshed = true;
                                changed_names.push(lbl);
                            }
                        }
                        if let Some(command) = watch.manual {
                            let failed = watch.targets.len().saturating_sub(successful);
                            let count = successful + command.tabs;
                            *c.status = match (crate::i18n::is_en(), failed) {
                                (true, 0) => format!("Synced {count} external link(s)"),
                                (false, 0) => format!("已同步 {count} 个外部链接"),
                                (true, _) => format!("Synced {count}, {failed} failed (kept cached values)"),
                                (false, _) => format!("已同步 {count} 个，{failed} 个读取失败，保留原缓存"),
                            };
                            persist_refresh = !changed_names.is_empty();
                        } else if !changed_names.is_empty() {
                            *c.doc_gen = c.doc_gen.wrapping_add(1);
                            *c.status = format!("外部链接已自动同步更新：{}", changed_names.join("、"));
                        }
                        updated_from_bg = !changed_names.is_empty();
                        if updated_from_bg {
                            c.tasks.last_edit = None;
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if a.xlink_bg_rx.take().is_some_and(|watch| watch.manual.is_some()) {
                        *c.status = crate::i18n::pick("外部链接同步中断，已保留缓存", "Update interrupted. Kept cached values.").into();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }
    if updated_from_bg {
        if persist_refresh {
            host.commit_link_cache_change();
        }
        host.sync_external_links_meta(bg_before, bg_was_shared);
        host.invalidate_cf_stats();
        host.request_silent_bg_recalc();
        ctx.request_repaint();
    }

    let is_editing = host.is_editing() || host.is_note_editing() || ctx.wants_keyboard_input();
    let pending_save = save::has_pending_save(host);
    let filters = {
        let (c, a) = host.io_mut();
        let typing_recent = a
            .last_typing_input
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(1500));
        if c.wb.links.is_empty()
            || is_editing
            || typing_recent
            || c.tasks.busy
            || c.tasks.open_rx.is_some()
            || pending_save
        {
            return;
        }
        // 保持 1.5s 周期唤醒，即使鼠标静止不动也能自动感知外部 Excel/WPS/共享盘保存的新数据
        ctx.request_repaint_after(std::time::Duration::from_millis(1500));

        // Do not scan every formula cell on the UI thread for external links while a formula
        // recalculation or active edit burst is still settling.
        if c.tasks.has_pending_calculation(false)
            || c.doc.calc.bg_recalc_rx.is_some()
            || c.tasks
                .last_edit
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(1500))
        {
            return;
        }

        let due = a
            .xlink_last_check
            .map(|t| t.elapsed() >= std::time::Duration::from_millis(1500))
            .unwrap_or(true);
        if !due {
            return;
        }
        *a.xlink_last_check = Some(std::time::Instant::now());
        sheetcore::xlinks::build_book_filters(c.wb)
    };

    let tab_was_shared = host.only_shared_cell_edits();
    let tab_before = host.io_ref().0.wb.capture_external_links();
    let changed = sync_xlinks_from_open_tabs_inline_with_filters(host, &filters);
    let _ = apply_open_tab_xlink_changes(host, changed, Some(ctx));
    host.sync_external_links_meta(tab_before, tab_was_shared);

    if host.io_mut().1.xlink_bg_rx.is_some() {
        return;
    }

    spawn_xlink_bg_watch(host, &filters, Some(ctx.clone()));
}
