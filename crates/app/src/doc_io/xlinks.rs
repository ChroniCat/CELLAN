//! 外部链接内存标签同步、后台磁盘监控与不受信任链接横幅（M2-4b）。

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::doc_session::TabSlot;
use crate::recent;
use crate::{NoticeAction, NoticeBanner, NoticeLevel, XlinkWatchResult};

use super::{DocIoHost, save};

#[cfg(test)]
#[path = "xlinks_tests.rs"]
pub(super) mod tests;

// The slab budget in sheetcore is per relationship. Bound its total cost even
// when a document contains many external books or their indices are recycled.
const MAX_TRACKED_OPEN_LINKS: usize = 16;
const XLINK_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const XLINK_STILL_WRITING_RETRY: Duration = Duration::from_millis(150);

#[cfg(test)]
thread_local! {
    static TEST_THREAD_POLL_CAPTURE_CLONES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static TEST_THREAD_POLL_INTERVAL_MS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn persistent_poll_interval() -> Duration {
    let custom = TEST_THREAD_POLL_INTERVAL_MS.with(|c| c.get());
    if custom > 0 {
        Duration::from_millis(custom)
    } else {
        XLINK_POLL_INTERVAL
    }
}

#[cfg(not(test))]
#[inline]
fn persistent_poll_interval() -> Duration {
    XLINK_POLL_INTERVAL
}

#[cfg(test)]
struct WorkerExitFlagGuard(Arc<AtomicBool>);

#[cfg(test)]
impl Drop for WorkerExitFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

type LinksBefore = Option<(Vec<sheetcore::xlinks::ExternalBook>, bool)>;

/// The links before a change, for the room only. Holding a second handle on the cached values
/// makes the next write copy all of them, so a workbook outside a room must not take one.
#[inline]
fn links_before_change(host: &impl DocIoHost) -> LinksBefore {
    host.shares_link_changes().then(|| host.io_ref().0.wb.capture_external_links())
}

#[inline]
fn capture_external_links_for_poll(host: &impl DocIoHost) -> LinksBefore {
    #[cfg(test)]
    TEST_THREAD_POLL_CAPTURE_CLONES.with(|c| c.set(c.get().saturating_add(1)));
    links_before_change(host)
}

fn send_link_change(host: &mut impl DocIoHost, before: LinksBefore, was_shared: bool) {
    if let Some(before) = before {
        host.sync_external_links_meta(before, was_shared);
    }
}

pub(crate) struct OpenTabSync {
    pub(crate) source_uid: u64,
    target: String,
    abs: Option<String>,
    state: Option<sheetcore::xlinks::OpenLinkSync>,
}

pub(crate) fn pending_tab_target(link: &sheetcore::xlinks::ExternalBook) -> bool {
    let name = link.target.trim();
    link.abs.is_none() && !name.contains(['/', '\\', ':'])
        && (name.is_empty() || sheetcore::xlinks::is_untitled_target(link) || link.part.is_empty())
}

/// Saving a dependent as a new file invalidates relative disk paths, but
/// it cannot replace a still-unnamed source's live identity.
pub(crate) fn clear_published_tab_bindings(
    map: &mut HashMap<(u64, usize), u64>,
    uid: u64,
    links: &[sheetcore::xlinks::ExternalBook],
) {
    if map.is_empty() { return; }
    let pending: std::collections::HashSet<_> = links.iter()
        .filter(|l| pending_tab_target(l))
        .map(|l| l.index)
        .collect();
    map.retain(|&(dep, idx), _| dep != uid || pending.contains(&idx));
}

impl OpenTabSync {
    pub(crate) fn note_file_target(&mut self, target: &str, abs: &str) {
        self.target = target.to_owned();
        self.abs = Some(abs.to_owned());
        self.state = None;
    }

    pub(crate) fn matches_pending_source(
        &self,
        source: u64,
        link: &sheetcore::xlinks::ExternalBook,
    ) -> bool {
        self.source_uid == source && self.target == link.target && self.abs == link.abs
    }
}

struct WatchLinkMeta {
    link_idx: usize,
    slim: sheetcore::xlinks::ExternalBook,
    bf: sheetcore::xlinks::BookFilter,
    prev_stamp: Option<(PathBuf, u64, u128, u64)>,
    prev_res: Option<PathBuf>,
}

struct WatchJob {
    spec_gen: u64,
    doc_uid: u64,
    trusted: bool,
    base: PathBuf,
    hints: Vec<PathBuf>,
    load_recent_in_bg: bool,
    metas: Vec<WatchLinkMeta>,
}

enum WatchCmd {
    Update(WatchJob),
    CheckNow,
    Stop,
}

struct PersistentWatchMsg {
    spec_gen: u64,
    result: XlinkWatchResult,
}

struct ManualWatch {
    rx: std::sync::mpsc::Receiver<XlinkWatchResult>,
    path: Option<PathBuf>,
    manual: ManualRefresh,
    targets: Vec<(usize, usize, String, Option<String>)>,
}

struct PersistentWatch {
    cmd_tx: std::sync::mpsc::Sender<WatchCmd>,
    rx: std::sync::mpsc::Receiver<PersistentWatchMsg>,
    stopped: Arc<AtomicBool>,
    wake: Arc<Mutex<Option<egui::Context>>>,
    missed_wake: Arc<AtomicBool>,
    doc_uid: u64,
    path: Option<PathBuf>,
    targets: Vec<(usize, usize, String, Option<String>)>,
    watch_sig: u64,
    open_tabs_sig: u64,
    spec_gen: u64,
    #[cfg(test)]
    thread_id: Arc<Mutex<Option<std::thread::ThreadId>>>,
    #[cfg(test)]
    ticks: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    exited: Arc<AtomicBool>,
}

impl PersistentWatch {
    fn set_wake_ctx(&self, ctx: &egui::Context) -> bool {
        let mut guard = self.wake.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(ctx.clone());
            return self.missed_wake.swap(false, Ordering::AcqRel);
        }
        false
    }
}

impl Drop for PersistentWatch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(WatchCmd::Stop);
    }
}

enum WatchMode {
    Manual(ManualWatch),
    Persistent(PersistentWatch),
}

/// Discard a result if a relationship was repointed, reindexed, or the
/// destination was saved under another name while its XML was being read.
pub(crate) struct XlinkWatch {
    mode: WatchMode,
}

impl XlinkWatch {
    pub(crate) fn is_manual(&self) -> bool {
        matches!(self.mode, WatchMode::Manual(_))
    }
}

struct ManualRefresh {
    only: Option<usize>,
    generation: u64,
    tabs: usize,
}

fn notify_watch_wake(wake: &Mutex<Option<egui::Context>>, missed_wake: &AtomicBool) {
    let ctx = {
        let guard = wake.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ctx) = guard.as_ref() {
            Some(ctx.clone())
        } else {
            missed_wake.store(true, Ordering::Release);
            None
        }
    };
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
}

