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
    /// 计数未就绪时点击的「重复项 / 唯一项」及当时的勾选版本、搜索范围。
    queued: Option<(ChoiceAction, u64, String)>,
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
        let (narrows, queued) = (pending.narrows, pending.queued.clone());
        self.set_scope(counts, narrows);
        if let Some((action, rev, query)) = queued
            && rev == self.selection_rev
        {
            self.apply_action_to_query(action, &query);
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

    pub(super) fn choice_waiting_for_counts(&self) -> bool {
        self.pending_scope.as_ref()
            .and_then(|p| p.queued.as_ref())
            .is_some_and(|(_, rev, _)| *rev == self.selection_rev)
    }

    pub(super) fn apply_choice_action(&mut self, action: ChoiceAction) {
        if matches!(action, ChoiceAction::Duplicates | ChoiceAction::Unique) {
            if self.scope_unavailable { return }
            if let Some(pending) = &mut self.pending_scope {
                pending.queued = Some((action, self.selection_rev, self.search.clone()));
                return;
            }
        }
        self.apply_action_to_query(action, &self.search.clone());
    }

    fn apply_action_to_query(&mut self, action: ChoiceAction, query: &str) {
        let searching = !query.trim().is_empty();
        let visible: Vec<usize> = (0..self.scope_len())
            .map(|pos| self.scope_index(pos))
            .filter(|&i| !searching || pivot_item_matches_query(&self.items[i], query))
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

#[cfg(test)]
mod deferred_selection {
    use super::*;
    use crate::pivot_ui::refresh_tests::{number, text};
    use crate::test_env::TestEnv;

    use std::time::{Duration, Instant};
    fn fresh() -> (egui::Context, Box<SheetApp>) {
        let ctx = eframe::egui::Context::default();
        let mk = || {
            let mut p = crate::ui_prefs::UiPrefs::default();
            p.user_name = "synthetic".into();
            let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
            app.workspace.detached_canvas = false;
            app
        };

        ctx.set_fonts(crate::font_defs());
        let mut a = mk();
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        assert!(a.net.is_none() && !a.doc.audit.audit_state.tracking_active(&a.wb));
        a.wb.sheets.truncate(1);
        a.wb.sheet_mut(0).name = "Data".into();
        a.wb.sheets.push(Sheet::new("Report"));
        a.sheet_idx = 1;
        (ctx, a)
    }
    fn val(col: u32) -> ValueField {
        ValueField {
            col,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }
    }
    fn spec(last_row: u32, row_col: u32, val_col: u32) -> PivotSpec2 {
        PivotSpec2 {
            source: (0, 0, last_row, val_col),
            rows: vec![AxisField::plain(row_col)],
            cols: vec![],
            values: vec![val(val_col)],
            filters: vec![],
            layout: PivotLayout::default(),
        }
    }
    fn create(a: &mut SheetApp, n: &str, anchor: (u32, u32), spec: PivotSpec2) -> u64 {
        let mut p = PivotTableModel::new(
            n.into(),
            "Data".into(),
            Some(a.wb.sheet(0).identity),
            1,
            anchor,
            spec,
        );
        p.options.auto_refresh = false;
        p.options.auto_expand_source = false;
        p.ensure_ext_synced();
        let id = p.id;
        a.wb.pivots.push(p);
        id
    }
    fn refresh(a: &mut SheetApp, id: u64) {
        assert!(
            a.recompute_pivot_by_id_checked(id, "seed", false),
            "{}",
            a.status
        );
        settle(a);
    }
    fn settle(a: &mut SheetApp) {
        let until = Instant::now() + Duration::from_secs(25);
        while a.pivot_ui.bg_rx.is_some()
            || a.pivot_ui.bg_filter_pages_rx.is_some()
            || a.pivot_ui.bg_drill_rx.is_some()
            || a.has_pending_save()
        {
            a.poll_pivot_model_bg();
            a.poll_save();
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn source(a: &mut SheetApp, n: u32, different: bool) {
        let s = a.wb.sheet_mut(0);
        for (c, h) in ["Region", "Item", "Amount"].into_iter().enumerate() {
            s.set(0, c as u32, text(h));
        }
        for r in 1..=n {
            s.set(r, 0, text(if r % 2 == 1 { "East" } else { "West" }));
            s.set(
                r,
                1,
                text(if !different || r % 2 == 1 {
                    "Pen"
                } else {
                    "Book"
                }),
            );
            s.set(r, 2, number(if r % 2 == 1 { 100. } else { 200. }));
        }
    }
    fn button(o: &egui::FullOutput, n: &str) -> Option<egui::Pos2> {
        fn walk(s: &egui::Shape, n: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == n => Some(t.pos + t.galley.size() * 0.5),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, n)),
                _ => None,
            }
        }
        o.shapes.iter().find_map(|s| walk(&s.shape, n))
    }

    type Paint = fn(&mut SheetApp, &egui::Context);
    fn frame(
        a: &mut SheetApp,
        ctx: &egui::Context,
        paint: Paint,
        ev: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1800., 1300.),
                )),
                events: ev,
                ..Default::default()
            },
            |ctx| paint(a, ctx),
        )
    }
    fn quiet(a: &mut SheetApp, ctx: &egui::Context, paint: Paint) -> egui::FullOutput {
        for _ in 0..5 {
            let _ = frame(a, ctx, paint, vec![]);
        }
        frame(a, ctx, paint, vec![])
    }
    fn mouse(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }
    fn click(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, pos: Pos2) {
        let _ = frame(a, ctx, paint, vec![egui::Event::PointerMoved(pos)]);
        let _ = frame(a, ctx, paint, vec![mouse(pos, true)]);
        let _ = frame(a, ctx, paint, vec![mouse(pos, false)]);
    }
    fn label(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, name: &str, en: &str) -> bool {
        let o = quiet(a, ctx, paint);
        if let Some(pos) = button(&o, name).or_else(|| button(&o, en)) {
            click(a, ctx, paint, pos);
            true
        } else {
            let labels = o
                .shapes
                .iter()
                .filter_map(|e| {
                    if let egui::Shape::Text(t) = &e.shape {
                        Some(t.galley.text())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            println!("miss={name} labels={labels:?}");
            false
        }
    }
    #[test]
    fn unique_action_uses_the_click_scope_and_waits_for_real_counts() {
        let _e = TestEnv::new("deferred-pivot");
        let _display_guard = _e.chinese_controls();
        _e.sc("SC_AUTO_SHARE", "0");
        let (_, mut base) = fresh();
        let n = COUNT_IMMEDIATE_ROWS as u32 + 7;
        source(&mut base, n, false);
        base.wb.sheet_mut(0).set(n, 0, text("North"));
        let id = create(&mut base, "Sales", (0, 0), spec(n, 0, 2));
        refresh(&mut base, id);
        for scenario in [
            "confirm_ready",
            "confirm_early",
            "clear_early",
            "clear_after",
            "click_other",
            "cancel",
        ] {
            let (ctx, mut a) = fresh();
            a.wb = base.wb.clone();
            let p: Paint = SheetApp::draw_pivot_grid_filter_popup;
            a.open_pivot_grid_filter(id, PivotFilterTarget::RowField(0), Pos2::new(60., 40.));
            let f = &mut a.pivot_ui.grid_filter.as_mut().unwrap().fields[0];
            let pending = f.pending_scope.as_mut().expect("large field queues counts");
            assert!(!pending.narrows);
            // Delay just the completion of the actual count result across chosen UI frames.
            let real = std::mem::take(&mut pending.slot);
            let hold = pending.slot.clone();
            let worker = Arc::downgrade(&hold);
            let state = |a: &SheetApp| {
                if let Some(st) = &a.pivot_ui.grid_filter {
                    let f = &st.fields[0];
                    let mut chosen = f.selected.iter().collect::<Vec<_>>();
                    chosen.sort();
                    format!(
                        "pending={} queued={:?} valid={} selected={chosen:?} search={} rev={}",
                        f.pending_scope.is_some(),
                        f.pending_scope.as_ref().and_then(|s| s.queued.as_ref()),
                        f.valid(),
                        f.search,
                        f.selection_rev
                    )
                } else {
                    "closed".into()
                }
            };

            let original = a.undo.depth();
            let initial_dirty = a.wb.dirty;
            let _ = quiet(&mut a, &ctx, p);
            if scenario.starts_with("clear") {
                let _ = frame(&mut a, &ctx, p, vec![egui::Event::Text("East".into())]);
            }
            if scenario.starts_with("clear") {
                assert_eq!(
                    a.pivot_ui.grid_filter.as_ref().unwrap().fields[0].search,
                    "East"
                );
            }
            let hit = label(&mut a, &ctx, p, "唯一项", "Unique");
            assert!(hit);
            assert!(
                a.pivot_ui.grid_filter.as_ref().unwrap().fields[0]
                    .pending_scope
                    .as_ref()
                    .unwrap()
                    .queued
                    .is_some()
            );
            println!("deferred={scenario} unique_hit={hit} {}", state(&a));
            if scenario == "confirm_early" {
                let hit = label(&mut a, &ctx, p, "确定", "OK");
                println!("deferred={scenario} ok_hit={hit} {}", state(&a));
            }
            if scenario == "confirm_early" {
                assert!(
                    a.pivot_ui.grid_filter.is_some(),
                    "OK must not accept all before counting"
                );
                assert_eq!((a.undo.depth(), a.wb.dirty), (original, initial_dirty));
            }
            if scenario == "cancel" {
                assert!(label(&mut a, &ctx, p, "取消", "Cancel"));
                assert!(a.pivot_ui.grid_filter.is_none());
            }
            if scenario == "click_other" {
                let hit = label(&mut a, &ctx, p, "West", "West");
                assert!(hit);
                println!("deferred={scenario} item_hit={hit} {}", state(&a));
            }
            let clear = |a: &mut SheetApp| {
                let f = &mut a.pivot_ui.grid_filter.as_mut().unwrap().fields[0];
                f.search.clear();
                f.pre_search_selected = None;
                f.append_search = false;
                let _ = frame(a, &ctx, p, vec![]);
            };
            if scenario == "clear_early" {
                clear(&mut a);
            }
            let start = Instant::now();
            while real.get().is_none() {
                std::thread::sleep(Duration::from_millis(1));
                assert!(start.elapsed().as_secs() < 20);
            }
            let counts = real.get().unwrap().as_ref().expect("successful count");
            assert_eq!(
                n, 100_007,
                "review expected amounts if the threshold changes"
            );
            assert_eq!(counts.get("East"), Some(&50_003));
            assert_eq!(counts.get("West"), Some(&50_003));
            assert_eq!(counts.get("North"), Some(&1));
            assert!(hold.set(real.get().unwrap().clone()).is_ok());
            drop(worker);
            let _ = frame(&mut a, &ctx, p, vec![]);
            if scenario == "clear_after" {
                clear(&mut a);
            }

            if scenario == "cancel" {
                assert!(a.pivot_ui.grid_filter.is_none());
                assert_eq!((a.undo.depth(), a.wb.dirty), (original, initial_dirty));
                let q = &a.wb.pivots[0];
                assert_eq!(
                    a.wb.sheet(1).value(q.rect.2, q.rect.3),
                    sheetcore::Value::Number(15_001_000.)
                );
                continue;
            }
            let (expected_hidden, total) = match scenario {
                "clear_early" | "clear_after" => (vec!["East"], 10_000_700.),
                "click_other" => (vec!["West"], 5_000_400.),
                _ => (vec!["East", "West"], 100.),
            };
            assert!(
                a.pivot_ui.grid_filter.as_ref().unwrap().fields[0]
                    .pending_scope
                    .is_none()
            );
            assert!(label(&mut a, &ctx, p, "确定", "OK"));
            settle(&mut a);
            assert!(a.pivot_ui.grid_filter.is_none());
            assert_eq!(a.undo.depth(), (original.0 + 1, 0));
            let check = |w: &sheetcore::Workbook| {
                let q = &w.pivots[0];
                let mut hidden = q.options.row_ext[0].hidden_items.clone();
                hidden.sort();
                assert_eq!(hidden, expected_hidden, "{scenario}");
                assert_eq!(
                    w.sheet(1).value(q.rect.2, q.rect.3),
                    sheetcore::Value::Number(total)
                );
            };
            check(&a.wb);
            // Keep the large source in memory except for a representative persistence check.
            if scenario == "confirm_early" {
                let path = _e.path("unique-north.xlsx");
                sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
                check(&sheetcore::xlsx::load(&path).unwrap());
            }
            a.do_undo(false);
            settle(&mut a);
            let q = &a.wb.pivots[0];
            assert_eq!(
                a.wb.sheet(1).value(q.rect.2, q.rect.3),
                sheetcore::Value::Number(15_001_000.)
            );
            a.do_undo(true);
            settle(&mut a);
            check(&a.wb);
        }
    }
}
