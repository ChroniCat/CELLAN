//! WPS 网格锚定切片器、可视化周期条日程表、切片器设置与报表连接（Batch 3E）：
//! - 卡片坐标绑定工作表网格坐标系，随滚动/缩放联动，支持右下角拖拽调宽/高
//! - 标题栏「多选」切换、清除筛选、⚙ 设置（标题/列数/6 套主题色/报表连接）、删除
//! - 点击筛选写入非侵入式 `options.slicer_filters`，绝不强行向透视表插入可见页筛选行
//! - 可视化日历周期条日程表（年/季度/月/日粒度切换 + 周期瓦片单击/Shift 区间选 + 起止微调）
//! - 报表连接对话框：将单个切片器/日程表绑定到多张同源透视表并自动共享 PivotCache

use super::{
    GroupBy, PivotSlicerSpec, PivotTableModel, grid_filter, next_pivot_id,
};
use crate::{SheetApp, theme, ui_kit};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::Value;
use sheetcore::pivot::member_caption;
use sheetcore::undo::PivotUndoEdit;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, PartialEq)]
struct SlicerBounds {
    pos: [f32; 2],
    size: Vec2,
}

impl SlicerBounds {
    fn of(sl: &PivotSlicerSpec) -> Self {
        Self { pos: sl.pos, size: Vec2::new(sl.width, sl.height) }
    }

    fn card_size(self, timeline: bool) -> Vec2 {
        Vec2::new(self.size.x.max(140.0), self.size.y.max(if timeline { 126.0 } else { 130.0 }))
    }
}

pub(crate) struct SlicerDrag {
    target: crate::sheet_edit_target::SheetEditTarget,
    pid: u64,
    sid: u64,
    resize: bool,
    press: Pos2,
    scale: f32,
    initial: SlicerBounds,
    preview: SlicerBounds,
}

impl SlicerDrag {
    fn update(&mut self, point: Pos2) {
        let delta = point - self.press;
        if self.resize {
            let size = self.initial.size + delta;
            self.preview.size = Vec2::new(size.x.clamp(150.0, 640.0), size.y.clamp(110.0, 520.0));
        } else {
            let [x, y] = self.initial.pos;
            self.preview.pos = [(x + delta.x / self.scale).max(0.0), (y + delta.y / self.scale).max(0.0)];
        }
    }