fn compute_xlink_sigs(host: &mut impl DocIoHost) -> (u64, u64) {
    let (c, a) = host.io_mut();
    let uid = *c.doc_uid;
    let trusted = a.xlinks_trusted_docs.contains(&uid);

    let mut watch_h = std::collections::hash_map::DefaultHasher::new();
    uid.hash(&mut watch_h);
    c.wb.path.hash(&mut watch_h);
    trusted.hash(&mut watch_h);
    if let Some(ref cached) = *a.recent_cache {
        true.hash(&mut watch_h);
        cached.len().hash(&mut watch_h);
        for entry in cached {
            entry.path.hash(&mut watch_h);
        }
    } else {
        false.hash(&mut watch_h);
    }
    c.wb.links.len().hash(&mut watch_h);
    for l in &c.wb.links {
        l.index.hash(&mut watch_h);
        l.target.hash(&mut watch_h);
        l.abs.hash(&mut watch_h);
        l.sheets.len().hash(&mut watch_h);
        for sh in &l.sheets {
            sh.hash(&mut watch_h);
        }
    }
    c.wb.sheets.len().hash(&mut watch_h);
    for sh in &c.wb.sheets {
        sh.identity.hash(&mut watch_h);
        sh.formula_revision().hash(&mut watch_h);
    }
    c.wb.names.len().hash(&mut watch_h);
    for (name, scope, refers) in &c.wb.names {
        name.hash(&mut watch_h);
        scope.hash(&mut watch_h);
        refers.hash(&mut watch_h);
    }
    c.workspace.tabs.len().hash(&mut watch_h);
    for tab in &c.workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            doc.core.doc_uid.hash(&mut watch_h);
            doc.core.tasks.open_rx.is_some().hash(&mut watch_h);
            doc.core.wb.path.hash(&mut watch_h);
            doc.core.wb.dirty.hash(&mut watch_h);
        }
    }

    let mut open_h = std::collections::hash_map::DefaultHasher::new();
    uid.hash(&mut open_h);
    c.wb.path.hash(&mut open_h);
    c.wb.links.len().hash(&mut open_h);
    for l in &c.wb.links {
        l.index.hash(&mut open_h);
        l.target.hash(&mut open_h);
        l.abs.hash(&mut open_h);
    }
    c.wb.sheets.len().hash(&mut open_h);
    for sh in &c.wb.sheets {
        sh.identity.hash(&mut open_h);
        sh.formula_revision().hash(&mut open_h);
    }
    c.workspace.tabs.len().hash(&mut open_h);
    for tab in &c.workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            doc.core.doc_uid.hash(&mut open_h);
            doc.core.doc_gen.hash(&mut open_h);
            doc.core.tasks.open_rx.is_some().hash(&mut open_h);
            doc.core.wb.path.hash(&mut open_h);
        }
    }

    (watch_h.finish(), open_h.finish())
}

/// Retained BIFF8 (`.xls`) and XLSB (`.xlsb`) workbooks preserve their original binary
/// container and cannot rewrite `SUPBOOK`/`XCT`/`CRN` external-link tables on in-place save.
/// Keep their embedded external caches offline instead of silently mutating `wb.links`.
#[inline]
pub(crate) fn is_offline_binary_xlinks(wb: &sheetcore::Workbook) -> bool {
    wb.biff8_source.is_some() || wb.xlsb_source.is_some()
}

/// Signed workbooks must never silently mutate cached external links on open or idle
/// polling (which would dirty the document without user intent or undo). Explicit
/// user-triggered refresh (`request_refresh`) remains available for signed OOXML.
#[inline]
pub(crate) fn is_auto_xlinks_suppressed(wb: &sheetcore::Workbook) -> bool {
    is_offline_binary_xlinks(wb) || wb.document_signature_source.is_some()
}

fn has_any_open_tab_source(host: &impl DocIoHost) -> bool {
    let (c, a) = host.io_ref();
    !c.wb.links.is_empty()
        && !is_offline_binary_xlinks(c.wb)
        && c.workspace.tabs.iter().any(|t| matches!(t, TabSlot::Parked(_)))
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
        })
}


fn strip_verbatim_prefix(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return std::borrow::Cow::Owned(PathBuf::from(format!(r"\\{rest}")));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return std::borrow::Cow::Owned(PathBuf::from(rest));
            }
        }
    }
    std::borrow::Cow::Borrowed(path)
}

