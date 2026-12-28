//! 透视表筛选列表的逐级联动：候选项与计数只反映「其他字段筛选之后」仍存在的源记录，
//! 与普通自动筛选一致。`GridFilterField::items` 始终保存整列项目，列表只展示 `scope` 内的部分，
//! 因此被其他字段筛掉的项目保留原有勾选，不会因为看不见而被悄悄改动。

use super::*;
use sheetcore::pivot_engine::{cascading_field_item_counts, distinct_field_item_counts};
use std::sync::{Arc, OnceLock};

/// 没有其他筛选时，此行数以内随候选项一并同步统计。
pub(super) const COUNT_IMMEDIATE_ROWS: usize = 100_000;
/// 有其他筛选时，超过此行数改由后台线程统计，避免打开弹窗时卡住界面。
const CASCADE_IMMEDIATE_ROWS: u32 = 20_000;

type ItemCounts = HashMap<String, u32>;
// None means the hypothetical report could not be computed. Some(empty)
// is a successful count in which no records meet the other filters.
type ScopeSlot = Arc<OnceLock<Option<ItemCounts>>>;

fn unavailable_hint() -> &'static str {
    pick(
        "暂时无法按其他字段筛选统计，显示全部项目。请缩小数据范围后重试。",
        "Counts with the other filters are unavailable. Showing all items. Reduce the source range and retry.",
    )
}

/// 后台统计中的联动结果。弹窗关闭或重新收窄后结果槽随之释放，排队中的任务直接退出。
#[derive(Clone, Debug)]
pub(super) struct PendingScope {
    slot: ScopeSlot,
    /// 结果是否用于收窄列表；`false` 表示列表已可用，只差计数。
    narrows: bool,
    /// 计数未就绪时点击的「重复项 / 唯一项」及当时的勾选版本。
    queued: Option<(ChoiceAction, u64)>,
}

/// 一次联动统计所需的只读快照；工作表与样式均为写时复制，克隆不复制单元格。
pub(in crate::pivot_ui) struct ScopeJob {
    pub(super) sheet: Sheet,
    pub(super) styles: sheetcore::style::StyleTable,
    pub(super) date_system: sheetcore::model::DateSystem,
    pub(super) model: PivotTableModel,
    pub(super) target: PivotFilterTarget,
    pub(super) col: u32,
    pub(super) group: GroupBy,
    pub(super) narrows: bool,
    pub(super) rows: u32,
}

impl ScopeJob {
    /// 小表立即得到结果，大表交给后台线程，返回稍后写入结果的槽位。
    fn start(self) -> Result<Option<ItemCounts>, ScopeSlot> {
        if self.rows <= CASCADE_IMMEDIATE_ROWS {
            return Ok(self.run());
        }
        let slot = ScopeSlot::default();
        let result = Arc::downgrade(&slot);
        let job = Arc::new(self);
        let queued = Arc::clone(&job);
        let submitted = crate::recalc_sched::bg_calc_worker_pool().submit(move || {
            if result.strong_count() == 0 {
                return;
            }
            let counts = queued.run();
            if let Some(slot) = result.upgrade() {
                let _ = slot.set(counts);
            }
        });
        if submitted.is_err() { Ok(job.run()) } else { Err(slot) }
    }

    fn run(&self) -> Option<ItemCounts> {
        sheetcore::formula::with_date_system(self.date_system, || {
            if self.narrows {
                cascading_field_item_counts(&self.sheet, &self.styles, &self.model, self.target)
            } else {
                Some(distinct_field_item_counts(
                    &self.sheet, Some(&self.styles), self.model.spec.source, self.col, &self.group, usize::MAX,
                ))
            }
        })
    }
}

impl GridFilterField {
    pub(super) fn start_scope(&mut self, job: ScopeJob) {
        self.scope_unavailable = false;
        let narrows = job.narrows;
        let slot = match job.start() {
            Ok(Some(counts)) => return self.set_scope(counts, narrows),
            Ok(None) => return self.scope_failed(),
            Err(slot) => slot,
        };
        self.scope = None;
        // 旧的联动计数不能在新结果就绪前继续显示。
        self.item_counts.clear();
        self.pending_scope = Some(PendingScope { slot, narrows, queued: None });
        self.flat_cache.valid = false;
        self.date_cache.valid = false;
        self.refresh_has_date_items();
    }

