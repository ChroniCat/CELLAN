//! Status bar statistics for the current selection.

use super::{SheetApp, filter_choices};
use eframe::egui;

/// 状态栏统计单项：供状态栏渲染与单击左键直接复制。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusStatItem {
    pub(crate) bit: u8,
    pub(crate) label: &'static str,
    pub(crate) value: String,
}

impl StatusStatItem {
    pub(crate) fn display_text(&self) -> String {
        format!("{}: {}", self.label, self.value)
    }
}

fn format_stat_num(v: f64) -> String {
    let mut s = format!("{v:.4}");
    while s.contains('.') && (s.ends_with('0') || s.ends_with('.')) {
        s.pop();
    }
    if s == "-0" {
        s = "0".into();
    }
    s
}

/// 状态栏统计累加器（UI-25）：计数=非空格；数值统计只吃 Number。
#[derive(Default, Clone, Copy)]
pub(crate) struct StatsAcc {
    pub(super) count: u64,
    pub(super) nums: u64,
    pub(super) sum: f64,
    min: f64,
    max: f64,
}

impl StatsAcc {
    pub(super) fn add(&mut self, v: Option<f64>) {
        self.count += 1;
        if let Some(v) = v {
            if self.nums == 0 {
                self.min = v;
                self.max = v;
            } else {
                self.min = self.min.min(v);
                self.max = self.max.max(v);
            }
            self.nums += 1;
            self.sum += v;
        }
    }

    pub(super) fn merge(&mut self, other: Self) {
        if other.count == 0 {
            return;
        }
        self.count += other.count;
        if other.nums > 0 {
            if self.nums == 0 {
                self.min = other.min;
                self.max = other.max;
            } else {
                self.min = self.min.min(other.min);
                self.max = self.max.max(other.max);
            }
            self.nums += other.nums;
            self.sum += other.sum;
        }
    }

    pub(crate) fn items(&self, mask: u8) -> Vec<StatusStatItem> {
        let mut out: Vec<StatusStatItem> = Vec::with_capacity(6);
        let en = crate::i18n::is_en();
        if mask & 1 != 0 && self.nums > 0 {
            out.push(StatusStatItem {
                bit: 1,
                label: if en { "Average" } else { "平均值" },
                value: format_stat_num(self.sum / self.nums as f64),
            });
        }
        if mask & 2 != 0 && self.count > 0 {
            out.push(StatusStatItem {
                bit: 2,
                label: if en { "Count" } else { "计数" },
                value: self.count.to_string(),
            });
        }
        if mask & 4 != 0 && self.nums > 0 {
            out.push(StatusStatItem {
                bit: 4,
                label: if en { "Numerical Count" } else { "数值计数" },
                value: self.nums.to_string(),
            });
        }
        if mask & 8 != 0 && self.nums > 0 {
            out.push(StatusStatItem {
                bit: 8,
                label: if en { "Sum" } else { "求和" },
                value: format_stat_num(self.sum),
            });
        }
        if mask & 16 != 0 && self.nums > 0 {
            out.push(StatusStatItem {
                bit: 16,
                label: if en { "Min" } else { "最小值" },
                value: format_stat_num(self.min),
            });
        }
        if mask & 32 != 0 && self.nums > 0 {
            out.push(StatusStatItem {
                bit: 32,
                label: if en { "Max" } else { "最大值" },
                value: format_stat_num(self.max),
            });
        }
        out
    }

    pub(super) fn text(&self, mask: u8) -> String {
        self.items(mask)
            .into_iter()
            .map(|item| item.display_text())
            .collect::<Vec<_>>()
            .join("    ")
    }
}

/// UI-25：统计要排除的行 —— 手动隐藏、分级/组合隐藏、当前筛选隐藏。
///
/// 口径来自本机 Excel 16.0 (Build 20326) 状态栏 UIA 实测
/// （`implementation-evidence/ui25-hidden-marker.txt`）：
/// - 手动隐藏第 2 行后选 A1:A4（1,2,text,4）：计数 3、求和 5、平均 2.5（第 2 行排除）；
/// - 折叠分级隐藏第 7-8 行后选 A6:A8（7,8）：计数 1、求和 7（同样排除）；
/// - 手动隐藏 B 列后选 A1:B1（1,100）：计数 2、求和 101（隐藏列**仍计入**）。
///
/// 隐藏列因此不参与过滤：Excel 状态栏按行隐藏生效，和 SUBTOTAL 的行语义一致。
pub(super) fn stats_hidden_rows(sheet: &sheetcore::model::Sheet) -> std::collections::HashSet<u32> {
    let mut skip = (*sheet.hidden_rows).clone();
    skip.extend(sheet.hidden_rows_user.iter().copied());
    if sheet.hidden_rows.is_empty() {
        for f in sheet.filters().filter(|f| f.has_any_active()) {
            skip.extend(f.hidden_rows(sheet));
        }
    }
    skip
}

#[inline]
fn sheet_has_zero_height_rows(sheet: &sheetcore::model::Sheet) -> bool {
    sheet.rows.default_size() <= 0.0 || sheet.rows.spans().iter().any(|s| s.size <= 0.0)
}