fn path_is_inside_dir(path: &Path, dir: &Path) -> bool {
    let p = strip_verbatim_prefix(path);
    let d = strip_verbatim_prefix(dir);
    if p.starts_with(d.as_ref()) {
        return true;
    }
    #[cfg(windows)]
    {
        let mut pc = p.components();
        for dc in d.components() {
            let Some(next) = pc.next() else {
                return false;
            };
            if !sheetcore::path_norm::eq_nfc_case_insensitive(
                &next.as_os_str().to_string_lossy(),
                &dc.as_os_str().to_string_lossy(),
            ) {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 生成符合 OOXML / Excel / WPS 规范的外部工作簿关系目标（RFC 3987 IRI）：
/// 非 ASCII 字符保持 UTF-8 原文，仅对 URI 保留/不安全 ASCII 字符做 `%XX` 转义。
pub(crate) fn xlink_file_targets(
    workbook: Option<&Path>,
    source: &Path,
) -> Option<(String, String)> {
    let clean_source = strip_verbatim_prefix(source);
    let absolute_url = url::Url::from_file_path(clean_source.as_ref()).ok()?;
    let relative_url = workbook
        .and_then(Path::parent)
        .filter(|parent| path_is_inside_dir(clean_source.as_ref(), parent))
        .and_then(|parent| {
            let clean_parent = strip_verbatim_prefix(parent);
            url::Url::from_directory_path(clean_parent.as_ref()).ok()
        })
        .and_then(|base| base.make_relative(&absolute_url));
    let absolute = sheetcore::xlinks::normalize_ooxml_file_target(absolute_url.as_str()).into_owned();
    let target = relative_url
        .map(|rel| sheetcore::xlinks::normalize_ooxml_file_target(&rel).into_owned())
        .unwrap_or_else(|| absolute.clone());
    Some((target, absolute))
}

/// 仅在外部链接尚无有效来源路径时补全 `target`/`abs`，绝不覆写已从 WPS/Excel 包导入的有效 `target`
/// （同时对历史版本遗留的非 ASCII `%E8%B4%A7` 百分号编码自动做 IRI 自愈）。
pub(crate) fn fill_missing_link_targets(
    link: &mut sheetcore::xlinks::ExternalBook,
    wb_path: Option<&Path>,
    source: &Path,
) {
    let trimmed = link.target.trim();
    let needs_target = trimmed.is_empty()
        || matches!(trimmed, "未命名" | "Untitled")
        || (link.part.is_empty() && link.abs.is_none());
    let needs_abs = link.abs.is_none();
    if needs_target || needs_abs {
        if let Some((target, abs)) = xlink_file_targets(wb_path, source) {
            if needs_target {
                link.target = target;
            } else {
                let normalized = sheetcore::xlinks::normalize_ooxml_file_target(&link.target);
                if normalized.as_ref() != link.target {
                    link.target = normalized.into_owned();
                }
            }
            if needs_abs || needs_target {
                link.abs = Some(abs);
            }
        }
    }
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
        sheetcore::path_norm::eq_nfc_case_insensitive(&sa, &sb)
    }
    #[cfg(target_os = "macos")]
    {
        sheetcore::path_norm::eq_nfc_case_insensitive(
            &a.to_string_lossy(),
            &b.to_string_lossy(),
        )
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        sheetcore::path_norm::normalize_path_nfc(a) == sheetcore::path_norm::normalize_path_nfc(b)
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
            std::path::Component::Normal(seg) => {
                out.push(&*sheetcore::path_norm::normalize_os_str_nfc(seg));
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
    sheetcore::xlinks::resolve_link_target_lexical(link, wb_path)
}

/// 找出下游工作簿 `dep_links` 中指向当前已打开源工作簿（`src_doc_uid`）的全部链接槽位下标（0 基）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn matching_link_positions_for_source(
    dep_doc_uid: u64,
    dep_wb_path: Option<&Path>,
    dep_links: &[sheetcore::xlinks::ExternalBook],
    src_doc_uid: u64,
    src_wb_path: Option<&Path>,
    src_open_path: Option<&Path>,
    src_title: &str,
    xlink_tab_uids: &HashMap<(u64, usize), u64>,
    xlink_resolved: &HashMap<(u64, usize), Option<PathBuf>>,
) -> Vec<usize> {
    let mut matched = Vec::new();
    for (pos, link) in dep_links.iter().enumerate() {
        if let Some(&bound_uid) = xlink_tab_uids.get(&(dep_doc_uid, link.index)) {
            if bound_uid == src_doc_uid {
                matched.push(pos);
            }
            continue;
        }
        if sheetcore::xlinks::is_untitled_target(link) {
            continue;
        }
        if let Some(want_path) =
            candidate_link_path_parts(dep_doc_uid, dep_wb_path, xlink_resolved, link)
        {
            if src_wb_path.is_some_and(|p| paths_match_for_xlink(p, &want_path)) {
                matched.push(pos);
                continue;
            }
        }
        if !sheetcore::xlinks::admits_filename_search(link)
            || xlink_resolved
                .get(&(dep_doc_uid, link.index))
                .is_some_and(Option::is_some)
        {
            continue;
        }
        let want_name = link.file_name().to_lowercase();
        if want_name.is_empty() {
            continue;
        }
        let matches_name = src_wb_path
            .or(src_open_path)
            .and_then(sheetcore::path_norm::file_name_lossy_nfc)
            .map(|n| n.to_lowercase() == want_name)
            .unwrap_or_else(|| {
                let t = sheetcore::path_norm::normalize_nfc(src_title).to_lowercase();
                t == want_name || format!("{t}.xlsx") == want_name
            });
        if matches_name {
            matched.push(pos);
        }
    }
    matched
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
    if sheetcore::xlinks::is_untitled_target(link) {
        return None;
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
    if !sheetcore::xlinks::admits_filename_search(link)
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
            .as_deref()
            .or(doc.core.tasks.open_path.as_deref())
            .and_then(sheetcore::path_norm::file_name_lossy_nfc)
            .map(|n| n.to_lowercase() == want_name)
            .unwrap_or_else(|| {
                let t = sheetcore::path_norm::normalize_nfc(&doc.title).to_lowercase();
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
    if c.wb.links.is_empty() || is_offline_binary_xlinks(c.wb) {
        return Vec::new();
    }
    let uid = *c.doc_uid;
    let wb_path = c.wb.path.clone();
    let mut changed_names = Vec::new();
    for li in 0..c.wb.links.len() {
        let Some(bf) = filters.get(li) else { continue };
        let link_idx = c.wb.links[li].index;
        if only.is_some_and(|idx| idx != link_idx)
            || c.doc.collab.shift_intro.conditional_queue.iter().any(|q| q.stages_source(link_idx))
        {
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
            fill_missing_link_targets(&mut c.wb.links[li], wb_path.as_deref(), p);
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
            stamp.target.clone_from(&link.target);
            stamp.abs.clone_from(&link.abs);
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
        if c.wb.links.is_empty() || is_offline_binary_xlinks(c.wb) {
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
    // A tab switch or a rename carries no explicit refresh authorization.
    // Manual request_refresh performs its own validation and stays available.
    if is_auto_xlinks_suppressed(host.io_ref().0.wb) {
        return Vec::new();
    }
    let was_shared = host.only_shared_cell_edits();
    let before = links_before_change(host);
    let changed_names = sync_xlinks_from_open_tabs_inline(host);
    let out = apply_open_tab_xlink_changes(host, changed_names, ctx);
    send_link_change(host, before, was_shared);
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

/// A display label belongs to this edit only. While the source tab is alive,
/// its UID is authoritative. A closing tab may leave a bounded value snapshot
/// with an exact file path, never a substitute filename made from the label.
#[derive(Clone)]
pub(crate) struct PickedBook {
    pub(crate) uid: u64,
    closed: Option<Arc<ClosedPick>>,
}

impl From<u64> for PickedBook {
    fn from(uid: u64) -> Self {
        Self { uid, closed: None }
    }
}

struct ClosedPick {
    path: PathBuf,
    sheets: Vec<String>,
    filter: sheetcore::xlinks::ResolvedFilter,
    cells: Vec<((usize, u32, u32), sheetcore::Value)>,
}

impl ClosedPick {
    fn capture(wb: &sheetcore::Workbook, formula: &str, label: &str) -> Option<Self> {
        // Bound work on tab close, including empty or nearly empty rectangles.
        const MAX_CELLS: u64 = 4096;
        let path = wb.path.as_ref()?;
        if wb.dirty || !path.is_absolute() || wb.sheets.len() > 256 {
            return None;
        }
        xlink_file_targets(None, path)?;
        let sheets: Vec<_> = wb.sheets.iter().map(|s| s.name.clone()).collect();
        let filter = sheetcore::xlinks::picked_reference_filter(formula, label, &sheets, false)?;
        let mut remaining = MAX_CELLS;
        let mut cells = Vec::new();
        for (&slot, rects) in &filter.by_slot {
            let sheet = wb.sheets.get(slot)?;
            for &(r1, c1, r2, c2) in rects {
                let rows = u64::from(r2.checked_sub(r1)?) + 1;
                let cols = u64::from(c2.checked_sub(c1)?) + 1;
                remaining = remaining.checked_sub(rows.checked_mul(cols)?)?;
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        cells.push(((slot, r, c), sheet.value(r, c)));
                    }
                }
            }
        }
        Some(Self {
            path: path.clone(),
            sheets,
            filter,
            cells,
        })
    }

    fn apply(&self, link: &mut sheetcore::xlinks::ExternalBook) {
        if link.sheets.is_empty() {
            link.sheets.clone_from(&self.sheets);
        }
        // Existing links can have other consumers. Preserve all cells outside
        // this pick, including when a picked value was cleared before closing.
        let mut changed = false;
        for (key, value) in &self.cells {
            let new = (value != &sheetcore::Value::Empty).then_some(value);
            if link.cache.get(key) == new {
                continue;
            }
            let cache = Arc::make_mut(&mut link.cache.0);
            if let Some(value) = new {
                cache.insert(*key, value.clone());
            } else {
                cache.remove(key);
            }
            changed = true;
        }
        if changed {
            link.cache.invalidate_col_index();
        }
        link.refreshed = true;
    }
}

impl PickedBook {
    pub(crate) fn remember_closing_source(
        picks: &mut HashMap<String, Self>,
        formula: &str,
        source_uid: u64,
        source: &sheetcore::Workbook,
    ) {
        for (label, pick) in picks.iter_mut().filter(|(_, pick)| pick.uid == source_uid) {
            let text = crate::auto_close_formula_parens(formula);
            pick.closed = ClosedPick::capture(source, &text, label).map(Arc::new);
        }
    }

    pub(crate) fn slot(&self, host: &impl DocIoHost) -> Option<usize> {
        let (c, a) = host.io_ref();
        c.wb.links.iter().position(|link| {
            if let Some(&uid) = a.xlink_tab_uids.get(&(c.doc_uid, link.index)) {
                return self.uid == uid;
            }
            self.closed.as_ref().is_some_and(|pick| {
                (link.sheets.is_empty() || link.sheets == pick.sheets)
                    && candidate_link_path_parts(c.doc_uid, c.wb.path.as_deref(), a.xlink_resolved, link)
                        .is_some_and(|path| paths_match_for_xlink(&path, &pick.path))
            })
        })
    }

    pub(crate) fn covers(&self, formula: &str, label: &str, fill: bool) -> bool {
        let Some(pick) = self.closed.as_ref() else { return false; };
        // Check every external operand before coalescing the ranges. An F4
        // relative reference can leave a larger overlapping fixed range on fill.
        sheetcore::xlinks::picked_reference_filter(formula, label, &pick.sheets, fill)
            .as_ref() == Some(&pick.filter)
    }
}

/// 登记公式里引用的外部工作簿：优先匹配同窗口已打开标签页（支持未保存工作簿、跨目录工作簿及未保存修改），
/// 返回本次新登记的外部工作簿数量。
pub(crate) fn register_external_books_for_formula(
    host: &mut impl DocIoHost,
    formula: &str,
) -> usize {
    let was_shared = host.only_shared_cell_edits();
    let before = links_before_change(host);
    let mut added = 0usize;
    let books = sheetcore::xlinks::books_in_formula(formula);
    for name in books {
        if name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let name_nfc = sheetcore::path_norm::normalize_nfc(&name);
        let name_lower = name_nfc.to_lowercase();
        let want_fname = name_nfc
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(name_nfc.as_ref())
            .to_lowercase();
        let picked = host.edit_picked_book(&name_lower);
        let picked_uid = picked.map(|p| p.uid);
        let closed = picked.and_then(|p| p.closed.as_ref().map(|v| (p.slot(host), v.clone())));
        let (c, a) = host.io_mut();
        let uid = *c.doc_uid;
        let wb_path = c.wb.path.clone();
        if let Some((existing, source)) = closed {
            let slot = match existing {
                Some(slot) => slot,
                None => {
                    let Some((target, abs)) = xlink_file_targets(wb_path.as_deref(), &source.path)
                        else { continue; };
                    let slot = c.wb.links.len();
                    c.wb.links.push(sheetcore::xlinks::ExternalBook {
                        index: slot + 1, target, abs: Some(abs), ..Default::default()
                    });
                    added += 1;
                    slot
                }
            };
            let link = &mut c.wb.links[slot];
            source.apply(link);
            a.xlink_resolved.insert((uid, link.index), Some(source.path.clone()));
            continue;
        }
        let registered = if picked_uid.is_none() {
            sheetcore::xlinks::resolve_book(c.wb, &name)
        } else {
            None
        };
        let matched_tab = picked_uid
            .and_then(|suid| {
                c.workspace
                    .tabs
                    .iter()
                    .position(|tab| matches!(tab, TabSlot::Parked(d) if d.core.doc_uid == suid))
            })
            .or_else(|| {
                if picked_uid.is_some() {
                    return None;
                }
                if let Some(slot) = registered {
                    return find_open_tab_for_link_parts(
                        uid, wb_path.as_deref(), &c.workspace.tabs, a.xlink_tab_uids,
                        a.xlink_resolved, &c.wb.links[slot],
                    );
                }
                c.workspace.tabs.iter().position(|tab| {
                    let TabSlot::Parked(doc) = tab else {
                        return false;
                    };
                    if let Some(p) =
                        doc.core.wb.path.as_deref().or(doc.core.tasks.open_path.as_deref())
                    {
                        if sheetcore::path_norm::eq_nfc_case_insensitive(
                            &p.to_string_lossy(),
                            &name_nfc,
                        ) {
                            return true;
                        }
                        if sheetcore::path_norm::file_name_lossy_nfc(p)
                            .is_some_and(|fnm| fnm.to_lowercase() == want_fname)
                        {
                            return true;
                        }
                    }
                    let t = sheetcore::path_norm::normalize_nfc(&doc.title).to_lowercase();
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
            .or_else(|| {
                if picked_uid.is_none() {
                    return registered;
                }
                // Explicit picks may reuse an exact source, never another
                // tab's slot just because the two files have the same name.
                let TabSlot::Parked(src) = &c.workspace.tabs[matched_tab?] else { return None; };
                let source = src.core.wb.path.as_deref()?;
                c.wb.links.iter().position(|l| {
                    !a.xlink_tab_uids.contains_key(&(uid, l.index))
                        && candidate_link_path_parts(uid, wb_path.as_deref(), a.xlink_resolved, l)
                            .is_some_and(|p| paths_match_for_xlink(&p, source))
                })
            });

        if let Some(li) = existing {
            if !is_offline_binary_xlinks(c.wb)
                && let Some(ti) = matched_tab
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
                    fill_missing_link_targets(&mut c.wb.links[li], wb_path.as_deref(), p);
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
        } else if picked_uid.is_none() {
            // Manual entry only. A closed picked label is never a filename.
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
                target: sheetcore::xlinks::encode_ooxml_relative_segment(&fname),
                ..Default::default()
            });
            added += 1;
        }
    }
    send_link_change(host, before, was_shared);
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
    upsert_persistent_watch(host, filters, wake);
}

fn build_watch_job_and_targets(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
    manual: Option<&ManualRefresh>,
    spec_gen: u64,
) -> Option<(WatchJob, Option<PathBuf>, Vec<(usize, usize, String, Option<String>)>)> {
    let (mut hints, load_recent_in_bg) = {
        let (c, _) = host.io_ref();
        if c.wb.links.is_empty() || is_offline_binary_xlinks(c.wb) {
            return None;
        }
        xlink_hint_paths_cached_only(host)
    };
    let (c, a) = host.io_mut();
    if c.wb.links.is_empty() || is_offline_binary_xlinks(c.wb) {
        return None;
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
    // 仅克隆轻量元数据与被引用范围（不克隆大体积 cache）
    let mut targets = Vec::new();
    let metas: Vec<WatchLinkMeta> = c
        .wb
        .links
        .iter()
        .enumerate()
        .filter_map(|(li, l)| {
            let bf = filters.get(li)?;
            if let Some(command) = manual {
                if command.only.is_some_and(|idx| idx != l.index)
                    || !bf.any_ref
                    || find_open_tab_for_link_parts(
                        uid,
                        c.wb.path.as_deref(),
                        &c.workspace.tabs,
                        a.xlink_tab_uids,
                        a.xlink_resolved,
                        l,
                    )
                    .is_some()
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
            Some(WatchLinkMeta {
                link_idx: l.index,
                slim,
                bf: bf.clone(),
                prev_stamp,
                prev_res,
            })
        })
        .collect();
    Some((
        WatchJob {
            spec_gen,
            doc_uid: uid,
            trusted,
            base,
            hints,
            load_recent_in_bg,
            metas,
        },
        c.wb.path.clone(),
        targets,
    ))
}

fn run_probe_pass(
    job: &mut WatchJob,
    forced: bool,
    stopped: Option<&AtomicBool>,
) -> Option<(XlinkWatchResult, bool, bool)> {
    if job.load_recent_in_bg {
        for p in recent::load() {
            if !job.hints.contains(&p) {
                job.hints.push(p);
            }
        }
        job.load_recent_in_bg = false;
    }
    let mut resolved = HashMap::new();
    let mut updates = Vec::new();
    let mut any_res_diff = false;
    let mut any_still_writing = false;
    let now = std::time::SystemTime::now();

    for meta in &mut job.metas {
        if stopped.is_some_and(|s| s.load(Ordering::Acquire)) {
            return None;
        }
        let found = if job.trusted {
            sheetcore::xlinks::resolve_path_with_hints(&meta.slim, &job.base, &job.hints)
        } else {
            sheetcore::xlinks::resolve_safe_local_path(&meta.slim, &job.base)
        };
        if found != meta.prev_res {
            any_res_diff = true;
        }
        if found.is_none() {
            meta.prev_stamp = None;
        }
        if meta.bf.any_ref {
            if let Some(ref p) = found {
                if let Ok(md) = std::fs::metadata(p) {
                    let mtime = md.modified().ok();
                    // 若源文件刚在 120ms 内正在写入落盘，留待下一轮读取完整归档
                    let still_writing = mtime
                        .and_then(|t| now.duration_since(t).ok())
                        .is_some_and(|age| age < Duration::from_millis(120));
                    if !forced && still_writing {
                        any_still_writing = true;
                    }
                    if forced || !still_writing {
                        let ns = mtime
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        let stamp = (p.clone(), md.len(), ns, meta.bf.fingerprint());
                        if forced || meta.prev_stamp.as_ref() != Some(&stamp) {
                            if let Ok(snap) = sheetcore::xlinks::read_link_projection(
                                p,
                                &meta.slim.sheets,
                                Some(&meta.bf),
                            ) && std::fs::metadata(p).is_ok_and(|after| {
                                after.len() == md.len() && after.modified().ok() == mtime
                            }) {
                                meta.prev_stamp = Some(stamp.clone());
                                updates.push((meta.link_idx, stamp, snap));
                            }
                        }
                    }
                }
            }
        }
        meta.prev_res = found.clone();
        resolved.insert(meta.link_idx, found);
    }

    let notify = forced || !updates.is_empty() || any_res_diff;
    Some((
        XlinkWatchResult {
            doc_uid: job.doc_uid,
            resolved,
            updates,
        },
        notify,
        any_still_writing,
    ))
}

fn upsert_persistent_watch(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
    wake: Option<egui::Context>,
) {
    let (watch_sig, open_tabs_sig) = compute_xlink_sigs(host);
    let existing_gen = match host.io_mut().1.xlink_bg_rx.as_ref() {
        Some(XlinkWatch { mode: WatchMode::Manual(_) }) => return,
        Some(XlinkWatch { mode: WatchMode::Persistent(pw) }) => Some(pw.spec_gen.wrapping_add(1).max(1)),
        None => None,
    };
    let next_gen = existing_gen.unwrap_or(1);
    let Some((job, wb_path, targets)) = build_watch_job_and_targets(host, filters, None, next_gen)
    else {
        return;
    };

    let (c, a) = host.io_mut();
    let uid = *c.doc_uid;
    if let Some(XlinkWatch { mode: WatchMode::Persistent(pw) }) = a.xlink_bg_rx.as_mut() {
        if let Some(ref ctx) = wake {
            let _ = pw.set_wake_ctx(ctx);
        }
        if pw.cmd_tx.send(WatchCmd::Update(job)).is_ok() {
            pw.doc_uid = uid;
            pw.path = wb_path;
            pw.targets = targets;
            pw.watch_sig = watch_sig;
            pw.open_tabs_sig = open_tabs_sig;
            pw.spec_gen = next_gen;
            return;
        }
        // 后台线程已意外退出时平滑重建单个常驻线程
        *a.xlink_bg_rx = None;
        let Some((rebuilt_job, rebuilt_path, rebuilt_targets)) =
            build_watch_job_and_targets(host, filters, None, 1)
        else {
            return;
        };
        spawn_persistent_thread(
            host,
            rebuilt_job,
            rebuilt_path,
            rebuilt_targets,
            wake,
            watch_sig,
            open_tabs_sig,
        );
        return;
    }

    spawn_persistent_thread(host, job, wb_path, targets, wake, watch_sig, open_tabs_sig);
}

fn spawn_persistent_thread(
    host: &mut impl DocIoHost,
    initial_job: WatchJob,
    wb_path: Option<PathBuf>,
    targets: Vec<(usize, usize, String, Option<String>)>,
    wake: Option<egui::Context>,
    watch_sig: u64,
    open_tabs_sig: u64,
) {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<WatchCmd>();
    let (res_tx, res_rx) = std::sync::mpsc::channel::<PersistentWatchMsg>();
    let stopped = Arc::new(AtomicBool::new(false));
    let worker_stopped = Arc::clone(&stopped);
    let wake_slot = Arc::new(Mutex::new(wake));
    let worker_wake = Arc::clone(&wake_slot);
    let missed_wake = Arc::new(AtomicBool::new(false));
    let worker_missed = Arc::clone(&missed_wake);
    let spec_gen = initial_job.spec_gen;
    let uid = initial_job.doc_uid;
    let poll_interval = persistent_poll_interval();
    #[cfg(test)]
    let thread_id = Arc::new(Mutex::new(None));
    #[cfg(test)]
    let worker_thread_id = Arc::clone(&thread_id);
    #[cfg(test)]
    let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    #[cfg(test)]
    let worker_ticks = Arc::clone(&ticks);
    #[cfg(test)]
    let exited = Arc::new(AtomicBool::new(false));
    #[cfg(test)]
    let worker_exited = Arc::clone(&exited);

    let spawned = std::thread::Builder::new()
        .name("cellan-xlink-watch".into())
        .spawn(move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            #[cfg(test)]
            let _exit_guard = WorkerExitFlagGuard(worker_exited);
            #[cfg(test)]
            {
                *worker_thread_id.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(std::thread::current().id());
            }
            let mut job = initial_job;
            loop {
                if worker_stopped.load(Ordering::Acquire) {
                    break;
                }
                let Some((result, notify, any_still_writing)) =
                    run_probe_pass(&mut job, false, Some(&worker_stopped))
                else {
                    break;
                };
                #[cfg(test)]
                worker_ticks.fetch_add(1, Ordering::AcqRel);
                if worker_stopped.load(Ordering::Acquire) {
                    break;
                }
                if notify {
                    if res_tx
                        .send(PersistentWatchMsg {
                            spec_gen: job.spec_gen,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                    notify_watch_wake(&worker_wake, &worker_missed);
                }

                let wait = if any_still_writing {
                    XLINK_STILL_WRITING_RETRY.min(poll_interval)
                } else {
                    poll_interval
                };
                match cmd_rx.recv_timeout(wait) {
                    Ok(WatchCmd::Stop) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                    Ok(WatchCmd::Update(next_job)) => {
                        job = next_job;
                        while let Ok(cmd) = cmd_rx.try_recv() {
                            match cmd {
                                WatchCmd::Update(newer) => job = newer,
                                WatchCmd::CheckNow => {}
                                WatchCmd::Stop => return,
                            }
                        }
                    }
                    Ok(WatchCmd::CheckNow) => {
                        while let Ok(cmd) = cmd_rx.try_recv() {
                            match cmd {
                                WatchCmd::Update(newer) => job = newer,
                                WatchCmd::CheckNow => {}
                                WatchCmd::Stop => return,
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        });

    if spawned.is_ok() {
        let (_, a) = host.io_mut();
        *a.xlink_bg_rx = Some(XlinkWatch {
            mode: WatchMode::Persistent(PersistentWatch {
                cmd_tx,
                rx: res_rx,
                stopped,
                wake: wake_slot,
                missed_wake,
                doc_uid: uid,
                path: wb_path,
                targets,
                watch_sig,
                open_tabs_sig,
                spec_gen,
                #[cfg(test)]
                thread_id,
                #[cfg(test)]
                ticks,
                #[cfg(test)]
                exited,
            }),
        });
    }
}

fn start_manual_watch(
    host: &mut impl DocIoHost,
    filters: &[sheetcore::xlinks::BookFilter],
    wake: Option<egui::Context>,
    manual: ManualRefresh,
) {
    let Some((mut job, wb_path, targets)) = build_watch_job_and_targets(host, filters, Some(&manual), 0)
    else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let (_, a) = host.io_mut();
        *a.xlink_bg_rx = Some(XlinkWatch {
            mode: WatchMode::Manual(ManualWatch {
                rx,
                path: wb_path,
                manual,
                targets,
            }),
        });
    }
    let _ = std::thread::Builder::new()
        .name("cellan-xlink-refresh".into())
        .spawn(move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            if let Some((result, notify, _)) = run_probe_pass(&mut job, true, None) {
                let _ = tx.send(result);
                if notify && let Some(wake) = wake {
                    wake.request_repaint();
                }
            }
        });
}

/// 公式写入单元格后、首次求值前，立即按最新被引用范围填充外部链接缓存：
/// 1) 已打开标签页直接从内存零延迟同步；
/// 2) 未打开的本地文件交由后台外部链接线程异步读取 ZIP/XML，绝不在提交热路径阻塞 UI 线程。
pub(crate) fn sync_external_links_after_formula_write(host: &mut impl DocIoHost) {
    let was_shared = host.only_shared_cell_edits();
    let filters = {
        let (c, _) = host.io_ref();
        if c.wb.links.is_empty() || is_offline_binary_xlinks(c.wb) {
            return;
        }
        sheetcore::xlinks::build_book_filters(c.wb)
    };
    let before = links_before_change(host);
    let _ = sync_xlinks_from_open_tabs_inline_with_filters(host, &filters);
    send_link_change(host, before, was_shared);
    let (need_disk_load, has_manual, wake) = {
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
        let has_manual = a.xlink_bg_rx.as_ref().is_some_and(XlinkWatch::is_manual);
        if need_disk_load {
            if has_manual {
                // 已有手动刷新在进行：清空节流时间戳，待本轮结束后立刻重新拉取新公式引用范围
                *a.xlink_last_check = None;
            } else {
                *a.xlink_last_check = Some(Instant::now());
            }
        }
        (need_disk_load, has_manual, c.doc.calc.bg_recalc_wake.clone())
    };
    if need_disk_load && !has_manual {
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
        if c.wb.links.is_empty()
            || is_offline_binary_xlinks(c.wb)
            || a.xlinks_trusted_docs.contains(c.doc_uid)
        {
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
        if is_offline_binary_xlinks(c.wb) {
            *c.status = crate::i18n::pick(
                "旧版 .xls/.xlsb 原包模式暂不支持刷新外部链接，请先「另存为 .xlsx」",
                "External link refresh is unavailable in legacy .xls/.xlsb preserve mode; Save As .xlsx first.",
            )
            .into();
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
    let before_open = links_before_change(host);
    let changed = sync_open_sources(host, &filters, only);
    if !changed.is_empty() {
        host.commit_link_cache_change();
        host.invalidate_cf_stats();
        host.request_silent_bg_recalc();
    }
    send_link_change(host, before_open, was_shared);
    let tabs = {
        let (c, _) = host.io_ref();
        c.wb.links.iter().zip(&filters).filter(|(l, bf)| {
            only.is_none_or(|idx| idx == l.index) && bf.any_ref && find_open_tab_for_link(host, l).is_some()
        }).count()
    };
    let (c, _) = host.io_mut();
    *c.status = crate::i18n::pick("正在同步外部链接…", "Updating external links…").into();
    let command = ManualRefresh { only, generation: *c.doc_gen, tabs };
    start_manual_watch(host, &filters, Some(ctx.clone()), command);
}

pub(crate) fn poll_auto_xlinks(host: &mut impl DocIoHost, ctx: &egui::Context) {
    // 若活动工作簿已无外部链接、处于离线二进制原包模式或带有整簿签名，立刻关闭常驻后台监测线程（M9/H14），零克隆、零重绘。
    {
        let (c, a) = host.io_mut();
        if c.wb.links.is_empty() || is_auto_xlinks_suppressed(c.wb) {
            if a.xlink_bg_rx.as_ref().is_some_and(|w| !w.is_manual()) {
                *a.xlink_bg_rx = None;
            }
            if a.xlink_bg_rx.is_none() {
                return;
            }
        }
    }

    struct WatchDeliveryMeta {
        path: Option<PathBuf>,
        manual: Option<ManualRefresh>,
        targets: Vec<(usize, usize, String, Option<String>)>,
    }
    enum WatchDelivery {
        Ready(XlinkWatchResult, WatchDeliveryMeta),
    }

    // 1. 仅接收通道结果；若无待应用更新则全程零 `Vec<ExternalBook>` 克隆。
    let mut manual_finished = false;
    let mut manual_interrupted = false;
    let mut pending_deliveries: Vec<WatchDelivery> = Vec::new();
    {
        let (_, a) = host.io_mut();
        enum DrainKind {
            None,
            ManualReady(XlinkWatchResult),
            ManualDisconnected,
            PersistentDisconnected,
        }
        let mut action = DrainKind::None;
        if let Some(watch) = a.xlink_bg_rx.as_ref() {
            match &watch.mode {
                WatchMode::Manual(mw) => match mw.rx.try_recv() {
                    Ok(res) => action = DrainKind::ManualReady(res),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        action = DrainKind::ManualDisconnected;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                },
                WatchMode::Persistent(pw) => {
                    let _ = pw.set_wake_ctx(ctx);
                    loop {
                        match pw.rx.try_recv() {
                            Ok(msg) => {
                                if msg.spec_gen == pw.spec_gen {
                                    pending_deliveries.push(WatchDelivery::Ready(
                                        msg.result,
                                        WatchDeliveryMeta {
                                            path: pw.path.clone(),
                                            manual: None,
                                            targets: pw.targets.clone(),
                                        },
                                    ));
                                }
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                action = DrainKind::PersistentDisconnected;
                                break;
                            }
                        }
                    }
                }
            }
        }
        match action {
            DrainKind::None => {}
            DrainKind::ManualReady(res) => {
                if let Some(XlinkWatch { mode: WatchMode::Manual(mw) }) = a.xlink_bg_rx.take() {
                    manual_finished = true;
                    pending_deliveries.push(WatchDelivery::Ready(
                        res,
                        WatchDeliveryMeta {
                            path: mw.path,
                            manual: Some(mw.manual),
                            targets: mw.targets,
                        },
                    ));
                }
            }
            DrainKind::ManualDisconnected => {
                if a.xlink_bg_rx.take().is_some_and(|w| w.is_manual()) {
                    manual_finished = true;
                    manual_interrupted = true;
                }
            }
            DrainKind::PersistentDisconnected => {
                *a.xlink_bg_rx = None;
            }
        }
    }

    if manual_interrupted {
        let (c, a) = host.io_mut();
        *a.xlink_last_check = Some(Instant::now());
        *c.status = crate::i18n::pick(
            "外部链接同步中断，已保留缓存",
            "Update interrupted. Kept cached values.",
        )
        .into();
    }

    let mut updated_from_bg = false;
    let mut persist_refresh = false;
    let mut bg_was_shared = false;
    let mut bg_before: LinksBefore = None;

    for delivery in pending_deliveries {
        if let WatchDelivery::Ready(res, watch) = delivery {
            let current = {
                let (c, _) = host.io_mut();
                res.doc_uid == *c.doc_uid
                    && !is_offline_binary_xlinks(c.wb)
                    && (watch.manual.is_some() || c.wb.document_signature_source.is_none())
                    && watch.path == c.wb.path
                    && watch.manual.as_ref().is_none_or(|m| m.generation == *c.doc_gen)
                    && watch.targets.iter().all(|(pos, idx, target, abs)| {
                        c.wb.links.get(*pos)
                            .is_some_and(|l| l.index == *idx && l.target == *target && l.abs == *abs)
                    })
            };
            if current && !res.updates.is_empty() && bg_before.is_none() {
                bg_was_shared = host.only_shared_cell_edits();
                bg_before = capture_external_links_for_poll(host);
            }
            {
                let (c, a) = host.io_mut();
                let manual = watch.manual.is_some();
                {
                    if !current {
                        *a.xlink_last_check = manual.then(std::time::Instant::now);
                        if manual && res.doc_uid == *c.doc_uid {
                            *c.status = crate::i18n::pick("工作簿已更改，请重新同步", "Workbook changed. Update links again.").into();
                        }
                    } else {
                        if manual {
                            *a.xlink_last_check = Some(std::time::Instant::now());
                        }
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
                            if sheetcore::xlinks::snapshot_differs_on_filter(
                                link,
                                bf,
                                &new_sheets,
                                &new_cache,
                                new_dnames.as_deref(),
                            ) || (manual && !link.refreshed) {
                                let lbl = sheetcore::xlinks::label(link);
                                link.sheets = new_sheets;
                                link.cache = sheetcore::xlinks::ExternalCache::from_map(new_cache);
                                if let Some(new_dnames) = new_dnames {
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
                        if !changed_names.is_empty() {
                            updated_from_bg = true;
                            c.tasks.last_edit = None;
                        }
                    }
                }
            }
        }
    }

    if updated_from_bg {
        if persist_refresh {
            host.commit_link_cache_change();
        }
        if let Some(before) = bg_before {
            host.sync_external_links_meta(before, bg_was_shared);
        }
        host.invalidate_cf_stats();
        host.request_silent_bg_recalc();
        ctx.request_repaint();
    }

    if manual_finished {
        // 手动刷新刚结束：先留空 `xlink_bg_rx` 供调用方感知完成，并在 1.5s 后恢复一次常驻监测启动。
        let wb = host.io_ref().0.wb;
        if !wb.links.is_empty() && !is_auto_xlinks_suppressed(wb) {
            ctx.request_repaint_after(XLINK_POLL_INTERVAL);
        }
        return;
    }

    // 2. 常驻监测快速路径：若单线程常驻监测已就绪且签名与打开标签均未变化，
    //    直接 0 克隆、0 重绘返回，实现空闲态 0Hz 休眠。
    {
        let (c, a) = host.io_mut();
        if c.wb.links.is_empty()
            || is_auto_xlinks_suppressed(c.wb)
            || a.xlink_bg_rx.as_ref().is_some_and(XlinkWatch::is_manual)
        {
            return;
        }
    }

    let (watch_sig, open_tabs_sig) = compute_xlink_sigs(host);
    let is_editing = host.is_editing() || host.is_note_editing() || ctx.wants_keyboard_input();
    let pending_save = save::has_pending_save(host);

    enum PollAction {
        Idle,
        Defer(Duration),
        CheckNow,
        SyncAndUpsert { sync_open_tabs: bool },
    }

    let action = {
        let (c, a) = host.io_mut();
        let check_requested = a.xlink_last_check.is_none();
        let (watch_matches, open_tabs_unchanged) = match a.xlink_bg_rx.as_ref() {
            Some(XlinkWatch { mode: WatchMode::Persistent(pw) }) => (
                pw.watch_sig == watch_sig && pw.doc_uid == *c.doc_uid && pw.path == c.wb.path,
                pw.open_tabs_sig == open_tabs_sig,
            ),
            _ => (false, false),
        };

        if watch_matches && open_tabs_unchanged && !check_requested {
            PollAction::Idle
        } else if is_editing || c.tasks.busy || c.tasks.open_rx.is_some() || pending_save {
            // 编辑/加载/保存期间暂停，不触发 UI 线程扫描，也不新建后台探测线程。
            PollAction::Idle
        } else if let Some(t) = a.last_typing_input
            && t.elapsed() < XLINK_POLL_INTERVAL
        {
            PollAction::Defer(XLINK_POLL_INTERVAL.saturating_sub(t.elapsed()))
        } else if c.tasks.has_pending_calculation(false) || c.doc.calc.bg_recalc_rx.is_some() {
            PollAction::Idle
        } else if let Some(t) = c.tasks.last_edit
            && t.elapsed() < XLINK_POLL_INTERVAL
        {
            PollAction::Defer(XLINK_POLL_INTERVAL.saturating_sub(t.elapsed()))
        } else if watch_matches && open_tabs_unchanged && check_requested {
            *a.xlink_last_check = Some(Instant::now());
            PollAction::CheckNow
        } else if a.xlink_bg_rx.is_none()
            && let Some(t) = a.xlink_last_check
            && t.elapsed() < XLINK_POLL_INTERVAL
        {
            PollAction::Defer(XLINK_POLL_INTERVAL.saturating_sub(t.elapsed()))
        } else {
            *a.xlink_last_check = Some(Instant::now());
            PollAction::SyncAndUpsert {
                sync_open_tabs: !open_tabs_unchanged || check_requested,
            }
        }
    };

    match action {
        PollAction::Idle => return,
        PollAction::Defer(wait) => {
            if !wait.is_zero() {
                ctx.request_repaint_after(wait);
            }
            return;
        }
        PollAction::CheckNow => {
            let sent = {
                let (_, a) = host.io_mut();
                matches!(
                    a.xlink_bg_rx.as_ref(),
                    Some(XlinkWatch { mode: WatchMode::Persistent(pw) })
                        if pw.cmd_tx.send(WatchCmd::CheckNow).is_ok()
                )
            };
            if sent {
                return;
            }
            // 后台线程意外退出时回退至重建路径
            *host.io_mut().1.xlink_bg_rx = None;
        }
        PollAction::SyncAndUpsert { sync_open_tabs } => {
            let filters = {
                let (c, _) = host.io_ref();
                sheetcore::xlinks::build_book_filters(c.wb)
            };
            if sync_open_tabs && has_any_open_tab_source(host) {
                let tab_was_shared = host.only_shared_cell_edits();
                let tab_before = capture_external_links_for_poll(host);
                let changed = sync_xlinks_from_open_tabs_inline_with_filters(host, &filters);
                let _ = apply_open_tab_xlink_changes(host, changed, Some(ctx));
                send_link_change(host, tab_before, tab_was_shared);
            }
            upsert_persistent_watch(host, &filters, Some(ctx.clone()));
            return;
        }
    }

    // `CheckNow` 检测到通道断开后的兜底重建
    let filters = {
        let (c, _) = host.io_ref();
        sheetcore::xlinks::build_book_filters(c.wb)
    };
    upsert_persistent_watch(host, &filters, Some(ctx.clone()));
}

#[cfg(test)]
mod idle_watch_tests {
    use super::*;

    // Exercise exactly one unforced check. A second, real local source proves that
    // the absence of a cache change is not the result of missing the polling window.
    #[test]
    fn one_automatic_watch_pass_ignores_namesake_but_reads_the_other_valid_source() {
        use crate::test_env::FixtureSheets;
        let env=crate::test_env::TestEnv::new("m3-link-watch-identity");
        env.sc("SC_AUTO_SHARE","0");
        let a=env.path("A");
        let b=env.path("B");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let other=b.join("prices.xlsx");
        let original=a.join("prices.xlsx");
        let valid=b.join("independent.xlsx");
        write_source_workbook(&original,418.);
        write_source_workbook(&other,926.);
        write_source_workbook(&valid,731.);
        let mut app=crate::SheetApp::new_with_context(&egui::Context::default(),None);
        app.workspace.show_start=false;
        app.workspace.has_open_workbook=true;
        app.app.autosave=false;
        app.doc.collab.auto_share=false;
        app.wb.path=Some(b.join("invoice.xlsx"));
        for (index,name) in [(1usize,"../A/prices.xlsx"),(2usize,"independent.xlsx")] {
            app.wb.links.push(ExternalBook {
                index,target:name.into(),sheets:vec!["Sheet1".into()],..Default::default()
            });
            app.wb.fixture_sheet_mut(0).set(0,index as u32-1,Cell {
                value: Value::Empty,formula:Some(format!("=[{index}]Sheet1!A1").into()),
            });
        }
        let filters=sheetcore::xlinks::build_book_filters(&app.wb);
        let (mut job,_,_)=build_watch_job_and_targets(&mut *app,&filters,None,1).unwrap();
        assert!(!job.trusted && !job.load_recent_in_bg && job.hints.is_empty());
        assert_eq!(job.metas.len(),2);
        // Same bounded age window as the existing idle_watch_tests. Do not alter previous stamps.
        std::thread::sleep(Duration::from_millis(150));
        let (record,notify,still_writing)=run_probe_pass(&mut job,false,None).unwrap();
        assert!(!still_writing);
        assert!(notify);
        assert_eq!(record.resolved.get(&1),Some(&None));
        assert_eq!(record.resolved.get(&2),Some(&Some(valid.clone())));
        assert_eq!(record.updates.len(),1);
        let (idx,stamp,(_,values,_))=&record.updates[0];
        assert_eq!(*idx,2);
        assert_eq!(stamp.0,valid);
        assert_eq!(values.get(&(0,0,0)),Some(&Value::Number(731.)));
    }

    use sheetcore::model::{Cell, Value, Workbook};
    use sheetcore::xlinks::ExternalBook;

    struct PollIntervalGuard;

    impl PollIntervalGuard {
        fn new(ms: u64) -> Self {
            TEST_THREAD_POLL_INTERVAL_MS.with(|c| c.set(ms));
            Self
        }
    }

    impl Drop for PollIntervalGuard {
        fn drop(&mut self) {
            TEST_THREAD_POLL_INTERVAL_MS.with(|c| c.set(0));
        }
    }

    fn write_source_workbook(path: &Path, num: f64) {
        let mut src = Workbook::new_blank();
        src.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(num),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(path, &src).unwrap();
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    #[test]
    fn xlinks_idle_sleeps_zero_hz_zero_clones_single_thread_and_wakes_on_disk_change() {
        let env = crate::test_env::TestEnv::new("xlinks-idle-zero-hz");
        let _interval_guard = PollIntervalGuard::new(35);

        let src_path = env.path("src.xlsx");
        let main_path = env.path("main.xlsx");
        write_source_workbook(&src_path, 10.0);
        // 避开 120ms still_writing 窗口，确保首轮即刻读盘
        std::thread::sleep(Duration::from_millis(150));

        let wake_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_cb_hits = Arc::clone(&wake_hits);
        let ctx = egui::Context::default();
        ctx.set_request_repaint_callback(move |info| {
            if info.delay < Duration::from_secs(60) {
                wake_cb_hits.fetch_add(1, Ordering::AcqRel);
            }
        });

        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.path = Some(main_path);
        app.wb.links.push(ExternalBook {
            index: 1,
            target: "src.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                formula: Some("=[1]Sheet1!A1*2".into()),
                value: Value::Empty,
            },
        );

        // 1. 首次空闲轮询启动单个常驻线程并加载初始缓存值 10.0
        assert!(
            wait_until(Duration::from_secs(5), || {
                poll_auto_xlinks(&mut *app, &ctx);
                app.wb.links[0].cache.get(&(0, 0, 0)) == Some(&Value::Number(10.0))
            }),
            "常驻外部链接线程应自动读取初始外部值 10.0"
        );

        // 提取该常驻线程的标识句柄（ThreadId、tick 计数、退出标志）
        let (tid_slot, ticks, exited) = match app.app.xlink_bg_rx.as_ref() {
            Some(XlinkWatch {
                mode: WatchMode::Persistent(pw),
            }) => (
                Arc::clone(&pw.thread_id),
                Arc::clone(&pw.ticks),
                Arc::clone(&pw.exited),
            ),
            _ => panic!("预期处于单线程常驻 PersistentWatch 模式"),
        };
        assert!(
            wait_until(Duration::from_secs(1), || {
                tid_slot.lock().unwrap().is_some()
            }),
            "常驻线程应已登记 ThreadId"
        );
        let initial_tid = tid_slot.lock().unwrap().unwrap();

        // 排空初始同步产生的重绘请求，进入稳态空闲
        for _ in 0..3 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                poll_auto_xlinks(&mut *app, ctx);
            });
        }

        // 2. 稳态空闲验证：多帧 + 多轮后台 35ms 周期探测，零克隆、零重绘、零新建线程
        TEST_THREAD_POLL_CAPTURE_CLONES.with(|c| c.set(0));
        wake_hits.store(0, Ordering::Release);
        let ticks_before = ticks.load(Ordering::Acquire);

        for _ in 0..10 {
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                poll_auto_xlinks(&mut *app, ctx);
            });
            assert_eq!(
                out.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
                Duration::MAX,
                "外部链接空闲稳态下 poll_auto_xlinks 不得再请求定时重绘（须保持 0Hz 休眠）"
            );
        }
        assert!(
            wait_until(Duration::from_secs(2), || {
                ticks.load(Ordering::Acquire) >= ticks_before + 4
            }),
            "常驻后台线程应持续静默完成多轮元数据比对"
        );
        assert_eq!(
            wake_hits.load(Ordering::Acquire),
            0,
            "外部文件无变更时后台线程不得主动唤醒 UI 重绘"
        );
        assert_eq!(
            TEST_THREAD_POLL_CAPTURE_CLONES.with(|c| c.get()),
            0,
            "空闲稳态帧不得调用 capture_external_links() 克隆 Vec<ExternalBook>"
        );
        let current_tid = match app.app.xlink_bg_rx.as_ref() {
            Some(XlinkWatch {
                mode: WatchMode::Persistent(pw),
            }) => pw.thread_id.lock().unwrap().unwrap(),
            _ => panic!("常驻线程不应在空闲稳态下丢失或重建"),
        };
        assert_eq!(
            current_tid, initial_tid,
            "多轮周期监测必须复用同一个常驻 OS 线程，禁止每周期 thread::spawn"
        );

        // 3. 编辑态零克隆验证
        app.begin_edit(Some("=1+2".into()));
        for _ in 0..5 {
            poll_auto_xlinks(&mut *app, &ctx);
        }
        assert_eq!(
            TEST_THREAD_POLL_CAPTURE_CLONES.with(|c| c.get()),
            0,
            "编辑态 poll_auto_xlinks 不得克隆 Vec<ExternalBook>"
        );
        app.cancel_edit();

        // 4. 外部文件真实发生修改（不清空 xlink_last_check）-> 常驻线程自动唤醒 UI 并刷新缓存
        wake_hits.store(0, Ordering::Release);
        write_source_workbook(&src_path, 55.0);
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            wait_until(Duration::from_secs(3), || {
                wake_hits.load(Ordering::Acquire) > 0
            }),
            "外部源文件修改后常驻后台线程应主动调用 ctx.request_repaint() 唤醒 UI"
        );
        assert!(
            wait_until(Duration::from_secs(2), || {
                poll_auto_xlinks(&mut *app, &ctx);
                app.wb.links[0].cache.get(&(0, 0, 0)) == Some(&Value::Number(55.0))
            }),
            "收到唤醒后 poll_auto_xlinks 应将外部缓存更新为 55.0"
        );

        // 5. 清除外部链接后常驻后台线程必须立刻干净退出（M9 无线程泄漏）
        app.wb.links.clear();
        poll_auto_xlinks(&mut *app, &ctx);
        assert!(app.app.xlink_bg_rx.is_none());
        assert!(
            wait_until(Duration::from_secs(2), || exited.load(Ordering::Acquire)),
            "清空外部链接后常驻监测线程应立即退出，不得泄漏"
        );
    }

    #[test]
    fn xlinks_missing_or_untrusted_links_sleep_at_zero_hz_and_drop_stops_thread() {
        let env = crate::test_env::TestEnv::new("xlinks-untrusted-idle");
        let _interval_guard = PollIntervalGuard::new(35);

        let wake_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_cb_hits = Arc::clone(&wake_hits);
        let ctx = egui::Context::default();
        ctx.set_request_repaint_callback(move |info| {
            if info.delay < Duration::from_secs(60) {
                wake_cb_hits.fetch_add(1, Ordering::AcqRel);
            }
        });

        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.path = Some(env.path("book.xlsx"));
        app.wb.links.push(ExternalBook {
            index: 1,
            target: r"\\offline-server\share\missing.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                formula: Some("=[1]Sheet1!A1".into()),
                value: Value::Number(9.0),
            },
        );

        // 启动常驻监测并等待完成至少 3 轮探测
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            poll_auto_xlinks(&mut *app, ctx);
        });
        let (ticks, exited) = match app.app.xlink_bg_rx.as_ref() {
            Some(XlinkWatch {
                mode: WatchMode::Persistent(pw),
            }) => (Arc::clone(&pw.ticks), Arc::clone(&pw.exited)),
            _ => panic!("预期启动单线程常驻监测"),
        };
        assert!(wait_until(Duration::from_secs(2), || {
            ticks.load(Ordering::Acquire) >= 3
        }));

        TEST_THREAD_POLL_CAPTURE_CLONES.with(|c| c.set(0));
        wake_hits.store(0, Ordering::Release);
        for _ in 0..5 {
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                poll_auto_xlinks(&mut *app, ctx);
            });
            assert_eq!(
                out.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
                Duration::MAX,
                "未受信任/失联外部链接空闲时必须保持 0Hz 休眠"
            );
        }
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            wake_hits.load(Ordering::Acquire),
            0,
            "未受信任/失联链接在无变化时不得唤醒 UI"
        );
        assert_eq!(TEST_THREAD_POLL_CAPTURE_CLONES.with(|c| c.get()), 0);

        // Drop `SheetApp` 必须触发 `PersistentWatch::drop` 并干净退出线程
        drop(app);
        assert!(
            wait_until(Duration::from_secs(2), || exited.load(Ordering::Acquire)),
            "Drop SheetApp 后常驻监测线程应干净退出"
        );
    }
}

#[cfg(test)]
mod m5p2d_passive_links;