    pub(super) fn scope_len(&self) -> usize {
        self.scope.as_ref().map_or(self.items.len(), Vec::len)
    }

    pub(super) fn scope_index(&self, pos: usize) -> usize {
        self.scope.as_ref().map_or(pos, |scope| scope[pos])
    }

    pub(super) fn count_in_scope(&self, keys: &HashSet<String>) -> usize {
        (0..self.scope_len())
            .filter(|&pos| keys.contains(&self.items[self.scope_index(pos)].key))
            .count()
    }

    pub(super) fn refresh_has_date_items(&mut self) {
        self.has_date_items = (0..self.scope_len())
            .any(|pos| self.item_dates.get(self.scope_index(pos)).is_some_and(Option::is_some));
    }

    /// 列表内容尚未按其他字段收窄，此时不能展示整列项目误导用户。
    pub(super) fn scope_loading(&self) -> bool {
        self.pending_scope.as_ref().is_some_and(|p| p.narrows)
    }

    pub(super) fn scope_hint(&self) -> Option<String> {
        if self.scope_unavailable {
            return Some(unavailable_hint().to_owned());
        }
        let hidden = self.items.len() - self.scope_len();
        (hidden > 0).then(|| {
            if is_en() {
                format!("{hidden} items have no records under the other fields' filters and are not listed")
            } else {
                format!("另有 {hidden} 项在其他字段的筛选下没有记录，未列出")
            }
        })
    }

    fn scope_failed(&mut self) {
        self.set_scope(ItemCounts::new(), false);
        self.scope_unavailable = true;
    }

    pub(super) fn set_scope(&mut self, counts: ItemCounts, narrows: bool) {
        self.scope_unavailable = false;
        self.scope = narrows
            .then(|| {
                (0..self.items.len())
                    .filter(|&i| counts.contains_key(&self.items[i].key))
                    .collect::<Vec<_>>()
            })
            .filter(|scope| scope.len() < self.items.len());
        self.item_counts = counts;
        self.pending_scope = None;
        self.flat_cache.valid = false;
        self.date_cache.valid = false;
        self.refresh_has_date_items();
    }

    /// 取回后台统计结果。返回 `true` 表示仍在等待。
    pub(super) fn poll_scope(&mut self) -> bool {
        let Some(pending) = &self.pending_scope else {
            return false;
        };
        let abandoned = Arc::weak_count(&pending.slot) == 0;
        let Some(counts) = pending.slot.get().cloned() else {
            if abandoned {
                // 任务异常退出：退回整列候选项，不让列表一直停在加载状态。
                self.scope_failed();
            }
            return self.pending_scope.is_some();
        };
        let Some(counts) = counts else {
            self.scope_failed();
            return false;
        };
        let (narrows, queued) = (pending.narrows, pending.queued);
        self.set_scope(counts, narrows);
        if let Some((action, rev)) = queued
            && rev == self.selection_rev
        {
            self.apply_choice_action(action);
        }
        false
    }

    /// 与普通筛选同一组「(全选) / 重复项 / 唯一项 / 反选」。
    pub(super) fn draw_choice_header(
        &self,
        ui: &mut egui::Ui,
        width: f32,
        all_label: &str,
        checked: usize,
        visible: usize,
    ) -> Option<ChoiceAction> {
        let label = if self.search.trim().is_empty() {
            all_label
        } else {
            pick("(全选搜索结果)", "(Select All Matches)")
        };
        let all = visible > 0 && checked == visible;
        let count = format!("{checked}/{visible}");
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.set_width((width - 16.0).max(120.0));
            choice_header(ui, label, Some(&count), all, checked > 0 && !all)
        })
        .inner
    }

    pub(super) fn apply_choice_action(&mut self, action: ChoiceAction) {
        if matches!(action, ChoiceAction::Duplicates | ChoiceAction::Unique) {
            if self.scope_unavailable { return }
            if let Some(pending) = &mut self.pending_scope {
                pending.queued = Some((action, self.selection_rev));
                return;
            }
        }
        let searching = !self.search.trim().is_empty();
        let visible: Vec<usize> = (0..self.scope_len())
            .map(|pos| self.scope_index(pos))
            .filter(|&i| !searching || pivot_item_matches_query(&self.items[i], &self.search))
            .collect();
        let all_on = !visible.is_empty()
            && visible.iter().all(|&i| self.selected.contains(&self.items[i].key));
        self.mark_selection_changed();
        if !searching {
            match action {
                // 未搜索时「全选」针对整个字段：勾上等于不筛选本字段，取消后再点选即只留所选。
                ChoiceAction::SelectAll if !all_on => {
                    self.selected = self.items.iter().map(|it| it.key.clone()).collect();
                    return;
                }
                // 重复项 / 唯一项与「仅此」一样是明确的取舍，不保留列表外的旧勾选。
                ChoiceAction::SelectAll | ChoiceAction::Duplicates | ChoiceAction::Unique => {
                    self.selected.clear();
                }
                ChoiceAction::Invert => {}
            }
        }
        for i in visible {
            let key = &self.items[i].key;
            let was_on = self.selected.contains(key);
            let on = match action {
                ChoiceAction::SelectAll => !all_on,
                _ => action.selected(was_on, self.item_counts.get(key).copied().unwrap_or(0)),
            };
            if on && !was_on {
                self.selected.insert(key.clone());
            } else if !on && was_on {
                self.selected.remove(key);
            }
        }
    }
}