/// Visit each selected, non-empty cell once using zero-clone `CellView` reads.
fn visit_stats_values(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut visit: impl FnMut(Option<f64>),
) {
    let compiled_filters: Vec<_> = stats_filters(sheet, rects)
        .map(|f| filter_choices::CompiledFilter::new(sheet, f)).collect();
    let has_any_hidden = sheet_has_zero_height_rows(sheet)
        || !sheet.hidden_rows.is_empty()
        || !sheet.hidden_rows_user.is_empty()
        || !compiled_filters.is_empty();
    let row_hidden = |r: u32| -> bool {
        if !has_any_hidden {
            return false;
        }
        if sheet.rows.size(r) <= 0.0
            || sheet.hidden_rows.contains(&r)
            || sheet.hidden_rows_user.contains(&r)
        {
            return true;
        }
        compiled_filters.iter().any(|cf| cf.row_hidden(sheet, r))
    };

    for (i, &rect) in rects.iter().enumerate() {
        let mut previous_row = None;
        let mut hidden = false;
        let mut add = |r, c, view: sheetcore::store::CellView<'_>| {
            if has_any_hidden {
                if previous_row != Some(r) {
                    previous_row = Some(r);
                    hidden = row_hidden(r);
                }
                if hidden {
                    return;
                }
            }
            if i == 0
                || !rects[..i].iter().any(|&(r1, c1, r2, c2)| {
                    r1 <= r && r <= r2 && c1 <= c && c <= c2
                })
            {
                visit(view.as_f64());
            }
        };
        let (r1, c1, r2, c2) = rect;
        let area = (u64::from(r2.saturating_sub(r1)) + 1)
            * (u64::from(c2.saturating_sub(c1)) + 1);
        if area <= 4096 {
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if let Some(view) = sheet.get_view(r, c).filter(|v| !v.is_blank()) {
                        add(r, c, view);
                    }
                }
            }
        } else {
            for (key, view) in sheet.iter_rect_views(rect) {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                    return;
                }
                if !view.is_blank() {
                    add(key.row, key.col, view);
                }
            }
        }
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return;
        }
    }
}

/// 并行状态栏选区统计累加器：对大单矩形按 `PAGE_ROWS` 页带多核扫描并归约 `StatsAcc`。
fn compute_stats_acc(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> StatsAcc {
    if rects.len() == 1 && sheet.len() >= 32_768 {
        let (r1, c1, r2, c2) = rects[0];
        let eff_r2 = sheet
            .used_bounds()
            .map_or(r2, |(_, _, ur2, _)| r2.min(ur2));
        let eff_c2 = sheet
            .used_bounds()
            .map_or(c2, |(_, _, _, uc2)| c2.min(uc2));
        if r1 <= eff_r2 && c1 <= eff_c2 {
            let span = eff_r2 - r1;
            let area = (u64::from(span) + 1) * (u64::from(eff_c2 - c1) + 1);
            if area > 4096 && span >= 16_384 {
                let page_rows = sheetcore::store::PAGE_ROWS;
                let p_lo = r1 / page_rows;
                let p_hi = eff_r2 / page_rows;
                let n_pages = (p_hi - p_lo + 1) as usize;
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get().clamp(2, 8))
                    .unwrap_or(4)
                    .min(n_pages);
                if workers >= 2 {
                    let pages_per = n_pages.div_ceil(workers) as u32;
                    let mut total = StatsAcc::default();
                    std::thread::scope(|s| {
                        let mut handles = Vec::with_capacity(workers);
                        let mut p = p_lo;
                        while p <= p_hi {
                            let lo = (p * page_rows).max(r1);
                            let hi = ((p + pages_per) * page_rows)
                                .saturating_sub(1)
                                .min(eff_r2);
                            handles.push(s.spawn(move || {
                                let mut local = StatsAcc::default();
                                visit_stats_values(sheet, &[(lo, c1, hi, eff_c2)], cancel, |v| {
                                    local.add(v)
                                });
                                local
                            }));
                            p += pages_per;
                        }
                        for h in handles {
                            if let Ok(part) = h.join() {
                                total.merge(part);
                            }
                        }
                    });
                    return total;
                }
            }
        }
    }
    let mut acc = StatsAcc::default();
    visit_stats_values(sheet, rects, cancel, |v| acc.add(v));
    acc
}