    #[cfg(test)]
    pub(super) fn preview_position(&self) -> [f32; 2] {
        self.preview.pos
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PivotSlicerSettingsDialog {
    pub pivot_id: u64,
    pub slicer_id: u64,
    pub title: String,
    pub columns: u8,
    pub style_preset: u8,
    pub timeline: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotReportConnectionsDialog {
    pub host_pivot_id: u64,
    pub slicer_id: u64,
    pub slicer_title: String,
    /// `(pivot_id, pivot_name, sheet_name, checked)`
    pub candidates: Vec<(u64, String, String, bool)>,
}

const SLICER_STYLE_NAMES: [(&str, &str); 6] = [
    ("钴蓝", "Cobalt"),
    ("翡翠绿", "Emerald"),
    ("暖阳橙", "Amber"),
    ("石墨灰", "Slate"),
    ("靛蓝", "Indigo"),
    ("青碧", "Teal"),
];

pub(crate) fn slicer_preset_colors(
    preset: u8,
    pal: theme::ThemePalette,
) -> (Color32, Color32, Color32, Color32) {
    // (accent, header_bg, active_fill, active_fg)
    if pal.theme == theme::AppTheme::HighContrast {
        return (pal.accent, pal.surface_subtle(), pal.accent_tint, pal.accent);
    }
    let dark = pal.theme.is_dark();
    let accent = match (preset, dark) {
        // 1: Emerald (CELLAN 翡翠绿)
        (1, false) => Color32::from_rgb(4, 120, 87),
        (1, true) => Color32::from_rgb(52, 211, 153),
        // 2: Warm Amber (暖阳橙)
        (2, false) => Color32::from_rgb(180, 83, 9),
        (2, true) => Color32::from_rgb(251, 191, 36),
        // 3: Graphite Slate (石墨灰)
        (3, false) => Color32::from_rgb(71, 85, 105),
        (3, true) => Color32::from_rgb(156, 172, 194),
        // 4: Indigo (CELLAN 靛蓝)
        (4, false) => Color32::from_rgb(79, 70, 229),
        (4, true) => Color32::from_rgb(148, 158, 252),
        // 5: Teal (CELLAN 青碧)
        (5, false) => Color32::from_rgb(15, 118, 110),
        (5, true) => Color32::from_rgb(45, 212, 191),
        // 0 / default: Cobalt (CELLAN 钴蓝)
        (_, false) => Color32::from_rgb(37, 99, 235),
        (_, true) => Color32::from_rgb(96, 165, 250),
    };
    let header_bg = pal
        .surface_subtle()
        .lerp_to_gamma(accent, if dark { 0.14 } else { 0.10 });
    let active_fill = pal
        .card_bg
        .lerp_to_gamma(accent, if dark { 0.22 } else { 0.13 });
    let active_fg = if dark {
        pal.text
    } else if theme::contrast_ratio(accent, active_fill) >= 4.5 {
        accent
    } else {
        // 浅色/护眼主题下保持品牌强调色不变，仅对浅染色选中胶囊上的前景墨水微加深至 WCAG AA >= 4.5:1
        let mut ink = accent;
        for step in 1..=6 {
            let cand = accent.lerp_to_gamma(Color32::from_rgb(12, 18, 28), step as f32 * 0.10);
            ink = cand;
            if theme::contrast_ratio(cand, active_fill) >= 4.6 {
                break;
            }
        }
        ink
    };
    (accent, header_bg, active_fill, active_fg)
}

#[derive(Clone, Debug)]
pub(crate) struct TimelineBucket {
    pub(crate) label: String,
    pub(crate) group_header: String,
    pub(crate) start_iso: String,
    pub(crate) end_iso: String,
    pub(crate) keys: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct TimelineCacheEntry {
    /// 保活源 `items` `Arc`，确保 `Arc::ptr_eq` 命中零 ABA 风险
    pub(crate) items: std::sync::Arc<[sheetcore::pivot_engine::DistinctFieldItem]>,
    pub(crate) is_1904: bool,
    pub(crate) is_en: bool,
    /// 已解析并按 `(year, month, day)` 升序排列的日期列表，跨粒度切换复用
    pub(crate) sorted_dates: std::sync::Arc<[((i32, u32, u32), String)]>,
    /// 4 种时间粒度（0=年, 1=季, 2=月, 3=日）的懒建桶缓存
    pub(crate) buckets_by_level: [Option<std::sync::Arc<[TimelineBucket]>>; 4],
}

fn parse_sorted_timeline_dates(
    items: &[sheetcore::pivot_engine::DistinctFieldItem],
    date_system: sheetcore::model::DateSystem,
) -> std::sync::Arc<[((i32, u32, u32), String)]> {
    let has_dates = items
        .iter()
        .any(|it| sheetcore::pivot::member_date(&it.key).is_some());
    let mut dates: Vec<((i32, u32, u32), String)> =
        sheetcore::formula::with_date_system(date_system, || {
            items
                .iter()
                .filter_map(|it| {
                    if has_dates && sheetcore::pivot::member_date(&it.key).is_none() {
                        return None;
                    }
                    let value = sheetcore::pivot::member_number(&it.key)
                        .map(Value::Number)
                        .unwrap_or_else(|| Value::Text(member_caption(&it.key).as_ref().into()));
                    sheetcore::pivot::parse_date_ymd(&value).map(|date| (date, it.key.clone()))
                })
                .collect()
        });
    dates.sort_by_key(|(d, _)| *d);
    std::sync::Arc::from(dates)
}

fn build_timeline_buckets(
    dates: &[((i32, u32, u32), String)],
    level: u8,
) -> Vec<TimelineBucket> {
    let en = crate::i18n::is_en();
    const EN_MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut map: BTreeMap<(i32, u32, u32), (String, String, String, String, Vec<String>)> =
        BTreeMap::new();
    for ((y, m, d), key) in dates {
        let (y, m, d) = (*y, *m, *d);
        let yr_grp = if en { format!("{y} ") } else { format!("{y}年") };
        let (bk, label, grp, lo, hi) = match level {
            0 => (
                (y, 0, 0),
                if en { format!("{y}") } else { format!("{y}年") },
                String::new(),
                format!("{y:04}-01-01"),
                format!("{y:04}-12-31"),
            ),
            1 => {
                let q = (m - 1) / 3 + 1;
                let sm = (q - 1) * 3 + 1;
                let em = q * 3;
                let ed = match em {
                    3 | 12 => 31,
                    _ => 30,
                };
                (
                    (y, q, 0),
                    format!("Q{q}"),
                    yr_grp,
                    format!("{y:04}-{sm:02}-01"),
                    format!("{y:04}-{em:02}-{ed:02}"),
                )
            }
            3 => (
                (y, m, d),
                format!("{m}/{d}"),
                yr_grp,
                format!("{y:04}-{m:02}-{d:02}"),
                format!("{y:04}-{m:02}-{d:02}"),
            ),
            _ => {
                let ed = match m {
                    1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                    4 | 6 | 9 | 11 => 30,
                    2 => {
                        if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                            29
                        } else {
                            28
                        }
                    }
                    _ => 30,
                };
                let m_lbl = if en {
                    EN_MONTHS
                        .get((m.saturating_sub(1)) as usize)
                        .copied()
                        .unwrap_or("?")
                        .to_string()
                } else {
                    format!("{m}月")
                };
                (
                    (y, m, 0),
                    m_lbl,
                    yr_grp,
                    format!("{y:04}-{m:02}-01"),
                    format!("{y:04}-{m:02}-{ed:02}"),
                )
            }
        };
        map.entry(bk)
            .and_modify(|e| e.4.push(key.clone()))
            .or_insert_with(|| (label, grp, lo, hi, vec![key.clone()]));
    }
    map.into_values()
        .map(|(label, group_header, start_iso, end_iso, keys)| TimelineBucket {
            label,
            group_header,
            start_iso,
            end_iso,
            keys,
        })
        .collect()
}

/// 单次扫描计算当前选中的起止桶下标（未筛选时 O(1)，零 `Vec<usize>` 堆分配）。
fn timeline_selected_bounds_cached(
    buckets: &[TimelineBucket],
    saved: Option<&CachedSlicerKeep>,
    is_filtered: bool,
) -> Option<(usize, usize)> {
    if buckets.is_empty() {
        return None;
    }
    let Some(saved) = saved else {
        return Some((0, buckets.len() - 1));
    };
    if !is_filtered || saved.exact.is_empty() {
        return Some((0, buckets.len() - 1));
    }
    let first = buckets
        .iter()
        .position(|b| b.keys.iter().any(|k| saved.matches(k)))?;
    let last = buckets
        .iter()
        .rposition(|b| b.keys.iter().any(|k| saved.matches(k)))
        .unwrap_or(first);
    Some((first, last))
}

/// 根据横向 `ScrollArea` 的可见视口 `[viewport_min_x, viewport_max_x]` 计算需要布局的瓦片下标区间
/// （左右各保留 1 个预渲染缓冲瓦片，确保滚动顺滑且选中/悬停不闪烁）。
pub(crate) fn visible_timeline_tile_range(
    total: usize,
    viewport_min_x: f32,
    viewport_max_x: f32,
    tile_w: f32,
    gap: f32,
) -> std::ops::Range<usize> {
    if total == 0 {
        return 0..0;
    }
    let step = (tile_w + gap).max(1.0);
    let min_x = viewport_min_x.max(0.0);
    let max_x = viewport_max_x.max(min_x);
    let first = ((min_x / step).floor() as usize)
        .saturating_sub(1)
        .min(total - 1);
    let last_excl = (((max_x + gap) / step).ceil() as usize + 1).clamp(first + 1, total);
    first..last_excl
}

/// 缓存切片器激活筛选集合，避免每帧把 `keep: Vec<String>` 重建为 `HashSet`。
#[derive(Clone, Debug)]
pub(crate) struct CachedSlicerKeep {
    pub(crate) doc_uid: u64,
    pub(crate) doc_gen: u64,
    pub(crate) slice_ptr: usize,
    pub(crate) slice_len: usize,
    pub(crate) sample_fp: u64,
    pub(crate) exact: std::sync::Arc<HashSet<String>>,
    pub(crate) has_ambiguous: bool,
}

impl CachedSlicerKeep {
    #[inline]
    pub(crate) fn matches(&self, actual: &str) -> bool {
        if self.exact.contains(actual) {
            return true;
        }
        if !self.has_ambiguous {
            return false;
        }
        self.exact
            .iter()
            .any(|saved| sheetcore::pivot::member_matches(actual, saved))
    }
}

#[inline]
fn slicer_keep_sample_fp(keep: &[String]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    keep.len().hash(&mut h);
    if let Some(first) = keep.first() {
        first.hash(&mut h);
    }
    if keep.len() > 1 {
        if let Some(mid) = keep.get(keep.len() / 2) {
            mid.hash(&mut h);
        }
        if let Some(last) = keep.last() {
            last.hash(&mut h);
        }
    }
    h.finish()
}

pub(super) fn slicer_active_keep_slice(model: &PivotTableModel, col: u32) -> &[String] {
    if let Some(f) = model.spec.filters.iter().find(|f| f.col == col) {
        f.keep.as_slice()
    } else {
        model
            .options
            .slicer_filters
            .get(&col)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

pub(super) fn slicer_active_keep(model: &PivotTableModel, col: u32) -> Vec<String> {
    slicer_active_keep_slice(model, col).to_vec()
}

pub(super) fn set_slicer_keep_non_intrusive(model: &mut PivotTableModel, col: u32, keep: Vec<String>) {
    if let Some(f) = model.spec.filters.iter_mut().find(|f| f.col == col) {
        f.keep = keep;
        model.options.slicer_filters.remove(&col);
    } else if keep.is_empty() {
        model.options.slicer_filters.remove(&col);
    } else {
        model.options.slicer_filters.insert(col, keep);
    }
}

fn slicer_wait_message() -> &'static str {
    crate::i18n::pick(
        "关联透视表正在刷新，请等待刷新完成后重试。",
        "A linked PivotTable is refreshing. Please try again when it finishes.",
    )
}

// 连接新控件时可能需要补全缓存名。列出报表、检查待提交定义、预检写入和
// 实际调整连接必须使用同一个名字，避免漏掉已使用这个名字的报表。
fn connection_slicer(mut sl: PivotSlicerSpec) -> PivotSlicerSpec {
    if sl.native_name.is_empty() {
        let stem = if sl.timeline { "Timeline" } else { "Slicer" };
        sl.native_name = format!("{stem}_{}", sl.id);
    }
    if sl.cache_name.is_empty() {
        sl.cache_name = format!("{}_Cache", sl.native_name);
    }
    sl
}

impl SheetApp {
    // 同名非空缓存的控件可能显示在另一张表上。只检查有暂存定义的报表，
    // 普通数据刷新和无关切片器仍可独立编辑。
    fn pending_slicer_reports(&self) -> impl Iterator<Item = &PivotTableModel> {
        self.wb.pivots.iter().filter(move |p| {
            !p.options.slicers.is_empty() && self.pivot_definition_pending(p.id)
        })
    }

    fn slicer_edit_pending(&self, pid: u64, sid: u64, connecting: bool) -> bool {
        if self.pivot_definition_pending(pid) {
            return true;
        }
        let Some(host) = self.wb.pivots.iter().find(|p| p.id == pid)
            .and_then(|p| p.options.slicers.iter().find(|s| s.id == sid))
        else {
            return false;
        };
        let resolved = (connecting && host.cache_name.is_empty())
            .then(|| connection_slicer(host.clone()));
        let cache = &resolved.as_ref().unwrap_or(host).cache_name;
        !cache.is_empty() && self.pending_slicer_reports().any(|p| {
            p.options.slicers.iter().any(|sl| &sl.cache_name == cache)
        })
    }

    fn check_slicer_report_write(&self, model: &PivotTableModel) -> Result<(), String> {
        if self.pivot_definition_pending(model.id) {
            return Err(slicer_wait_message().into());
        }
        self.check_pivot_write(model.target_sheet, model.rect)
    }

    /// 结束与否由原视图的按钮事件决定；移出可见区后不会再有控件的 drag_stopped。
    /// 只在正式提交时构造历史，避免带入拖动期间已失效的筛选和其他报表。
    fn advance_slicer_drag(&mut self, ctx: &egui::Context, blocked: bool) {
        let Some(mut drag) = self.pivot_ui.slicer_drag_before.take() else { return };
        if blocked || !drag.target.is_current(self) {
            return;
        }
        // This overlay runs before grid shortcuts. The same Esc cannot also
        // cancel a cut operation or clear a selection behind the slicer.
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            let keys = crate::key_dispatch::KeyFrameSnapshot::from_egui(ctx);
            ctx.input_mut(|i| keys.consume_press(i, egui::Key::Escape));
            self.status = crate::i18n::pick("已取消切片器调整", "Slicer adjustment cancelled").into();
            return;
        }
        if self.slicer_edit_pending(drag.pid, drag.sid, false) {
            self.status = slicer_wait_message().into();
            return;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == drag.pid) else { return };
        let model = &self.wb.pivots[pidx];
        let Some(si) = model.options.slicers.iter().position(|sl| sl.id == drag.sid) else { return };
        let sl = &model.options.slicers[si];
        if self.slicer_display_sheet_index(model, sl) != self.sheet_idx || SlicerBounds::of(sl) != drag.initial {
            return;
        }
        let Some((point, _)) = ctx.input(crate::grid::primary_release) else {
            if ctx.input(|i| i.pointer.primary_down())
                && let Some(point) = ctx.pointer_interact_pos()
            {
                drag.update(point);
                self.pivot_ui.slicer_drag_before = Some(drag);
            }
            return;
        };
        drag.update(point);
        if drag.preview == drag.initial {
            return;
        }
        self.commit_slicer_control(
            "调整透视表切片器位置或大小",
            drag.pid,
            drag.sid,
            |sl| {
                sl.pos = drag.preview.pos;
                sl.width = drag.preview.size.x;
                sl.height = drag.preview.size.y;
            },
        );
    }

    /// One undoable change to a slicer or timeline card. Every report connected to the card
    /// holds its own copy of it, so all copies take the change; the reports' filters stay out
    /// of it.
    fn commit_slicer_control(
        &mut self,
        label: &str,
        pid: u64,
        sid: u64,
        edit: impl Fn(&mut PivotSlicerSpec),
    ) {
        let Some((target_sheet, card)) = self.wb.pivots.iter().find(|p| p.id == pid).and_then(|p| {
            let card = p.options.slicers.iter().find(|s| s.id == sid)?;
            Some((p.target_sheet, card.clone()))
        }) else {
            return;
        };
        let pivots_before = self.wb.pivots.clone();
        for p in &mut self.wb.pivots {
            for s in &mut p.options.slicers {
                let same = (p.id == pid && s.id == sid)
                    || (!card.cache_name.is_empty()
                        && s.cache_name == card.cache_name
                        && s.native_name == card.native_name);
                if same {
                    edit(s);
                    p.modified = true;
                }
            }
        }
        self.commit_pivot_tx(
            label,
            (self.sheet_idx, self.sel.0, self.sel.1),
            PivotUndoEdit {
                relocation: None,
                target_sheet,
                inserted_sheets: Vec::new(),
                linked_charts: Vec::new(),
                deltas: Vec::new(),
                col_widths: Vec::new(),
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before: self.wb.pivots_removed_parts.clone(),
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
    }

    fn slicer_display_sheet_index(&self, model: &PivotTableModel, sl: &PivotSlicerSpec) -> usize {
        sl.display_sheet
            .and_then(|id| self.wb.sheets.iter().position(|s| s.identity == id))
            .unwrap_or(model.target_sheet)
            .min(self.wb.sheets.len().saturating_sub(1))
    }

    pub(crate) fn open_pivot_report_connections_dialog(&mut self, host_pid: u64, slicer_id: u64) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == host_pid) else {
            return;
        };
        let host = &self.wb.pivots[pidx];
        let Some(sl) = host.options.slicers.iter().find(|s| s.id == slicer_id) else {
            return;
        };
        let cache = connection_slicer(sl.clone()).cache_name;
        let sl_title = sl.title.clone();
        let mut candidates = Vec::new();
        for p in &self.wb.pivots {
            let connected = p.id == host_pid || p.options.slicers.iter().any(|s| s.cache_name == cache);
            // An existing connection is always listed: confirming the dialog must not drop it unseen.
            if !connected && !host.can_share_slicer_cache(p, &self.wb) {
                continue;
            }
            let sh_name = self
                .wb
                .sheets
                .get(p.target_sheet)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            candidates.push((p.id, p.name.clone(), sh_name, connected));
        }
        self.pivot_ui.report_connections_dialog = Some(PivotReportConnectionsDialog {
            host_pivot_id: host_pid,
            slicer_id,
            slicer_title: sl_title,
            candidates,
        });
    }

    pub(crate) fn apply_pivot_report_connections(
        &mut self,
        host_pid: u64,
        slicer_id: u64,
        connected_pids: &[u64],
    ) {
        if self.edit_blocked() {
            return;
        }
        let Some(hidx) = self.wb.pivots.iter().position(|p| p.id == host_pid) else {
            return;
        };
        let Some(sidx) = self.wb.pivots[hidx]
            .options
            .slicers
            .iter()
            .position(|s| s.id == slicer_id)
        else {
            return;
        };
        let compatible_pids: std::collections::HashSet<u64> = self
            .wb
            .pivots
            .iter()
            .filter(|p| {
                p.id == host_pid || self.wb.pivots[hidx].can_share_slicer_cache(p, &self.wb)
            })
            .map(|p| p.id)
            .collect();
        // 原子预检：在修改任何透视表/切片器前，检查宿主及受影响切片器所在表的 EditObjects 权限，
        // 以及宿主透视表和所有新增/更新/断开连接的目标透视表所在表的 PivotTables/锁定权限。
        let host_sl_ref = &self.wb.pivots[hidx].options.slicers[sidx];
        let host_sl = connection_slicer(host_sl_ref.clone());
        let mut obj_sheets: Vec<usize> = vec![self.slicer_display_sheet_index(&self.wb.pivots[hidx], host_sl_ref)];
        let mut affected_pivots: Vec<usize> = vec![hidx];
        for (pidx, p) in self.wb.pivots.iter().enumerate() {
            if p.id == host_pid {
                continue;
            }
            let existing_pos = p.options.slicers.iter().position(|s| s.cache_name == host_sl.cache_name);
            let compatible = compatible_pids.contains(&p.id);
            let will_connect = connected_pids.contains(&p.id) && (compatible || existing_pos.is_some());
            let will_disconnect = !will_connect && existing_pos.is_some();
            if will_connect || will_disconnect {
                affected_pivots.push(pidx);
                if let Some(pos) = existing_pos {
                    obj_sheets.push(self.slicer_display_sheet_index(p, &p.options.slicers[pos]));
                }
            }
        }
        obj_sheets.sort_unstable();
        obj_sheets.dedup();
        for disp_si in obj_sheets {
            if !self.write_preflight_on_op(
                disp_si,
                &[],
                "更新切片器报表连接",
                Some(sheetcore::protection::ProtOp::EditObjects),
            ) {
                return;
            }
        }
        for pidx in affected_pivots {
            if let Err(reason) = self.check_slicer_report_write(&self.wb.pivots[pidx]) {
                self.status = reason;
                return;
            }
        }
        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();

        let shared_cache_key = self.wb.pivots[hidx]
            .imported_cache
            .clone()
            .unwrap_or_else(|| format!("cellan_shared_cache_{}", host_pid));
        self.wb.pivots[hidx].imported_cache = Some(shared_cache_key.clone());
        self.wb.pivots[hidx].options.slicers[sidx] = host_sl.clone();
        self.wb.pivots[hidx].modified = true;

        let active_keep = slicer_active_keep(&self.wb.pivots[hidx], host_sl.col);
        let host_target_sheet = self.wb.pivots[hidx].target_sheet;
        let host_sheet_id = self.wb.sheets.get(host_target_sheet).map(|s| s.identity);
        let mut to_recompute = Vec::new();

        for p in &mut self.wb.pivots {
            if p.id == host_pid {
                continue;
            }
            let existing = p
                .options
                .slicers
                .iter()
                .position(|s| s.cache_name == host_sl.cache_name);
            let compatible = compatible_pids.contains(&p.id);
            if connected_pids.contains(&p.id) && (compatible || existing.is_some()) {
                if compatible {
                    p.imported_cache = Some(shared_cache_key.clone());
                }
                if existing.is_none() {
                    let mut linked = host_sl.clone();
                    linked.id = next_pivot_id();
                    if linked.display_sheet.is_none() {
                        linked.display_sheet = host_sheet_id;
                    }
                    p.options.slicers.push(linked);
                }
                set_slicer_keep_non_intrusive(p, host_sl.col, active_keep.clone());
                p.modified = true;
                to_recompute.push(p.id);
            } else if let Some(pos) = existing {
                p.options.slicers.remove(pos);
                p.options.slicer_filters.remove(&host_sl.col);
                p.modified = true;
                to_recompute.push(p.id);
            }
        }

        let target_sheet = self.wb.pivots[hidx].target_sheet;
        if to_recompute.is_empty() {
            if self.wb.pivots != pivots_before {
                self.commit_pivot_tx(
                    "更新切片器报表连接".to_string(),
                    (self.sheet_idx, self.sel.0, self.sel.1),
                    PivotUndoEdit {
                        relocation: None,
                        target_sheet,
                        inserted_sheets: Vec::new(),
                        linked_charts: Vec::new(),
                        deltas: Vec::new(),
                        col_widths: Vec::new(),
                        pivots_before,
                        pivots_after: self.wb.pivots.clone(),
                        removed_before,
                        removed_after: self.wb.pivots_removed_parts.clone(),
                    },
                );
                if self.pivot_edit_refused() {
                    return;
                }
            }
            self.status = "已更新切片器报表连接".into();
        } else {
            self.refresh_slicer_changes(pivots_before, &to_recompute, "更新切片器报表连接");
        }
    }

    pub(crate) fn draw_pivot_slicer_settings_dialog(&mut self, ctx: &egui::Context) {
        // 连接窗有自己的确定和取消。父窗只暂停绘制，仍持有未提交的标题与样式。
        if self.pivot_ui.report_connections_dialog.is_some() {
            return;
        }
        let Some(mut dlg) = self.pivot_ui.slicer_settings_dialog.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut close_now = false;
        let mut open_connections = false;
        let waiting = self.slicer_edit_pending(dlg.pivot_id, dlg.slicer_id, false);

        let win_title = if dlg.timeline {
            crate::i18n::pick("日程表设置", "Timeline Settings")
        } else {
            crate::i18n::pick("切片器设置", "Slicer Settings")
        };
        let pal = theme::palette();
        ui_kit::window(ctx, win_title, 412.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                // 卡片 1：常规属性（标题与列数）
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("常规设置", "General"),
                    );
                    egui::Grid::new("pivot_slicer_cfg_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(crate::i18n::pick("标题：", "Caption:"));
                            let title_resp = ui_kit::singleline_input(
                                ui,
                                &mut dlg.title,
                                236.0,
                                crate::i18n::pick("输入控件标题", "Enter caption"),
                            );
                            if ui_kit::text_edit_enter_submitted(ui, &title_resp) {
                                apply = true;
                            }
                            ui.end_row();

                            if !dlg.timeline {
                                ui.label(crate::i18n::pick("按钮列数：", "Columns:"));
                                let mut c = dlg.columns.max(1) as f64;
                                if ui_kit::spin(ui, &mut c, 1.0, 6.0, 1.0, 72.0) {
                                    dlg.columns = c.round().clamp(1.0, 6.0) as u8;
                                }
                                ui.end_row();
                            }
                        });
                });

                // 卡片 2：CELLAN 现代主题色板
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("样式配色", "Color Style"),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                        for (i, (zh, en)) in SLICER_STYLE_NAMES.iter().enumerate() {
                            let (acc, _, _, _) = slicer_preset_colors(i as u8, pal);
                            let selected = dlg.style_preset == i as u8;
                            let sel_fg = if pal.theme == theme::AppTheme::HighContrast {
                                pal.on_accent()
                            } else {
                                theme::best_contrast_ink(
                                    acc,
                                    Color32::from_rgb(14, 18, 24),
                                    Color32::WHITE,
                                )
                            };
                            let label = crate::i18n::pick(zh, en);
                            let font = if selected {
                                ui_kit::medium_in(ui.ctx(), 12.0)
                            } else {
                                FontId::proportional(12.0)
                            };
                            let text_w = ui
                                .painter()
                                .layout_no_wrap(label.to_string(), font.clone(), pal.text)
                                .size()
                                .x;
                            let chip_w = (text_w + 26.0).max(66.0);
                            let (chip_r, chip_resp) =
                                ui.allocate_exact_size(Vec2::new(chip_w, 25.0), Sense::click());
                            if chip_resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let fill = if selected {
                                acc
                            } else if chip_resp.hovered() {
                                pal.hover
                            } else {
                                pal.card_bg
                            };
                            let border = if selected {
                                acc
                            } else if chip_resp.hovered() {
                                acc
                            } else {
                                pal.card_border
                            };
                            ui.painter().rect(
                                chip_r,
                                5.0,
                                fill,
                                Stroke::new(if selected { 1.4_f32 } else { 1.0_f32 }, border),
                                egui::StrokeKind::Inside,
                            );
                            let dot_c = Pos2::new(chip_r.left() + 10.0, chip_r.center().y);
                            ui.painter().circle_filled(
                                dot_c,
                                4.0,
                                if selected { sel_fg } else { acc },
                            );
                            ui.painter().text(
                                Pos2::new(chip_r.left() + 19.0, chip_r.center().y),
                                Align2::LEFT_CENTER,
                                label,
                                font,
                                if selected { sel_fg } else { pal.text },
                            );
                            if chip_resp.clicked() {
                                dlg.style_preset = i as u8;
                            }
                        }
                    });
                });

                // 卡片 3：跨透视表报表连接
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("报表连接", "Report Connections"),
                    );
                    ui.label(
                        egui::RichText::new(crate::i18n::pick(
                            "可将此控件联动绑定至多张同源数据透视表。",
                            "Link this control to filter multiple PivotTables sharing the same source.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                    if ui_kit::secondary_button(
                        ui,
                        crate::i18n::pick(
                            "管理报表连接…",
                            "Manage Report Connections…",
                        ),
                    )
                    .clicked()
                    {
                        open_connections = true;
                    }
                });

                if waiting {
                    ui.label(slicer_wait_message());
                }
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                        close_now = true;
                    }
                    if ui_kit::primary_button(ui, crate::i18n::pick("确定", "OK")).clicked() {
                        apply = true;
                    }
                });
            });

        if waiting && (apply || open_connections) {
            self.status = slicer_wait_message().into();
        } else if open_connections {
            self.open_pivot_report_connections_dialog(dlg.pivot_id, dlg.slicer_id);
        } else if apply {
            let _ = self.apply_pivot_slicer_settings(&dlg);
            return;
        }
        if !close_now && open {
            self.pivot_ui.slicer_settings_dialog = Some(dlg);
        }
    }

    pub(crate) fn apply_pivot_slicer_settings(&mut self, dlg: &PivotSlicerSettingsDialog) -> bool {
        if self.edit_blocked() {
            return false;
        }
        if self.slicer_edit_pending(dlg.pivot_id, dlg.slicer_id, false) {
            self.status = slicer_wait_message().into();
            return false;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id) else {
            return false;
        };
        let Some(sidx) = self.wb.pivots[pidx]
            .options
            .slicers
            .iter()
            .position(|s| s.id == dlg.slicer_id)
        else {
            return false;
        };
        let cache = self.wb.pivots[pidx].options.slicers[sidx].cache_name.clone();
        let mut obj_sheets: Vec<usize> = Vec::new();
        for p in &self.wb.pivots {
            for s in &p.options.slicers {
                let same = (p.id == dlg.pivot_id && s.id == dlg.slicer_id)
                    || (!cache.is_empty() && s.cache_name == cache);
                if same {
                    obj_sheets.push(self.slicer_display_sheet_index(p, s));
                }
            }
        }
        obj_sheets.sort_unstable();
        obj_sheets.dedup();
        for disp_si in obj_sheets {
            if !self.write_preflight_on_op(
                disp_si,
                &[],
                "修改切片器设置",
                Some(sheetcore::protection::ProtOp::EditObjects),
            ) {
                return false;
            }
        }
        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let target_sheet = self.wb.pivots[pidx].target_sheet;
        let title = dlg.title.trim().to_string();
        for p in &mut self.wb.pivots {
            for s in &mut p.options.slicers {
                let same = (p.id == dlg.pivot_id && s.id == dlg.slicer_id)
                    || (!cache.is_empty() && s.cache_name == cache);
                if same {
                    if !title.is_empty() {
                        s.title = title.clone();
                    }
                    s.columns = dlg.columns.clamp(1, 6);
                    s.style_preset = dlg.style_preset.min(5);
                    p.modified = true;
                }
            }
        }
        if self.wb.pivots != pivots_before {
            self.commit_pivot_tx(
                "修改切片器设置".to_string(),
                (self.sheet_idx, self.sel.0, self.sel.1),
                PivotUndoEdit {
                    relocation: None,
                    target_sheet,
                    inserted_sheets: Vec::new(),
                    linked_charts: Vec::new(),
                    deltas: Vec::new(),
                    col_widths: Vec::new(),
                    pivots_before,
                    pivots_after: self.wb.pivots.clone(),
                    removed_before,
                    removed_after: self.wb.pivots_removed_parts.clone(),
                },
            );
            return !self.pivot_edit_refused();
        }
        false
    }

    pub(crate) fn draw_pivot_report_connections_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.report_connections_dialog.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut close_now = false;

        let mut waiting = self.slicer_edit_pending(dlg.host_pivot_id, dlg.slicer_id, true);
        let rc_title = if crate::i18n::is_en() {
            format!("Report Connections ({})", dlg.slicer_title)
        } else {
            format!("报表连接（{}）", dlg.slicer_title)
        };
        let pal = theme::palette();
        ui_kit::window(ctx, &rc_title, 440.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("同源数据透视表", "Connected PivotTables"),
                    );
                    ui.label(
                        egui::RichText::new(crate::i18n::pick(
                            "勾选要由该切片器/日程表联动筛选的同源数据透视表：",
                            "Select PivotTables with the same data source to connect:",
                        ))
                        .size(12.0)
                        .color(pal.text_weak),
                    );
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        let list_w = ui.available_width().max(120.0);
                        ui.set_min_width(list_w);
                        ui.set_max_width(list_w);
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("prc_pivots_list")
                            .max_height(180.0)
                            .min_scrolled_height(120.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.spacing_mut().item_spacing.y = 2.0;
                                if dlg.candidates.is_empty() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick(
                                            "暂无可连接的同源数据透视表",
                                            "No PivotTables with the same data source available",
                                        ))
                                        .size(12.0)
                                        .color(pal.text_weak),
                                    );
                                }
                                for (pid, pname, sh_name, checked) in &mut dlg.candidates {
                                    let is_host = *pid == dlg.host_pivot_id;
                                    let row_lbl = if crate::i18n::is_en() {
                                        format!(
                                            "{pname} (Sheet: {sh_name}){}",
                                            if is_host { " [Host]" } else { "" }
                                        )
                                    } else {
                                        format!(
                                            "{pname}（工作表：{sh_name}）{}",
                                            if is_host { " [宿主]" } else { "" }
                                        )
                                    };
                                    let row_w = ui.available_width().max(120.0);
                                    let resp = ui_kit::check_row(ui, &row_lbl, *checked, !is_host, row_w);
                                    if !is_host && resp.clicked() {
                                        *checked = !*checked;
                                    }
                                    waiting |= *checked && self.pivot_definition_pending(*pid);
                                }
                            });
                    });
                });

                if waiting {
                    ui.label(slicer_wait_message());
                }
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                        close_now = true;
                    }
                    if ui_kit::primary_button(ui, crate::i18n::pick("确定", "OK")).clicked() {
                        apply = true;
                    }
                });
            });

        if waiting && apply {
            self.status = slicer_wait_message().into();
        } else if apply {
            let chosen: Vec<u64> = dlg
                .candidates
                .iter()
                .filter_map(|(pid, _, _, c)| (*c).then_some(*pid))
                .collect();
            self.apply_pivot_report_connections(dlg.host_pivot_id, dlg.slicer_id, &chosen);
            return;
        }
        if !close_now && open {
            self.pivot_ui.report_connections_dialog = Some(dlg);
        }
    }

    /// 按 `(pivot_id, slicer_id)` + `items` `Arc` 身份 + `date_system` + 语言 + 粒度缓存日程表分桶，
    /// 命中时 O(1) 返回 `Arc<[TimelineBucket]>`，消除每帧重复解析日期、排序与重复建桶。
    pub(crate) fn timeline_buckets_for_slicer(
        &mut self,
        pid: u64,
        slicer_id: u64,
        items: &std::sync::Arc<[sheetcore::pivot_engine::DistinctFieldItem]>,
        level: u8,
    ) -> std::sync::Arc<[TimelineBucket]> {
        let lvl = (level.min(3)) as usize;
        let is_1904 = self.wb.date_system.is_1904();
        let is_en = crate::i18n::is_en();
        let cache_key = (pid, slicer_id);
        let entry_valid = self.pivot_ui.timeline_cache.get(&cache_key).is_some_and(|e| {
            std::sync::Arc::ptr_eq(&e.items, items)
                && e.is_1904 == is_1904
                && e.is_en == is_en
        });
        if !entry_valid {
            if self.pivot_ui.timeline_cache.len() >= 64 {
                self.pivot_ui.timeline_cache.clear();
            }
            let sorted_dates = parse_sorted_timeline_dates(items, self.wb.date_system);
            self.pivot_ui.timeline_cache.insert(
                cache_key,
                TimelineCacheEntry {
                    items: std::sync::Arc::clone(items),
                    is_1904,
                    is_en,
                    sorted_dates,
                    buckets_by_level: [None, None, None, None],
                },
            );
        }
        let entry = self
            .pivot_ui
            .timeline_cache
            .get_mut(&cache_key)
            .expect("timeline cache entry inserted above");
        if let Some(cached) = &entry.buckets_by_level[lvl] {
            return std::sync::Arc::clone(cached);
        }
        let built: std::sync::Arc<[TimelineBucket]> =
            std::sync::Arc::from(build_timeline_buckets(&entry.sorted_dates, lvl as u8));
        entry.buckets_by_level[lvl] = Some(std::sync::Arc::clone(&built));
        self.pivot_ui.timeline_bucket_builds = self.pivot_ui.timeline_bucket_builds.saturating_add(1);
        built
    }

    fn cached_slicer_keep(
        &mut self,
        pid: u64,
        slicer_id: u64,
        pidx: usize,
        col: u32,
    ) -> Option<std::sync::Arc<CachedSlicerKeep>> {
        let keep = slicer_active_keep_slice(&self.wb.pivots[pidx], col);
        if keep.is_empty() {
            return None;
        }
        let ptr = keep.as_ptr() as usize;
        let len = keep.len();
        let fp = slicer_keep_sample_fp(keep);
        let key = (pid, slicer_id);
        if let Some(entry) = self.pivot_ui.slicer_keep_cache.get(&key)
            && entry.doc_uid == self.doc_uid
            && entry.doc_gen == self.doc_gen
            && entry.slice_ptr == ptr
            && entry.slice_len == len
            && entry.sample_fp == fp
        {
            return Some(std::sync::Arc::clone(entry));
        }
        let mut exact: HashSet<String> = HashSet::with_capacity(len);
        let mut has_ambiguous = false;
        const PIVOT_KEY_PREFIX: &str = "\u{e000}pt:";
        let is_legacy_ambiguous = |key: &str| -> bool {
            if let Some(rest) = key.strip_prefix(PIVOT_KEY_PREFIX)
                && let Some(&tag) = rest.as_bytes().first()
                && matches!(tag, b's' | b'b' | b'n' | b'g' | b'd' | b'e' | b'm')
            {
                return tag == b'n';
            }
            // Any untagged legacy key (e.g. "East" / "华东") can match tagged actual keys
            // (e.g. "\u{e000}pt:sEast") via `sheetcore::pivot::member_matches`.
            true
        };
        for s in keep {
            if is_legacy_ambiguous(s) {
                has_ambiguous = true;
            }
            exact.insert(s.clone());
        }
        let built = std::sync::Arc::new(CachedSlicerKeep {
            doc_uid: self.doc_uid,
            doc_gen: self.doc_gen,
            slice_ptr: ptr,
            slice_len: len,
            sample_fp: fp,
            exact: std::sync::Arc::new(exact),
            has_ambiguous,
        });
        if self.pivot_ui.slicer_keep_cache.len() >= 128 {
            self.pivot_ui.slicer_keep_cache.clear();
        }
        self.pivot_ui
            .slicer_keep_cache
            .insert(key, std::sync::Arc::clone(&built));
        Some(built)
    }

    pub(crate) fn draw_modern_pivot_slicers(&mut self, ctx: &egui::Context) {
        self.poll_bg_distinct_items();
        let sheet_idx = self.sheet_idx;
        let sheet_identity = self.wb.sheet(sheet_idx).identity;
        // 悬浮在网格上的切片器/日程表跟随纸面语义：Dark + 白纸网格模式下渲染为浅色卡片
        let pal = self.effective_grid_palette().canvas_ui_palette();
        let blocked = self.is_edit_blocked()
            || self.chrome.dialog_modal
            || ui_kit::is_dialog_blocking(ctx);
        let can_edit_objects = self
            .wb
            .sheet(sheet_idx)
            .protection
            .as_ref()
            .is_none_or(|p| p.can(sheetcore::protection::ProtOp::EditObjects));
        self.advance_slicer_drag(ctx, blocked || !can_edit_objects);
        let mut pending_reports = HashSet::new();
        let mut pending_caches = HashSet::new();
        for p in self.pending_slicer_reports() {
            pending_reports.insert(p.id);
            for sl in &p.options.slicers {
                if !sl.cache_name.is_empty() {
                    pending_caches.insert(sl.cache_name.clone());
                }
            }
        }
        let mut to_refresh: Vec<(u64, u32, Vec<String>, Option<Option<(String, String)>>)> =
            Vec::new();
        let mut drawn: HashSet<(String, String)> = HashSet::new();
        let mut remove_slicer: Option<(u64, u64, String)> = None;
        let mut new_level: Option<(u64, u64, u8)> = None;
        let mut open_settings: Option<PivotSlicerSettingsDialog> = None;

        // 网格坐标锚点（无网格信息时如无头测试回退到 1:1 屏幕坐标）
        let grid_anchor = self.pivot_ui.last_grid_origin;
        let mut rendered_slicer_rows = 0usize;
        let mut rendered_timeline_tiles = 0usize;

        for pidx in 0..self.wb.pivots.len() {
            let n_slicers = self.wb.pivots[pidx].options.slicers.len();
            if n_slicers == 0 {
                continue;
            }
            let pid = self.wb.pivots[pidx].id;
            let pending = pending_reports.contains(&pid);
            let pivot_target_sheet = self.wb.pivots[pidx].target_sheet;

            for si in 0..n_slicers {
                // 先借用判断当前表与视口可见性，对其他表或屏外切片器零克隆跳过。
                let (screen_pos, scale, card_size) = {
                    let sl_ref = &self.wb.pivots[pidx].options.slicers[si];
                    if !sl_ref
                        .display_sheet
                        .map_or(pivot_target_sheet == sheet_idx, |id| id == sheet_identity)
                    {
                        continue;
                    }
                    let bounds = self.pivot_ui.slicer_drag_before.as_ref()
                        .filter(|d| d.pid == pid && d.sid == sl_ref.id)
                        .map_or_else(|| SlicerBounds::of(sl_ref), |d| d.preview);
                    let card = bounds.card_size(sl_ref.timeline);
                    let [x, y] = bounds.pos;
                    let (sp, sc, visible) = if let Some((ox, oy, sc, vis)) = grid_anchor {
                        let sc = sc.max(0.25);
                        let sp = Pos2::new(ox + x * sc, oy + y * sc);
                        // Only the anchor is in sheet units. The area and its 1 px
                        // frame on each side are drawn in screen points at all zooms.
                        let card_rect = Rect::from_min_size(sp, card + Vec2::splat(2.0));
                        (sp, sc, card_rect.intersects(vis))
                    } else {
                        (Pos2::new(x, y), 1.0_f32, true)
                    };
                    if !visible {
                        continue;
                    }
                    if !sl_ref.cache_name.is_empty()
                        && !drawn.insert((sl_ref.native_name.clone(), sl_ref.cache_name.clone()))
                    {
                        continue;
                    }
                    (sp, sc, card)
                };

                let mut sl = self.wb.pivots[pidx].options.slicers[si].clone();
                // 避免独立的对象历史捕获暂存报表。筛选（含清除）仍走原来的合并刷新。
                let waiting = pending || pending_caches.contains(sl.cache_name.as_str());
                let obj_blocked = blocked || !can_edit_objects || waiting;
                let src_si = self.source_sheet_index_of(&self.wb.pivots[pidx]);
                let src_rect = self.wb.pivots[pidx].spec.source;
                let slicer_items = self.distinct_items_for_slicer(
                    ctx,
                    src_si,
                    src_rect,
                    sl.col,
                    &GroupBy::None,
                );
                let items = slicer_items.items;
                let items_loading = slicer_items.loading;
                let items_stale = slicer_items.stale;
                let timeline_buckets = if sl.timeline && !(items_loading && items.is_empty()) {
                    Some(self.timeline_buckets_for_slicer(
                        pid,
                        sl.id,
                        &items,
                        sl.timeline_level.min(3),
                    ))
                } else {
                    None
                };
                let cached_keep = self.cached_slicer_keep(pid, sl.id, pidx, sl.col);
                let is_filtered = cached_keep.is_some();
                let (accent, hdr_bg, active_fill, active_fg) =
                    slicer_preset_colors(sl.style_preset, pal);

                let area_id = egui::Id::new(("modern_slicer", pid, sl.id));
                let mut new_keep: Option<(Vec<String>, Option<Option<(String, String)>>)> = None;
                let mut start_resize = None;
                let (card_w, card_h) = (card_size.x, card_size.y);

                let area_resp = egui::Area::new(area_id)
                    .order(egui::Order::Middle)
                    .fixed_pos(screen_pos)
                    .constrain(grid_anchor.is_none())
                    .show(ctx, |ui| {
                        if let Some((_, _, _, vis)) = grid_anchor {
                            ui.set_clip_rect(vis);
                        }
                        let card_border = if pal.theme == theme::AppTheme::HighContrast {
                            pal.card_border
                        } else {
                            accent.gamma_multiply(0.55)
                        };
                        egui::Frame::NONE
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, card_border))
                            .corner_radius(7.0)
                            .shadow(ui_kit::card_shadow(pal, 8, 2))
                            .inner_margin(egui::Margin::same(0))
                            .show(ui, |ui| {
                                ui.set_width(card_w);
                                // 拖拽标题条
                                let (trect, tresp) = ui.allocate_exact_size(
                                    Vec2::new(card_w, 28.0),
                                    if obj_blocked {
                                        Sense::hover()
                                    } else {
                                        Sense::click_and_drag()
                                    },
                                );
                                if waiting {
                                    tresp.clone().on_hover_text(slicer_wait_message());
                                }
                                ui.painter().rect_filled(
                                    trect,
                                    egui::CornerRadius {
                                        nw: 7,
                                        ne: 7,
                                        sw: 0,
                                        se: 0,
                                    },
                                    hdr_bg,
                                );
                                // 右上角操作区：关闭 | 设置 | 清除(若有) | 多选(切片器)
                                let mut right_cursor = trect.right() - 4.0;
                                // 关闭按钮（矢量图标）
                                let x_rect = Rect::from_min_max(
                                    Pos2::new(right_cursor - 20.0, trect.top() + 4.0),
                                    Pos2::new(right_cursor, trect.bottom() - 4.0),
                                );
                                right_cursor = x_rect.left() - 2.0;
                                let x_resp = ui.interact(
                                    x_rect,
                                    area_id.with("x"),
                                    if obj_blocked { Sense::hover() } else { Sense::click() },
                                );
                                if !obj_blocked && x_resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(x_rect, 4.0, pal.hover);
                                }
                                if !obj_blocked
                                    && x_resp
                                        .on_hover_text(crate::i18n::pick(
                                            "删除此控件",
                                            "Delete this control",
                                        ))
                                        .clicked()
                                {
                                    remove_slicer = Some((pid, sl.id, sl.cache_name.clone()));
                                }
                                crate::ui_icons::draw_mono(
                                    ui.painter(),
                                    x_rect.shrink(3.0),
                                    crate::ui_icons::Icon::Close,
                                    pal.text_weak,
                                );

                                // 设置按钮（矢量齿轮图标）
                                let cfg_rect = Rect::from_min_max(
                                    Pos2::new(right_cursor - 20.0, trect.top() + 4.0),
                                    Pos2::new(right_cursor, trect.bottom() - 4.0),
                                );
                                right_cursor = cfg_rect.left() - 2.0;
                                let cfg_resp = ui.interact(
                                    cfg_rect,
                                    area_id.with("cfg"),
                                    if obj_blocked { Sense::hover() } else { Sense::click() },
                                );
                                if !obj_blocked && cfg_resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(cfg_rect, 4.0, pal.hover);
                                }
                                if !obj_blocked
                                    && cfg_resp
                                        .on_hover_text(crate::i18n::pick(
                                            "设置标题、列数、配色与报表连接…",
                                            "Caption, columns, style, and report connections…",
                                        ))
                                        .clicked()
                                {
                                    open_settings = Some(PivotSlicerSettingsDialog {
                                        pivot_id: pid,
                                        slicer_id: sl.id,
                                        title: sl.title.clone(),
                                        columns: sl.columns.max(1),
                                        style_preset: sl.style_preset,
                                        timeline: sl.timeline,
                                    });
                                }
                                crate::ui_icons::draw_mono(
                                    ui.painter(),
                                    cfg_rect.shrink(3.5),
                                    crate::ui_icons::Icon::PivotOptions,
                                    pal.text_weak,
                                );

                                // 清除筛选按钮
                                if is_filtered {
                                    let clr_w = if crate::i18n::is_en() { 36.0 } else { 30.0 };
                                    let clr_rect = Rect::from_min_max(
                                        Pos2::new(right_cursor - clr_w, trect.top() + 4.0),
                                        Pos2::new(right_cursor, trect.bottom() - 4.0),
                                    );
                                    right_cursor = clr_rect.left() - 2.0;
                                    let clr_resp = ui.interact(
                                        clr_rect,
                                        area_id.with("clr"),
                                        if blocked { Sense::hover() } else { Sense::click() },
                                    );
                                    if !blocked && clr_resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        ui.painter().rect_filled(clr_rect, 4.0, pal.hover);
                                    }
                                    if !blocked
                                        && clr_resp
                                            .on_hover_text(crate::i18n::pick(
                                                "清除此筛选",
                                                "Clear Filter",
                                            ))
                                            .clicked()
                                    {
                                        new_keep = Some((Vec::new(), Some(None)));
                                    }
                                    ui.painter().text(
                                        clr_rect.center(),
                                        Align2::CENTER_CENTER,
                                        crate::i18n::pick("清除", "Clear"),
                                        ui_kit::medium_in(ui.ctx(), 11.0),
                                        accent,
                                    );
                                }

                                // 切片器标题栏「多选」切换按钮
                                if !sl.timeline {
                                    let ms_w = if crate::i18n::is_en() { 36.0 } else { 32.0 };
                                    let ms_rect = Rect::from_min_max(
                                        Pos2::new(right_cursor - ms_w, trect.top() + 4.0),
                                        Pos2::new(right_cursor, trect.bottom() - 4.0),
                                    );
                                    right_cursor = ms_rect.left() - 4.0;
                                    let ms_resp = ui.interact(
                                        ms_rect,
                                        area_id.with("multi"),
                                        if obj_blocked { Sense::hover() } else { Sense::click() },
                                    );
                                    if sl.multi_select {
                                        ui.painter().rect_filled(ms_rect, 3.0, active_fill);
                                        ui.painter().rect_stroke(
                                            ms_rect,
                                            3.0,
                                            Stroke::new(1.0_f32, accent),
                                            egui::StrokeKind::Inside,
                                        );
                                    } else if !obj_blocked && ms_resp.hovered() {
                                        ui.painter().rect_filled(ms_rect, 3.0, pal.hover);
                                    }
                                    if !obj_blocked && ms_resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if !obj_blocked
                                        && ms_resp
                                            .on_hover_text(crate::i18n::pick(
                                                "切换多选模式（Alt+S）",
                                                "Toggle Multi-Select (Alt+S)",
                                            ))
                                            .clicked()
                                    {
                                        sl.multi_select = !sl.multi_select;
                                    }
                                    ui.painter().text(
                                        ms_rect.center(),
                                        Align2::CENTER_CENTER,
                                        crate::i18n::pick("多选", "Multi"),
                                        if sl.multi_select {
                                            ui_kit::medium_in(ui.ctx(), 11.0)
                                        } else {
                                            FontId::proportional(11.0)
                                        },
                                        if sl.multi_select {
                                            active_fg
                                        } else {
                                            pal.text_weak
                                        },
                                    );
                                }

                                let title_max_w = (right_cursor - (trect.left() + 10.0)).max(24.0);
                                let mut title_job = egui::text::LayoutJob::simple_singleline(
                                    sl.title.clone(),
                                    ui_kit::medium_in(ui.ctx(), 12.0),
                                    pal.text,
                                );
                                title_job.wrap =
                                    egui::text::TextWrapping::truncate_at_width(title_max_w);
                                let title_g = ui.painter().layout_job(title_job);
                                let title_pos = Pos2::new(
                                    trect.left() + 10.0,
                                    trect.center().y - title_g.size().y * 0.5,
                                );
                                ui.painter().galley(title_pos, title_g, pal.text);
                                if tresp.drag_started_by(egui::PointerButton::Primary) && !obj_blocked {
                                    start_resize = Some(false);
                                }

                                // 内容体
                                let body_h = (card_h - 44.0).max(70.0);
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        if items_loading && items.is_empty() {
                                            ui.label(
                                                egui::RichText::new(if sl.timeline {
                                                    crate::i18n::pick(
                                                        "正在加载时间线…",
                                                        "Loading timeline…",
                                                    )
                                                } else {
                                                    crate::i18n::pick(
                                                        "正在加载筛选项…",
                                                        "Loading items…",
                                                    )
                                                })
                                                .size(12.0)
                                                .color(pal.text_weak),
                                            );
                                            return;
                                        }
                                        if items_loading && items_stale {
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick(
                                                    "正在更新…",
                                                    "Updating…",
                                                ))
                                                .size(11.0)
                                                .color(pal.text_weak),
                                            );
                                        }
                                        if sl.timeline {
                                            // ===== 可视化日历周期条日程表（缓存分桶 + 单次选区扫描 + 横向瓦片虚拟化） =====
                                            let cur_lvl = sl.timeline_level.min(3);
                                            let buckets: &[TimelineBucket] = timeline_buckets
                                                .as_deref()
                                                .unwrap_or(&[]);
                                            let sel_bounds = timeline_selected_bounds_cached(
                                                buckets,
                                                cached_keep.as_deref(),
                                                is_filtered,
                                            );
                                            let range_text = if !is_filtered || buckets.is_empty() {
                                                crate::i18n::pick("全部期间", "All Periods")
                                                    .to_string()
                                            } else if let Some((lo, hi)) = sel_bounds {
                                                let a = &buckets[lo];
                                                let b = &buckets[hi];
                                                if lo == hi {
                                                    format!("{}{}", a.group_header, a.label)
                                                } else {
                                                    format!(
                                                        "{}{} – {}{}",
                                                        a.group_header,
                                                        a.label,
                                                        b.group_header,
                                                        b.label
                                                    )
                                                }
                                            } else {
                                                crate::i18n::pick("未选期间", "No Period")
                                                    .to_string()
                                            };
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(range_text)
                                                        .size(11.0)
                                                        .strong()
                                                        .color(accent),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        let mut lvl = cur_lvl;
                                                        ui.add_enabled_ui(!obj_blocked, |ui| {
                                                            let lvl_opts = [
                                                                (0u8, crate::i18n::pick("年", "Year")),
                                                                (1, crate::i18n::pick("季度", "Quarter")),
                                                                (2, crate::i18n::pick("月", "Month")),
                                                                (3, crate::i18n::pick("日", "Day")),
                                                            ];
                                                            if ui_kit::combo_box(
                                                                ui,
                                                                area_id.with("tl_lvl"),
                                                                &mut lvl,
                                                                &lvl_opts,
                                                                if crate::i18n::is_en() {
                                                                    76.0
                                                                } else {
                                                                    68.0
                                                                },
                                                            ) {
                                                                new_level = Some((pid, sl.id, lvl));
                                                                ui.ctx().request_repaint();
                                                            }
                                                        });
                                                    },
                                                );
                                            });
                                            ui.add_space(4.0);
                                            if buckets.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick(
                                                        "（无有效日期）",
                                                        "(No valid dates)",
                                                    ))
                                                    .weak(),
                                                );
                                                return;
                                            }
                                            let (cur_lo, cur_hi) =
                                                sel_bounds.unwrap_or((0, buckets.len() - 1));
                                            let shift = ui.input(|i| i.modifiers.shift);

                                            let apply_bucket_range =
                                                |lo: usize,
                                                 hi: usize,
                                                 buckets: &[TimelineBucket]|
                                                 -> (Vec<String>, Option<Option<(String, String)>>) {
                                                    let lo = lo.min(buckets.len() - 1);
                                                    let hi = hi.min(buckets.len() - 1).max(lo);
                                                    if lo == 0 && hi + 1 == buckets.len() {
                                                        (Vec::new(), Some(None))
                                                    } else {
                                                        let keys: Vec<String> = buckets[lo..=hi]
                                                            .iter()
                                                            .flat_map(|b| b.keys.iter().cloned())
                                                            .collect();
                                                        let rng = (
                                                            buckets[lo].start_iso.clone(),
                                                            buckets[hi].end_iso.clone(),
                                                        );
                                                        (keys, Some(Some(rng)))
                                                    }
                                                };

                                            // 横向可滚动周期瓦片条（视口虚拟化：仅布局可见区间 [first..last]）
                                            const TL_TILE_W: f32 = 44.0;
                                            const TL_TILE_H: f32 = 26.0;
                                            const TL_TILE_GAP: f32 = 3.0;
                                            const TL_HDR_H: f32 = 16.0;
                                            const TL_COL_H: f32 = TL_HDR_H + 2.0 + TL_TILE_H;
                                            let tile_step = TL_TILE_W + TL_TILE_GAP;
                                            egui::ScrollArea::horizontal()
                                                .id_salt(area_id.with("tl_strip"))
                                                .auto_shrink([false, false])
                                                .max_height((body_h - 32.0).max(TL_COL_H + 6.0))
                                                .show_viewport(ui, |ui, viewport| {
                                                    let vis_range = visible_timeline_tile_range(
                                                        buckets.len(),
                                                        viewport.min.x,
                                                        viewport.max.x,
                                                        TL_TILE_W,
                                                        TL_TILE_GAP,
                                                    );
                                                    rendered_timeline_tiles += vis_range.len();
                                                    let lead_w = vis_range.start as f32 * tile_step;
                                                    let trail_w = buckets
                                                        .len()
                                                        .saturating_sub(vis_range.end)
                                                        as f32
                                                        * tile_step;
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 0.0;
                                                        if lead_w > 0.0 {
                                                            ui.allocate_exact_size(
                                                                Vec2::new(lead_w, TL_COL_H),
                                                                Sense::hover(),
                                                            );
                                                        }
                                                        for bi in vis_range.clone() {
                                                            let b = &buckets[bi];
                                                            let active = bi >= cur_lo && bi <= cur_hi;
                                                            let show_grp = bi == vis_range.start
                                                                || b.group_header
                                                                    != buckets[bi - 1].group_header;
                                                            let grp_txt = if show_grp {
                                                                b.group_header.as_str()
                                                            } else {
                                                                ""
                                                            };
                                                            ui.push_id(bi, |ui| {
                                                                ui.allocate_ui_with_layout(
                                                                    Vec2::new(TL_TILE_W, TL_COL_H),
                                                                    egui::Layout::top_down(
                                                                        egui::Align::LEFT,
                                                                    ),
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .y = 0.0;
                                                                        let (hdr_rect, _) = ui
                                                                            .allocate_exact_size(
                                                                                Vec2::new(
                                                                                    TL_TILE_W,
                                                                                    TL_HDR_H,
                                                                                ),
                                                                                Sense::hover(),
                                                                            );
                                                                        if !grp_txt.is_empty() {
                                                                            ui.painter().text(
                                                                                Pos2::new(
                                                                                    hdr_rect.left(),
                                                                                    hdr_rect
                                                                                        .center()
                                                                                        .y,
                                                                                ),
                                                                                Align2::LEFT_CENTER,
                                                                                grp_txt,
                                                                                FontId::proportional(
                                                                                    11.0,
                                                                                ),
                                                                                pal.text_weak,
                                                                            );
                                                                        }
                                                                        ui.add_space(2.0);
                                                                        let tile_fill = if active {
                                                                            accent
                                                                        } else {
                                                                            pal.surface_subtle()
                                                                        };
                                                                        let tile_fg = if active {
                                                                            if pal.theme
                                                                                == theme::AppTheme::HighContrast
                                                                            {
                                                                                pal.on_accent()
                                                                            } else {
                                                                                theme::best_contrast_ink(
                                                                                    accent,
                                                                                    Color32::from_rgb(
                                                                                        12, 18, 24,
                                                                                    ),
                                                                                    Color32::WHITE,
                                                                                )
                                                                            }
                                                                        } else {
                                                                            pal.text
                                                                        };
                                                                        let r = ui
                                                                            .add_enabled_ui(
                                                                                !blocked,
                                                                                |ui| {
                                                                                    ui_kit::tile_button(
                                                                                        ui,
                                                                                        egui::RichText::new(
                                                                                            &b.label,
                                                                                        )
                                                                                        .size(11.0)
                                                                                        .color(
                                                                                            tile_fg,
                                                                                        ),
                                                                                        [
                                                                                            TL_TILE_W,
                                                                                            TL_TILE_H,
                                                                                        ],
                                                                                        tile_fill,
                                                                                        Stroke::new(
                                                                                            1.0_f32,
                                                                                            if active {
                                                                                                accent
                                                                                            } else {
                                                                                                pal.card_border
                                                                                            },
                                                                                        ),
                                                                                    )
                                                                                },
                                                                            )
                                                                            .inner;
                                                                        if r.on_hover_text(if crate::i18n::is_en() {
                                                                            format!(
                                                                                "{}{} (Click to select; Shift+Click to extend range)",
                                                                                b.group_header,
                                                                                b.label
                                                                            )
                                                                        } else {
                                                                            format!(
                                                                                "{}{}（单击选中；Shift+单击扩展区间）",
                                                                                b.group_header,
                                                                                b.label
                                                                            )
                                                                        })
                                                                        .clicked()
                                                                        {
                                                                            if shift && is_filtered {
                                                                                let nlo =
                                                                                    cur_lo.min(bi);
                                                                                let nhi =
                                                                                    cur_hi.max(bi);
                                                                                new_keep = Some(
                                                                                    apply_bucket_range(
                                                                                        nlo, nhi,
                                                                                        buckets,
                                                                                    ),
                                                                                );
                                                                            } else if is_filtered
                                                                                && cur_lo == bi
                                                                                && cur_hi == bi
                                                                            {
                                                                                new_keep = Some((
                                                                                    Vec::new(),
                                                                                    Some(None),
                                                                                ));
                                                                            } else {
                                                                                new_keep = Some(
                                                                                    apply_bucket_range(
                                                                                        bi, bi,
                                                                                        buckets,
                                                                                    ),
                                                                                );
                                                                            }
                                                                        }
                                                                    },
                                                                );
                                                            });
                                                            if bi + 1 < vis_range.end {
                                                                ui.add_space(TL_TILE_GAP);
                                                            }
                                                        }
                                                        if trail_w > 0.0 {
                                                            ui.allocate_exact_size(
                                                                Vec2::new(trail_w, TL_COL_H),
                                                                Sense::hover(),
                                                            );
                                                        }
                                                    });
                                                });
                                            // 首尾范围微调栏（模拟起止手柄）
                                            if buckets.len() > 1 {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                                    let pick = crate::i18n::pick;
                                                    for (enabled, label, tip, lo, hi) in [
                                                        (
                                                            cur_lo > 0,
                                                            pick("向左扩展", "Expand Start"),
                                                            pick("起始期间向左扩展 1 格", "Extend start period earlier by 1 unit"),
                                                            cur_lo.saturating_sub(1),
                                                            cur_hi,
                                                        ),
                                                        (
                                                            cur_lo < cur_hi,
                                                            pick("收窄起点", "Trim Start"),
                                                            pick("起始期间向右收窄 1 格", "Trim start period later by 1 unit"),
                                                            cur_lo + 1,
                                                            cur_hi,
                                                        ),
                                                        (
                                                            cur_hi > cur_lo,
                                                            pick("收窄终点", "Trim End"),
                                                            pick("结束期间向左收窄 1 格", "Trim end period earlier by 1 unit"),
                                                            cur_lo,
                                                            cur_hi.saturating_sub(1),
                                                        ),
                                                        (
                                                            cur_hi + 1 < buckets.len(),
                                                            pick("向右扩展", "Expand End"),
                                                            pick("结束期间向右扩展 1 格", "Extend end period later by 1 unit"),
                                                            cur_lo,
                                                            cur_hi + 1,
                                                        ),
                                                    ] {
                                                        if ui
                                                            .add_enabled_ui(!blocked && enabled, |ui| {
                                                                ui_kit::small_action(ui, egui::RichText::new(label).size(11.0))
                                                            })
                                                            .inner
                                                            .on_hover_text(tip)
                                                            .clicked()
                                                        {
                                                            new_keep = Some(apply_bucket_range(lo, hi, buckets));
                                                        }
                                                    }
                                                });
                                            }
                                            return;
                                        }

                                        // ===== 多列按钮切片器网格（虚拟化仅布局可见行） =====
                                        let max_fit_cols =
                                            ((card_w - 16.0 + 5.0) / 53.0).floor().max(1.0) as usize;
                                        let cols_n = (sl.columns as usize)
                                            .clamp(1, 6)
                                            .min(max_fit_cols);
                                        let btn_w = ((card_w - 16.0 - (cols_n as f32 - 1.0) * 5.0)
                                            / cols_n as f32)
                                            .max(48.0);
                                        let multi = sl.multi_select
                                            || ui.input(|i| i.modifiers.command);
                                        let num_rows = items.len().div_ceil(cols_n);
                                        const SLICER_BTN_H: f32 = 24.0;
                                        ui.scope(|ui| {
                                            ui.spacing_mut().item_spacing.y = 4.0;
                                            egui::ScrollArea::vertical()
                                                .id_salt(area_id.with("sc"))
                                                .max_height(body_h)
                                                .auto_shrink([false, false])
                                                .show_rows(
                                                    ui,
                                                    SLICER_BTN_H,
                                                    num_rows,
                                                    |ui, row_range| {
                                                        rendered_slicer_rows += row_range.len();
                                                        for row_idx in row_range {
                                                            let start = row_idx * cols_n;
                                                            let end =
                                                                (start + cols_n).min(items.len());
                                                            let chunk = &items[start..end];
                                                            ui.push_id(row_idx, |ui| {
                                                                ui.horizontal(|ui| {
                                                                    ui.set_height(SLICER_BTN_H);
                                                                    ui.spacing_mut()
                                                                        .item_spacing
                                                                        .x = 5.0;
                                                                    for it in chunk {
                                                                        let active = cached_keep
                                                                            .as_deref()
                                                                            .is_none_or(|ck| ck.matches(&it.key));
                                                                        let fill = if active {
                                                                            active_fill
                                                                        } else {
                                                                            pal.surface_subtle()
                                                                        };
                                                                        let stroke = if active {
                                                                            Stroke::new(
                                                                                1.0_f32, accent,
                                                                            )
                                                                        } else {
                                                                            Stroke::new(
                                                                                1.0_f32,
                                                                                pal.card_border,
                                                                            )
                                                                        };
                                                                        let fg = if active {
                                                                            active_fg
                                                                        } else {
                                                                            pal.text_weak
                                                                        };
                                                                        let btn_resp = ui
                                                                            .add_enabled_ui(!blocked, |ui| {
                                                                                ui_kit::tile_button(
                                                                                    ui,
                                                                                    egui::RichText::new(&it.label)
                                                                                        .size(12.0)
                                                                                        .color(fg),
                                                                                    [btn_w, SLICER_BTN_H],
                                                                                    fill,
                                                                                    stroke,
                                                                                )
                                                                            })
                                                                            .inner;
                                                                        if btn_resp
                                                                            .on_hover_ui(|ui| {
                                                                                ui.label(if crate::i18n::is_en() {
                                                                                    format!(
                                                                                        "{} (Click to filter; enable Multi or hold Ctrl to multi-select)",
                                                                                        it.label
                                                                                    )
                                                                                } else {
                                                                                    format!(
                                                                                        "{}（单击筛选；开启「多选」或按住 Ctrl 可多选）",
                                                                                        it.label
                                                                                    )
                                                                                });
                                                                            })
                                                                            .clicked()
                                                                        {
                                                                            let saved_refs: HashSet<&str> = cached_keep
                                                                                .as_deref()
                                                                                .map(|ck| {
                                                                                    ck.exact
                                                                                        .iter()
                                                                                        .map(String::as_str)
                                                                                        .collect()
                                                                                })
                                                                                .unwrap_or_default();
                                                                            new_keep = Some((
                                                                                grid_filter::slicer_click_selection(
                                                                                    &items,
                                                                                    &saved_refs,
                                                                                    &it.key,
                                                                                    multi,
                                                                                ),
                                                                                None,
                                                                            ));
                                                                        }
                                                                    }
                                                                });
                                                            });
                                                        }
                                                    },
                                                );
                                        });
                                    });
                            });
                    });

                // 右下角拖拽缩放手柄（同时调整 width / height）
                let card_rect = area_resp.response.rect;
                if card_rect.is_positive() && !obj_blocked {
                    let grip = Rect::from_min_max(
                        Pos2::new(card_rect.right() - 12.0, card_rect.bottom() - 12.0),
                        card_rect.max,
                    );
                    let g_resp = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Middle,
                        area_id.with("grip_paint"),
                    ));
                    g_resp.line_segment(
                        [
                            Pos2::new(grip.left() + 4.0, grip.bottom() - 2.0),
                            Pos2::new(grip.right() - 2.0, grip.top() + 4.0),
                        ],
                        Stroke::new(1.0_f32, pal.text_weak.gamma_multiply(0.6)),
                    );
                    let resize_resp = egui::Area::new(area_id.with("resize_handle"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(grip.min)
                        .show(ctx, |ui| {
                            ui.allocate_exact_size(Vec2::splat(12.0), Sense::drag()).1
                        })
                        .inner;
                    if resize_resp.hovered() || resize_resp.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                    }
                    if resize_resp.drag_started_by(egui::PointerButton::Primary) {
                        start_resize = Some(true);
                    }
                }

                let sl_col = sl.col;
                if let Some(resize) = start_resize
                    && !obj_blocked
                    && !self.interaction.drag_cancelled_until_release
                    && self.pivot_ui.slicer_drag_before.is_none()
                    && let Some(press) = ctx.input(|i| i.pointer.press_origin())
                {
                    let initial = SlicerBounds::of(&sl);
                    self.pivot_ui.slicer_drag_before = Some(SlicerDrag {
                        target: crate::sheet_edit_target::SheetEditTarget::current(self, self.sel),
                        pid, sid: sl.id, resize, press, scale, initial, preview: initial,
                    });
                    self.advance_slicer_drag(ctx, false);
                    ctx.request_repaint();
                }
                if !obj_blocked && self.wb.pivots[pidx].options.slicers[si] != sl {
                    self.wb.pivots[pidx].modified = true;
                    self.wb.dirty = true;
                    self.wb.pivots[pidx].options.slicers[si] = sl;
                }
                if let Some((keep, tl_range_upd)) = new_keep
                    && !self.edit_blocked()
                    && self
                        .check_pivot_write(
                            self.wb.pivots[pidx].target_sheet,
                            self.wb.pivots[pidx].rect,
                        )
                        .is_ok()
                {
                    // Reports that share this slicer follow in `recompute_pivot_by_id`.
                    to_refresh.push((pid, sl_col, keep, tl_range_upd));
                }
            }
        }

        self.pivot_ui.last_slicer_rendered_rows = rendered_slicer_rows;
        self.pivot_ui.last_timeline_rendered_tiles = rendered_timeline_tiles;

        if let Some(cfg) = open_settings {
            self.pivot_ui.slicer_settings_dialog = Some(cfg);
        }

        if let Some((pid, sid, level)) = new_level
            && !self.edit_blocked()
        {
            self.commit_slicer_control("更改日程表的时间级别", pid, sid, |sl| {
                sl.timeline_level = level;
            });
        }

        self.pivot_ui.finish_slicer_displays();
        if let Some((pid, sid, cache_name)) = remove_slicer
            && !self.edit_blocked()
            && let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid)
        {
            let target_sheet = self.wb.pivots[pidx].target_sheet;
            let mut obj_sheets: Vec<usize> = vec![sheet_idx];
            let mut affected_pivots: Vec<usize> = vec![pidx];
            for (mi, model) in self.wb.pivots.iter().enumerate() {
                for s in &model.options.slicers {
                    let drop_it = if !cache_name.is_empty() {
                        s.cache_name == cache_name
                    } else {
                        model.id == pid && s.id == sid
                    };
                    if drop_it {
                        obj_sheets.push(self.slicer_display_sheet_index(model, s));
                        affected_pivots.push(mi);
                    }
                }
            }
            obj_sheets.sort_unstable();
            obj_sheets.dedup();
            affected_pivots.sort_unstable();
            affected_pivots.dedup();
            for disp_si in obj_sheets {
                if !self.write_preflight_on_op(
                    disp_si,
                    &[],
                    "删除透视表切片器",
                    Some(sheetcore::protection::ProtOp::EditObjects),
                ) {
                    return;
                }
            }
            for mi in affected_pivots {
                if let Err(reason) = self.check_slicer_report_write(&self.wb.pivots[mi]) {
                    self.status = reason;
                    return;
                }
            }
            let pivots_before = self.wb.pivots.clone();
            let removed_before = self.wb.pivots_removed_parts.clone();
            let mut cleared_cols = Vec::new();
            let mut removed_slicers: Vec<(u64, u64)> = Vec::new();
            for model in &mut self.wb.pivots {
                let before_len = model.options.slicers.len();
                let mut rm_cols = Vec::new();
                let model_id = model.id;
                model.options.slicers.retain(|s| {
                    let drop_it = if !cache_name.is_empty() {
                        s.cache_name == cache_name
                    } else {
                        model_id == pid && s.id == sid
                    };
                    if drop_it {
                        rm_cols.push(s.col);
                        removed_slicers.push((model_id, s.id));
                    }
                    !drop_it
                });
                if model.options.slicers.len() != before_len {
                    for c in rm_cols {
                        if !model.options.slicers.iter().any(|s| s.col == c)
                            && model.options.slicer_filters.remove(&c).is_some()
                        {
                            cleared_cols.push(model.id);
                        }
                    }
                    model.modified = true;
                }
            }
            self.pivot_ui.timeline_drag_draft.remove(&(pid, sid));
            self.pivot_ui.timeline_cache.remove(&(pid, sid));
            for key in removed_slicers {
                self.pivot_ui.timeline_drag_draft.remove(&key);
                self.pivot_ui.timeline_cache.remove(&key);
            }
            if cleared_cols.is_empty() {
                self.commit_pivot_tx(
                    "删除透视表切片器".to_string(),
                    (self.sheet_idx, self.sel.0, self.sel.1),
                    PivotUndoEdit {
                        relocation: None,
                        target_sheet,
                        inserted_sheets: Vec::new(),
                        linked_charts: Vec::new(),
                        deltas: Vec::new(),
                        col_widths: Vec::new(),
                        pivots_before,
                        pivots_after: self.wb.pivots.clone(),
                        removed_before,
                        removed_after: self.wb.pivots_removed_parts.clone(),
                    },
                );
            } else if !self.refresh_slicer_changes(pivots_before, &cleared_cols, "删除透视表切片器") {
                return;
            }
        }
        for (pid, col, keep, tl_range_upd) in to_refresh {
            if let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) {
                self.capture_pivot_undo_before();
                let model = &mut self.wb.pivots[pidx];
                set_slicer_keep_non_intrusive(model, col, keep);
                if let Some(rng_opt) = tl_range_upd {
                    for s in &mut model.options.slicers {
                        if s.timeline && s.col == col {
                            s.timeline_range = rng_opt.clone();
                        }
                    }
                }
                model.modified = true;
                self.recompute_pivot_by_id(pid, "切片器筛选透视表", true);
            }
        }
    }
}