/// 字段设置与报表筛选对话框的联动状态。对话框仍持有整列项目，只把列表收窄到有记录的部分。
#[derive(Clone, Debug, Default)]
pub(crate) enum DialogScope {
    #[default]
    NotStarted,
    Loading(ScopeSlot),
    Whole,
    Unavailable,
    Narrowed(Vec<DistinctFieldItem>),
}

impl DialogScope {
    /// 首次绘制时启动统计，之后取回结果。`job` 返回 `None` 表示没有其他筛选。
    pub(in crate::pivot_ui) fn sync(
        &mut self,
        ctx: &egui::Context,
        all: &[DistinctFieldItem],
        job: impl FnOnce() -> Option<ScopeJob>,
    ) {
        let counts = match self {
            Self::NotStarted => match job().filter(|job| job.narrows).map(ScopeJob::start) {
                None => {
                    *self = Self::Whole;
                    return;
                }
                Some(Ok(counts)) => counts,
                Some(Err(slot)) => {
                    *self = Self::Loading(slot);
                    ctx.request_repaint_after(std::time::Duration::from_millis(32));
                    return;
                }
            },
            Self::Loading(slot) => {
                let abandoned = Arc::weak_count(slot) == 0;
                match slot.get().cloned() {
                    Some(counts) => counts,
                    None if abandoned => {
                        *self = Self::Unavailable;
                        return;
                    }
                    None => {
                        ctx.request_repaint_after(std::time::Duration::from_millis(32));
                        return;
                    }
                }
            }
            Self::Whole | Self::Unavailable | Self::Narrowed(_) => return,
        };
        let Some(counts) = counts else {
            *self = Self::Unavailable;
            return;
        };
        let present: Vec<_> = all.iter().filter(|it| counts.contains_key(&it.key)).cloned().collect();
        *self = if present.len() < all.len() { Self::Narrowed(present) } else { Self::Whole };
    }

    pub(in crate::pivot_ui) fn show_warning(&self, ui: &mut egui::Ui) {
        if matches!(self, Self::Unavailable) {
            ui.label(unavailable_hint());
        }
    }

    /// 当前应展示的项目；`None` 表示仍在统计。
    pub(in crate::pivot_ui) fn list<'a>(
        &'a self,
        all: &'a [DistinctFieldItem],
    ) -> Option<&'a [DistinctFieldItem]> {
        match self {
            Self::NotStarted | Self::Loading(_) => None,
            Self::Whole | Self::Unavailable => Some(all),
            Self::Narrowed(items) => Some(items),
        }
    }
}

/// 联动统计期间占住列表位置，弹窗不跳动。
pub(in crate::pivot_ui) fn draw_loading(ui: &mut egui::Ui, width: f32, height: f32) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        egui::Layout::centered_and_justified(egui::Direction::TopDown),
        |ui| {
            ui.label(
                egui::RichText::new(pick(
                    "正在按其他字段的筛选统计…",
                    "Applying the other fields' filters…",
                ))
                .size(12.0)
                .color(theme::palette().text_weak),
            );
        },
    );
}