/// O(spans_live + spans_old) 检测两份行高 `Axis::spans()` 中「行高 <= 0」区间的对称差是否与选区重叠。
fn zero_size_diff_overlaps(
    live_spans: &[sheetcore::layout::Span],
    old_spans: &[sheetcore::layout::Span],
    rects: &[(u32, u32, u32, u32)],
) -> bool {
    let overlaps = |lo: u32, hi: u32| rects.iter().any(|&(r1, _, r2, _)| lo <= r2 && hi >= r1);
    let mut a: Vec<(u32, u32)> = live_spans
        .iter()
        .filter(|s| s.size <= 0.0)
        .map(|s| (s.start, s.end))
        .collect();
    let mut b: Vec<(u32, u32)> = old_spans
        .iter()
        .filter(|s| s.size <= 0.0)
        .map(|s| (s.start, s.end))
        .collect();
    let merge = |v: &mut Vec<(u32, u32)>| {
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(v.len());
        for (lo, hi) in v.drain(..) {
            if let Some(last) = out.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                out.push((lo, hi));
            }
        }
        *v = out;
    };
    merge(&mut a);
    merge(&mut b);
    let (mut i, mut j) = (0usize, 0usize);
    let mut cur_a = a.first().copied();
    let mut cur_b = b.first().copied();
    while let (Some((a0, a1)), Some((b0, b1))) = (cur_a, cur_b) {
        if a1 < b0 {
            if overlaps(a0, a1) {
                return true;
            }
            i += 1;
            cur_a = a.get(i).copied();
        } else if b1 < a0 {
            if overlaps(b0, b1) {
                return true;
            }
            j += 1;
            cur_b = b.get(j).copied();
        } else {
            if a0 < b0 && overlaps(a0, b0 - 1) {
                return true;
            }
            if b0 < a0 && overlaps(b0, a0 - 1) {
                return true;
            }
            if a1 < b1 {
                cur_b = Some((a1 + 1, b1));
                i += 1;
                cur_a = a.get(i).copied();
            } else if b1 < a1 {
                cur_a = Some((b1 + 1, a1));
                j += 1;
                cur_b = b.get(j).copied();
            } else {
                i += 1;
                j += 1;
                cur_a = a.get(i).copied();
                cur_b = b.get(j).copied();
            }
        }
    }
    if let Some((a0, a1)) = cur_a {
        if overlaps(a0, a1) || a[i + 1..].iter().any(|&(lo, hi)| overlaps(lo, hi)) {
            return true;
        }
    }
    if let Some((b0, b1)) = cur_b {
        if overlaps(b0, b1) || b[j + 1..].iter().any(|&(lo, hi)| overlaps(lo, hi)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
pub(super) fn collect_stats_values(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
) -> Vec<Option<f64>> {
    let mut vals = Vec::new();
    visit_stats_values(sheet, rects, None, |v| vals.push(v));
    vals
}

/// 多选区统计入口（测试兼容入口）；隐藏行口径见 [`stats_hidden_rows`]。
#[cfg(test)]
pub(super) fn status_stats_rects(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    mask: u8,
) -> String {
    compute_stats_acc(sheet, rects, None).text(mask)
}

/// 状态栏统计文本（C25）：单矩形兼容入口；按位掩码输出 Excel 同名项。
#[cfg(test)]
pub(super) fn status_stats_text(
    sheet: &sheetcore::model::Sheet,
    rect: (u32, u32, u32, u32),
    mask: u8,
) -> String {
    status_stats_rects(sheet, &[rect], mask)
}

#[derive(Clone)]
pub(super) struct StatsKey {
    document: u64,
    sheet: u64,
    cells: sheetcore::store::CellVersion,
    rows: u64,
    visibility: (u64, u64),
    rects: Vec<(u32, u32, u32, u32)>,
    filters: Vec<sheetcore::sort_filter::Filter>,
}

fn stats_filters<'a>(
    sheet: &'a sheetcore::Sheet, rects: &'a [(u32, u32, u32, u32)],
) -> impl Iterator<Item = &'a sheetcore::sort_filter::Filter> {
    sheet.filters().filter(move |f| sheet.hidden_rows.is_empty() &&
        (!f.allows.is_empty() || !f.criteria.is_empty()) &&
        rects.iter().any(|&(r1,_,r2,_)| r2 > f.range.0 && r1 <= f.range.2))
}

impl StatsKey {
    fn current(&mut self, doc: u64, live: &sheetcore::Sheet, rects: &[(u32,u32,u32,u32)],
        source: Option<&sheetcore::Sheet>) -> bool {
        let same_filters = match source {
            Some(old) => stats_filters(old, rects).eq(stats_filters(live, rects)),
            None => self.filters.iter().eq(stats_filters(live, rects)),
        };
        if self.document != doc || self.sheet != live.identity || self.rects != rects
            || !same_filters { return false; }
        let rows = live.rows.revision();
        let visibility = (live.hidden_rows.revision(), live.hidden_rows_user.revision());
        if self.rows != rows || self.visibility != visibility {
            let Some(old) = source else { return false; };
            let overlaps = |lo: u32, hi: u32| rects.iter().any(|&(r1, _, r2, _)| lo <= r2 && hi >= r1);
            if self.rows != rows && live.rows.zero_size_revision() != old.rows.zero_size_revision() {
                if (live.rows.default_size() <= 0.0) != (old.rows.default_size() <= 0.0) {
                    return false;
                }
                if zero_size_diff_overlaps(live.rows.spans(), old.rows.spans(), rects) {
                    return false;
                }
            }
            for (before, after) in [(&old.hidden_rows, &live.hidden_rows), (&old.hidden_rows_user, &live.hidden_rows_user)] {
                if before.revision() != after.revision()
                    && before
                        .symmetric_difference_intervals(after)
                        .into_iter()
                        .any(|(lo, hi)| overlaps(lo, hi))
                {
                    return false;
                }
            }
        }
        if self.cells != *live.cell_version() {
            let Some(old) = source else { return false; };
            if !live.same_cells_in(old, rects, false) { return false; }
            // A filter column can be outside the selection and still hide one of its rows.
            for f in stats_filters(live, rects) {
                let mut columns = Vec::new();
                for &(r1,_,r2,_) in rects {
                    let start = r1.max(f.range.0.saturating_add(1));
                    let end = r2.min(f.range.2);
                    if start <= end {
                        columns.extend(f.allows.keys().chain(f.criteria.keys()).filter(|&&c| f.range.1 <= c && c <= f.range.3)
                            .map(|&c| (start,c,end,c)));
                    }
                }
                if !columns.is_empty() && !live.same_cells_in(old, &columns, false) { return false; }
            }
        }
        self.cells = live.cell_version().clone();
        self.rows = rows;
        self.visibility = visibility;
        true
    }
}

struct StatsWorkItem {
    id: u64,
    snapshot: std::sync::Arc<sheetcore::Sheet>,
    rects: Vec<(u32, u32, u32, u32)>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    wake: egui::Context,
}

struct StatsWorkerQueue {
    latest: Option<StatsWorkItem>,
    shutdown: bool,
}

pub(super) struct StatsWorker {
    queue: std::sync::Arc<(std::sync::Mutex<StatsWorkerQueue>, std::sync::Condvar)>,
    rx: std::sync::mpsc::Receiver<(u64, StatsAcc)>,
    next_id: u64,
}