#[allow(dead_code)]
pub(super) fn _keep_slicer_spec_import(_s: &PivotSlicerSpec) {}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, Value};
    use sheetcore::pivot_multi::PivotSpec2;

    fn shared_slicer_app() -> Box<SheetApp> {
        let mut app = super::super::refresh_tests::report_app(false);
        let mut peer = app.wb.pivots[0].clone();
        peer.id = next_pivot_id();
        peer.name = "Other".into();
        peer.target_sheet = app.wb.sheets.len();
        app.wb.sheets.push(sheetcore::model::Sheet::new("Other"));
        let peer_id = peer.id;
        app.wb.pivots.push(peer);
        assert!(app.recompute_pivot_by_id_checked(peer_id, "initialize", false));
        for p in &mut app.wb.pivots {
            p.options.slicers.push(PivotSlicerSpec {
                id: next_pivot_id(),
                native_name: "Slicer_Region".into(),
                cache_name: "Region_Cache".into(),
                title: "Region".into(),
                pos: [20.0, 20.0],
                ..Default::default()
            });
        }
        app.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 1,
            title: "Amount".into(),
            pos: [320.0, 20.0],
            ..Default::default()
        });
        app.wb.dirty = false;
        app
    }

    fn slicer_frame(ctx: &egui::Context, app: &mut SheetApp, events: Vec<egui::Event>) {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 900.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                if app.pivot_ui.slicer_settings_dialog.is_some() {
                    app.draw_pivot_slicer_settings_dialog(ctx);
                } else if app.pivot_ui.report_connections_dialog.is_some() {
                    app.draw_pivot_report_connections_dialog(ctx);
                } else {
                    app.draw_modern_pivot_slicers(ctx);
                }
            },
        );
    }

    fn mark_pending(app: &mut SheetApp, id: u64) {
        let old = app.wb.pivots.iter().find(|p| p.id == id).unwrap().clone();
        app.pivot_ui.running_before = Some((id, super::super::PivotRefreshBefore {
            captured: true,
            undoable_definition: true,
            records: true,
            changed: std::collections::HashMap::from([(id, old)]),
        }));
    }

    #[test]
    fn slicer_dialogs_keep_drafts_for_pending_shared_and_new_connections() {
        let _env = crate::test_env::TestEnv::new("slicer-pending-dialogs");
        let mut app = shared_slicer_app();
        let pid = app.wb.pivots[0].id;
        let peer = app.wb.pivots[1].id;
        let shared = app.wb.pivots[0].options.slicers[0].id;
        let solo = app.wb.pivots[0].options.slicers[1].id;
        let (_worker, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);
        mark_pending(&mut app, peer);
        let before = app.wb.pivots.clone();
        let history = app.undo.depth();
        let generation = app.doc_gen;
        let settings = PivotSlicerSettingsDialog {
            pivot_id: pid, slicer_id: shared, title: "Draft".into(),
            columns: 3, style_preset: 2, timeline: false,
        };
        assert!(!app.apply_pivot_slicer_settings(&settings));
        assert_eq!(app.status, slicer_wait_message());
        let submit = |app: &mut SheetApp| {
            let ctx = egui::Context::default();
            slicer_frame(&ctx, app, vec![]);
            slicer_frame(&ctx, app, vec![]);
            app.status.clear();
            slicer_frame(&ctx, app, vec![egui::Event::Key {
                key: egui::Key::Enter, physical_key: Some(egui::Key::Enter),
                pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
            }]);
        };
        app.pivot_ui.slicer_settings_dialog = Some(settings);
        submit(&mut app);
        assert_eq!(app.status, slicer_wait_message());
        let draft = app.pivot_ui.slicer_settings_dialog.take().unwrap();
        assert_eq!((draft.title.as_str(), draft.columns, draft.style_preset), ("Draft", 3, 2));
        for (sid, connect) in [(shared, false), (solo, true)] {
            // 取消勾选仍会改动原来的连接，新增勾选则涉及尚未共用缓存的报表。
            app.status.clear();
            let chosen = if connect { vec![pid, peer] } else { vec![pid] };
            app.apply_pivot_report_connections(pid, sid, &chosen);
            assert_eq!(app.status, slicer_wait_message());
            app.open_pivot_report_connections_dialog(pid, sid);
            let dlg = app.pivot_ui.report_connections_dialog.as_mut().unwrap();
            let row = dlg.candidates.iter_mut().find(|row| row.0 == peer).unwrap();
            assert_ne!(row.3, connect);
            row.3 = connect;
            submit(&mut app);
            assert_eq!(app.status, slicer_wait_message());
            let saved = app.pivot_ui.report_connections_dialog.take().unwrap();
            assert_eq!(saved.candidates.iter().find(|row| row.0 == peer).unwrap().3, connect);
        }
        assert_eq!(app.wb.pivots, before);
        assert_eq!((app.undo.depth(), app.doc_gen), (history, generation));
        assert!(!app.wb.dirty);
        assert!(app.pivot_ui.queued_refreshes.is_empty());
        // 仍有普通刷新回执在途，但定义已提交，原设置草稿可以再次提交。
        app.pivot_ui.running_before = None;
        app.pivot_ui.slicer_settings_dialog = Some(draft);
        submit(&mut app);
        assert!(app.pivot_ui.slicer_settings_dialog.is_none());
        assert!(app.wb.pivots.iter().all(|p| p.options.slicers[0].title == "Draft"));
        assert_eq!(app.undo.depth().0, history.0 + 1);

        // 宿主缓存名尚未写回，但补全后的名字已被另一张报表使用。
        mark_pending(&mut app, peer);
        let host = &mut app.wb.pivots[0].options.slicers[0];
        host.cache_name.clear();
        host.native_name = "Region".into();
        let before = app.wb.pivots.clone();
        app.status.clear();
        app.apply_pivot_report_connections(pid, shared, &[pid]);
        assert_eq!(app.status, slicer_wait_message());
        assert_eq!(app.wb.pivots, before);
        assert_eq!(app.undo.depth().0, history.0 + 1);
    }

    fn slicer_pointer(ctx: &egui::Context, app: &mut SheetApp, start: Pos2, end: Pos2) {
        let button = |pos, pressed| egui::Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        };
        slicer_frame(ctx, app, vec![egui::Event::PointerMoved(start)]);
        slicer_frame(ctx, app, vec![button(start, true)]);
        if start != end {
            slicer_frame(ctx, app, vec![egui::Event::PointerMoved(end)]);
        }
        slicer_frame(ctx, app, vec![button(end, false)]);
    }

    #[test]
    fn slicer_pending_definition_blocks_object_changes_but_keeps_filter_queue() {
        let _env = crate::test_env::TestEnv::new("slicer-pending-cards");
        let mut app = shared_slicer_app();
        let ctx = egui::Context::default();
        let pid = app.wb.pivots[0].id;
        let peer = app.wb.pivots[1].id;
        let area = |sid| egui::Id::new(("modern_slicer", pid, sid));
        let linked = area(app.wb.pivots[0].options.slicers[0].id);
        let solo = area(app.wb.pivots[0].options.slicers[1].id);
        let click = |app: &mut SheetApp, id| {
            let pos = ctx.read_response(id).expect("visible control").rect.center();
            slicer_pointer(&ctx, app, pos, pos);
        };
        let (_worker, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);
        set_slicer_keep_non_intrusive(&mut app.wb.pivots[0], 0, vec!["North".into()]);
        let before = app.wb.pivots.clone();
        let history = (app.undo.depth(), app.doc_gen);
        slicer_frame(&ctx, &mut app, vec![]);
        slicer_frame(&ctx, &mut app, vec![]);
        let grip = ctx.memory(|m| m.area_rect(linked.with("resize_handle"))).unwrap().center();
        mark_pending(&mut app, peer);
        slicer_frame(&ctx, &mut app, vec![]);
        for key in ["multi", "cfg", "x"] {
            click(&mut app, linked.with(key));
            assert!(app.pivot_ui.slicer_settings_dialog.is_none());
        }
        for pos in [Pos2::new(60.0, 32.0), grip] {
            slicer_pointer(&ctx, &mut app, pos, pos + Vec2::new(40.0, 32.0));
        }
        assert_eq!(app.wb.pivots, before);
        assert!(!app.wb.dirty);
        assert!(app.pivot_ui.slicer_drag_before.is_none());
        click(&mut app, solo.with("multi"));
        assert!(app.wb.pivots[0].options.slicers[1].multi_select);
        mark_pending(&mut app, pid);
        slicer_frame(&ctx, &mut app, vec![]);
        click(&mut app, solo.with("multi"));
        assert!(app.wb.pivots[0].options.slicers[1].multi_select);
        click(&mut app, linked.with("clr"));
        assert!(slicer_active_keep_slice(&app.wb.pivots[0], 0).is_empty());
        assert!(app.pivot_ui.queued_refreshes.iter().any(|q| q.id == pid));
        assert_eq!((app.undo.depth(), app.doc_gen), history);
        app.pivot_ui.running_before = None;
        assert!(app.pivot_definition_pending(pid), "the queued definition is still pending");
        assert!(!app.apply_pivot_slicer_settings(&PivotSlicerSettingsDialog {
            pivot_id: pid, slicer_id: before[0].options.slicers[1].id, title: "Wait".into(),
            columns: 1, style_preset: 0, timeline: false,
        }));
        assert_eq!(app.status, slicer_wait_message());
    }

    #[test]
    fn slicer_drag_undo_excludes_unrelated_pending_report_and_allows_plain_refresh() {
        let _env = crate::test_env::TestEnv::new("slicer-pending-drag");
        let mut app = shared_slicer_app();
        let ctx = egui::Context::default();
        let (_worker, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);
        let peer = app.wb.pivots[1].id;
        let solo = &app.wb.pivots[0].options.slicers[1];
        let id = egui::Id::new(("modern_slicer", app.wb.pivots[0].id, solo.id));
        let original = solo.clone();
        let history = app.undo.depth().0;
        mark_pending(&mut app, peer);
        app.wb.pivots[1].options.grand_total_caption = Some("Pending".into());
        let start = Pos2::new(360.0, 32.0);
        let end = start + Vec2::new(50.0, 40.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        };
        slicer_frame(&ctx, &mut app, vec![]);
        slicer_frame(&ctx, &mut app, vec![egui::Event::PointerMoved(start)]);
        slicer_frame(&ctx, &mut app, vec![button(start, true)]);
        slicer_frame(&ctx, &mut app, vec![egui::Event::PointerMoved(end)]);
        assert!(app.pivot_ui.slicer_drag_before.is_some());
        // 模拟另一张报表在拖动过程中收到拒绝并恢复定义，尚有普通数据刷新在途。
        app.wb.pivots[1].options.grand_total_caption = None;
        app.pivot_ui.running_before = None;
        slicer_frame(&ctx, &mut app, vec![button(end, false)]);
        let moved = app.wb.pivots[0].options.slicers[1].clone();
        assert_ne!(moved.pos, original.pos);
        assert_eq!(app.undo.depth().0, history + 1);
        slicer_frame(&ctx, &mut app, vec![]);
        let grip = ctx.memory(|m| m.area_rect(id.with("resize_handle"))).unwrap().center();
        slicer_pointer(&ctx, &mut app, grip, grip + Vec2::new(30.0, 20.0));
        let resized = &app.wb.pivots[0].options.slicers[1];
        assert!(resized.width > moved.width && resized.height > moved.height);
        assert_eq!(app.undo.depth().0, history + 2);
        app.pivot_ui.bg_rx = None;
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.pivots[0].options.slicers[1], moved);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.pivots[0].options.slicers[1], original);
        assert_eq!(app.wb.pivots[1].options.grand_total_caption, None);
    }

    #[test]
    fn slicer_arc_cache_and_virtualized_button_rows() {
        let _env = crate::test_env::TestEnv::new("slicer-arc-cache-virt");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 构造含 600 个唯一类目（2 列切片器共 300 行按钮）的数据源表
        let (src_name, src_id) = {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("类目".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for r in 1..=600u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("ITEM_{r:04}").into()),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    1,
                    Cell {
                        value: Value::Number(r as f64),
                        formula: None,
                    },
                );
            }
            (sh.name.clone(), sh.identity)
        };
        let spec = PivotSpec2 {
            source: (0, 0, 600, 1),
            rows: Vec::new(),
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: sheetcore::pivot_multi::PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "透视表1".into(),
            src_name,
            Some(src_id),
            0,
            (0, 4),
            spec,
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: 101,
            col: 0,
            title: "类目".into(),
            pos: [20.0, 20.0],
            width: 240.0,
            height: 220.0,
            columns: 2,
            timeline: false,
            ..Default::default()
        });
        app.wb.pivots.push(model.clone());

        // 1. Arc 缓存命中必须共享同一底层分配（零 Vec 克隆），不同 GroupBy 互不冲突
        let a1 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        let a2 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        assert_eq!(a1.len(), 600);
        assert!(std::sync::Arc::ptr_eq(&a1, &a2), "缓存命中应返回 O(1) Arc::clone");

        let b1 = app.distinct_items_for_col_arc(&model, 1, &GroupBy::Bucket(50.0));
        let b2 = app.distinct_items_for_col_arc(&model, 1, &GroupBy::Bucket(50.0));
        let b3 = app.distinct_items_for_col_arc(&model, 1, &GroupBy::Bucket(100.0));
        assert!(std::sync::Arc::ptr_eq(&b1, &b2));
        assert!(!std::sync::Arc::ptr_eq(&b1, &b3));

        // 2. 连续两帧渲染 600 项多列切片器：必须仅布局可视窗口内的少量按钮行（远小于 300 行）
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1280.0, 800.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.draw_modern_pivot_slicers(ctx);
                },
            );
        }
        let rendered = app.pivot_ui.last_slicer_rendered_rows;
        assert!(
            rendered > 0 && rendered <= 25,
            "600 项(300 行)切片器必须虚拟化仅渲染可见行，实际渲染行数={rendered}"
        );

        // 3. 源数据单元格变更（cell_revision 递增）后缓存必须失效并刷新
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("ITEM_UPDATED".into()),
                formula: None,
            },
        );
        let a3 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        assert!(!std::sync::Arc::ptr_eq(&a1, &a3));
        assert!(a3.iter().any(|it| it.key == "ITEM_UPDATED"));
    }

    #[test]
    fn slicer_presets_harmony_shadow_and_ui_kit_dialogs_render_across_themes() {
        let _env = crate::test_env::TestEnv::new("slicer-presets-and-dialogs");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 1) Verify CELLAN modern preset accents (Cobalt / Emerald / Amber / Slate / Indigo / Teal)
        let light_pal = theme::palette_for(theme::AppTheme::Light);
        let dark_pal = theme::palette_for(theme::AppTheme::Dark);
        let hc_pal = theme::palette_for(theme::AppTheme::HighContrast);
        assert_eq!(slicer_preset_colors(0, light_pal).0, Color32::from_rgb(37, 99, 235));
        assert_eq!(slicer_preset_colors(1, light_pal).0, Color32::from_rgb(4, 120, 87));
        assert_eq!(slicer_preset_colors(4, light_pal).0, Color32::from_rgb(79, 70, 229));
        assert_eq!(slicer_preset_colors(5, light_pal).0, Color32::from_rgb(15, 118, 110));
        for p in 0..6u8 {
            let (la, _, _, _) = slicer_preset_colors(p, light_pal);
            let (da, _, _, _) = slicer_preset_colors(p, dark_pal);
            assert_ne!(la, da, "preset {p} must have distinct dark-mode luminance");
            let (ha, _, _, _) = slicer_preset_colors(p, hc_pal);
            assert_eq!(ha, hc_pal.accent, "HighContrast preset {p} must use palette accent");
        }
        assert_eq!(
            ui_kit::card_shadow(hc_pal, 8, 2),
            egui::epaint::Shadow::NONE,
            "HighContrast slicer card shadow must be Shadow::NONE"
        );

        // 2) Render slicer settings (both slicer & timeline) and report connections dialogs across all themes
        let raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        for th in theme::AppTheme::ALL {
            theme::apply_app_theme(&ctx, th);
            for timeline in [false, true] {
                app.pivot_ui.slicer_settings_dialog = Some(PivotSlicerSettingsDialog {
                    pivot_id: 1,
                    slicer_id: 10,
                    title: if timeline { "日期".into() } else { "地区".into() },
                    columns: 2,
                    style_preset: 4,
                    timeline,
                });
                let _ = ctx.run(raw(), |ctx| {
                    app.draw_pivot_slicer_settings_dialog(ctx);
                });
                assert!(app.pivot_ui.slicer_settings_dialog.is_some());
            }
            app.pivot_ui.slicer_settings_dialog = None;

            app.pivot_ui.report_connections_dialog = Some(PivotReportConnectionsDialog {
                host_pivot_id: 1,
                slicer_id: 10,
                slicer_title: "地区".into(),
                candidates: vec![
                    (1, "透视表1".into(), "Sheet1".into(), true),
                    (2, "透视表2".into(), "Sheet2".into(), false),
                ],
            });
            let _ = ctx.run(raw(), |ctx| {
                app.draw_pivot_report_connections_dialog(ctx);
            });
            assert!(app.pivot_ui.report_connections_dialog.is_some());
            app.pivot_ui.report_connections_dialog = None;
        }
        theme::apply_app_theme(&ctx, theme::AppTheme::Light);
    }

    #[test]
    fn slicer_preset_colors_meet_wcag_aa_across_all_themes() {
        for th in theme::AppTheme::ALL {
            let pal = theme::palette_for(th);
            for preset in 0..6u8 {
                let (accent, header_bg, active_fill, active_fg) = slicer_preset_colors(preset, pal);
                let cr_active = theme::contrast_ratio(active_fg, active_fill);
                assert!(
                    cr_active >= 4.5,
                    "slicer preset {preset} on {th:?}: active_fg vs active_fill contrast {cr_active:.2} < 4.5"
                );
                let cr_hdr = theme::contrast_ratio(pal.text, header_bg);
                assert!(
                    cr_hdr >= 4.5,
                    "slicer preset {preset} on {th:?}: header text vs header_bg contrast {cr_hdr:.2} < 4.5"
                );
                let tile_fg = if th == theme::AppTheme::HighContrast {
                    pal.on_accent()
                } else {
                    theme::best_contrast_ink(accent, Color32::from_rgb(14, 18, 24), Color32::WHITE)
                };
                let cr_tile = theme::contrast_ratio(tile_fg, accent);
                assert!(
                    cr_tile >= 4.5,
                    "slicer preset {preset} on {th:?}: selected tile fg vs accent contrast {cr_tile:.2} < 4.5"
                );
            }
        }
    }

    #[test]
    fn timeline_slicer_caches_buckets_and_virtualizes_horizontal_tiles() {
        let _env = crate::test_env::TestEnv::new("timeline-slicer-cache-virt");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 构造 400 个连续日期（按日粒度共 400 个横向时间瓦片）
        let (src_name, src_id) = {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for i in 0..400u32 {
                // 2024-01-01 起连续 400 天（Excel 序列号 45292 + i）
                let serial = 45292.0 + i as f64;
                let r = i + 1;
                sh.set(r, 0, Cell { value: Value::Number(serial), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(10.0 + i as f64), formula: None });
            }
            let date_st = app.wb.styles.intern(sheetcore::style::CellStyle {
                format: "yyyy-mm-dd".into(),
                ..Default::default()
            });
            for i in 0..400u32 {
                app.wb.sheet_mut(0).set_style(i + 1, 0, date_st);
            }
            let sh = app.wb.sheet(0);
            (sh.name.clone(), sh.identity)
        };
        let spec = PivotSpec2 {
            source: (0, 0, 400, 1),
            rows: Vec::new(),
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: sheetcore::pivot_multi::PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "透视表日程".into(),
            src_name,
            Some(src_id),
            0,
            (0, 4),
            spec,
        );
        let pid = model.id;
        model.options.slicers.push(PivotSlicerSpec {
            id: 202,
            col: 0,
            title: "日期".into(),
            pos: [20.0, 20.0],
            width: 280.0,
            height: 150.0,
            columns: 1,
            timeline: true,
            timeline_level: 3, // 日粒度 -> 400 个桶
            ..Default::default()
        });
        app.wb.pivots.push(model.clone());

        // 1. 连续 5 帧渲染：build_timeline_buckets 必须只执行 1 次（彻底消除每帧重排与单帧建桶 2 次）
        let raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        for _ in 0..5 {
            let _ = ctx.run(raw(), |ctx| {
                app.draw_modern_pivot_slicers(ctx);
            });
        }
        assert_eq!(
            app.pivot_ui.timeline_bucket_builds, 1,
            "5 帧稳态渲染日程表应仅建桶 1 次，实际={}",
            app.pivot_ui.timeline_bucket_builds
        );

        // 2. 缓存命中直接返回同一 Arc（零重建）
        let items = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        let b1 = app.timeline_buckets_for_slicer(pid, 202, &items, 3);
        let b2 = app.timeline_buckets_for_slicer(pid, 202, &items, 3);
        assert_eq!(b1.len(), 400);
        assert!(std::sync::Arc::ptr_eq(&b1, &b2));
        assert_eq!(app.pivot_ui.timeline_bucket_builds, 1);

        // 3. 横向瓦片虚拟化：400 个日瓦片在 280px 宽卡片内仅布局少量可见瓦片
        let rendered_tiles = app.pivot_ui.last_timeline_rendered_tiles;
        assert!(
            rendered_tiles > 0 && rendered_tiles <= 20,
            "400 日桶日程表必须虚拟化仅渲染可见瓦片，实际渲染瓦片数={rendered_tiles}"
        );

        // 4. 虚拟化区间纯函数边界与滚动偏移校验
        assert_eq!(visible_timeline_tile_range(0, 0.0, 260.0, 44.0, 3.0), 0..0);
        assert_eq!(visible_timeline_tile_range(1000, 0.0, 260.0, 44.0, 3.0), 0..7);
        assert_eq!(visible_timeline_tile_range(1000, 4700.0, 4960.0, 44.0, 3.0), 99..107);
        assert_eq!(visible_timeline_tile_range(10, 0.0, 2000.0, 44.0, 3.0), 0..10);

        // 5. 源数据变更后缓存必须自动失效并刷新
        app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(46000.0), formula: None });
        let items2 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        let b3 = app.timeline_buckets_for_slicer(pid, 202, &items2, 3);
        assert!(!std::sync::Arc::ptr_eq(&b1, &b3));
        assert_eq!(app.pivot_ui.timeline_bucket_builds, 2);

        // 6. 删除透视表必须释放 timeline_cache（防 M9 强引用泄漏）
        assert!(!app.pivot_ui.timeline_cache.is_empty());
        app.delete_pivot_by_id(pid);
        assert!(
            app.pivot_ui.timeline_cache.is_empty(),
            "deleting pivot must clear timeline_cache"
        );
    }

    #[test]
    fn cached_slicer_keep_matches_legacy_untagged_string_keys() {
        let _env = crate::test_env::TestEnv::new("slicer-keep-legacy-untagged-keys");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.seed_pivot_demo_workbook();
        let pid = app.wb.pivots[0].id;
        app.wb.pivots[0].options.slicer_filters.insert(
            0,
            vec!["East".to_string(), "华东".to_string()],
        );
        let cached = app
            .cached_slicer_keep(pid, 77, 0, 0)
            .expect("cached keep for legacy untagged keys");
        assert!(cached.has_ambiguous, "untagged legacy keys must enable member_matches fallback");
        assert!(cached.matches("East"));
        assert!(cached.matches("\u{e000}pt:sEast"));
        assert!(cached.matches("华东"));
        assert!(cached.matches("\u{e000}pt:s华东"));
        assert!(!cached.matches("West"));
        assert!(!cached.matches("\u{e000}pt:sWest"));

        // Tagged non-legacy key keeps fast exact-set path without scanning fallback.
        app.wb.pivots[0]
            .options
            .slicer_filters
            .insert(0, vec!["\u{e000}pt:g42".to_string()]);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        let cached_tagged = app
            .cached_slicer_keep(pid, 77, 0, 0)
            .expect("cached keep for tagged key");
        assert!(!cached_tagged.has_ambiguous);
        assert!(cached_tagged.matches("\u{e000}pt:g42"));
        assert!(!cached_tagged.matches("\u{e000}pt:g43"));
    }

    #[test]
    fn f54_distinct_items_cache_overwrites_in_place_shares_summary_arc_and_enforces_byte_cap() {
        use crate::pivot_ui::{
            DistinctItemsCacheEntry, DistinctItemsCacheKey, DistinctItemsRev, GroupByCacheKey,
        };
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_engine::DistinctFieldItem;
        use sheetcore::pivot_multi::{AxisField, ShowAs, ValueField};
        let _env = crate::test_env::TestEnv::new("f54-distinct-cache-in-place-arc-cap");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Cat".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
            for r in 1..=200u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("C_{:03}", r).into()),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    1,
                    Cell {
                        value: Value::Number(r as f64),
                        formula: None,
                    },
                );
            }
        }
        let spec = PivotSpec2 {
            source: (0, 0, 200, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: Default::default(),
        };
        let model = PivotTableModel::new(
            "P1".into(),
            "Sheet1".into(),
            Some(app.wb.sheet(0).identity),
            0,
            (0, 4),
            spec,
        );
        app.wb.pivots.push(model.clone());

        // 1. 连续修改源表 20 次，同一列缓存必须就地覆写（条目数恒为 1，不堆积 20 份过期副本）
        for step in 0..20u32 {
            let label = format!("EDIT_{step:02}");
            app.wb.sheet_mut(0).set(
                1,
                0,
                Cell {
                    value: Value::Text(label.clone().into()),
                    formula: None,
                },
            );
            let items = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
            assert!(items.iter().any(|it| it.key == label));
            assert_eq!(
                app.pivot_ui.distinct_items_cache.len(),
                1,
                "修订号变更应就地覆写同一缓存槽，不应堆积过期副本（step={step}）"
            );
        }

        // 2. 筛选弹窗 summary 与 entry.items 必须共享同一 Arc<[DistinctFieldItem]>（零双份存储）
        let summary = app.distinct_field_summary_for_col(&model, 0, &GroupBy::None, 100_000);
        assert_eq!(app.pivot_ui.distinct_items_cache.len(), 1);
        let entry = app.pivot_ui.distinct_items_cache.values().next().unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&entry.items, &summary.items),
            "弹窗路径 entry.items 必须与 summary.items 共享同一 Arc"
        );
        let items_after = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        assert!(
            std::sync::Arc::ptr_eq(&items_after, &summary.items),
            "后续切片器/字段查询应直接复用 summary 共享的 Arc"
        );

        // 3. 总字节上限 + LRU 淘汰校验：超出字节预算时淘汰最久未用条目并维持总字节 <= cap
        app.pivot_ui.clear_distinct_items_cache();
        assert_eq!(app.pivot_ui.distinct_items_cache_bytes, 0);
        let make_entry = |n: usize| {
            let vec: Vec<DistinctFieldItem> = (0..n)
                .map(|i| DistinctFieldItem {
                    key: format!("KEY_{i:04}"),
                    label: format!("LABEL_{i:04}"),
                })
                .collect();
            let items: std::sync::Arc<[DistinctFieldItem]> = std::sync::Arc::from(vec);
            let approx_bytes = 1024;
            DistinctItemsCacheEntry {
                rev: DistinctItemsRev {
                    cell_rev: 1,
                    style_rev: 1,
                    styles_len: 1,
                    is_1904: false,
                },
                items,
                summary: None,
                summary_count_max_rows: 0,
                approx_bytes,
                last_used: 0,
            }
        };
        let k0: DistinctItemsCacheKey = (1, 1, (0, 0, 10, 1), 0, GroupByCacheKey::None);
        let k1: DistinctItemsCacheKey = (1, 1, (0, 0, 10, 1), 1, GroupByCacheKey::None);
        let k2: DistinctItemsCacheKey = (1, 1, (0, 0, 10, 1), 2, GroupByCacheKey::None);
        let k3: DistinctItemsCacheKey = (1, 1, (0, 0, 10, 1), 3, GroupByCacheKey::None);
        let cap = 2500usize; // 最多容纳 2 条 1024B 条目
        app.pivot_ui
            .insert_distinct_items_entry_with_caps(k0.clone(), make_entry(4), 64, cap);
        app.pivot_ui
            .insert_distinct_items_entry_with_caps(k1.clone(), make_entry(4), 64, cap);
        // 刷新 k0 的访问时间，使 k1 成为最久未用项
        if let Some(e) = app.pivot_ui.distinct_items_cache.get_mut(&k0) {
            e.last_used = 999;
        }
        app.pivot_ui
            .insert_distinct_items_entry_with_caps(k2.clone(), make_entry(4), 64, cap);
        assert!(app.pivot_ui.distinct_items_cache_bytes <= cap);
        assert!(app.pivot_ui.distinct_items_cache.contains_key(&k0), "最近访问的 k0 应保留");
        assert!(!app.pivot_ui.distinct_items_cache.contains_key(&k1), "最久未用的 k1 应被淘汰");
        assert!(app.pivot_ui.distinct_items_cache.contains_key(&k2));
        app.pivot_ui
            .insert_distinct_items_entry_with_caps(k3.clone(), make_entry(4), 64, cap);
        assert!(app.pivot_ui.distinct_items_cache_bytes <= cap);
        assert_eq!(app.pivot_ui.distinct_items_cache.len(), 2);
    }

    #[test]
    fn f54_high_cardinality_slicer_scans_in_background_showing_loading_then_stale_with_no_fake_buttons() {
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_multi::{AxisField, ShowAs, ValueField};
        let _env = crate::test_env::TestEnv::new("f54-high-card-slicer-bg");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);

        const ROWS: u32 = 9_000; // > BG_DISTINCT_SCAN_MIN_ROWS (8_000)
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("SKU".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amt".into()), formula: None });
            for r in 1..=ROWS {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("SKU_{:04}", r % 500).into()),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    1,
                    Cell {
                        value: Value::Number((r % 100) as f64),
                        formula: None,
                    },
                );
            }
        }
        let spec = PivotSpec2 {
            source: (0, 0, ROWS, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: Default::default(),
        };
        let mut model = PivotTableModel::new(
            "P_BG".into(),
            "Sheet1".into(),
            Some(app.wb.sheet(0).identity),
            0,
            (0, 4),
            spec,
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: 501,
            col: 0,
            title: "商品".into(),
            pos: [20.0, 20.0],
            width: 240.0,
            height: 220.0,
            columns: 2,
            timeline: false,
            ..Default::default()
        });
        app.wb.pivots.push(model);

        fn collect_shape_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.job.text.clone()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect_shape_texts(s, out);
                    }
                }
                _ => {}
            }
        }
        let run_frame = |app: &mut SheetApp| -> Vec<String> {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1280.0, 800.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.draw_modern_pivot_slicers(ctx);
                },
            );
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect_shape_texts(&clipped.shape, &mut texts);
            }
            texts
        };

        // 1. 先让 egui::Area 完成首帧尺寸探测（首次创建 Area 需 1 帧 sizing pass），再验证冷启动后台加载态
        let key: crate::pivot_ui::DistinctItemsCacheKey = (
            app.doc_uid,
            app.wb.sheet(0).identity,
            (0, 0, ROWS, 1),
            0,
            crate::pivot_ui::GroupByCacheKey::None,
        );
        let rev0 = app.distinct_items_rev_for_sheet(0);
        app.pivot_ui.bg_distinct_in_flight.insert(key.clone(), rev0);
        let _ = run_frame(&mut app); // egui Area sizing pass
        app.pivot_ui.bg_distinct_in_flight.remove(&key);

        // 冷启动真实触发后台扫描：首帧直接返回加载态且零假按钮
        let cold_texts = run_frame(&mut app);
        assert_eq!(
            app.pivot_ui.last_slicer_rendered_rows, 0,
            "冷启动后台加载期间不应绘制任何假按钮"
        );
        assert!(
            cold_texts
                .iter()
                .any(|t| t.contains("正在加载筛选项") || t.contains("Loading items")),
            "冷启动后台加载期间应显示加载提示，实际文本={cold_texts:?}"
        );
        assert!(
            !cold_texts.iter().any(|t| t.starts_with("SKU_")),
            "冷启动加载期间不应出现未完成的条目按钮"
        );

        // 2. 等待后台扫描完成并渲染真实虚拟化按钮
        let mut loaded_texts = Vec::new();
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            loaded_texts = run_frame(&mut app);
            if app.pivot_ui.last_slicer_rendered_rows > 0 {
                break;
            }
        }
        assert!(
            app.pivot_ui.last_slicer_rendered_rows > 0,
            "后台扫描完成后应渲染真实切片器按钮"
        );
        assert_eq!(app.pivot_ui.distinct_items_cache.len(), 1);
        assert!(
            !loaded_texts
                .iter()
                .any(|t| t.contains("正在加载筛选项") || t.contains("Loading items")),
            "加载完成后不应残留加载提示"
        );

        // 3. 修改源表一格：首帧继续展示旧缓存按钮（零闪烁、无假按钮）并附带更新提示，同时在后台刷新
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("SKU_NEW_9999".into()),
                formula: None,
            },
        );
        let stale_texts = run_frame(&mut app);
        assert!(
            app.pivot_ui.last_slicer_rendered_rows > 0,
            "源表变更后台重算期间应继续显示旧值按钮，避免闪空"
        );
        assert!(
            stale_texts
                .iter()
                .any(|t| t.contains("正在更新") || t.contains("Updating")),
            "后台更新期间应显示更新态提示，实际文本={stale_texts:?}"
        );
        assert!(
            !stale_texts
                .iter()
                .any(|t| t.contains("正在加载筛选项") || t.contains("Loading items")),
            "已有旧缓存时不应回退到空白加载态"
        );

        // 4. 等待后台刷新完成：就地覆写缓存槽，新项生效且更新态消失
        let mut refreshed = false;
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let _ = run_frame(&mut app);
            if app
                .pivot_ui
                .distinct_items_cache
                .values()
                .any(|e| e.items.iter().any(|it| it.key == "SKU_NEW_9999"))
            {
                refreshed = true;
                break;
            }
        }
        assert!(refreshed, "后台刷新应在合理时间内把新项写回缓存");
        assert_eq!(
            app.pivot_ui.distinct_items_cache.len(),
            1,
            "后台刷新完成后应就地覆写同一缓存键"
        );
        // 再渲染一帧确认更新态已清除
        let final_texts = run_frame(&mut app);
        assert!(
            !final_texts
                .iter()
                .any(|t| t.contains("正在更新") || t.contains("Updating")),
            "刷新完成后不应残留更新态提示，实际文本={final_texts:?}"
        );
    }

    #[test]
    fn pivot_h23_report_connections_blocks_incompatible_pivot_caches() {
        use sheetcore::model::Workbook;
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_multi::{AxisField, PivotLayout, ShowAs, ValueField};

        let _env = crate::test_env::TestEnv::new("pivot-h23-report-connections");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb = Workbook::new_blank();
        {
            let sh = app.wb.sheet_mut(0);
            sh.name = "Data".into();
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Date".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("Sales".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("East".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(45658.0), formula: None });
            sh.set(1, 2, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("West".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(45689.0), formula: None });
            sh.set(2, 2, Cell { value: Value::Number(200.0), formula: None });
        }
        app.wb.sheets.push(sheetcore::model::Sheet::new("Report"));

        let make = |wb: &Workbook, name: &str, anchor: (u32, u32)| {
            let mut m = PivotTableModel::new(
                name.into(),
                "Data".into(),
                Some(wb.sheets[0].identity),
                1,
                anchor,
                PivotSpec2 {
                    source: (0, 0, 2, 2),
                    rows: vec![AxisField { col: 0, group: GroupBy::None }],
                    cols: vec![],
                    filters: vec![],
                    values: vec![ValueField {
                        col: 2,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    layout: PivotLayout::default(),
                },
            );
            m.ensure_ext_synced();
            m
        };

        let mut host = make(&app.wb, "Host", (0, 0));
        host.options.calc_fields.push(("Bonus".into(), "=Sales*0.1".into()));
        let slicer_id = next_pivot_id();
        host.options.slicers.push(PivotSlicerSpec {
            id: slicer_id,
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_Host".into(),
            cache_name: "Slicer_Host_Cache".into(),
            ..Default::default()
        });
        let host_id = host.id;

        let compat = make(&app.wb, "Compat", (0, 4));
        let compat_id = compat.id;

        let mut grouped = make(&app.wb, "Grouped", (0, 8));
        grouped.spec.rows.push(AxisField { col: 1, group: GroupBy::Year });
        grouped.ensure_ext_synced();
        let grouped_id = grouped.id;

        let mut incompat_calc = make(&app.wb, "IncompatCalc", (0, 12));
        incompat_calc.options.calc_fields.push(("Bonus".into(), "=Sales*0.2".into()));
        let incompat_calc_id = incompat_calc.id;

        app.wb.pivots = vec![host, compat, grouped, incompat_calc];

        app.open_pivot_report_connections_dialog(host_id, slicer_id);
        let dlg = app.pivot_ui.report_connections_dialog.as_ref().expect("dialog should open");
        let cand_ids: Vec<u64> = dlg.candidates.iter().map(|c| c.0).collect();
        assert!(cand_ids.contains(&host_id));
        assert!(cand_ids.contains(&compat_id));
        assert!(cand_ids.contains(&grouped_id), "a pivot which groups dates can use the same cache");
        assert!(!cand_ids.contains(&incompat_calc_id), "conflicting calc_field pivot must be excluded");

        // Attempt to force-connect all pivots (including incompatible ones)
        app.apply_pivot_report_connections(
            host_id,
            slicer_id,
            &[host_id, compat_id, grouped_id, incompat_calc_id],
        );
        let by_id = |pid: u64| app.wb.pivots.iter().find(|p| p.id == pid).unwrap();
        assert_eq!(by_id(compat_id).options.slicers.len(), 1, "compatible peer must be linked");
        assert_eq!(by_id(grouped_id).options.slicers.len(), 1, "grouped peer must be linked");
        assert!(by_id(incompat_calc_id).options.slicers.is_empty(), "incompatible calc peer must NOT be linked");

        // A linked pivot which became incompatible stays listed, and OK keeps its slicer.
        let pos = app.wb.pivots.iter().position(|p| p.id == compat_id).unwrap();
        app.wb.pivots[pos].options.calc_fields.push(("Bonus".into(), "=Sales*0.3".into()));
        app.open_pivot_report_connections_dialog(host_id, slicer_id);
        let dlg = app.pivot_ui.report_connections_dialog.as_ref().unwrap();
        let shown: Vec<u64> = dlg.candidates.iter().filter(|c| c.3).map(|c| c.0).collect();
        assert!(shown.contains(&compat_id), "{shown:?}");
        app.apply_pivot_report_connections(host_id, slicer_id, &shown);
        let kept = app.wb.pivots.iter().find(|p| p.id == compat_id).unwrap();
        assert_eq!(kept.options.slicers.len(), 1, "confirming the dialog must not drop a connection");
    }

    #[test]
    fn pivot_h27_insert_slicer_seeds_filter_from_ungrouped_axis_hidden_items() {
        use sheetcore::model::Workbook;
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_multi::{AxisField, PivotLayout, ShowAs, ValueField};

        let _env = crate::test_env::TestEnv::new("pivot-h27-insert-slicer-seed");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb = Workbook::new_blank();
        {
            let sh = app.wb.sheet_mut(0);
            sh.name = "Data".into();
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Sales".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("East".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("West".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("North".into()), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(300.0), formula: None });
        }
        app.wb.sheets.push(sheetcore::model::Sheet::new("Report"));
        let mut model = PivotTableModel::new(
            "PivotSeed".into(),
            "Data".into(),
            Some(app.wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 1),
                rows: vec![AxisField { col: 0, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: PivotLayout::default(),
            },
        );
        model.ensure_ext_synced();
        model.options.row_ext[0].hidden_items = vec!["West".into()];
        app.wb.pivots.push(model);
        let p0 = app.wb.pivots[0].clone_for_compute();
        let profiles = app.profiles_for_pivot(&p0);
        app.apply_pivot_slicer_picker_selection(0, false, vec![0], &profiles);
        let seeded = app.wb.pivots[0]
            .options
            .slicer_filters
            .get(&0)
            .expect("inserting slicer on filtered row field must seed slicer_filters");
        assert!(seeded.iter().any(|k| k == "East"), "{seeded:?}");
        assert!(seeded.iter().any(|k| k == "North"), "{seeded:?}");
        assert!(!seeded.iter().any(|k| k == "West"), "hidden item West must be excluded: {seeded:?}");

        // Verify saved .xlsx slicerCache matches pivotTable <items>
        let file = _env.path("h27-seeded.xlsx");
        sheetcore::xlsx::save(&file, &app.wb).unwrap();
        let sc = String::from_utf8(
            sheetcore::xlsx::read_part(&file, "xl/slicerCaches/slicerCache1.xml").unwrap(),
        )
        .unwrap();
        let pt = String::from_utf8(
            sheetcore::xlsx::read_part(&file, "xl/pivotTables/pivotTable1.xml").unwrap(),
        )
        .unwrap();
        // Cache sharedItems order is East(0), West(1), North(2)
        assert!(sc.contains(r#"<i x="0" s="1"/><i x="1" s="0"/><i x="2" s="1"/>"#), "{sc}");
        assert!(pt.contains(r#"<item h="1" x="1"/>"#), "{pt}");
    }

    #[test]
    fn h10_slicer_settings_connections_picker_and_drag_enforce_edit_objects_and_pivot_perms() {
        use sheetcore::model::Workbook;
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_multi::{AxisField, PivotLayout, ShowAs, ValueField};

        let _env = crate::test_env::TestEnv::new("h10-slicer-edit-objects");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb = Workbook::new_blank();
        {
            let sh = app.wb.sheet_mut(0);
            sh.name = "Data".into();
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Sales".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("East".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("West".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
        }
        app.wb.sheets.push(sheetcore::model::Sheet::new("Report1"));
        app.wb.sheets.push(sheetcore::model::Sheet::new("Report2"));

        let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        for si in [1usize, 2usize] {
            let sh = app.wb.sheet_mut(si);
            for r in 0..8u32 {
                for c in 0..4u32 {
                    sh.set_style(r, c, unlocked_sid);
                }
            }
        }

        let make = |wb: &Workbook, name: &str, sheet: usize| {
            let mut m = PivotTableModel::new(
                name.into(),
                "Data".into(),
                Some(wb.sheets[0].identity),
                sheet,
                (0, 0),
                PivotSpec2 {
                    source: (0, 0, 2, 1),
                    rows: vec![AxisField { col: 0, group: GroupBy::None }],
                    cols: vec![],
                    filters: vec![],
                    values: vec![ValueField {
                        col: 1,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    layout: PivotLayout::default(),
                },
            );
            m.ensure_ext_synced();
            m
        };
        let mut p1 = make(&app.wb, "P1", 1);
        let p2 = make(&app.wb, "P2", 2);
        let slicer_id = next_pivot_id();
        p1.options.slicers.push(PivotSlicerSpec {
            id: slicer_id,
            col: 0,
            title: "Region".into(),
            pos: [20.0, 20.0],
            width: 220.0,
            height: 180.0,
            columns: 1,
            timeline: false,
            ..Default::default()
        });
        let p1_id = p1.id;
        let p2_id = p2.id;
        app.wb.pivots.push(p1);
        app.wb.pivots.push(p2);

        // 1) Report1 protected with PivotTables=true, EditObjects=false:
        //    settings, report connections, picker add/remove, and drag/resize/delete must all be blocked!
        let mut prot1 = sheetcore::protection::SheetProtection::default();
        prot1.perms.pivot_tables = true;
        prot1.perms.edit_objects = false;
        app.wb.sheet_mut(1).protection = Some(prot1);
        app.sheet_idx = 1;
        app.wb.dirty = false;

        let dlg = PivotSlicerSettingsDialog {
            pivot_id: p1_id,
            slicer_id,
            title: "Hacked".into(),
            columns: 3,
            style_preset: 2,
            timeline: false,
        };
        assert!(!app.apply_pivot_slicer_settings(&dlg));
        assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Region");
        assert!(!app.wb.dirty);

        app.apply_pivot_report_connections(p1_id, slicer_id, &[p1_id, p2_id]);
        assert!(app.wb.pivots[1].options.slicers.is_empty());
        assert!(!app.wb.dirty);

        let p0_snap = app.wb.pivots[0].clone_for_compute();
        let profiles = app.profiles_for_pivot(&p0_snap);
        app.apply_pivot_slicer_picker_selection(0, false, vec![], &profiles);
        assert_eq!(app.wb.pivots[0].options.slicers.len(), 1);
        assert!(!app.wb.dirty);

        // Simulate dragging across slicer header when EditObjects == false -> pos unchanged!
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |c| app.draw_modern_pivot_slicers(c),
            );
        };
        run(&mut app, vec![]);
        run(
            &mut app,
            vec![
                egui::Event::PointerMoved(Pos2::new(60.0, 32.0)),
                egui::Event::PointerButton {
                    pos: Pos2::new(60.0, 32.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run(&mut app, vec![egui::Event::PointerMoved(Pos2::new(160.0, 120.0))]);
        run(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: Pos2::new(160.0, 120.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.wb.pivots[0].options.slicers[0].pos, [20.0, 20.0]);
        assert!(!app.wb.dirty);

        // 2) Enable EditObjects=true on Report1, but protect Report2 with PivotTables=false:
        //    apply_pivot_report_connections connecting P2 must be rejected atomically!
        app.wb.sheet_mut(1).protection.as_mut().unwrap().perms.edit_objects = true;
        let mut prot2 = sheetcore::protection::SheetProtection::default();
        prot2.perms.pivot_tables = false;
        prot2.perms.edit_objects = true;
        app.wb.sheet_mut(2).protection = Some(prot2);
        app.apply_pivot_report_connections(p1_id, slicer_id, &[p1_id, p2_id]);
        assert!(app.wb.pivots[1].options.slicers.is_empty());
        assert!(!app.wb.dirty);

        // 3) Allowing PivotTables=true on Report2 lets settings & report connections succeed!
        app.wb.sheet_mut(2).protection.as_mut().unwrap().perms.pivot_tables = true;
        assert!(app.apply_pivot_slicer_settings(&dlg));
        assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Hacked");
        app.apply_pivot_report_connections(p1_id, slicer_id, &[p1_id, p2_id]);
        assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
    }
}

#[cfg(test)]
#[test]
fn m308_host_sheet_delete_restores_slicer_binding_on_the_surviving_report() {
    let env = crate::test_env::TestEnv::new("m308-slicer-host");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = super::refresh_tests::report_app(false);
    a.wb.sheets.push(sheetcore::Sheet::new("Destination"));
    let report_id = a.wb.sheet(1).identity;
    let dest_id = a.wb.sheet(2).identity;
    let pid = a.wb.pivots[0].id;
    let sid = next_pivot_id();
    a.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
        id: sid,
        col: 0,
        title: "Region".into(),
        ..Default::default()
    });
    let assert_host = |a: &SheetApp, restored: bool| {
        assert_eq!(a.wb.sheets.len(), if restored { 3 } else { 2 });
        let p = a.wb.pivots.iter().find(|p| p.id == pid).unwrap();
        assert_eq!(a.wb.sheet(p.target_sheet).identity, dest_id);
        let s = p.options.slicers.iter().find(|s| s.id == sid).unwrap();
        assert_eq!(s.display_sheet, restored.then_some(report_id));
        let shown = a.slicer_display_sheet_index(p, s);
        assert_eq!(a.wb.sheet(shown).identity, if restored { report_id } else { dest_id });
    };
    a.sel = (0, 0);
    a.sel_end = a.sel;
    a.run_pivot_command("PivotMove");
    let mut wizard = a.pivot_ui.create_wizard.take().unwrap();
    wizard.dest_new_sheet = false;
    wizard.dest_cell_text = "Destination!D5".into();
    a.try_create_pivot_from_plan(&wizard, None).unwrap();
    assert_host(&a, true);
    a.delete_sheet(1);
    // The confirm return is not the success predicate. Check the live object.
    let _ = a.confirm_delete_sheet();
    assert_host(&a, false);
    for redo in [false, true, false] {
        assert!(a.apply_undo(redo), "{}", a.status);
        assert_host(&a, !redo);
    }
}