impl StatsWorker {
    fn new() -> Self {
        let queue = std::sync::Arc::new((
            std::sync::Mutex::new(StatsWorkerQueue {
                latest: None,
                shutdown: false,
            }),
            std::sync::Condvar::new(),
        ));
        let (tx, rx) = std::sync::mpsc::channel::<(u64, StatsAcc)>();
        let q = queue.clone();
        std::thread::spawn(move || {
            let (lock, cvar) = &*q;
            loop {
                let item = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while guard.latest.is_none() && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.shutdown {
                        break;
                    }
                    guard.latest.take()
                };
                let Some(item) = item else { continue };
                if item.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                let acc = compute_stats_acc(&item.snapshot, &item.rects, Some(&item.cancel));
                if item.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                if tx.send((item.id, acc)).is_err() {
                    break;
                }
                item.wake.request_repaint();
            }
        });
        Self {
            queue,
            rx,
            next_id: 1,
        }
    }

    fn submit(
        &mut self,
        snapshot: std::sync::Arc<sheetcore::Sheet>,
        rects: Vec<(u32, u32, u32, u32)>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        wake: egui::Context,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.latest.take() {
            prev.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        guard.latest = Some(StatsWorkItem {
            id,
            snapshot,
            rects,
            cancel,
            wake,
        });
        cvar.notify_one();
        id
    }
}

impl Drop for StatsWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.latest.take() {
            prev.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        guard.shutdown = true;
        cvar.notify_one();
    }
}

pub(super) struct StatsJob {
    id: u64,
    key: StatsKey,
    pub(super) snapshot: std::sync::Arc<sheetcore::Sheet>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for StatsJob {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SheetApp {
    pub(super) fn selection_stats_label(
        &mut self, ctx: &egui::Context, rects: &[(u32, u32, u32, u32)], area: u64, mask: u8,
    ) -> String {
        use std::sync::atomic::Ordering;
        let sheet = self.wb.sheet(self.sheet_idx);
        let mut completed: Option<(u64, StatsAcc)> = None;
        if let Some(worker) = self.caches.stats_worker.as_ref() {
            while let Ok(msg) = worker.rx.try_recv() {
                completed = Some(msg);
            }
        }
        if let Some(job) = self.caches.stats_job.as_mut() {
            let current = job.key.current(self.doc_uid, sheet, rects, Some(&job.snapshot));
            if !current {
                job.cancel.store(true, Ordering::Relaxed);
                self.caches.stats_job = None;
            } else if let Some((done_id, acc)) = completed.filter(|(id, _)| *id == job.id) {
                let _ = done_id;
                let finished = self.caches.stats_job.take().unwrap();
                if !finished.cancel.load(Ordering::Relaxed) {
                    self.caches.stat_cache = Some((finished.key.clone(), acc, Some(finished.snapshot.clone())));
                }
            }
        }
        if mask == 0 || area == 0 { return String::new(); }
        if let Some((key, acc, snapshot)) = self.caches.stat_cache.as_mut() {
            if key.current(self.doc_uid, sheet, rects, snapshot.as_deref()) { return acc.text(mask); }
        }
        if area > 4096 && self.caches.stats_job.is_some() {
            return crate::i18n::pick("计算中…", "Calculating…").into();
        }
        let key = StatsKey {
            document: self.doc_uid, sheet: sheet.identity, cells: sheet.cell_version().clone(),
            rows: sheet.rows.revision(), visibility: (sheet.hidden_rows.revision(), sheet.hidden_rows_user.revision()),
            rects: rects.to_vec(), filters: if area <= 4096 { stats_filters(sheet, rects).cloned().collect() } else { Vec::new() },
        };
        if area <= 4096 {
            let acc = compute_stats_acc(sheet, rects, None);
            let result = acc.text(mask);
            self.caches.stat_cache = Some((key, acc, None));
            return result;
        }
        if self.caches.stats_job.is_none() {
            let snapshot = std::sync::Arc::new(sheet.selection_stats_snapshot_with_filter(stats_filters(sheet, rects).next().is_some()));
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let worker = self.caches.stats_worker.get_or_insert_with(StatsWorker::new);
            let id = worker.submit(
                snapshot.clone(),
                rects.to_vec(),
                cancel.clone(),
                ctx.clone(),
            );
            self.caches.stats_job = Some(StatsJob { id, key, snapshot, cancel });
        }
        crate::i18n::pick("计算中…", "Calculating…").into()
    }
}

pub(crate) fn is_calculating_stat_label(stat: &str) -> bool {
    stat == "计算中…" || stat == "Calculating…"
}

/// 读取当前帧与 `selection_stats_label` 对齐的状态栏统计项列表；
/// 空白或异步计算中返回空切片（此时状态栏不提供单项点击复制）。
pub(crate) fn cached_status_stat_items(
    caches: &crate::app_state::RenderCacheState,
    stat: &str,
    mask: u8,
) -> Vec<StatusStatItem> {
    if mask == 0
        || stat.is_empty()
        || caches.stats_job.is_some()
        || is_calculating_stat_label(stat)
    {
        return Vec::new();
    }
    caches
        .stat_cache
        .as_ref()
        .map(|(_, acc, _)| acc.items(mask))
        .unwrap_or_default()
}

/// 将状态栏统计纯文本写入系统剪贴板，并退场旧的内部单元格/图片剪贴板。
pub(crate) fn copy_status_bar_text(
    ctx: &egui::Context,
    clipboard: &mut crate::app_state::ClipboardState,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    clipboard.replace_with_plain_text();
    ctx.copy_text(text.to_string());
    #[cfg(test)]
    crate::clipboard::set_test_clipboard(text);
}

const STAT_COPY_TOAST_HOLD_SECS: f64 = 1.2;
const STAT_COPY_TOAST_FADE_SECS: f64 = 0.3;
const STAT_COPY_TOAST_TOTAL_SECS: f64 = STAT_COPY_TOAST_HOLD_SECS + STAT_COPY_TOAST_FADE_SECS;

#[derive(Clone, Debug, Default)]
struct StatCopyToast {
    bit: u8,
    anchor_x: f32,
    anchor_top: f32,
    copied_at: f64,
}

fn stat_copy_toast_id() -> egui::Id {
    egui::Id::new("status_stat_copy_toast")
}

fn stat_copy_toast_alpha(elapsed: f64) -> Option<f32> {
    if elapsed < 0.0 || elapsed >= STAT_COPY_TOAST_TOTAL_SECS {
        return None;
    }
    if elapsed <= STAT_COPY_TOAST_HOLD_SECS {
        Some(1.0)
    } else {
        Some((1.0 - ((elapsed - STAT_COPY_TOAST_HOLD_SECS) / STAT_COPY_TOAST_FADE_SECS) as f32).clamp(0.0, 1.0))
    }
}

/// 在状态栏右侧（`right_to_left` 布局内）绘制可逐项左键单击复制的统计项。
/// 返回本次点击（或右键“复制统计结果”）触发的待复制纯文本。
pub(crate) fn draw_status_bar_stats(
    ui: &mut egui::Ui,
    status_pal: crate::theme::ThemePalette,
    stat_mask: &mut u8,
    stat: &str,
    items: &[StatusStatItem],
) -> Option<String> {
    if stat.is_empty() {
        return None;
    }
    let mut copied_text: Option<String> = None;
    if items.is_empty() {
        ui.add_space(8.0);
        let (sep_r, _) = ui.allocate_exact_size(egui::Vec2::new(1.0, 12.0), egui::Sense::hover());
        ui.painter().rect_filled(sep_r, 0.0, status_pal.card_border);
        ui.add_space(8.0);
        let resp = ui.add(
            egui::Label::new(
                egui::RichText::new(stat)
                    .size(11.0)
                    .color(status_pal.text_weak),
            )
            .truncate(),
        );
        let stat_tip = if crate::i18n::is_en() {
            format!("{stat}\nRight-click to choose stats or copy")
        } else {
            format!("{stat}\n右键选择统计项或复制结果")
        };
        resp.clone().on_hover_text(stat_tip);
        resp.context_menu(|ui| {
            if let Some(summary) = stats_mask_menu(ui, stat_mask, stat) {
                copied_text = Some(summary);
            }
        });
        return copied_text;
    }

    if ui.available_width() < 36.0 {
        return None;
    }
    ui.add_space(8.0);
    let (sep_r, _) = ui.allocate_exact_size(egui::Vec2::new(1.0, 12.0), egui::Sense::hover());
    ui.painter().rect_filled(sep_r, 0.0, status_pal.card_border);
    ui.add_space(6.0);

    let now = ui.ctx().input(|i| i.time);
    let toast_id = stat_copy_toast_id();
    let mut active_toast = ui
        .ctx()
        .data(|d| d.get_temp::<StatCopyToast>(toast_id))
        .filter(|t| stat_copy_toast_alpha(now - t.copied_at).is_some());
    let mut new_toast: Option<StatCopyToast> = None;

    let prev_spacing = ui.spacing().item_spacing.x;
    ui.spacing_mut().item_spacing.x = if ui.max_rect().width() < 760.0 { 2.0 } else { 4.0 };

    let pad_x = 6.0_f32;
    let font_id = egui::FontId::proportional(11.0);
    // 父容器使用 right_to_left 布局，逆序绘制以保持从左到右为「平均值 / 计数 / 数值计数 / 求和 / 最小值 / 最大值」
    for item in items.iter().rev() {
        let avail = ui.available_width();
        if avail < 28.0 {
            break;
        }
        let display = item.display_text();
        let full_w = ui
            .painter()
            .layout_no_wrap(display.clone(), font_id.clone(), status_pal.text_weak)
            .size()
            .x;
        let btn_w = (full_w + pad_x * 2.0).min(avail);
        let (_, rect) = ui.allocate_space(egui::Vec2::new(btn_w, 18.0));
        let id = ui.make_persistent_id(("status_stat_item", item.bit));
        let resp = ui.interact(rect, id, egui::Sense::click());

        let toast_alpha_here = active_toast
            .as_ref()
            .filter(|t| t.bit == item.bit)
            .and_then(|t| stat_copy_toast_alpha(now - t.copied_at))
            .unwrap_or(0.0);
        if toast_alpha_here > 0.0
            && let Some(t) = active_toast.as_mut()
        {
            t.anchor_x = rect.center().x;
            t.anchor_top = rect.top();
        }

        let clicked = resp.clicked();
        if clicked {
            copied_text = Some(item.value.clone());
            new_toast = Some(StatCopyToast {
                bit: item.bit,
                anchor_x: rect.center().x,
                anchor_top: rect.top(),
                copied_at: now,
            });
        }

        let hov = crate::ui_kit::anim_hover(ui.ctx(), resp.id.with("hov"), resp.hovered());
        let hi = hov.max(if clicked { 1.0 } else { toast_alpha_here });
        let bg = if resp.is_pointer_button_down_on() {
            status_pal.pressed
        } else {
            crate::ui_kit::lerp_color(egui::Color32::TRANSPARENT, status_pal.hover_on_page, hi)
        };
        if bg != egui::Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 3.0, bg);
        }
        let text_col = crate::ui_kit::lerp_color(status_pal.text_weak, status_pal.text, hi);
        let inner_w = (btn_w - pad_x * 2.0).max(0.0);
        let mut job = egui::text::LayoutJob::simple_singleline(
            display.clone(),
            font_id.clone(),
            text_col,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(inner_w);
        let galley = ui.painter().layout_job(job);
        let text_pos = egui::pos2(
            rect.left() + pad_x,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, text_col);

        crate::ui_kit::a11y_name(&resp, &display, true, None);
        crate::ui_kit::focus_ring(ui, &resp, rect, 3.0);
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        let showing_toast_here = clicked || toast_alpha_here > 0.0;
        if !showing_toast_here {
            let tip = if crate::i18n::is_en() {
                format!("{display}\nClick to copy {}\nRight-click to choose stats", item.value)
            } else {
                format!("{display}\n单击左键复制 {}\n右键选择统计项", item.value)
            };
            resp.clone().on_hover_text(tip);
        }
        resp.context_menu(|ui| {
            if let Some(summary) = stats_mask_menu(ui, stat_mask, stat) {
                copied_text = Some(summary);
            }
        });
    }

    ui.spacing_mut().item_spacing.x = prev_spacing;

    if let Some(toast) = new_toast.or(active_toast) {
        ui.ctx().data_mut(|d| d.insert_temp(toast_id, toast));
    }

    copied_text
}

/// 在全局 Tooltip 浮层绘制状态栏统计项点击后的“复制成功”气泡提示（带向下小三角，自动淡出）。
pub(crate) fn draw_status_stat_copy_toast(
    ctx: &egui::Context,
    pal: crate::theme::ThemePalette,
) -> bool {
    let toast_id = stat_copy_toast_id();
    let Some(toast) = ctx.data(|d| d.get_temp::<StatCopyToast>(toast_id)) else {
        return false;
    };
    let now = ctx.input(|i| i.time);
    let elapsed = now - toast.copied_at;
    let Some(alpha) = stat_copy_toast_alpha(elapsed) else {
        ctx.data_mut(|d| d.remove_temp::<StatCopyToast>(toast_id));
        return false;
    };
    if elapsed <= STAT_COPY_TOAST_HOLD_SECS {
        let remaining_hold = (STAT_COPY_TOAST_HOLD_SECS - elapsed).max(0.016);
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining_hold));
    } else {
        ctx.request_repaint();
    }

    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, toast_id));
    let label = crate::i18n::pick("复制成功", "Copied");
    let bg = pal.dialog_bg.gamma_multiply(alpha);
    let border = pal.card_border.gamma_multiply(alpha);
    let text_col = pal.text.gamma_multiply(alpha);
    let galley = painter.layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(12.0),
        text_col,
    );

    let pad_x = 12.0_f32;
    let pad_y = 6.0_f32;
    let box_w = galley.size().x + pad_x * 2.0;
    let box_h = galley.size().y + pad_y * 2.0;
    let caret_h = 5.0_f32;
    let caret_half_w = 5.0_f32;
    let gap = 3.0_f32;

    let screen = ctx.screen_rect();
    let tip_y = toast.anchor_top - gap;
    let box_bottom = tip_y - caret_h;
    let box_top = (box_bottom - box_h).max(screen.top() + 4.0);
    let box_left = (toast.anchor_x - box_w * 0.5).clamp(
        screen.left() + 4.0,
        (screen.right() - 4.0 - box_w).max(screen.left() + 4.0),
    );
    let bubble_rect = egui::Rect::from_min_size(
        egui::pos2(box_left, box_top),
        egui::vec2(box_w, box_h),
    );
    let tip_x = toast
        .anchor_x
        .clamp(bubble_rect.left() + 10.0, bubble_rect.right() - 10.0);

    if pal.theme != crate::theme::AppTheme::HighContrast {
        let mut shadow = crate::ui_kit::card_shadow(pal, 14, 4);
        shadow.color = shadow.color.gamma_multiply(alpha);
        painter.add(shadow.as_shape(bubble_rect, 5.0));
    }
    painter.rect_filled(bubble_rect, 5.0, bg);
    painter.rect_stroke(
        bubble_rect,
        5.0,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let caret_base_y = bubble_rect.bottom();
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(tip_x - caret_half_w, caret_base_y - 1.2),
            egui::pos2(tip_x + caret_half_w, caret_base_y - 1.2),
            egui::pos2(tip_x, caret_base_y + caret_h),
        ],
        bg,
        egui::Stroke::NONE,
    ));
    let caret_stroke = egui::Stroke::new(1.0_f32, border);
    painter.line_segment(
        [
            egui::pos2(tip_x - caret_half_w, caret_base_y - 0.5),
            egui::pos2(tip_x, caret_base_y + caret_h),
        ],
        caret_stroke,
    );
    painter.line_segment(
        [
            egui::pos2(tip_x, caret_base_y + caret_h),
            egui::pos2(tip_x + caret_half_w, caret_base_y - 0.5),
        ],
        caret_stroke,
    );
    let text_pos = egui::pos2(
        bubble_rect.center().x - galley.size().x * 0.5,
        bubble_rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, text_col);
    true
}

/// UI-25 状态栏统计菜单：六项开关 + 复制当前结果。
pub(super) fn stats_mask_menu(ui: &mut egui::Ui, mask: &mut u8, stat: &str) -> Option<String> {
    let mut copied = None;
    for (bit, name) in [
        (1u8, crate::i18n::pick("平均值", "Average")),
        (2, crate::i18n::pick("计数", "Count")),
        (4, crate::i18n::pick("数值计数", "Numerical Count")),
        (8, crate::i18n::pick("求和", "Sum")),
        (16, crate::i18n::pick("最小值", "Min")),
        (32, crate::i18n::pick("最大值", "Max")),
    ] {
        let mut on = *mask & bit != 0;
        if ui.checkbox(&mut on, name).changed() {
            if on {
                *mask |= bit;
            } else {
                *mask &= !bit;
            }
        }
    }
    ui.separator();
    if ui
        .add_enabled(
            !stat.is_empty() && !is_calculating_stat_label(stat),
            egui::Button::new(crate::i18n::pick("复制统计结果", "Copy Summary")),
        )
        .clicked()
    {
        copied = Some(stat.to_string());
        ui.close_menu();
    }
    copied
}

#[cfg(test)]
mod perf_tests {
    use super::{StatsAcc, StatusStatItem, zero_size_diff_overlaps};
    use crate::SheetApp;
    use eframe::egui;
    use sheetcore::layout::Span;
    use sheetcore::model::{Cell, Value};

    fn find_text_rect(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Rect> {
        fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == needle => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, needle))
    }

    fn copied_commands(out: &egui::FullOutput) -> Vec<String> {
        out.platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn run_status_bar_frame(
        app: &mut SheetApp,
        ctx: &egui::Context,
        screen: egui::Rect,
        time: f64,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                crate::frame_pipeline::update_phase4_status_bar_and_sidebars(app, ctx);
            },
        )
    }

    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn zero_size_diff_overlaps_runs_in_o_spans_on_million_rows() {
        let mk = |start, end| Span { start, end, size: 0.0, start_px: 0.0, end_px: 0.0 };
        let a = [mk(100, 999_900)];
        let b_same = [mk(100, 999_900)];
        assert!(!zero_size_diff_overlaps(&a, &b_same, &[(0, 0, 1_000_000, 5)]));

        let b_split = [mk(100, 499_999), mk(500_101, 999_900)];
        assert!(!zero_size_diff_overlaps(&a, &b_split, &[(0, 0, 499_999, 5)]));
        assert!(zero_size_diff_overlaps(&a, &b_split, &[(500_050, 0, 600_000, 5)]));
    }

    #[test]
    fn stats_acc_items_match_summary_and_trim_numeric_values() {
        let _env = crate::test_env::TestEnv::new("stats-acc-items");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let mut acc = StatsAcc::default();
        acc.add(Some(10.0));
        acc.add(Some(20.0));
        acc.add(None); // non-empty text cell
        acc.add(Some(30.5));

        let default_items = acc.items(0b00_1011);
        assert_eq!(
            default_items,
            vec![
                StatusStatItem { bit: 1, label: "平均值", value: "20.1667".into() },
                StatusStatItem { bit: 2, label: "计数", value: "4".into() },
                StatusStatItem { bit: 8, label: "求和", value: "60.5".into() },
            ]
        );
        let all_items = acc.items(0b11_1111);
        assert_eq!(all_items.len(), 6);
        assert_eq!(all_items[2], StatusStatItem { bit: 4, label: "数值计数", value: "3".into() });
        assert_eq!(all_items[4], StatusStatItem { bit: 16, label: "最小值", value: "10".into() });
        assert_eq!(all_items[5], StatusStatItem { bit: 32, label: "最大值", value: "30.5".into() });
        assert_eq!(
            acc.text(0b11_1111),
            "平均值: 20.1667    计数: 4    数值计数: 3    求和: 60.5    最小值: 10    最大值: 30.5"
        );

        let mut neg_zero = StatsAcc::default();
        neg_zero.add(Some(-0.0));
        assert_eq!(neg_zero.items(8)[0].value, "0");

        let mut text_only = StatsAcc::default();
        text_only.add(None);
        assert_eq!(
            text_only.items(0b11_1111),
            vec![StatusStatItem { bit: 2, label: "计数", value: "1".into() }]
        );

        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::EnUs);
        assert_eq!(
            acc.items(0b00_1011),
            vec![
                StatusStatItem { bit: 1, label: "Average", value: "20.1667".into() },
                StatusStatItem { bit: 2, label: "Count", value: "4".into() },
                StatusStatItem { bit: 8, label: "Sum", value: "60.5".into() },
            ]
        );
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    }

    #[test]
    fn status_bar_left_click_copies_each_default_stat_and_shows_toast() {
        let _env = crate::test_env::TestEnv::new("status-bar-stat-left-click-copy");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 0b00_1011;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(30.0), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (2, 0);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));

        // Frame 0: render status bar and locate all three default stat pills.
        let out0 = run_status_bar_frame(&mut app, &ctx, screen, 1.0, Vec::new());
        let avg_rect = find_text_rect(&out0.shapes, "平均值: 20").expect("应渲染平均值项");
        let cnt_rect = find_text_rect(&out0.shapes, "计数: 3").expect("应渲染计数项");
        let sum_rect = find_text_rect(&out0.shapes, "求和: 60").expect("应渲染求和项");
        assert!(
            avg_rect.center().x < cnt_rect.center().x && cnt_rect.center().x < sum_rect.center().x,
            "状态栏三项从左到右应为 平均值 < 计数 < 求和: avg={avg_rect:?} cnt={cnt_rect:?} sum={sum_rect:?}"
        );
        assert!(
            find_text_rect(&out0.shapes, "复制成功").is_none(),
            "未点击前不应弹出复制成功气泡"
        );

        // Pre-populate stale internal cell clip & picture clip to verify stat copy replaces them.
        app.clip_copy(false, &ctx);
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.5, Vec::new());
        assert!(app.clipboard.clip.is_some());
        app.clipboard.pic_clip_obj = Some(sheetcore::pic::Picture {
            name: "stale".into(),
            ..Default::default()
        });

        // Right-clicking a stat item opens the context menu and must NOT trigger left-click copy/toast.
        let right_click = vec![
            egui::Event::PointerMoved(sum_rect.center()),
            egui::Event::PointerButton {
                pos: sum_rect.center(),
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: sum_rect.center(),
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let out_rclick = run_status_bar_frame(&mut app, &ctx, screen, 1.8, right_click);
        assert!(copied_commands(&out_rclick).is_empty(), "右键状态栏统计项不应触发左键复制");
        assert!(find_text_rect(&out_rclick.shapes, "复制成功").is_none());
        // Dismiss context menu before testing left-click.
        let _ = run_status_bar_frame(
            &mut app,
            &ctx,
            screen,
            1.9,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );

        // 1) Left-click "求和: 60" -> copies "60", clears stale clips, shows "复制成功" above it.
        let out_sum = run_status_bar_frame(&mut app, &ctx, screen, 2.0, click_events(sum_rect.center()));
        assert_eq!(copied_commands(&out_sum), vec!["60".to_string()]);
        assert_eq!(crate::clipboard::read_text().as_deref(), Some("60"));
        assert!(app.clipboard.clip.is_none(), "复制统计值应清理旧的单元格选区剪贴板");
        assert!(app.clipboard.pic_clip_obj.is_none(), "复制统计值应清理旧的图片剪贴板");
        let toast_sum = find_text_rect(&out_sum.shapes, "复制成功")
            .expect("点击求和后应立即弹出「复制成功」气泡");
        assert!(
            toast_sum.bottom() < sum_rect.top(),
            "「复制成功」气泡应位于状态栏上方: toast={toast_sum:?} sum={sum_rect:?}"
        );
        assert!(
            (toast_sum.center().x - sum_rect.center().x).abs() < 24.0,
            "「复制成功」气泡应居中对齐被点击项: toast={toast_sum:?} sum={sum_rect:?}"
        );

        // Pasting into B1 immediately after clicking "求和: 60" pastes numeric 60, not stale cells/image.
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(60.0));
        assert!(app.wb.sheet(0).pictures.is_empty());

        // Restore selection A1:A3 and verify toast fades out cleanly after 1.5s.
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        let out_hold = run_status_bar_frame(&mut app, &ctx, screen, 3.0, Vec::new());
        assert!(find_text_rect(&out_hold.shapes, "复制成功").is_some());
        let out_done = run_status_bar_frame(&mut app, &ctx, screen, 3.6, Vec::new());
        assert!(
            find_text_rect(&out_done.shapes, "复制成功").is_none(),
            "超过 1.5s 后「复制成功」气泡应自动消失"
        );

        // 2) Left-click "计数: 3" -> copies "3" and anchors toast above "计数: 3".
        let cnt_rect2 = find_text_rect(&out_done.shapes, "计数: 3").expect("应渲染计数项");
        let out_cnt = run_status_bar_frame(&mut app, &ctx, screen, 4.0, click_events(cnt_rect2.center()));
        assert_eq!(copied_commands(&out_cnt), vec!["3".to_string()]);
        assert_eq!(crate::clipboard::read_text().as_deref(), Some("3"));
        let toast_cnt = find_text_rect(&out_cnt.shapes, "复制成功").expect("点击计数应弹出气泡");
        assert!((toast_cnt.center().x - cnt_rect2.center().x).abs() < 24.0);

        // 3) Left-click "平均值: 20" -> copies "20" and moves toast above "平均值: 20".
        let avg_rect2 = find_text_rect(&out_cnt.shapes, "平均值: 20").expect("应渲染平均值项");
        let out_avg = run_status_bar_frame(&mut app, &ctx, screen, 4.2, click_events(avg_rect2.center()));
        assert_eq!(copied_commands(&out_avg), vec!["20".to_string()]);
        assert_eq!(crate::clipboard::read_text().as_deref(), Some("20"));
        let toast_avg = find_text_rect(&out_avg.shapes, "复制成功").expect("点击平均值应弹出气泡");
        assert!((toast_avg.center().x - avg_rect2.center().x).abs() < 24.0);
    }

    #[test]
    fn status_bar_stat_copy_handles_all_six_items_narrow_window_and_calculating_state() {
        let _env = crate::test_env::TestEnv::new("status-bar-stat-edge-cases");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 0b11_1111;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(15.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("note".into()), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (2, 0);

        let wide = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 720.0));
        let out_wide = run_status_bar_frame(&mut app, &ctx, wide, 1.0, Vec::new());
        let min_rect = find_text_rect(&out_wide.shapes, "最小值: 5").expect("应渲染最小值");
        let max_rect = find_text_rect(&out_wide.shapes, "最大值: 15").expect("应渲染最大值");
        let num_rect = find_text_rect(&out_wide.shapes, "数值计数: 2").expect("应渲染数值计数");
        assert!(num_rect.center().x < min_rect.center().x && min_rect.center().x < max_rect.center().x);

        let out_max = run_status_bar_frame(&mut app, &ctx, wide, 1.5, click_events(max_rect.center()));
        assert_eq!(copied_commands(&out_max), vec!["15".to_string()]);

        // Narrow window should render cleanly without panic or overflow.
        let narrow = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(520.0, 480.0));
        let _ = run_status_bar_frame(&mut app, &ctx, narrow, 3.5, Vec::new());

        // Clicking while calculating (>4096 cells, async job pending) must not copy "计算中…".
        app.sel = (0, 0);
        app.sel_end = (12_000, 0);
        let out_calc = run_status_bar_frame(&mut app, &ctx, wide, 4.0, Vec::new());
        if let Some(calc_rect) = find_text_rect(&out_calc.shapes, "计算中…") {
            let out_click = run_status_bar_frame(&mut app, &ctx, wide, 4.05, click_events(calc_rect.center()));
            assert!(
                copied_commands(&out_click).is_empty(),
                "计算中占位文本不可被单击复制"
            );
        }
    }
}
