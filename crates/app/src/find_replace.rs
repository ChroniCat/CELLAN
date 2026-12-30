//! 查找与替换独立窄接口模块（M2-2a）。
//!
//! 本模块承接原本散落在 `main.rs` 中的查找替换状态、范围同步、单元格/批注替换写操作
//! 以及“查找与替换 / 查找全部结果”UI 渲染，遵循两条强约束边界：
//! - **UI / 决策路径**：仅借用窄上下文 [`FindUiCtx`] / [`FindAllWindowCtx`]，返回动作列表
//!   [`Vec<FindUiAction>`] 交由调用方派发，不持有宿主状态引用；
//! - **写操作路径**：仅通过窄门面 trait [`FindReplaceHost`] 交互，每次修改通过短生命周期
//!   `host.ctx_mut()` 获取 [`FindReplaceCtx`]（保留 `wb` 字段名以保持 M1 裸写棘轮精确追踪），
//!   并在调用任何事务/重算/协作钩子前释放该借用，杜绝双 `&mut self` 借用冲突；
//! - 本模块生产代码对顶层应用结构体完全不可见（0 反向耦合）。

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use sheetcore::model::Workbook;
use sheetcore::search::{Hit, SearchOpts, SearchOrder};

use crate::app_state::FindJobsState;
use crate::find_navigation::SingleReplacePlan;
use crate::{cell_name, col_label, paint_fitted_label, theme, ui_icons, ui_kit};

/// 不区分大小写地把 needle 换成 repl（保留原文其余部分）
#[allow(dead_code)]
pub(crate) fn replace_ignore_case(hay: &str, needle: &str, repl: &str, case_sensitive: bool) -> String {
    if needle.is_empty() {
        return hay.to_string();
    }
    if case_sensitive {
        return hay.replace(needle, repl);
    }
    let lower = hay.to_lowercase();
    let nl = needle.to_lowercase();
    let mut out = String::with_capacity(hay.len());
    let mut i = 0usize;
    while let Some(p) = lower[i..].find(&nl) {
        let at = i + p;
        out.push_str(&hay[i..at]);
        out.push_str(repl);
        i = at + nl.len();
    }
    out.push_str(&hay[i..]);
    out
}

#[derive(Clone, Default)]
pub(crate) struct FindState {
    pub(crate) open: bool,
    pub(crate) tab: u8,
    pub(crate) find: String,
    pub(crate) replace: String,
    pub(crate) match_case: bool,
    pub(crate) whole_cell: bool,
    /// 启用 Excel 通配符（`*`、`?`、`~`）
    pub(crate) use_wildcards: bool,
    /// 在批注中查找
    pub(crate) in_comments: bool,
    /// 仅匹配加粗格式单元格
    pub(crate) match_bold: bool,
    /// 按格式筛选：单元格填充底色（`Some(Some(rgb))` 指定底色，`Some(None)` 无填充，`None` 不限）
    pub(crate) match_fill: Option<Option<[u8; 3]>>,
    /// 按格式筛选：字体颜色（`Some(rgb)` 指定字色，`None` 不限）
    pub(crate) match_font_color: Option<[u8; 3]>,
    /// 仅查找/替换可见单元格，跳过筛选隐藏行与手动隐藏的行、列。
    pub(crate) skip_hidden: bool,
    /// 本次查找会话中用户是否显式修改过 `skip_hidden`（避免覆盖用户主动选择）
    pub(crate) skip_hidden_user_override: bool,
    /// 最近搜索记录（最多 10 条，按最近使用去重排序）
    pub(crate) history: Vec<String>,
    /// 查找对话框当前是否处于键盘活跃态（用于区分对话框内 `↑`/`↓` 选结果与网格方向键）
    pub(crate) dialog_kb_active: bool,
    /// 打开或重新唤起查找会话时，在首帧聚焦并全选「查找内容」输入框（消费一次）
    pub(crate) focus_select_query: bool,
    /// 0 = 当前工作表，1 = 整个工作簿，2 = 当前选区
    pub(crate) scope: u8,
    /// false = 行优先，true = 列优先
    pub(crate) order_column: bool,
    /// scope==2 时锁定的搜索选区：与命中光标分离，连续“下一个”不会退化成单格
    pub(crate) session_rect: Option<(u32, u32, u32, u32)>,
    /// scope==2 时锁定的全部选区（主选区 + Ctrl 多选块），按选区快照顺序去重。
    /// `find_next` 会清空当前 extra_sel，不能靠它保存搜索范围。
    pub(crate) session_rects: Vec<(u32, u32, u32, u32)>,
    /// true = 在公式文本里查找/替换
    pub(crate) in_formula: bool,
    /// 值模式命中公式结果时，是否允许把公式替换成常量（默认否，避免静默破坏公式）
    pub(crate) replace_formula_results: bool,
    /// scope==2 是否由多格选区自动切换而来
    pub(crate) auto_selection_scope: bool,
    /// 非选区模式下的用户偏好范围（0 = 当前工作表，1 = 整个工作簿）
    pub(crate) non_selection_scope: u8,
    /// 内嵌结果列表是否由用户手动收起（默认展开）
    pub(crate) results_collapsed: bool,
    /// 通过“查找下一个/上一个”跳转后，通知内嵌结果列表滚到该命中（消费一次）
    pub(crate) scroll_to_hit: Option<Hit>,
    /// 上一次观察到的网格选区签名 `(sheet_idx, sel_rect, extra_sel)`，
    /// 用于区分“查找自己跳转”与“用户在网格中主动选新列/区域”
    pub(crate) observed_sel: Option<(usize, (u32, u32, u32, u32), Vec<(u32, u32, u32, u32)>)>,
    /// 输入防抖：最近一次键入修改查询词的时刻
    pub(crate) debounce_since: Option<f64>,
    /// 范围/选项/选区变更后需要立即刷新内嵌结果列表
    pub(crate) results_dirty: bool,
    pub(crate) hits: usize,
    /// 查找全部结果窗口
    pub(crate) find_all_open: bool,
    pub(crate) find_all: Arc<Vec<Hit>>,
    // Associate the notice with the accepted result list. A new query or an
    // obsolete worker cannot change the count shown for another snapshot.
    pub(crate) clipped_hits: std::sync::Weak<Vec<Hit>>,
}

pub(crate) fn blank_limit_notice(en: bool) -> String {
    let limit = sheetcore::search::MAX_STYLED_BLANK_SEARCH_HITS;
    if en {
        format!("Only the first {limit} colored blank cells are listed. Total unknown.")
    } else {
        format!("着色空白格仅列出前 {limit} 处，总数未统计")
    }
}

impl FindState {
    pub(crate) fn clipped(&self, hits: &Arc<Vec<Hit>>) -> bool {
        self.clipped_hits.as_ptr() == Arc::as_ptr(hits)
    }

    pub(crate) fn has_format_filter(&self) -> bool {
        self.match_bold || self.match_fill.is_some() || self.match_font_color.is_some()
    }

    pub(crate) fn has_query(&self) -> bool {
        !self.find.is_empty() || self.has_format_filter()
    }

    pub(crate) fn record_history(&mut self) {
        if self.find.trim().is_empty() {
            return;
        }
        let term = self.find.clone();
        self.history.retain(|h| h != &term);
        self.history.insert(0, term);
        self.history.truncate(10);
    }

    pub(crate) fn clear_session_transient(&mut self) {
        self.session_rect = None;
        self.session_rects.clear();
        if self.session_rects.capacity() > 64 {
            self.session_rects.shrink_to_fit();
        }
        self.find_all = Default::default();
        self.find_all_open = false;
        self.scroll_to_hit = None;
        self.observed_sel = None;
        self.debounce_since = None;
        self.results_dirty = true;
        self.skip_hidden = false;
        self.skip_hidden_user_override = false;
        self.replace_formula_results = false;
        self.dialog_kb_active = false;
        self.focus_select_query = false;
        if self.auto_selection_scope && self.scope == 2 {
            self.scope = self.non_selection_scope.min(1);
            self.auto_selection_scope = false;
        }
    }

    pub(crate) fn search_opts(&self) -> SearchOpts {
        SearchOpts {
            match_case: self.match_case,
            whole_cell: self.whole_cell,
            in_formula: self.in_formula,
            use_wildcards: self.use_wildcards,
            in_comments: self.in_comments,
            skip_hidden: self.skip_hidden,
            match_fill: self.match_fill,
            match_font_color: self.match_font_color,
            match_bold: self.match_bold.then_some(true),
        }
    }

    pub(crate) fn search_order(&self) -> SearchOrder {
        if self.order_column {
            SearchOrder::ColumnMajor
        } else {
            SearchOrder::RowMajor
        }
    }

    /// scope==2 的选区快照：主矩形 + Ctrl 多选矩形；没有快照时退回当前选择。
    pub(crate) fn active_rects(
        &self,
        main_rect: (u32, u32, u32, u32),
        extra_sel: &[(u32, u32, u32, u32)],
    ) -> Vec<(u32, u32, u32, u32)> {
        if self.scope != 2 {
            return Vec::new();
        }
        if !self.session_rects.is_empty() {
            return self.session_rects.clone();
        }
        let mut rects: Vec<(u32, u32, u32, u32)> = extra_sel
            .iter()
            .copied()
            .chain(std::iter::once(self.session_rect.unwrap_or(main_rect)))
            .map(|(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
            .collect();
        rects.sort_unstable();
        rects.dedup();
        rects
    }

    /// 零分配格式化当前选区范围文案（稀疏数千选区时不每帧克隆排序 `extra_sel`）。
    pub(crate) fn format_active_scope(
        &self,
        main_rect: (u32, u32, u32, u32),
        extra_sel: &[(u32, u32, u32, u32)],
    ) -> String {
        if self.scope != 2 {
            return format_find_scope_rects(&[]);
        }
        if !self.session_rects.is_empty() {
            return format_find_scope_rects(&self.session_rects);
        }
        let raw_main = self.session_rect.unwrap_or(main_rect);
        let m = (
            raw_main.0.min(raw_main.2),
            raw_main.1.min(raw_main.3),
            raw_main.0.max(raw_main.2),
            raw_main.1.max(raw_main.3),
        );
        if extra_sel.is_empty() {
            return format_find_scope_rect(m);
        }
        if extra_sel.len() >= 2 {
            let mut prev = extra_sel[0];
            let mut strictly_sorted_norm = prev.0 <= prev.2 && prev.1 <= prev.3;
            if strictly_sorted_norm {
                for &r in &extra_sel[1..] {
                    if r.0 > r.2 || r.1 > r.3 || prev >= r {
                        strictly_sorted_norm = false;
                        break;
                    }
                    prev = r;
                }
            }
            if strictly_sorted_norm {
                let m_present = extra_sel.binary_search(&m).is_ok();
                let total = extra_sel.len() + usize::from(!m_present);
                if total == 2 {
                    return format_find_scope_rects(extra_sel);
                }
                let first = extra_sel[0].min(m);
                let en = crate::i18n::is_en();
                return if en {
                    format!("{} ({total} ranges)", format_find_scope_rect(first))
                } else {
                    format!("{} 等 {total} 处", format_find_scope_rect(first))
                };
            }
        }
        let rects = self.active_rects(main_rect, extra_sel);
        format_find_scope_rects(&rects)
    }

    pub(crate) fn lock_rects(
        &mut self,
        main_rect: (u32, u32, u32, u32),
        extra_sel: &[(u32, u32, u32, u32)],
    ) {
        if self.scope != 2 || !self.session_rects.is_empty() {
            return;
        }
        self.session_rect = Some(main_rect);
        let mut rects: Vec<(u32, u32, u32, u32)> = extra_sel
            .iter()
            .copied()
            .chain(std::iter::once(main_rect))
            .map(|(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
            .collect();
        rects.sort_unstable();
        rects.dedup();
        self.session_rects = rects;
    }
}

/// 当前是否选中了多于一个单元格的区域（且不是全选整张工作表、也不是单个合并单元格）。
/// 选中整列（如 B 列）、整行、局部多格区域或 Ctrl 多选块时返回 true。
pub(crate) fn has_multi_cell_selection(
    wb: &Workbook,
    sheet_idx: usize,
    main_rect: (u32, u32, u32, u32),
    extra_sel: &[(u32, u32, u32, u32)],
) -> bool {
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    if !extra_sel.is_empty() {
        let m = (
            main_rect.0.min(main_rect.2),
            main_rect.1.min(main_rect.3),
            main_rect.0.max(main_rect.2),
            main_rect.1.max(main_rect.3),
        );
        if m.0 != m.2 || m.1 != m.3 {
            return true;
        }
        return extra_sel.iter().any(|&(r1, c1, r2, c2)| {
            let r = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
            r != m || r.0 != r.2 || r.1 != r.3
        });
    }
    let (r1, c1, r2, c2) = main_rect;
    if r1 == r2 && c1 == c2 {
        return false;
    }
    if r1 == 0 && c1 == 0 && r2 == MAX_ROWS - 1 && c2 == MAX_COLS - 1 {
        return false;
    }
    if wb.sheet(sheet_idx).merge_at(r1, c1) == Some((r1, c1, r2, c2)) {
        return false;
    }
    true
}

/// 在非模态查找窗口打开期间，感知用户在网格中主动切换选区（如点击 B 列列头或换选其他列）：
/// - 选中新的整列/整行/多格区域时，自动切换为「当前选区」并刷新结果；
/// - 尚未锁定选区前在网格点单格取消选区时，平滑退回原来的工作表/工作簿范围；
/// - 由查找跳转自身引发的选区变化会更新 `observed_sel`，不会误触发解锁。
pub(crate) fn sync_find_scope_with_grid_selection(
    find: &mut FindState,
    find_jobs: &mut FindJobsState,
    wb: &Workbook,
    sheet_idx: usize,
    main_rect: (u32, u32, u32, u32),
    extra_sel: &[(u32, u32, u32, u32)],
) {
    let Some(prev) = find.observed_sel.as_mut() else {
        find.observed_sel = Some((sheet_idx, main_rect, extra_sel.to_vec()));
        return;
    };
    if prev.0 == sheet_idx && prev.1 == main_rect && prev.2.as_slice() == extra_sel {
        return;
    }
    let sheet_changed = prev.0 != sheet_idx;
    prev.0 = sheet_idx;
    prev.1 = main_rect;
    prev.2.clear();
    prev.2.extend_from_slice(extra_sel);
    if extra_sel.is_empty() && prev.2.capacity() > 64 {
        prev.2.shrink_to_fit();
    }
    find.dialog_kb_active = false;
    let has_query = find.has_query();
    if has_multi_cell_selection(wb, sheet_idx, main_rect, extra_sel) {
        if find.scope != 2 {
            find.non_selection_scope = find.scope.min(1);
        }
        find.scope = 2;
        find.auto_selection_scope = true;
        find.session_rect = None;
        find.session_rects.clear();
        find_jobs.find_navigation = None;
        find.results_dirty = has_query;
    } else if sheet_changed {
        if find.scope == 2 {
            find.session_rect = None;
            find.session_rects.clear();
            if find.auto_selection_scope {
                find.scope = find.non_selection_scope.min(1);
                find.auto_selection_scope = false;
            }
            find_jobs.find_navigation = None;
            find.results_dirty = has_query;
        } else if find.scope == 0 {
            find.results_dirty = has_query;
        }
    } else if find.scope == 2 && find.session_rects.is_empty() && find.auto_selection_scope {
        find.scope = find.non_selection_scope.min(1);
        find.auto_selection_scope = false;
        find_jobs.find_navigation = None;
        find.results_dirty = has_query;
    }
}

/// 从 Ribbon/快捷键/搜索框开始一次新的查找会话：
/// 旧会话锁定的选区快照必须清掉，否则下一次“全部替换”仍会作用到旧区域；
/// 若当前选中了多格区域（如整列 B、多行或局部区域），自动将查找范围切到「当前选区」，
/// 若仅选中单格或全表全选，则自动恢复为工作表/工作簿范围。
/// 若当前表存在筛选隐藏行，默认开启「仅可见单元格」保护隐藏行数据不被误改。
/// 连续 Next 不走这里，会话内定位继续使用已锁定快照。
pub(crate) fn open_new_session(
    find: &mut FindState,
    find_jobs: &mut FindJobsState,
    wb: &Workbook,
    sheet_idx: usize,
    main_rect: (u32, u32, u32, u32),
    extra_sel: &[(u32, u32, u32, u32)],
) {
    let was_open = find.open;
    find_jobs.find_navigation = None;
    find.session_rect = None;
    find.session_rects.clear();
    if find.session_rects.capacity() > 64 {
        find.session_rects.shrink_to_fit();
    }
    find.find_all = Default::default();
    find.scroll_to_hit = None;
    find.debounce_since = None;
    let has_filtered_hidden = !wb.sheet(sheet_idx).hidden_rows.is_empty();
    if !was_open {
        find.replace_formula_results = false;
        find.skip_hidden_user_override = false;
        find.skip_hidden = has_filtered_hidden;
    } else if !find.skip_hidden_user_override && has_filtered_hidden {
        find.skip_hidden = true;
    }
    if has_multi_cell_selection(wb, sheet_idx, main_rect, extra_sel) {
        if find.scope != 2 {
            find.non_selection_scope = find.scope.min(1);
        }
        find.scope = 2;
        find.auto_selection_scope = true;
    } else {
        if find.scope == 2 {
            find.scope = find.non_selection_scope.min(1);
        }
        find.auto_selection_scope = false;
    }
    find.observed_sel = Some((sheet_idx, main_rect, extra_sel.to_vec()));
    find.dialog_kb_active = true;
    find.focus_select_query = true;
    find.results_dirty = find.has_query();
    find.open = true;
}

pub(crate) fn cancel_find_scan(
    find_jobs: &mut FindJobsState,
    indexing_summary: bool,
    status: &mut String,
) {
    if find_jobs.find_scan.take().is_some() || indexing_summary {
        find_jobs.find_navigation = None;
        *status = "已取消扫描".into();
    }
}

// ============================================================================
// Narrow Write Facade (`FindReplaceHost` + short-lived `FindReplaceCtx`)
// ============================================================================

/// 短生命周期替换状态视图。保留字段名 `wb` 以便 M1 架构棘轮词法精准计数。
pub(crate) struct FindReplaceCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) find: &'a mut FindState,
    pub(crate) status: &'a mut String,
    pub(crate) has_net: bool,
}

/// One preflighted cell. Only this planner can construct a replacement.
/// Notes and the generated thread summary always share a single owner.
pub(crate) struct CommentReplacement {
    position: (u32, u32),
    edit: sheetcore::undo::MetaEdit,
}

impl CommentReplacement {
    pub(crate) fn into_parts(self) -> ((usize, u32, u32), sheetcore::undo::MetaEdit) {
        ((self.edit.sheet, self.position.0, self.position.1), self.edit)
    }
}

/// 替换写操作的窄宿主门面（薄适配器由主模块提供，严禁暴露完整宿主类型）。
pub(crate) trait FindReplaceHost {
    fn ctx_mut(&mut self) -> FindReplaceCtx<'_>;
    fn plan_single_replace(&self, sheet: usize, r: u32, c: u32) -> SingleReplacePlan;
    fn find_next(&mut self, backwards: bool);
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], action: &str) -> bool;
    fn comment_write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], action: &str) -> bool;
    fn execute_single_replace(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        new_cell: sheetcore::Cell,
        new_style: Option<u16>,
    ) -> Result<bool, sheetcore::tx::TxError>;
    fn start_replace_scan(&mut self);
    #[allow(clippy::too_many_arguments)]
    fn replace_comment_text_at(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        needle: &str,
        replace: &str,
        whole_cell: bool,
        match_case: bool,
    ) -> Result<bool, String>;
    fn replace_all_comments_with_opts(&mut self) -> usize;
    fn thread_change_allowed(&mut self, needed: bool) -> bool;
    fn validate_thread_limits(
        &self,
        total_entries: usize,
        texts: &[&str],
        authors: &[&str],
    ) -> Result<(), String>;
    fn submit_comment_replacement(&mut self, change: CommentReplacement) -> bool;
}

pub(crate) fn replace_current(host: &mut impl FindReplaceHost) {
    let (si, (r, c)) = {
        let ctx = host.ctx_mut();
        (ctx.sheet_idx, ctx.sel)
    };
    match host.plan_single_replace(si, r, c) {
        SingleReplacePlan::EmptyNeedle => {
            let ctx = host.ctx_mut();
            if ctx.find.has_format_filter() {
                *ctx.status = "仅按格式查找不支持空关键词替换，请先输入要查找的内容".into();
            }
        }
        SingleReplacePlan::NotAMatch | SingleReplacePlan::NoChange => {
            host.ctx_mut().find.record_history();
            host.find_next(false);
        }
        SingleReplacePlan::Comment => {
            let (needle, replace, opts, whole_cell, match_case) = {
                let ctx = host.ctx_mut();
                ctx.find.record_history();
                (
                    ctx.find.find.clone(),
                    ctx.find.replace.clone(),
                    ctx.find.search_opts(),
                    ctx.find.whole_cell,
                    ctx.find.match_case,
                )
            };
            let res = if opts.use_wildcards {
                replace_comment_text_at_opts(host, si, r, c, &needle, &replace, &opts)
            } else {
                host.replace_comment_text_at(si, r, c, &needle, &replace, whole_cell, match_case)
            };
            match res {
                Ok(true) => {
                    *host.ctx_mut().status = format!("已替换 {} 的批注", cell_name(r, c));
                    host.find_next(false);
                }
                Ok(false) => {
                    host.find_next(false);
                }
                Err(_) => {}
            }
        }
        SingleReplacePlan::FormatLiteral => {
            host.ctx_mut().find.record_history();
            host.find_next(false);
            *host.ctx_mut().status = crate::i18n::pick(
                "匹配涉及显示格式，已保留原内容",
                "The match includes formatting. The original cell was preserved.",
            )
            .into();
        }
        SingleReplacePlan::FormulaResultProtected => {
            host.ctx_mut().find.record_history();
            let addr = cell_name(r, c);
            let msg = if crate::i18n::is_en() {
                format!("{addr} is a formula result. Enable “Replace matched formulas with fixed values” or search formulas.")
            } else {
                format!("{addr} 是公式结果，已跳过。可勾选“将匹配的公式改为固定值”或切换到公式模式")
            };
            host.find_next(false);
            // find_next 会写“找到…”，这里要保留真正的拒绝原因
            *host.ctx_mut().status = msg;
        }
        SingleReplacePlan::PivotProtected => {
            let ctx = host.ctx_mut();
            ctx.find.record_history();
            *ctx.status = "不能替换数据透视表中的单元格".into();
        }
        SingleReplacePlan::Ready(new_cell) => {
            host.ctx_mut().find.record_history();
            match host.execute_single_replace(si, r, c, new_cell, None) {
                Ok(true) => {
                    *host.ctx_mut().status = format!("已替换 {}", cell_name(r, c));
                    host.find_next(false);
                }
                Ok(false) => {
                    host.find_next(false);
                }
                Err(_) => {}
            }
        }
    }
}

pub(crate) fn replace_all(host: &mut impl FindReplaceHost) {
    let in_comments = {
        let ctx = host.ctx_mut();
        if ctx.find.find.is_empty() {
            if ctx.find.has_format_filter() {
                *ctx.status = "仅按格式查找不支持空关键词替换，请先输入要查找的内容".into();
            }
            return;
        }
        ctx.find.record_history();
        ctx.find.in_comments
    };
    if in_comments {
        let _ = host.replace_all_comments_with_opts();
        return;
    }
    // 后台查找完成后在当前文档一次提交，生成单个撤销步骤。
    host.start_replace_scan();
}

/// 支持通配符（`SearchOpts`）的单格批注/线程替换（与 `replace_comment_text_at` 同等保护、撤销与协作广播）。
pub(crate) fn replace_comment_text_at_opts(
    host: &mut impl FindReplaceHost,
    sheet: usize,
    r: u32,
    c: u32,
    needle: &str,
    replace: &str,
    opts: &SearchOpts,
) -> Result<bool, String> {
    if needle.is_empty() {
        return Ok(false);
    }
    let replacer = sheetcore::search::CompiledReplace::new(needle, replace, opts);
    let mut scratch = sheetcore::search::ReplaceScratch::default();
    replace_comment_with(host, sheet, r, c, |src| replacer.replace_with_scratch(src, &mut scratch))
}

/// Literal and wildcard searches differ only in how they transform text.
/// Keep the permission, ordered send, local commit and save receipt together.
pub(crate) fn replace_comment_with(
    host: &mut impl FindReplaceHost,
    sheet: usize,
    r: u32,
    c: u32,
    mut replace_one: impl FnMut(&str) -> String,
) -> Result<bool, String> {
    let key = sheetcore::model::CellRef::new(r, c);
    let (old_note, old_thread, has_net) = {
        let ctx = host.ctx_mut();
        if sheet >= ctx.wb.sheets.len() {
            return Ok(false);
        }
        let sh = ctx.wb.sheet(sheet);
        (
            sh.notes.get(&key).cloned(),
            sh.threads.get(&key).cloned(),
            ctx.has_net,
        )
    };
    if old_note.is_none() && old_thread.is_none() {
        return Ok(false);
    }
    let mut new_thread = old_thread.clone();
    let mut thread_changed = false;
    if let Some(ref mut tc) = new_thread {
        for e in &mut tc.entries {
            let next = replace_one(&e.text);
            if next != e.text {
                e.text = next;
                thread_changed = true;
            }
        }
    }
    let mut new_note = old_note.clone();
    let mut note_changed = false;
    if thread_changed {
        if let Some(ref tc) = new_thread {
            let updated = sheetcore::notes::Note {
                r,
                c,
                text: tc.summary_text(),
                author: tc.root_author().to_string(),
            };
            if new_note.as_ref() != Some(&updated) {
                new_note = Some(updated);
                note_changed = true;
            }
        }
    } else if old_thread.is_none()
        && let Some(ref mut n) = new_note
    {
        let next = replace_one(&n.text);
        if next != n.text {
            n.text = next;
            note_changed = true;
        }
    }
    if thread_changed {
        if !host.thread_change_allowed(true) {
            return Err(host.ctx_mut().status.clone());
        }
        if has_net
            && !sheetcore::sync::thread_snapshots_fit(
                old_thread.as_ref().into_iter().chain(new_thread.as_ref()),
            )
        {
            let err = "批注会话过长，本次更改超出协作同步上限".to_owned();
            *host.ctx_mut().status = err.clone();
            return Err(err);
        }
    }
    if !note_changed && !thread_changed {
        return Ok(false);
    }
    if let Some(ref tc) = new_thread {
        let texts: Vec<&str> = tc.entries.iter().map(|e| e.text.as_str()).collect();
        let authors: Vec<&str> = tc.entries.iter().map(|e| e.author.as_str()).collect();
        if let Err(err) = host.validate_thread_limits(tc.entries.len(), &texts, &authors) {
            *host.ctx_mut().status = err.clone();
            return Err(err);
        }
    } else if let Some(ref n) = new_note
        && let Err(err) = host.validate_thread_limits(0, &[n.text.as_str()], &[n.author.as_str()])
    {
        *host.ctx_mut().status = err.clone();
        return Err(err);
    }
    if !host.comment_write_preflight_on(sheet, &[(r, c)], "替换批注") {
        return Err(host.ctx_mut().status.clone());
    }
    let edit = sheetcore::undo::MetaEdit {
        sheet,
        notes: if note_changed {
            vec![((r, c), old_note, new_note)]
        } else {
            Vec::new()
        },
        threads: if thread_changed {
            vec![((r, c), old_thread, new_thread)]
        } else {
            Vec::new()
        },
        ..Default::default()
    };
    if !host.submit_comment_replacement(CommentReplacement { position: (r, c), edit }) {
        let err = format!("{} 的批注替换未能同步到协作成员，已保留原批注", cell_name(r, c));
        *host.ctx_mut().status = err.clone();
        return Err(err);
    }
    Ok(true)
}

// ============================================================================
// Narrow UI Context & Action Return (`FindUiCtx` -> `Vec<FindUiAction>`)
// ============================================================================

pub(crate) const FIND_INPUT_ID_KEY: &str = "find_dialog_query_input_id";
const FIND_COMPACT_BAR_KEY: &str = "find_dialog_compact_bar_mode";
const FIND_COMPACT_FOCUS_KEY: &str = "find_compact_bar_request_focus";

/// 读取当前是否处于右上角精简悬浮查找条模式（默认 `false`，保持既有完整对话框默认行为）。
pub(crate) fn is_compact_find_bar(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::new(FIND_COMPACT_BAR_KEY)))
        .unwrap_or(false)
}

/// 切换精简悬浮查找条模式，并在切换时自动请求搜索框聚焦。
pub(crate) fn set_compact_find_bar(ctx: &egui::Context, compact: bool) {
    ctx.data_mut(|d| {
        d.insert_temp(egui::Id::new(FIND_COMPACT_BAR_KEY), compact);
        d.insert_temp(egui::Id::new(FIND_COMPACT_FOCUS_KEY), true);
    });
}

/// 翻转精简悬浮查找条模式并返回切换后的状态。
#[allow(dead_code)]
pub(crate) fn toggle_compact_find_bar(ctx: &egui::Context) -> bool {
    let next = !is_compact_find_bar(ctx);
    set_compact_find_bar(ctx, next);
    next
}

/// 计算右上角精简悬浮查找条的视口内安全矩形（始终严格裁剪在屏幕边界内）。
pub(crate) fn compute_compact_find_bar_rect(screen: Rect) -> Rect {
    let safe = screen.shrink(8.0);
    let w = 436.0_f32.min(safe.width().max(220.0));
    let h = 38.0_f32;
    let x = (safe.right() - w - 8.0).clamp(safe.left(), (safe.right() - w).max(safe.left()));
    let y = (screen.top() + 84.0).clamp(safe.top(), (safe.bottom() - h).max(safe.top()));
    Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, h))
}

/// 为精简查找条格式化紧凑匹配计数（如 `1/12`、`–/12`、`0/0`），返回 `(文案, 是否零命中)`。
pub(crate) fn format_compact_match_counter(
    hits: Option<&[Hit]>,
    cur: Hit,
    order: SearchOrder,
    has_query: bool,
) -> Option<(String, bool)> {
    if !has_query {
        return None;
    }
    let hits = hits?;
    if hits.is_empty() {
        return Some(("0/0".to_owned(), true));
    }
    if let Some(idx) = sheetcore::search::position(hits, cur, order) {
        Some((format!("{}/{}", idx + 1, hits.len()), false))
    } else {
        Some((format!("–/{}", hits.len()), false))
    }
}

pub(crate) enum FindUiAction {
    OpenGoto,
    FindNext { backwards: bool },
    ReplaceCurrent,
    ReplaceAll,
    CountSummary,
    FindAllList,
    SelectAllHits,
    CancelScan,
    PickHit { hit: Hit, index: usize, total: usize },
    RefreshInlineHits,
}

pub(crate) struct FindUiCtx<'a> {
    pub(crate) is_editing: bool,
    pub(crate) wb: &'a Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) sel_rect: (u32, u32, u32, u32),
    pub(crate) extra_sel: &'a [(u32, u32, u32, u32)],
    pub(crate) find: &'a mut FindState,
    pub(crate) find_jobs: &'a mut FindJobsState,
    pub(crate) current_hits: Option<Arc<Vec<Hit>>>,
    pub(crate) is_indexing: bool,
    pub(crate) indexing_summary: bool,
}

pub(crate) struct FindAllWindowCtx<'a> {
    pub(crate) wb: &'a Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) sel_rect: (u32, u32, u32, u32),
    pub(crate) extra_sel: &'a [(u32, u32, u32, u32)],
    pub(crate) find: &'a mut FindState,
}

/// 键盘 `↑`/`↓` 直接在内嵌结果列表中上下切换命中行（不干扰下拉框或网格编辑）。
/// 返回 `Some(true)` 表示向上步进，`Some(false)` 表示向下步进。
pub(crate) fn consume_find_result_step_key(
    ctx: &egui::Context,
    is_editing: bool,
    find: &FindState,
) -> Option<bool> {
    let find_input_id_key = egui::Id::new(FIND_INPUT_ID_KEY);
    let find_input_focused = ctx
        .data(|d| d.get_temp::<egui::Id>(find_input_id_key))
        .is_some_and(|id| ctx.memory(|m| m.has_focus(id)));
    if is_editing
        || !(find_input_focused || find.dialog_kb_active)
        || !find.has_query()
        || find.results_collapsed
        || (is_compact_find_bar(ctx) && find.tab == 0)
        || ctx.memory(|m| m.any_popup_open())
    {
        return None;
    }
    let (down, up) = ctx.input(|i| {
        let clean = !i.modifiers.command && !i.modifiers.alt && !i.modifiers.shift;
        (
            clean && i.key_pressed(Key::ArrowDown),
            clean && i.key_pressed(Key::ArrowUp),
        )
    });
    if !(down || up) {
        return None;
    }
    let key = if up { Key::ArrowUp } else { Key::ArrowDown };
    ctx.input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, key);
        i.events
            .retain(|ev| !matches!(ev, egui::Event::Key { key: k, pressed: true, .. } if *k == key));
    });
    Some(up)
}

/// 判断本帧是否需要刷新内嵌结果列表（键入走 180ms 防抖；切范围/选项立即刷新）。
pub(crate) fn should_refresh_inline_hits(
    ctx: &egui::Context,
    find: &mut FindState,
    find_jobs: &FindJobsState,
    now: f64,
    has_current_hits: bool,
    is_indexing: bool,
) -> bool {
    let compact_find = is_compact_find_bar(ctx) && find.tab == 0;
    if !find.has_query()
        || (find.results_collapsed && !compact_find)
        || find_jobs.find_scan.is_some()
    {
        return false;
    }
    if find.results_dirty {
        find.results_dirty = false;
        find.debounce_since = None;
        true
    } else if let Some(since) = find.debounce_since {
        if now - since >= 0.18 {
            find.debounce_since = None;
            true
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
            false
        }
    } else {
        !has_current_hits && !is_indexing
    }
}

/// 精简悬浮查找条模式（VS Code / 飞书表格风格单行胶囊，贴靠视口右上角）。
fn show_compact_find_bar(
    ctx: &egui::Context,
    ui_ctx: &mut FindUiCtx<'_>,
) -> Vec<FindUiAction> {
    let mut actions = Vec::new();
    let find_input_id_key = egui::Id::new(FIND_INPUT_ID_KEY);
    let focus_req_key = egui::Id::new(FIND_COMPACT_FOCUS_KEY);
    let now = ctx.input(|i| i.time);
    let en = crate::i18n::is_en();
    let pal = theme::palette();

    let mut close = false;
    let mut do_find = false;
    let mut do_prev = false;
    let mut expand_full = false;
    let mut text_changed = false;
    let mut request_refresh = false;

    let screen = ctx.screen_rect();
    let bar_rect = compute_compact_find_bar_rect(screen);
    let bar_w = bar_rect.width();

    let area_id = egui::Id::new("find_compact_floating_bar");
    let want_focus = ctx
        .data(|d| d.get_temp::<bool>(focus_req_key))
        .unwrap_or(false);
    if want_focus {
        ctx.data_mut(|d| d.insert_temp(focus_req_key, false));
    }

    let prev_case = ui_ctx.find.match_case;
    let current_hits_for_bar = if ui_ctx.find.has_query() {
        ui_ctx.current_hits.clone()
    } else {
        None
    };
    if ui_ctx.is_indexing {
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
    let indexing =
        ui_ctx.find.has_query() && (ui_ctx.is_indexing || ui_ctx.find.debounce_since.is_some());

    egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .fixed_pos(bar_rect.min)
        .default_size(bar_rect.size())
        .constrain_to(screen.shrink(4.0))
        .fade_in(false)
        .interactable(true)
        .show(ctx, |ui| {
            let stroke_w = if pal.theme == theme::AppTheme::HighContrast {
                1.5_f32
            } else {
                1.0_f32
            };
            let stroke_col = if pal.theme == theme::AppTheme::HighContrast {
                pal.accent
            } else {
                pal.card_border
            };
            egui::Frame::NONE
                .fill(pal.dialog_bg)
                .stroke(Stroke::new(stroke_w, stroke_col))
                .corner_radius(egui::CornerRadius::same(crate::tokens::surface::DIALOG_R))
                .shadow(ui_kit::popup_shadow(pal))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_min_width((bar_w - 16.0).max(200.0));
                    ui.set_max_width((bar_w - 16.0).max(200.0));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let has_query = ui_ctx.find.has_query();

                        let compact_icon_btn = |ui: &mut egui::Ui,
                                                id_salt: &str,
                                                enabled: bool,
                                                active: Option<bool>,
                                                tip: &str,
                                                paint_glyph: &dyn Fn(&mut egui::Ui, Rect, Color32)|
                         -> egui::Response {
                            let sense = if enabled { Sense::click() } else { Sense::hover() };
                            let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), sense);
                            if enabled && resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let is_on = active == Some(true);
                            let hov_t = ui_kit::anim_hover(
                                ui.ctx(),
                                resp.id.with(id_salt),
                                enabled && resp.hovered(),
                            );
                            let base_bg = if is_on {
                                pal.accent_tint
                            } else {
                                Color32::TRANSPARENT
                            };
                            let bg = if !enabled {
                                Color32::TRANSPARENT
                            } else if resp.is_pointer_button_down_on() {
                                pal.pressed
                            } else {
                                ui_kit::lerp_color(base_bg, pal.hover, hov_t)
                            };
                            if bg != Color32::TRANSPARENT {
                                ui.painter().rect_filled(rect, 4.0, bg);
                            }
                            if is_on {
                                ui.painter().rect_stroke(
                                    rect,
                                    4.0,
                                    Stroke::new(1.0_f32, pal.accent_border()),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            let fg = if !enabled {
                                ui_kit::disabled_color(pal)
                            } else if is_on {
                                pal.accent
                            } else if resp.hovered() {
                                pal.text
                            } else {
                                pal.text_weak
                            };
                            paint_glyph(ui, rect, fg);
                            ui_kit::focus_ring(ui, &resp, rect, 4.0);
                            ui_kit::a11y_name(&resp, tip, enabled, active);
                            if resp.hovered() || resp.contains_pointer() {
                                resp.on_hover_text(tip)
                            } else {
                                resp
                            }
                        };

                        let paint_vsep = |ui: &mut egui::Ui| {
                            let (sr, _) =
                                ui.allocate_exact_size(Vec2::new(3.0, 20.0), Sense::hover());
                            ui.painter().vline(
                                sr.center().x,
                                (sr.top() + 3.0)..=(sr.bottom() - 3.0),
                                Stroke::new(1.0_f32, pal.chrome_separator()),
                            );
                        };

                        // 右侧动作区固定排布，左侧搜索输入区自适应吃满剩余宽度
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            if ui_kit::close_icon_button(
                                ui,
                                if en { "Close Find (Esc)" } else { "关闭查找 (Esc)" },
                            )
                            .clicked()
                            {
                                close = true;
                            }
                            if compact_icon_btn(
                                ui,
                                "expand",
                                true,
                                None,
                                if en {
                                    "Expand to full Find & Replace dialog"
                                } else {
                                    "展开完整查找与替换对话框"
                                },
                                &|ui, rect, fg| {
                                    ui_icons::draw_mono(
                                        ui.painter(),
                                        Rect::from_center_size(rect.center(), Vec2::splat(14.0)),
                                        ui_icons::Icon::ShowDetail,
                                        fg,
                                    );
                                },
                            )
                            .clicked()
                            {
                                expand_full = true;
                            }
                            paint_vsep(ui);
                            if compact_icon_btn(
                                ui,
                                "next",
                                has_query,
                                None,
                                if en {
                                    "Next match (Enter)"
                                } else {
                                    "查找下一个 (Enter)"
                                },
                                &|ui, rect, fg| {
                                    ui_kit::caret(ui, rect.center(), fg);
                                },
                            )
                            .clicked()
                            {
                                do_find = true;
                            }
                            if compact_icon_btn(
                                ui,
                                "prev",
                                has_query,
                                None,
                                if en {
                                    "Previous match (Shift+Enter)"
                                } else {
                                    "查找上一个 (Shift+Enter)"
                                },
                                &|ui, rect, fg| {
                                    ui_kit::caret_up(ui, rect.center(), fg);
                                },
                            )
                            .clicked()
                            {
                                do_prev = true;
                            }
                            if compact_icon_btn(
                                ui,
                                "case",
                                true,
                                Some(ui_ctx.find.match_case),
                                if en { "Match case" } else { "区分大小写" },
                                &|ui, rect, fg| {
                                    let g = ui.painter().layout_no_wrap(
                                        "Aa".to_owned(),
                                        ui_kit::medium_in(ui.ctx(), 11.0),
                                        fg,
                                    );
                                    let pos = Align2::CENTER_CENTER
                                        .anchor_size(rect.center(), g.size())
                                        .min;
                                    ui.painter().galley(pos, g, fg);
                                },
                            )
                            .clicked()
                            {
                                ui_ctx.find.match_case = !ui_ctx.find.match_case;
                                ui_ctx.find.dialog_kb_active = true;
                            }
                            paint_vsep(ui);

                            // 匹配计数徽章（例如 1/12 或 0/0）
                            let cur_hit = Hit {
                                sheet: ui_ctx.sheet_idx,
                                row: ui_ctx.sel.0,
                                col: ui_ctx.sel.1,
                            };
                            if let Some((cnt_txt, is_zero)) = format_compact_match_counter(
                                current_hits_for_bar.as_deref().map(|v| v.as_slice()),
                                cur_hit,
                                ui_ctx.find.search_order(),
                                has_query,
                            ) {
                                let cnt_col = if is_zero { pal.err_fg } else { pal.text_weak };
                                let clipped = current_hits_for_bar.as_ref().is_some_and(|h| ui_ctx.find.clipped(h));
                                let cnt_txt = if clipped { format!("{cnt_txt}+") } else { cnt_txt };
                                let label = ui.label(
                                    egui::RichText::new(cnt_txt)
                                        .font(FontId::monospace(11.0))
                                        .color(cnt_col),
                                );
                                if clipped {
                                    label.on_hover_text(blank_limit_notice(en));
                                }
                            } else if indexing {
                                ui.spinner();
                            }

                            // 左侧：搜索图标 + 单行输入框 + 清空按钮
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let (ic_rect, _) =
                                    ui.allocate_exact_size(Vec2::new(16.0, 24.0), Sense::hover());
                                let input_id_prev =
                                    ctx.data(|d| d.get_temp::<egui::Id>(find_input_id_key));
                                let prev_focused = input_id_prev
                                    .is_some_and(|id| ctx.memory(|m| m.has_focus(id)));
                                ui_icons::draw_mono(
                                    ui.painter(),
                                    Rect::from_center_size(ic_rect.center(), Vec2::splat(14.0)),
                                    ui_icons::Icon::Find,
                                    if prev_focused { pal.accent } else { pal.text_weak },
                                );
                                let clear_reserve = if ui_ctx.find.find.is_empty() {
                                    0.0
                                } else {
                                    20.0
                                };
                                let edit_w = (ui.available_width() - clear_reserve).max(72.0);
                                let margin = egui::Margin::symmetric(4, 3);
                                let shape = ui.painter().add(egui::Shape::Noop);
                                let compact_input_id = area_id.with("find_compact_input");
                                let mut r = ui_kit::singleline_edit_with_id(
                                    ui,
                                    compact_input_id,
                                    &mut ui_ctx.find.find,
                                    |te| {
                                    te.frame(false)
                                        .margin(margin)
                                        .min_size(Vec2::new(edit_w, 26.0))
                                        .desired_width(edit_w)
                                        .vertical_align(egui::Align::Center)
                                        .font(FontId::proportional(ui_kit::T_BODY))
                                        .text_color(pal.text)
                                        .hint_text(
                                            egui::RichText::new(if en {
                                                "Find in sheet…"
                                            } else {
                                                "查找…"
                                            })
                                            .size(ui_kit::T_BODY)
                                            .color(pal.text_weak),
                                        )
                                });
                                r.rect += margin;
                                let focused = r.has_focus();
                                ui.painter().set(
                                    shape,
                                    egui::epaint::RectShape::new(
                                        r.rect,
                                        4.0,
                                        if focused {
                                            pal.grid_bg
                                        } else {
                                            pal.surface_subtle()
                                        },
                                        if focused {
                                            Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
                                        } else {
                                            Stroke::new(1.0_f32, pal.chrome_separator())
                                        },
                                        egui::StrokeKind::Inside,
                                    ),
                                );
                                let did_focus_select = if ui_ctx.find.focus_select_query {
                                    ui_ctx.find.focus_select_query = false;
                                    ui_kit::focus_and_select_all_text_edit(ctx, &r, &ui_ctx.find.find);
                                    true
                                } else {
                                    ui_kit::autofocus(ui, &r);
                                    if want_focus {
                                        r.request_focus();
                                    }
                                    false
                                };
                                ctx.data_mut(|d| d.insert_temp(find_input_id_key, r.id));
                                if r.has_focus() || r.clicked() {
                                    ui_ctx.find.dialog_kb_active = true;
                                }
                                text_changed = r.changed();

                                let ime_busy = ui_kit::text_edit_ime_busy(ui.ctx(), r.id);
                                if !did_focus_select
                                    && !ime_busy
                                    && ui_ctx.find.dialog_kb_active
                                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F))
                                {
                                    ui_kit::focus_and_select_all_text_edit(ctx, &r, &ui_ctx.find.find);
                                }
                                if let Some(backwards) = ui_kit::search_enter_backwards(ui, &r) {
                                    if backwards {
                                        do_prev = true;
                                    } else {
                                        do_find = true;
                                    }
                                    r.request_focus();
                                }
                                if !ui_ctx.is_editing
                                    && !ime_busy
                                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
                                {
                                    close = true;
                                }
                                if !ui_ctx.find.find.is_empty() {
                                    let tip = if en { "Clear search" } else { "清空搜索" };
                                    if ui_kit::close_icon_button_sized(ui, Vec2::splat(18.0), tip).clicked() {
                                        ui_ctx.find.find.clear();
                                        text_changed = true;
                                        r.request_focus();
                                    }
                                }
                            });
                        });
                    });
                });
        });

    if text_changed {
        ui_ctx.find.dialog_kb_active = true;
        if !ui_ctx.find.has_query() {
            ui_ctx.find.debounce_since = None;
            ui_ctx.find.results_dirty = false;
            if ui_ctx.find_jobs.find_scan.is_none() {
                ui_ctx.find_jobs.find_navigation = None;
            }
            ui_ctx.find.hits = 0;
            ui_ctx.find.find_all = Default::default();
            ui_ctx.current_hits = None;
        } else {
            ui_ctx.find.debounce_since = Some(now);
        }
    }
    if ui_ctx.find.match_case != prev_case && ui_ctx.find.has_query() {
        ui_ctx.find.results_dirty = true;
    }
    if !do_find
        && !do_prev
        && should_refresh_inline_hits(
            ctx,
            ui_ctx.find,
            ui_ctx.find_jobs,
            now,
            ui_ctx.current_hits.is_some(),
            ui_ctx.is_indexing,
        )
    {
        request_refresh = true;
    }
    if expand_full {
        set_compact_find_bar(ctx, false);
        ctx.request_repaint();
    }
    if do_find {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::FindNext { backwards: false });
    }
    if do_prev {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::FindNext { backwards: true });
    }
    if request_refresh && !do_find && !do_prev {
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::RefreshInlineHits);
    }
    if close {
        ui_ctx.find.open = false;
        ui_ctx.find_jobs.find_navigation = None;
        ui_ctx.find.find_all_open = false;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.dialog_kb_active = false;
        ui_ctx.find.focus_select_query = false;
        if let Some(id) = ctx.data(|d| d.get_temp::<egui::Id>(find_input_id_key)) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        if let Some(id) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        ctx.memory_mut(|m| m.stop_text_input());
    }
    actions
}

pub(crate) fn formula_review_dialog(
    ctx: &egui::Context,
    wb: &Workbook,
    total: usize,
    impact: &crate::find_navigation::FormulaImpact,
) -> Option<bool> {
    let en = crate::i18n::is_en();
    let mut open = true;
    let mut decision = None;
    ui_kit::window(ctx, if en { "Confirm Replace All" } else { "确认全部替换" }, 456.0)
        .open(&mut open)
        .show(ctx, |ui| {
            let fixed = impact.count - impact.cleared;
            let title = match (en, fixed, impact.cleared) {
                (true, _, 0) => format!("Cells to change: {total}. Formulas replaced with values: {fixed}"),
                (true, _, n) => format!("Cells to change: {total}. Formulas replaced with values: {fixed}. Cleared: {n}"),
                (false, _, 0) => format!("将修改 {total} 个单元格，其中 {fixed} 个公式将变为固定值"),
                (false, 0, n) => format!("将修改 {total} 个单元格，其中 {n} 个公式单元格将被清空"),
                (false, _, n) => format!("将修改 {total} 个单元格，{fixed} 个公式将变为固定值，另有 {n} 个公式单元格将被清空"),
            };
            ui_kit::state_banner(ui, ui_kit::StateKind::Warn, &title, if en {
                "These cells will no longer update when their source data changes."
            } else {
                "源数据变化时，这些单元格将不再自动更新。"
            });
            let d = &impact.example;
            let address = format!("{}!{}", wb.sheet(d.sheet).name, cell_name(d.row, d.col));
            let formula = if wb.is_formula_hidden(d.sheet, d.row, d.col) {
                ""
            } else {
                d.before.formula.as_deref().unwrap_or_default()
            };
            let result = if matches!(d.after.value, sheetcore::Value::Empty) {
                if en { "(cleared)" } else { "（清空）" }.to_owned()
            } else {
                sheetcore::style::format_cell_value_display(
                    &d.after.value, d.after_style, &wb.styles, wb.date_system,
                )
            };
            ui.add_space(8.0);
            ui.add(egui::Label::new(egui::RichText::new(address).strong()).truncate());
            for (label, value) in [
                (if en { "Formula" } else { "原公式" }, formula),
                (if en { "Result" } else { "替换后" }, result.as_str()),
            ] {
                let preview: String = value.chars().take(160).collect();
                ui.add(egui::Label::new(format!("{label}  {}", preview.replace(['\n', '\r'], " "))).truncate())
                    .on_hover_text(preview);
            }
            // Deliberately avoid accepting Enter carried over from the text input.
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" }).clicked() {
                    decision = Some(false);
                }
                if ui_kit::danger_button(ui, if en { "Replace All" } else { "确认替换" }, true).clicked() {
                    decision = Some(true);
                }
            });
        });
    if open { decision } else { Some(false) }
}

fn hidden_in_scope(
    wb: &Workbook,
    sheet: usize,
    find: &FindState,
    main: (u32, u32, u32, u32),
    extra: &[(u32, u32, u32, u32)],
) -> (bool, bool) {
    let sh = wb.sheet(sheet);
    let sheets = if find.scope == 1 { wb.sheets.as_slice() } else { std::slice::from_ref(sh) };
    let rows = sheets.iter().any(|s| !s.hidden_rows.is_empty() || !s.hidden_rows_user.is_empty());
    let cols = sheets.iter().any(|s| !s.hidden_cols.is_empty());
    if find.scope != 2 || !(rows || cols) {
        return (rows, cols);
    }
    // A hidden column outside a locked selection is not in the replacement scope.
    let (main, extra) = if let Some((first, rest)) = find.session_rects.split_first() {
        (*first, rest)
    } else {
        (find.session_rect.unwrap_or(main), extra)
    };
    let rects = std::iter::once(main).chain(extra.iter().copied());
    let hidden_rows = rows && rects.clone().any(|(a, _, b, _)| {
        sh.hidden_rows.intersects_range(a.min(b), a.max(b))
            || sh.hidden_rows_user.intersects_range(a.min(b), a.max(b))
    });
    let hidden_cols = cols && rects.into_iter().any(|(_, a, _, b)| {
        sh.hidden_cols.intersects_range(a.min(b), a.max(b))
    });
    (hidden_rows, hidden_cols)
}

fn hidden_scope_label(rows: bool, cols: bool, skip: bool, en: bool) -> Option<&'static str> {
    let (included, skipped) = match (rows, cols, en) {
        (true, true, false) => ("含隐藏行列", "已跳过隐藏行列"),
        (true, false, false) => ("含隐藏行", "已跳过隐藏行"),
        (false, true, false) => ("含隐藏列", "已跳过隐藏列"),
        (true, true, true) => ("Includes hidden rows and columns", "Hidden rows and columns skipped"),
        (true, false, true) => ("Includes hidden rows", "Hidden rows skipped"),
        (false, true, true) => ("Includes hidden columns", "Hidden columns skipped"),
        _ => return None,
    };
    Some(if skip { skipped } else { included })
}

pub(crate) const GOTO_TAB: u8 = 2;

pub(crate) fn navigation_window(ctx: &egui::Context, goto: bool) -> ui_kit::Dlg {
    let en = crate::i18n::is_en();
    ui_kit::window(
        ctx,
        crate::i18n::pick("查找、替换和定位", "Find, Replace and Go To"),
        if en { 560.0 } else { 520.0 },
    )
    .min_width(if en { 520.0 } else { 480.0 })
    .block_background(goto)
    .resizable(true)
}

/// All three pages share the same window and tab strip. Compact mode is a Find shortcut.
pub(crate) fn navigation_tabs(ui: &mut egui::Ui, tab: &mut u8, can_switch: bool) -> bool {
    let en = crate::i18n::is_en();
    let labels = if en { ["Find", "Replace", "Go To"] } else { ["查找", "替换", "定位"] };
    let goto = *tab == GOTO_TAB;
    let mut compact = false;
    ui.horizontal(|ui| {
        let reserve = if en { 98.0 } else { 78.0 };
        ui.allocate_ui_with_layout(
            Vec2::new((ui.available_width() - reserve).max(180.0), 34.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.add_enabled_ui(can_switch, |ui| ui_kit::dialog_tabs(ui, tab, &labels));
            },
        );
        if !goto {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                compact = ui_kit::pill(
                    ui,
                    crate::i18n::pick("精简浮条", "Compact Bar"),
                    crate::i18n::pick("切换为右上角精简悬浮查找条", "Switch to compact top-right floating Find bar"),
                ).clicked();
            });
        }
    });
    let owns_shortcuts = ui.memory(|m| m.focused()).is_some_and(|id| {
        ui.ctx().read_response(id).is_some_and(|r| r.layer_id == ui.layer_id())
            && !ui_kit::text_edit_ime_busy(ui.ctx(), id)
            && !ui_kit::text_edit_context_menu_open(ui.ctx(), id)
    });
    if can_switch && owns_shortcuts && !ui.memory(|m| m.any_popup_open()) {
        ui.input_mut(|i| {
            if !i.modifiers.alt && !i.modifiers.shift {
                if !goto && (i.consume_key(egui::Modifiers::COMMAND, Key::G)
                    || i.consume_key(egui::Modifiers::NONE, Key::F5)) {
                    *tab = GOTO_TAB;
                } else if goto && i.consume_key(egui::Modifiers::COMMAND, Key::F) {
                    *tab = 0;
                } else if i.consume_key(egui::Modifiers::COMMAND, Key::H) {
                    *tab = 1;
                }
            }
        });
    }
    compact
}

/// 查找/替换窗口（内置选区范围感知与内嵌结果列表，支持直接点选任意命中行定位；
/// 支持一键切换右上角精简悬浮查找条模式）。
pub(crate) fn show_find_dialog(
    ctx: &egui::Context,
    ui_ctx: &mut FindUiCtx<'_>,
) -> Vec<FindUiAction> {
    if ui_ctx.find.tab != 1 || ui_ctx.find.in_formula || ui_ctx.find.in_comments {
        ui_ctx.find.replace_formula_results = false;
    }
    if is_compact_find_bar(ctx) && ui_ctx.find.tab == 0 {
        return show_compact_find_bar(ctx, ui_ctx);
    }
    let mut actions = Vec::new();
    let find_input_id_key = egui::Id::new(FIND_INPUT_ID_KEY);
    let now = ctx.input(|i| i.time);
    let mut open = true;
    let mut close = false;
    let mut switch_to_compact = false;
    let mut do_find = false;
    let mut do_prev = false;
    let mut do_repl = false;
    let mut do_all = false;
    let mut do_count = false;
    let mut do_list = false;
    let mut do_select_all = false;
    let mut cancel_scan = false;
    let mut picked_hit: Option<(Hit, usize, usize)> = None;
    let mut switch_to_sheet_scope = false;
    let mut request_refresh = false;

    let en = crate::i18n::is_en();
    let formula_option = if en {
        "Replace matched formulas with fixed values"
    } else {
        "将匹配的公式改为固定值"
    };
    navigation_window(ctx, false)
        .open(&mut open)
        .show(ctx, |ui| {
            let mut tab = ui_ctx.find.tab;
            switch_to_compact = navigation_tabs(ui, &mut tab, ui_ctx.find_jobs.find_scan.is_none());
            if tab == GOTO_TAB {
                actions.push(FindUiAction::OpenGoto);
                return;
            }
            ui_ctx.find.tab = tab;
            ui.add_space(4.0);
            let mut text_changed = false;
            ui_kit::field(ui, if en { "Find what" } else { "查找内容" }, |ui| {
                let pal = theme::palette();
                let has_find_text = !ui_ctx.find.find.is_empty();
                let clear_w = if has_find_text { 26.0 } else { 0.0 };
                let hist_w = 28.0;
                let gap = ui.spacing().item_spacing.x;
                let extra_w = hist_w + gap + if has_find_text { clear_w + gap } else { 0.0 };
                let input_w = (ui.available_width() - extra_w).max(120.0);
                let (r, did_focus_select) = ui
                    .allocate_ui_with_layout(
                        Vec2::new(input_w, 34.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let find_input_id = egui::Id::new("find_dialog_query_input");
                            let r = ui_kit::text_input_sized(
                                ui,
                                Some(find_input_id),
                                &mut ui_ctx.find.find,
                                if en {
                                    "Enter text or value to find..."
                                } else {
                                    "输入要查找的文本或数值…"
                                },
                                Vec2::new(f32::INFINITY, 34.0),
                            );
                            let did_focus_select = if ui_ctx.find.focus_select_query {
                                ui_ctx.find.focus_select_query = false;
                                ui_kit::focus_and_select_all_text_edit(ctx, &r, &ui_ctx.find.find);
                                true
                            } else {
                                ui_kit::autofocus(ui, &r);
                                false
                            };
                            (r, did_focus_select)
                        },
                    )
                    .inner;
                ctx.data_mut(|d| d.insert_temp(find_input_id_key, r.id));
                if r.has_focus() || r.clicked() {
                    ui_ctx.find.dialog_kb_active = true;
                }
                text_changed = r.changed();
                if !did_focus_select
                    && !ui_kit::text_edit_ime_busy(ui.ctx(), r.id)
                    && ui_ctx.find.dialog_kb_active
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F))
                {
                    ui_ctx.find.tab = 0;
                    ui_kit::focus_and_select_all_text_edit(ctx, &r, &ui_ctx.find.find);
                }
                if let Some(backwards) = ui_kit::search_enter_backwards(ui, &r) {
                    if backwards {
                        do_prev = true;
                    } else {
                        do_find = true;
                    }
                    r.request_focus();
                }
                if has_find_text {
                    let tip = if en { "Clear search text" } else { "清空查找内容" };
                    if ui_kit::close_icon_button_sized(ui, Vec2::new(clear_w, 34.0), tip).clicked() {
                        ui_ctx.find.find.clear();
                        text_changed = true;
                        ui_ctx.find.dialog_kb_active = true;
                        r.request_focus();
                    }
                }
                let hist_popup_id = ui.make_persistent_id("find_history_popup");
                let hist_pass_id = hist_popup_id.with("dismiss");
                let hist_enabled = !ui_ctx.find.history.is_empty();
                let hist_open = ui.memory(|m| m.is_popup_open(hist_popup_id));
                let (hrect, hresp) = ui.allocate_exact_size(
                    Vec2::new(hist_w, 34.0),
                    if hist_enabled { Sense::click() } else { Sense::hover() },
                );
                if hist_enabled && hresp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let hhov = ui_kit::anim_hover(
                    ui.ctx(),
                    hresp.id.with("hist_hov"),
                    hist_enabled && hresp.hovered() && !hist_open,
                );
                let hfill = if !hist_enabled {
                    pal.surface_subtle()
                } else if hist_open {
                    pal.grid_bg
                } else if hresp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(pal.card_bg, pal.hover, hhov)
                };
                let hborder = if hist_open || hresp.has_focus() {
                    Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
                } else {
                    Stroke::new(1.0_f32, pal.card_border)
                };
                ui.painter()
                    .rect(hrect, 5.0, hfill, hborder, egui::StrokeKind::Inside);
                let caret_col = if !hist_enabled {
                    ui_kit::disabled_color(pal)
                } else if hist_open {
                    pal.accent
                } else {
                    pal.text_weak
                };
                if hist_open {
                    ui_kit::caret_up(ui, hrect.center(), caret_col);
                } else {
                    ui_kit::caret(ui, hrect.center(), caret_col);
                }
                ui_kit::a11y_name(
                    &hresp,
                    if en { "Recent searches" } else { "最近搜索记录" },
                    hist_enabled,
                    Some(hist_open),
                );
                let hist_btn = hresp.on_hover_text(if hist_enabled {
                    if en {
                        "Recent searches (click to reuse)"
                    } else {
                        "最近搜索记录（点击快速复用）"
                    }
                } else if en {
                    "No recent searches"
                } else {
                    "暂无搜索记录"
                });
                if hist_enabled && hist_btn.clicked() {
                    ui_ctx.find.dialog_kb_active = true;
                    ui.memory_mut(|m| m.toggle_popup(hist_popup_id));
                    if !hist_open {
                        ui_kit::clear_popup_dismiss_pass(ui.ctx(), hist_pass_id);
                    }
                }
                if ui.memory(|m| m.is_popup_open(hist_popup_id)) {
                    let screen = ui.ctx().screen_rect();
                    let pop_w = (input_w + extra_w)
                        .clamp(220.0, 340.0)
                        .min((screen.width() - 16.0).max(160.0));
                    let below_space = (screen.bottom() - hist_btn.rect.bottom() - 8.0).max(0.0);
                    let above_space = (hist_btn.rect.top() - screen.top() - 8.0).max(0.0);
                    let max_pop_h = below_space.max(above_space).min(240.0).max(96.0);
                    let last_h = ui
                        .ctx()
                        .data(|d| d.get_temp::<f32>(hist_popup_id.with("h")))
                        .unwrap_or(160.0)
                        .min(max_pop_h + 12.0);
                    let flip_up = below_space < last_h && above_space > below_space;
                    let pos_x = (hist_btn.rect.right() - pop_w).clamp(
                        screen.left() + 4.0,
                        (screen.right() - pop_w - 4.0).max(screen.left() + 4.0),
                    );
                    let pos_y = if flip_up {
                        (hist_btn.rect.top() - last_h - 3.0).max(screen.top() + 4.0)
                    } else {
                        (hist_btn.rect.bottom() + 3.0)
                            .min((screen.bottom() - last_h - 4.0).max(screen.top() + 4.0))
                    };
                    let mut picked_term: Option<String> = None;
                    let mut clear_hist = false;
                    let area = egui::Area::new(hist_popup_id)
                        .order(egui::Order::Tooltip)
                        .fixed_pos(egui::pos2(pos_x, pos_y))
                        .show(ui.ctx(), |ui| {
                            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                let inner_w = (pop_w - 12.0).max(140.0);
                                ui.set_width(inner_w);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt(hist_popup_id.with("scroll"))
                                    .max_height((max_pop_h - 36.0).max(60.0))
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        for item in &ui_ctx.find.history {
                                            if ui_kit::combo_option_row(
                                                ui,
                                                item,
                                                ui_ctx.find.find == *item,
                                                inner_w,
                                            )
                                            .clicked()
                                            {
                                                picked_term = Some(item.clone());
                                            }
                                        }
                                    });
                                if !ui_ctx.find.history.is_empty() {
                                    ui.separator();
                                    if ui_kit::popup_item(
                                        ui,
                                        if en { "Clear Search History" } else { "清空搜索历史" },
                                        true,
                                        inner_w,
                                    )
                                    .clicked()
                                    {
                                        clear_hist = true;
                                    }
                                }
                            });
                        });
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(hist_popup_id.with("h"), area.response.rect.height());
                    });
                    if let Some(term) = picked_term {
                        ui_ctx.find.find = term;
                        ui_ctx.find.debounce_since = None;
                        ui_ctx.find.results_dirty = true;
                        ui_ctx.find.dialog_kb_active = true;
                        r.request_focus();
                        ui.memory_mut(|m| m.close_popup());
                        ui_kit::clear_popup_dismiss_pass(ui.ctx(), hist_pass_id);
                    } else if clear_hist {
                        ui_ctx.find.history.clear();
                        ui.memory_mut(|m| m.close_popup());
                        ui_kit::clear_popup_dismiss_pass(ui.ctx(), hist_pass_id);
                    } else if ui_kit::should_dismiss_popup(
                        ui.ctx(),
                        hist_pass_id,
                        &[hist_btn.rect, area.response.rect],
                    ) {
                        ui.memory_mut(|m| m.close_popup());
                        ui_kit::clear_popup_dismiss_pass(ui.ctx(), hist_pass_id);
                    }
                } else {
                    ui_kit::clear_popup_dismiss_pass(ui.ctx(), hist_pass_id);
                }
            });
            if text_changed {
                ui_ctx.find.dialog_kb_active = true;
                if !ui_ctx.find.has_query() {
                    ui_ctx.find.debounce_since = None;
                    ui_ctx.find.results_dirty = false;
                    if ui_ctx.find_jobs.find_scan.is_none() {
                        ui_ctx.find_jobs.find_navigation = None;
                    }
                    ui_ctx.find.hits = 0;
                    ui_ctx.find.find_all = Default::default();
                    ui_ctx.current_hits = None;
                } else if ui_ctx.find.find.is_empty() {
                    ui_ctx.find.debounce_since = None;
                    ui_ctx.find.results_dirty = true;
                } else {
                    ui_ctx.find.debounce_since = Some(now);
                }
            }
            ui.add_enabled_ui(ui_ctx.find.has_query(), |ui| {
                ui.horizontal(|ui| {
                    if ui_kit::secondary_button(ui, if en { "Previous" } else { "上一个" })
                        .on_hover_text(crate::i18n::pick("向前查找，首次直接到最后一项 (Shift+Enter)", "Find previous, starting at the last match (Shift+Enter)"))
                        .clicked()
                    {
                        do_prev = true;
                    }
                    if ui_kit::primary_button(ui, if en { "Find Next" } else { "查找下一个" })
                        .clicked()
                    {
                        do_find = true;
                    }
                });
            });
            if ui_ctx.find.tab == 1 {
                ui_kit::field(ui, if en { "Replace with" } else { "替换为" }, |ui| {
                    let r = ui_kit::text_input(
                        ui,
                        &mut ui_ctx.find.replace,
                        if en {
                            "Enter replacement text..."
                        } else {
                            "输入替换后的新内容…"
                        },
                    );
                    if r.has_focus() || r.clicked() {
                        ui_ctx.find.dialog_kb_active = true;
                    }
                    let any_popup = ui.ctx().memory(|m| m.any_popup_open());
                    if !any_popup
                        && ui_ctx.find_jobs.find_scan.is_none()
                        && !ui_ctx.find.find.is_empty()
                        && ui_kit::text_edit_enter_submitted(ui, &r)
                    {
                        do_repl = true;
                        r.request_focus();
                    }
                });
            }
            let pal = theme::palette();
            let has_text_query = !ui_ctx.find.find.is_empty();
            let has_query_before_opts = ui_ctx.find.has_query();
            if ui_ctx.find.tab == 1 {
                let converting = ui_ctx.find.replace_formula_results;
                if converting {
                    let warning = if en {
                        "Replaced formulas will stop updating. Replace All will ask for confirmation."
                    } else {
                        "替换后公式将不再自动更新。全部替换前会显示受影响的公式数量。"
                    };
                    ui.colored_label(ui_kit::state_color(ui_kit::StateKind::Warn), warning);
                }
                let replace_label = if converting && ui_ctx.wb.sheet(ui_ctx.sheet_idx)
                    .get(ui_ctx.sel.0, ui_ctx.sel.1).is_some_and(|c| c.formula.is_some())
                {
                    if en { "Replace with fixed value" } else { "替换为固定值" }
                } else if en { "Replace" } else { "替换" };
                // 与上方 `ui_kit::field` 的标签宽度对齐，杜绝按钮左缘与输入框错位
                let field_lbl = if en { "Replace with" } else { "替换为" };
                let label_w = if en {
                    let gw = ui
                        .painter()
                        .layout_no_wrap(
                            field_lbl.to_owned(),
                            FontId::proportional(12.0),
                            pal.text_weak,
                        )
                        .size()
                        .x;
                    (gw.ceil() + 2.0_f32).max(84.0_f32)
                } else {
                    64.0_f32
                };
                ui.horizontal(|ui| {
                    ui.add_space(label_w + ui.spacing().item_spacing.x);
                    ui.add_enabled_ui(has_text_query && ui_ctx.find_jobs.find_scan.is_none(), |ui| {
                        if ui_kit::secondary_button(ui, replace_label)
                            .clicked()
                        {
                            do_repl = true;
                        }
                        if ui_kit::secondary_button(
                            ui,
                            if en { "Replace All" } else { "全部替换" },
                        )
                        .clicked()
                        {
                            do_all = true;
                        }
                    });
                });
            }
            let prev_scope = ui_ctx.find.scope;
            let prev_in_formula = ui_ctx.find.in_formula;
            let prev_order_column = ui_ctx.find.order_column;
            let mut clear_selection_scope = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(if en { "Within" } else { "范围" }).color(pal.text_weak));
                let scope_opts = if en {
                    [(0u8, "Current Sheet"), (1, "Workbook"), (2, "Selection")]
                } else {
                    [(0u8, "当前工作表"), (1, "整个工作簿"), (2, "当前选区")]
                };
                ui_kit::combo_box(
                    ui,
                    "find_scope",
                    &mut ui_ctx.find.scope,
                    &scope_opts,
                    if en { 118.0_f32 } else { 104.0_f32 },
                );
                if ui_ctx.find.scope == 2 {
                    let desc = ui_ctx
                        .find
                        .format_active_scope(ui_ctx.sel_rect, ui_ctx.extra_sel);
                    let tip = if en {
                        format!("Searching only within \"{desc}\". Click to switch to Current Sheet")
                    } else {
                        format!("当前仅在「{desc}」中查找，点击切换为当前工作表")
                    };
                    if find_scope_chip(ui, &desc, &tip).clicked() {
                        clear_selection_scope = true;
                    }
                }
                ui.label(egui::RichText::new(if en { "Look in" } else { "对象" }).color(pal.text_weak));
                let mode_opts = if en {
                    [(false, "Values"), (true, "Formulas")]
                } else {
                    [(false, "值"), (true, "公式")]
                };
                ui_kit::combo_box(
                    ui,
                    "find_mode",
                    &mut ui_ctx.find.in_formula,
                    &mode_opts,
                    if en { 90.0_f32 } else { 72.0_f32 },
                );
                ui.label(egui::RichText::new(if en { "Search" } else { "顺序" }).color(pal.text_weak));
                let order_opts = if en {
                    [(false, "By Rows"), (true, "By Columns")]
                } else {
                    [(false, "按行"), (true, "按列")]
                };
                ui_kit::combo_box(
                    ui,
                    "find_order",
                    &mut ui_ctx.find.order_column,
                    &order_opts,
                    if en { 102.0_f32 } else { 72.0_f32 },
                );
                let (rows, cols) = hidden_in_scope(
                    ui_ctx.wb, ui_ctx.sheet_idx, ui_ctx.find, ui_ctx.sel_rect, ui_ctx.extra_sel,
                );
                let skip = ui_ctx.find.skip_hidden;
                if let Some(label) = hidden_scope_label(rows, cols, skip, en)
                    && find_status_badge(ui, label, skip, if en {
                        "Toggle whether Find and Replace skip filtered rows and manually hidden rows or columns."
                    } else {
                        "点击切换查找和替换范围，可跳过筛选隐藏的行和手动隐藏的行、列。"
                    }).clicked()
                {
                    ui_ctx.find.skip_hidden = !skip;
                    ui_ctx.find.skip_hidden_user_override = true;
                    ui_ctx.find.results_dirty = ui_ctx.find.has_query();
                }
            });
            if clear_selection_scope {
                ui_ctx.find.scope = 0;
                ui_ctx.find.non_selection_scope = 0;
                ui_ctx.find.auto_selection_scope = false;
                ui_ctx.find.session_rect = None;
                ui_ctx.find.session_rects.clear();
                ui_ctx.find_jobs.find_navigation = None;
                ui_ctx.find.results_dirty = has_query_before_opts;
            } else if ui_ctx.find.scope != prev_scope {
                ui_ctx.find.auto_selection_scope = false;
                if ui_ctx.find.scope != 2 {
                    ui_ctx.find.non_selection_scope = ui_ctx.find.scope.min(1);
                }
                ui_ctx.find.session_rect = None;
                ui_ctx.find.session_rects.clear();
                ui_ctx.find_jobs.find_navigation = None;
                ui_ctx.find.results_dirty = has_query_before_opts;
            }
            if ui_ctx.find.in_formula != prev_in_formula
                || ui_ctx.find.order_column != prev_order_column
            {
                ui_ctx.find.results_dirty = has_query_before_opts;
            }

            let prev_opts = (
                ui_ctx.find.match_case,
                ui_ctx.find.whole_cell,
                ui_ctx.find.use_wildcards,
                ui_ctx.find.in_comments,
                ui_ctx.find.match_bold,
                ui_ctx.find.skip_hidden,
                ui_ctx.find.match_fill,
                ui_ctx.find.match_font_color,
            );
            let active_options = [
                (ui_ctx.find.skip_hidden, if en { "Visible cells only" } else { "仅可见单元格" }),
                (ui_ctx.find.match_case, if en { "Match case" } else { "区分大小写" }),
                (ui_ctx.find.whole_cell, if en { "Match entire cell" } else { "单元格完全匹配" }),
                (ui_ctx.find.use_wildcards, if en { "Wildcards" } else { "使用通配符" }),
                (ui_ctx.find.in_comments, if en { "Search comments" } else { "搜索批注" }),
                (ui_ctx.find.match_bold, if en { "Bold only" } else { "仅加粗格式" }),
                (ui_ctx.find.match_fill.is_some(), if en { "By fill color" } else { "按底色" }),
                (ui_ctx.find.match_font_color.is_some(), if en { "By font color" } else { "按字色" }),
                (
                    ui_ctx.find.tab == 1 && ui_ctx.find.replace_formula_results,
                    formula_option,
                ),
            ];
            let mut enabled = active_options
                .iter()
                .filter_map(|&(on, name)| on.then_some(name));
            let first = enabled.next();
            let options_title = match (first, enabled.count()) {
                (None, _) => if en { "Search Options" } else { "查找选项" }.to_owned(),
                (Some(name), 0) => {
                    if en {
                        format!("Search Options · {name}")
                    } else {
                        format!("查找选项 · {name}")
                    }
                }
                (_, others) => {
                    if en {
                        format!("Search Options · {} active", others + 1)
                    } else {
                        format!("查找选项 · 已启用 {} 项", others + 1)
                    }
                }
            };
            let opts_open_id = egui::Id::new("find_match_options_open");
            let mut options_open = ctx
                .data(|d| d.get_temp::<bool>(opts_open_id))
                .unwrap_or(first.is_some());
            ui_kit::disclosure_header(ui, &mut options_open, &options_title);
            ctx.data_mut(|d| d.insert_temp(opts_open_id, options_open));
            if options_open {
                ui.indent("find_match_options", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(
                            &mut ui_ctx.find.match_case,
                            if en { "Match case" } else { "区分大小写" },
                        );
                        ui.checkbox(
                            &mut ui_ctx.find.whole_cell,
                            if en { "Match entire cell" } else { "单元格完全匹配" },
                        );
                        ui.checkbox(
                            &mut ui_ctx.find.use_wildcards,
                            if en { "Use wildcards" } else { "使用通配符" },
                        )
                        .on_hover_text(if en {
                            "* matches any sequence, ? matches a single character, ~ escapes."
                        } else {
                            "* 匹配多个字符，? 匹配一个字符，~ 用于转义。"
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .checkbox(
                                &mut ui_ctx.find.skip_hidden,
                                if en { "Visible cells only" } else { "仅可见单元格" },
                            )
                            .on_hover_text(if en {
                                "Skip filtered rows and manually hidden rows or columns."
                            } else {
                                "查找和替换时跳过筛选隐藏的行和手动隐藏的行、列。"
                            })
                            .changed()
                        {
                            ui_ctx.find.skip_hidden_user_override = true;
                        }
                        ui.checkbox(
                            &mut ui_ctx.find.in_comments,
                            if en { "Search comments" } else { "搜索批注" },
                        )
                        .on_hover_text(if en {
                            "Search comment text and authors; supports replacing comment text."
                        } else {
                            "搜索批注正文及作者，可替换批注正文。"
                        });
                        ui.checkbox(
                            &mut ui_ctx.find.match_bold,
                            if en { "Bold only" } else { "仅加粗格式" },
                        );
                        if ui_ctx.find.tab == 1 && !ui_ctx.find.in_formula && !ui_ctx.find.in_comments {
                            ui.checkbox(&mut ui_ctx.find.replace_formula_results, formula_option)
                            .on_hover_text(if en {
                                "Replaced formulas become fixed values and stop updating automatically."
                            } else {
                                "按显示值替换时会移除原公式，源数据变化后结果不再自动更新。"
                            });
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui_kit::compact_toggle_with_tip(
                            ui,
                            if en { "Pick Cell Fill" } else { "吸取当前格底色" },
                            ui_ctx.find.match_fill.is_some(),
                            if en {
                                "Sample fill color from active cell (can search by fill color without text)"
                            } else {
                                "从当前选中单元格吸取填充底色（可不输入文字直接按底色查找）"
                            },
                        )
                        .clicked()
                        {
                            let sid = ui_ctx
                                .wb
                                .sheet(ui_ctx.sheet_idx)
                                .style_of(ui_ctx.sel.0, ui_ctx.sel.1);
                            let fill = ui_ctx.wb.styles.get(sid).fill;
                            ui_ctx.find.match_fill = Some(fill);
                            ui_ctx.find.dialog_kb_active = true;
                        }
                        if ui_kit::compact_toggle_with_tip(
                            ui,
                            if en { "No Fill" } else { "无填充" },
                            ui_ctx.find.match_fill == Some(None),
                            if en {
                                "Match only cells with no background fill color"
                            } else {
                                "仅匹配没有背景填充色的单元格"
                            },
                        )
                        .clicked()
                        {
                            ui_ctx.find.match_fill = if ui_ctx.find.match_fill == Some(None) {
                                None
                            } else {
                                Some(None)
                            };
                            ui_ctx.find.dialog_kb_active = true;
                        }
                        if ui_kit::compact_toggle_with_tip(
                            ui,
                            if en { "Pick Font Color" } else { "吸取当前格字色" },
                            ui_ctx.find.match_font_color.is_some(),
                            if en {
                                "Sample font color from active cell (e.g. find red warning text without typing)"
                            } else {
                                "从当前选中单元格吸取字体颜色（如查找红字提醒，可不输入文字直接查找）"
                            },
                        )
                        .clicked()
                        {
                            let sid = ui_ctx
                                .wb
                                .sheet(ui_ctx.sheet_idx)
                                .style_of(ui_ctx.sel.0, ui_ctx.sel.1);
                            let color = ui_ctx.wb.styles.get(sid).color;
                            ui_ctx.find.match_font_color = Some(color);
                            ui_ctx.find.dialog_kb_active = true;
                        }
                    });
                });
            }
            // 已选底色/字色条件以紧凑徽章常驻展示，收起“查找选项”时也一目了然且可一键清除
            if ui_ctx.find.match_fill.is_some() || ui_ctx.find.match_font_color.is_some() {
                ui.horizontal_wrapped(|ui| {
                    if let Some(fill_opt) = ui_ctx.find.match_fill {
                        let label = match fill_opt {
                            Some([r, g, b]) => {
                                if en {
                                    format!("Fill #{r:02X}{g:02X}{b:02X}")
                                } else {
                                    format!("底色 #{r:02X}{g:02X}{b:02X}")
                                }
                            }
                            None => if en { "No Fill" } else { "无填充" }.to_owned(),
                        };
                        if find_color_chip(
                            ui,
                            fill_opt,
                            &label,
                            if en { "Click to clear fill color filter" } else { "点击清除底色筛选条件" },
                        )
                        .clicked()
                        {
                            ui_ctx.find.match_fill = None;
                        }
                    }
                    if let Some(rgb) = ui_ctx.find.match_font_color {
                        let label = if en {
                            format!("Font #{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
                        } else {
                            format!("字色 #{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
                        };
                        if find_color_chip(
                            ui,
                            Some(rgb),
                            &label,
                            if en { "Click to clear font color filter" } else { "点击清除字色筛选条件" },
                        )
                        .clicked()
                        {
                            ui_ctx.find.match_font_color = None;
                        }
                    }
                });
            }
            let new_opts = (
                ui_ctx.find.match_case,
                ui_ctx.find.whole_cell,
                ui_ctx.find.use_wildcards,
                ui_ctx.find.in_comments,
                ui_ctx.find.match_bold,
                ui_ctx.find.skip_hidden,
                ui_ctx.find.match_fill,
                ui_ctx.find.match_font_color,
            );
            if ui_ctx.find.tab != 1 || ui_ctx.find.in_formula || ui_ctx.find.in_comments {
                ui_ctx.find.replace_formula_results = false;
            }
            let has_query = ui_ctx.find.has_query();
            if new_opts != prev_opts {
                if has_query {
                    ui_ctx.find.results_dirty = true;
                } else {
                    ui_ctx.find.debounce_since = None;
                    ui_ctx.find.results_dirty = false;
                    if ui_ctx.find_jobs.find_scan.is_none() {
                        ui_ctx.find_jobs.find_navigation = None;
                    }
                    ui_ctx.find.hits = 0;
                    ui_ctx.find.find_all = Default::default();
                    ui_ctx.current_hits = None;
                }
            }

            // 本帧交互产生的脏标记/防抖请求交由外层立刻刷新
            if !do_find
                && !do_prev
                && !do_all
                && !do_repl
                && should_refresh_inline_hits(
                    ctx,
                    ui_ctx.find,
                    ui_ctx.find_jobs,
                    now,
                    ui_ctx.current_hits.is_some(),
                    ui_ctx.is_indexing,
                )
            {
                request_refresh = true;
            }

            if ui_ctx.find_jobs.find_scan.is_some() || ui_ctx.indexing_summary {
                let message = if ui_ctx.find_jobs.find_scan.is_some() {
                    if en {
                        "Finding replaceable cells..."
                    } else {
                        "正在查找可替换的单元格…"
                    }
                } else if en {
                    "Counting matches..."
                } else {
                    "正在统计查找结果…"
                };
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(message);
                    if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" }).clicked() {
                        cancel_scan = true;
                    }
                });
            }

            let current_hits = if has_query && !request_refresh {
                ui_ctx.current_hits.clone()
            } else {
                None
            };
            if ui_ctx.is_indexing {
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
            let indexing =
                has_query && (ui_ctx.is_indexing || ui_ctx.find.debounce_since.is_some());
            let has_hits_now = current_hits.as_ref().is_some_and(|h| !h.is_empty());

            ui.horizontal(|ui| {
                ui.add_enabled_ui(has_query, |ui| {
                    if ui_kit::compact_toggle_with_tip(
                        ui,
                        if en { "Find All" } else { "查找全部" },
                        has_query && !ui_ctx.find.results_collapsed,
                        if en {
                            "List all matches in scope below; click any row to jump directly"
                        } else {
                            "在下方列出范围内全部匹配行，点击任意行直接定位"
                        },
                    )
                    .clicked()
                    {
                        do_list = true;
                    }
                    if ui_kit::compact_toggle_with_tip(
                        ui,
                        if en { "Count" } else { "统计数量" },
                        false,
                        if en { "Count matches in current scope" } else { "统计当前范围的匹配数" },
                    )
                    .clicked()
                    {
                        do_count = true;
                    }
                });
                ui.add_enabled_ui(has_hits_now, |ui| {
                    if ui_kit::compact_toggle_with_tip(
                        ui,
                        if en { "Select All" } else { "全选命中" },
                        false,
                        if en {
                            "Select all matched cells in current sheet (up to 2,000 cells) for batch highlighting, bolding, or copying"
                        } else {
                            "选中当前工作表的全部命中单元格（上限 2000 格），便于批量标色、加粗或复制"
                        },
                    )
                    .clicked()
                    {
                        do_select_all = true;
                    }
                });
                if has_query {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if find_collapse_toggle(
                            ui,
                            ui_ctx.find.results_collapsed,
                            if en {
                                "Expand or collapse the match results list below"
                            } else {
                                "展开或收起下方匹配结果列表"
                            },
                        )
                        .clicked()
                        {
                            ui_ctx.find.results_collapsed = !ui_ctx.find.results_collapsed;
                            if !ui_ctx.find.results_collapsed {
                                ui_ctx.find.results_dirty = true;
                                request_refresh = true;
                            }
                        }
                        if let Some(hits) = current_hits.as_ref() {
                            let cur_hit = Hit {
                                sheet: ui_ctx.sheet_idx,
                                row: ui_ctx.sel.0,
                                col: ui_ctx.sel.1,
                            };
                            let count_text = if ui_ctx.find.clipped(hits) {
                                if en { format!("{}+ matches", hits.len()) } else { format!("命中 {}+ 处", hits.len()) }
                            } else if hits.is_empty() {
                                if en { "0 matches" } else { "命中 0 处" }.to_owned()
                            } else if let Some(idx) = sheetcore::search::position(
                                hits,
                                cur_hit,
                                ui_ctx.find.search_order(),
                            ) {
                                if en {
                                    format!("{} of {}", idx + 1, hits.len())
                                } else {
                                    format!("第 {} / {} 处", idx + 1, hits.len())
                                }
                            } else if en {
                                if hits.len() == 1 {
                                    "1 match".to_owned()
                                } else {
                                    format!("{} matches", hits.len())
                                }
                            } else {
                                format!("命中 {} 处", hits.len())
                            };
                            ui.label(
                                egui::RichText::new(count_text).size(ui_kit::T_SMALL).color(
                                    if hits.is_empty() {
                                        pal.text_weak
                                    } else {
                                        pal.text
                                    },
                                ),
                            );
                        } else if indexing {
                            ui.label(
                                egui::RichText::new(if en { "Searching..." } else { "正在查找…" })
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            ui.spinner();
                        }
                    });
                }
            });

            if has_query && !ui_ctx.find.results_collapsed {
                if let Some(hits) = current_hits {
                    match render_find_results_list(
                        ui,
                        ctx,
                        ui_ctx.wb,
                        ui_ctx.sheet_idx,
                        ui_ctx.sel,
                        ui_ctx.sel_rect,
                        ui_ctx.extra_sel,
                        ui_ctx.find,
                        &hits,
                        210.0,
                        true,
                    ) {
                        FindResultsAction::None => {}
                        FindResultsAction::Pick(h, idx, total) => {
                            picked_hit = Some((h, idx, total));
                        }
                        FindResultsAction::SwitchToSheetScope => {
                            switch_to_sheet_scope = true;
                        }
                    }
                } else if indexing {
                    egui::Frame::NONE
                        .fill(pal.card_bg)
                        .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(if en {
                                        "Searching for matches..."
                                    } else {
                                        "正在检索匹配结果…"
                                    })
                                    .size(12.0)
                                    .color(pal.text_weak),
                                );
                            });
                        });
                }
            }

            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, if en { "Close" } else { "关闭" }).clicked() {
                    close = true;
                }
            });
        });

    if do_find {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::FindNext { backwards: false });
    }
    if do_prev {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::FindNext { backwards: true });
    }
    if do_repl {
        ui_ctx.find.dialog_kb_active = true;
        actions.push(FindUiAction::ReplaceCurrent);
    }
    if do_all {
        ui_ctx.find.dialog_kb_active = true;
        actions.push(FindUiAction::ReplaceAll);
    }
    if do_count {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::CountSummary);
    }
    if do_list {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        ui_ctx.find.results_collapsed = false;
        actions.push(FindUiAction::FindAllList);
    }
    if do_select_all {
        ui_ctx.find.dialog_kb_active = true;
        actions.push(FindUiAction::SelectAllHits);
    }
    if cancel_scan {
        actions.push(FindUiAction::CancelScan);
    }
    if let Some((hit, index, total)) = picked_hit {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.record_history();
        actions.push(FindUiAction::PickHit { hit, index, total });
    }
    if switch_to_sheet_scope {
        ui_ctx.find.dialog_kb_active = true;
        ui_ctx.find.scope = 0;
        ui_ctx.find.non_selection_scope = 0;
        ui_ctx.find.auto_selection_scope = false;
        ui_ctx.find.session_rect = None;
        ui_ctx.find.session_rects.clear();
        ui_ctx.find_jobs.find_navigation = None;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::RefreshInlineHits);
    } else if request_refresh && !do_find && !do_prev && !do_list {
        ui_ctx.find.results_dirty = false;
        actions.push(FindUiAction::RefreshInlineHits);
    }

    if switch_to_compact {
        ui_ctx.find.tab = 0;
        set_compact_find_bar(ctx, true);
        ctx.request_repaint();
    }

    let now_open = open && !close;
    ui_ctx.find.open = now_open;
    if !now_open {
        ui_ctx.find_jobs.find_navigation = None;
        ui_ctx.find.find_all_open = false;
        ui_ctx.find.debounce_since = None;
        ui_ctx.find.dialog_kb_active = false;
        ui_ctx.find.focus_select_query = false;
        // 对话框关闭后把键盘焦点还给网格；否则 Esc/× 后第一次键入仍被隐藏的查找框吃掉。
        if let Some(id) = ctx.data(|d| d.get_temp::<egui::Id>(find_input_id_key)) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        if let Some(id) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        ctx.memory_mut(|m| m.stop_text_input());
    }
    actions
}

fn find_hit_display_at(wb: &Workbook, sh: &sheetcore::Sheet, r: u32, c: u32) -> Option<String> {
    let (ar, ac) = sh
        .merge_at(r, c)
        .map(|(mr1, mc1, _, _)| (mr1, mc1))
        .unwrap_or((r, c));
    let txt = sheetcore::style::format_cell_display(sh, &wb.styles, wb.date_system, ar, ac);
    if txt.contains(['\r', '\n']) {
        let cleaned = txt.replace(['\r', '\n'], " ");
        let trimmed = cleaned.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    } else {
        let trimmed = txt.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == txt.len() {
            Some(txt)
        } else {
            Some(trimmed.to_owned())
        }
    }
}

fn find_hit_col_a_context(wb: &Workbook, sheet_idx: usize, row: u32, col: u32) -> Option<String> {
    if col == 0 {
        return None;
    }
    let sh = wb.sheets.get(sheet_idx)?;
    find_hit_display_at(wb, sh, row, 0)
}

fn find_hit_col_header_context(wb: &Workbook, sheet_idx: usize, row: u32, col: u32) -> Option<String> {
    let sh = wb.sheets.get(sheet_idx)?;
    let header_row = sh.filter_at(row, col).map(|f| f.range.0).unwrap_or(0);
    if row > header_row {
        find_hit_display_at(wb, sh, header_row, col)
    } else {
        None
    }
}

/// 为内嵌查找结果提供行上下文线索：返回 `(列头名称, A列标识文本)`，
/// 其中 A 列自动穿透纵向合并单元格到锚点，便于长台账中一眼辨认每条命中所属客户/项目。
pub(crate) fn find_hit_row_context(
    wb: &Workbook,
    sheet_idx: usize,
    row: u32,
    col: u32,
) -> (Option<String>, Option<String>) {
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return (None, None);
    };
    let header_row = sh.filter_at(row, col).map(|f| f.range.0).unwrap_or(0);
    let col_header = if row > header_row {
        find_hit_display_at(wb, sh, header_row, col)
    } else {
        None
    };
    let col_a = if col > 0 {
        find_hit_display_at(wb, sh, row, 0)
    } else {
        None
    };
    (col_header, col_a)
}

/// “查找全部”独立结果列表（仅在主查找窗口关闭、外部单独打开结果窗口时显示；
/// 主窗口打开期间结果直接内嵌在“查找与替换”对话框中，不重复弹出第二窗口）。
pub(crate) fn show_find_all_window(
    ctx: &egui::Context,
    ui_ctx: &mut FindAllWindowCtx<'_>,
) -> Vec<FindUiAction> {
    if !ui_ctx.find.find_all_open || ui_ctx.find.open {
        return Vec::new();
    }
    let mut open = true;
    let mut step = None;
    let mut picked: Option<(Hit, usize, usize)> = None;
    let en = crate::i18n::is_en();
    let all = Arc::clone(&ui_ctx.find.find_all);
    ui_kit::window(ctx, if en { "Find All Results" } else { "查找全部结果" }, 480.0)
        .min_width(420.0)
        .block_background(false)
        .open(&mut open)
        .resizable(true)
        .default_width(480.0)
        .show(ctx, |ui| {
            if !all.is_empty() {
                let pal = theme::palette();
                ui.horizontal(|ui| {
                    if ui_kit::secondary_button(ui, if en { "Previous" } else { "上一个" }).clicked() {
                        step = Some(true);
                    }
                    if ui_kit::secondary_button(ui, if en { "Next" } else { "下一个" }).clicked() {
                        step = Some(false);
                    }
                    ui.label(
                        egui::RichText::new(if ui_ctx.find.clipped(&all) {
                            if en { format!("{}+ matches", all.len()) } else { format!("命中 {}+ 处", all.len()) }
                        } else if en {
                            if all.len() == 1 {
                                "1 match found".to_owned()
                            } else {
                                format!("{} matches found", all.len())
                            }
                        } else {
                            format!("找到 {} 处", all.len())
                        })
                        .color(pal.text_weak),
                    );
                });
            }
            if let FindResultsAction::Pick(h, idx, total) = render_find_results_list(
                ui,
                ctx,
                ui_ctx.wb,
                ui_ctx.sheet_idx,
                ui_ctx.sel,
                ui_ctx.sel_rect,
                ui_ctx.extra_sel,
                ui_ctx.find,
                &all,
                320.0,
                false,
            ) {
                picked = Some((h, idx, total));
            }
        });
    ui_ctx.find.find_all_open = open;
    if let Some(backwards) = step {
        vec![FindUiAction::FindNext { backwards }]
    } else if let Some((hit, index, total)) = picked {
        vec![FindUiAction::PickHit { hit, index, total }]
    } else {
        Vec::new()
    }
}

enum FindResultsAction {
    None,
    Pick(Hit, usize, usize),
    SwitchToSheetScope,
}

/// 共用的查找结果表格渲染：支持单表/跨表自适应列宽、关键词高亮、长文本智能围绕关键词截取与点击定位。
#[allow(clippy::too_many_arguments)]
fn render_find_results_list(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    wb: &Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
    sel_rect: (u32, u32, u32, u32),
    extra_sel: &[(u32, u32, u32, u32)],
    find: &mut FindState,
    all: &[Hit],
    max_height: f32,
    inline: bool,
) -> FindResultsAction {
    let en = crate::i18n::is_en();
    let pal = theme::palette();
    if all.is_empty() {
        if !inline {
            ui_kit::state_view(
                ui,
                ui_kit::StateKind::Empty,
                ui_icons::Icon::Find,
                if en { "No matches found" } else { "没有找到匹配内容" },
                if en {
                    "Try a different keyword or check Match case / Match entire cell"
                } else {
                    "换个关键字，或检查「区分大小写 / 单元格匹配」"
                },
            );
            return FindResultsAction::None;
        }
        let mut switch_to_sheet = false;
        egui::Frame::NONE
            .fill(pal.card_bg)
            .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if find.scope == 2 {
                    let desc = find.format_active_scope(sel_rect, extra_sel);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(if en {
                                format!("No matches found in \"{desc}\"")
                            } else {
                                format!("在「{desc}」中未找到匹配内容")
                            })
                            .size(12.0)
                            .color(pal.text_weak),
                        );
                        if ui_kit::compact_toggle_with_tip(
                            ui,
                            if en { "Search Current Sheet" } else { "在当前工作表中查找" },
                            false,
                            if en {
                                "Clear selection limit and search the entire sheet"
                            } else {
                                "解除选区限制，在整张工作表中查找"
                            },
                        )
                        .clicked()
                        {
                            switch_to_sheet = true;
                        }
                    });
                } else {
                    ui.label(
                        egui::RichText::new(if en {
                            "No matches found"
                        } else {
                            "没有找到匹配内容"
                        })
                        .size(12.0)
                        .color(pal.text_weak),
                    );
                    ui.label(
                        egui::RichText::new(if en {
                            "Try another keyword, or check Match case / Match entire cell"
                        } else {
                            "可调整关键字，或检查「区分大小写 / 单元格完全匹配」"
                        })
                        .size(11.0)
                        .color(pal.text_muted),
                    );
                }
            });
        return if switch_to_sheet {
            FindResultsAction::SwitchToSheetScope
        } else {
            FindResultsAction::None
        };
    }

    let show_sheet_col = find.scope == 1
        || !inline
        || all.first().zip(all.last()).is_some_and(|(first, last)| {
            first.sheet != sheet_idx || last.sheet != first.sheet
        });
    let mut action = FindResultsAction::None;
    let row_h = 26.0;
    let total = all.len();
    if find.clipped_hits.upgrade().is_some_and(|hits| std::ptr::eq(hits.as_slice(), all)) {
        ui.label(egui::RichText::new(blank_limit_notice(en)).size(ui_kit::T_SMALL));
    }
    let match_case = find.match_case;
    let use_wildcards = find.use_wildcards;
    let in_formula = find.in_formula;
    let in_comments = find.in_comments;
    let has_format_filter = find.has_format_filter();
    let search_order = find.search_order();
    let a11y_active = ui_kit::is_accesskit_active(ctx);

    let frame = if inline {
        egui::Frame::NONE
            .fill(pal.grid_bg)
            .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::same(1))
    } else {
        egui::Frame::NONE
    };

    let other_order = match search_order {
        SearchOrder::RowMajor => SearchOrder::ColumnMajor,
        SearchOrder::ColumnMajor => SearchOrder::RowMajor,
    };
    let scroll_offset_key = egui::Id::new(("find_results_scroll_y", inline));
    let target_offset = find.scroll_to_hit.take().and_then(|target| {
        let idx = sheetcore::search::position(all, target, search_order)
            .or_else(|| sheetcore::search::position(all, target, other_order))?;
        let stride = row_h + 1.0;
        let top = idx as f32 * stride;
        let cur_off = ctx
            .data(|d| d.get_temp::<f32>(scroll_offset_key))
            .unwrap_or(0.0);
        if top < cur_off || top + row_h > cur_off + max_height {
            Some((top - max_height * 0.35).max(0.0))
        } else {
            None
        }
    });
    let needle = find.find.as_str();

    frame.show(ui, |ui| {
        let columns_3 = |row: Rect| {
            let padded = row.shrink2(Vec2::new(8.0, 0.0));
            let sheet_end = padded.left() + (padded.width() * 0.24).clamp(64.0, 128.0);
            let ref_end = sheet_end + (padded.width() * 0.16).clamp(58.0, 76.0);
            [
                Rect::from_min_max(padded.min, egui::pos2(sheet_end - 6.0, padded.bottom())),
                Rect::from_min_max(
                    egui::pos2(sheet_end, padded.top()),
                    egui::pos2(ref_end - 6.0, padded.bottom()),
                ),
                Rect::from_min_max(egui::pos2(ref_end, padded.top()), padded.max),
            ]
        };
        let columns_2 = |row: Rect| {
            let padded = row.shrink2(Vec2::new(8.0, 0.0));
            let ref_end = padded.left() + (padded.width() * 0.18).clamp(62.0, 82.0);
            [
                Rect::from_min_max(padded.min, egui::pos2(ref_end - 6.0, padded.bottom())),
                Rect::from_min_max(egui::pos2(ref_end, padded.top()), padded.max),
            ]
        };

        let (header, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), Sense::hover());
        let header_radius = if inline {
            egui::CornerRadius {
                nw: 5,
                ne: 5,
                sw: 0,
                se: 0,
            }
        } else {
            egui::CornerRadius::same(3)
        };
        ui.painter().rect_filled(header, header_radius, pal.header_bg);
        if show_sheet_col {
            let hdrs = if en {
                ["Sheet", "Cell", "Value"]
            } else {
                ["工作表", "单元格", "内容"]
            };
            for (rect, title) in columns_3(header).into_iter().zip(hdrs) {
                paint_fitted_label(
                    ui.painter(),
                    rect,
                    title,
                    ui_kit::medium_in(ctx, 11.0),
                    pal.text_weak,
                );
            }
        } else {
            let hdrs = if en {
                ["Cell", "Value"]
            } else {
                ["单元格", "内容"]
            };
            for (rect, title) in columns_2(header).into_iter().zip(hdrs) {
                paint_fitted_label(
                    ui.painter(),
                    rect,
                    title,
                    ui_kit::medium_in(ctx, 11.0),
                    pal.text_weak,
                );
            }
        }
        ui.spacing_mut().item_spacing.y = 1.0;
        ui_kit::style_list_scrollbar(ui);
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("find_result_rows")
            .max_height(max_height)
            .auto_shrink([false, true]);
        if let Some(offset) = target_offset {
            scroll = scroll.vertical_scroll_offset(offset);
        }
        let scroll_out = scroll.show_rows(ui, row_h, total, |ui, rows| {
            let normal_font = FontId::proportional(12.0);
            let bold_font = ui_kit::medium_in(ctx, 12.0);
            for i in rows {
                let h = &all[i];
                let (sheet, primary_text, suffix_text) = wb
                    .sheets
                    .get(h.sheet)
                    .map(|s| {
                        let val = sheetcore::style::format_cell_display(
                            s,
                            &wb.styles,
                            wb.date_system,
                            h.row,
                            h.col,
                        );
                        let fml = (!wb.is_formula_hidden(h.sheet, h.row, h.col))
                            .then(|| s.formula_of(h.row, h.col))
                            .flatten();
                        let ckey = sheetcore::model::CellRef::new(h.row, h.col);
                        let thread = s.threads.get(&ckey);
                        let note = s.notes.get(&ckey);
                        let thread_tag = if en { "[Thread]" } else { "[线程]" };
                        let note_tag = if en { "[Note]" } else { "[批注]" };
                        let (main, extra) = if in_comments {
                            if let Some(tc) = thread {
                                (format!("{thread_tag} {}", tc.summary_text()), None)
                            } else if let Some(n) = note {
                                (format!("{note_tag} {}", n.text), None)
                            } else {
                                (val, None)
                            }
                        } else if in_formula {
                            if let Some(f) = fml {
                                let extra = (!val.is_empty()).then(|| format!("  [{val}]"));
                                (f.to_owned(), extra)
                            } else {
                                (val, None)
                            }
                        } else {
                            match (fml, thread, note) {
                                (Some(f), _, _) => (val, Some(format!("  ({f})"))),
                                (None, Some(tc), _) if val.is_empty() => {
                                    (format!("{thread_tag} {}", tc.summary_text()), None)
                                }
                                (None, None, Some(n)) if val.is_empty() => {
                                    (format!("{note_tag} {}", n.text), None)
                                }
                                _ => (val, None),
                            }
                        };
                        (s.name.as_str(), main, extra)
                    })
                    .unwrap_or(("?", String::new(), None));
                let primary_clean = if primary_text.contains(['\r', '\n']) {
                    primary_text.replace(['\r', '\n'], " ")
                } else {
                    primary_text
                };
                let mut suffix_clean = suffix_text.map(|s| {
                    if s.contains(['\r', '\n']) {
                        s.replace(['\r', '\n'], " ")
                    } else {
                        s
                    }
                });
                let col_a_ctx = find_hit_col_a_context(wb, h.sheet, h.row, h.col);
                if primary_clean.is_empty() && has_format_filter && suffix_clean.is_none() {
                    suffix_clean = Some(if en { "(Empty cell)" } else { "(空单元格)" }.to_owned());
                }
                if let Some(ref a_val) = col_a_ctx
                    && !primary_clean.contains(a_val.as_str())
                {
                    let short_a: String = if a_val.chars().count() > 14 {
                        format!("{}…", a_val.chars().take(14).collect::<String>())
                    } else {
                        a_val.clone()
                    };
                    match suffix_clean.as_mut() {
                        Some(s) => s.push_str(&format!("  · {short_a}")),
                        None => suffix_clean = Some(format!("  · {short_a}")),
                    }
                }
                let address = cell_name(h.row, h.col);
                let active = h.sheet == sheet_idx && sel == (h.row, h.col);
                let (row, resp) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());
                if active || resp.hovered() {
                    ui.painter().rect_filled(
                        row,
                        3.0,
                        if active { pal.accent_tint } else { pal.hover },
                    );
                }
                if active {
                    let bar = Rect::from_min_max(
                        egui::pos2(row.left() + 1.0, row.top() + 3.0),
                        egui::pos2(row.left() + 4.0, row.bottom() - 3.0),
                    );
                    ui.painter().rect_filled(bar, 1.5, pal.accent);
                }
                let addr_color = if active { pal.accent } else { pal.text };
                let addr_font = if active {
                    bold_font.clone()
                } else {
                    normal_font.clone()
                };
                let value_rect = if show_sheet_col {
                    let [sheet_rect, address_rect, val_rect] = columns_3(row);
                    paint_fitted_label(
                        ui.painter(),
                        sheet_rect,
                        sheet,
                        normal_font.clone(),
                        pal.text_weak,
                    );
                    paint_fitted_label(
                        ui.painter(),
                        address_rect,
                        &address,
                        addr_font,
                        addr_color,
                    );
                    val_rect
                } else {
                    let [address_rect, val_rect] = columns_2(row);
                    paint_fitted_label(
                        ui.painter(),
                        address_rect,
                        &address,
                        addr_font,
                        addr_color,
                    );
                    val_rect
                };
                let hl_span =
                    find_highlight_span(&primary_clean, needle, match_case, use_wildcards);
                let (hl_fg, hl_bg) = if active {
                    (pal.on_accent(), pal.accent)
                } else {
                    match pal.theme.resolve() {
                        theme::AppTheme::HighContrast => (pal.on_accent(), pal.accent),
                        theme::AppTheme::Dark => (
                            Color32::from_rgb(254, 243, 199),
                            Color32::from_rgb(92, 72, 16),
                        ),
                        theme::AppTheme::Light
                        | theme::AppTheme::EyeCare
                        | theme::AppTheme::System => {
                            (pal.text, Color32::from_rgb(254, 240, 138))
                        }
                    }
                };
                paint_highlighted_snippet(
                    ui.painter(),
                    value_rect,
                    &primary_clean,
                    suffix_clean.as_deref(),
                    hl_span,
                    normal_font.clone(),
                    bold_font.clone(),
                    pal.text,
                    pal.text_weak,
                    hl_fg,
                    hl_bg,
                );
                let want_tip = resp.hovered() || resp.contains_pointer();
                if a11y_active || want_tip {
                    let full_preview = match suffix_clean.as_deref() {
                        Some(sfx) => format!("{primary_clean}{sfx}"),
                        None => primary_clean,
                    };
                    if a11y_active {
                        let full_label = format!("{sheet}!{address}  {full_preview}");
                        ui_kit::a11y_name(&resp, &full_label, true, Some(active));
                    }
                    ui_kit::focus_ring(ui, &resp, row, 3.0);
                    let resp = if want_tip {
                        let col_header = find_hit_col_header_context(wb, h.sheet, h.row, h.col);
                        let mut tip_head = if en {
                            format!("{sheet}!{address} (Row {}", h.row + 1)
                        } else {
                            format!("{sheet}!{address}（第 {} 行", h.row + 1)
                        };
                        if let Some(ref hdr) = col_header {
                            tip_head.push_str(&format!(" · {hdr}"));
                        }
                        if let Some(ref a_val) = col_a_ctx {
                            if en {
                                tip_head.push_str(&format!(" | Col A: {a_val}"));
                            } else {
                                tip_head.push_str(&format!(" | A列: {a_val}"));
                            }
                        }
                        tip_head.push(if en { ')' } else { '）' });
                        let tooltip = if full_preview.chars().count() > 240 {
                            let clipped: String = full_preview.chars().take(240).collect();
                            format!("{tip_head}\n{clipped}…")
                        } else {
                            format!("{tip_head}\n{full_preview}")
                        };
                        resp.on_hover_text(tooltip)
                    } else {
                        resp
                    };
                    if resp.clicked() {
                        action = FindResultsAction::Pick(*h, i, total);
                    }
                } else {
                    ui_kit::focus_ring(ui, &resp, row, 3.0);
                    if resp.clicked() {
                        action = FindResultsAction::Pick(*h, i, total);
                    }
                }
            }
        });
        ctx.data_mut(|d| d.insert_temp(scroll_offset_key, scroll_out.state.offset.y));
    });
    action
}

// ============================================================================
// Find & Replace UI Helpers & Formatting Utilities
// ============================================================================

pub(crate) fn format_find_scope_rect(rect: (u32, u32, u32, u32)) -> String {
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    let en = crate::i18n::is_en();
    if r1 == 0 && r2 == MAX_ROWS - 1 {
        if c1 == 0 && c2 == MAX_COLS - 1 {
            return if en { "Entire Sheet" } else { "整张工作表" }.into();
        }
        if c1 == c2 {
            return if en {
                format!("Col {}", col_label(c1))
            } else {
                format!("{} 列", col_label(c1))
            };
        }
        return if en {
            format!("Cols {}:{}", col_label(c1), col_label(c2))
        } else {
            format!("{}:{} 列", col_label(c1), col_label(c2))
        };
    }
    if c1 == 0 && c2 == MAX_COLS - 1 {
        if r1 == r2 {
            return if en {
                format!("Row {}", r1 + 1)
            } else {
                format!("第 {} 行", r1 + 1)
            };
        }
        return if en {
            format!("Rows {}:{}", r1 + 1, r2 + 1)
        } else {
            format!("第 {}:{} 行", r1 + 1, r2 + 1)
        };
    }
    if r1 == r2 && c1 == c2 {
        return cell_name(r1, c1);
    }
    format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
}

pub(crate) fn format_find_scope_rects(rects: &[(u32, u32, u32, u32)]) -> String {
    let en = crate::i18n::is_en();
    match rects {
        [] => if en { "Selection" } else { "当前选区" }.into(),
        [only] => format_find_scope_rect(*only),
        [a, b] => {
            let sa = format_find_scope_rect(*a);
            let sb = format_find_scope_rect(*b);
            if sa.chars().count() + sb.chars().count() <= 16 {
                format!("{sa}, {sb}")
            } else if en {
                format!("{sa} (+1 more)")
            } else {
                format!("{sa} 等 2 处")
            }
        }
        [first, ..] => {
            if en {
                format!("{} ({} ranges)", format_find_scope_rect(*first), rects.len())
            } else {
                format!("{} 等 {} 处", format_find_scope_rect(*first), rects.len())
            }
        }
    }
}

fn find_collapse_toggle(ui: &mut egui::Ui, collapsed: bool, tip: &str) -> egui::Response {
    let en = crate::i18n::is_en();
    let pal = theme::palette();
    let label = if collapsed {
        if en { "Show list" } else { "展开列表" }
    } else if en {
        "Hide"
    } else {
        "收起"
    };
    let font = FontId::proportional(ui_kit::T_BODY);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, pal.text);
    let size = Vec2::new(
        galley.size().x + 26.0,
        crate::tokens::size::BTN_H,
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = ui_kit::anim_state_bg(
        ui.ctx(),
        resp.id,
        true,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        pal.theme.is_dark(),
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 3.0, bg);
    }
    let text_pos = egui::pos2(rect.left() + 8.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, pal.text);
    let caret_pos = egui::pos2(rect.right() - 9.0, rect.center().y);
    if collapsed {
        ui_kit::caret(ui, caret_pos, pal.text_weak);
    } else {
        ui_kit::caret_up(ui, caret_pos, pal.text_weak);
    }
    ui_kit::focus_ring(ui, &resp, rect, 3.0);
    ui_kit::a11y_name(&resp, label, true, Some(!collapsed));
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 选区范围徽章（如 `B 列 ×`），点击可快速切回当前工作表。
fn find_scope_chip(ui: &mut egui::Ui, label: &str, tip: &str) -> egui::Response {
    let pal = theme::palette();
    let text = format!("{label} ×");
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), FontId::proportional(ui_kit::T_SMALL), pal.accent);
    let size = Vec2::new(galley.size().x + 14.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.accent_tint.lerp_to_gamma(pal.accent, 0.14)
    } else {
        pal.accent_tint
    };
    ui.painter().rect(
        rect,
        11.0,
        bg,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                pal.accent
            } else {
                pal.card_border
            },
        ),
        egui::StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley(pos, galley, pal.accent);
    ui_kit::focus_ring(ui, &resp, rect, 11.0);
    ui_kit::a11y_name(&resp, &text, true, None);
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 查找状态徽章（如「已跳过隐藏行」/「含隐藏行」），点击可快速切换。
fn find_status_badge(
    ui: &mut egui::Ui,
    label: &str,
    protected: bool,
    tip: &str,
) -> egui::Response {
    let pal = theme::palette();
    let fg = if protected { pal.accent } else { pal.text_weak };
    let base_bg = if protected {
        pal.accent_tint
    } else {
        pal.card_bg
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.0), fg);
    let size = Vec2::new(galley.size().x + 14.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        base_bg.lerp_to_gamma(pal.accent, 0.14)
    } else {
        base_bg
    };
    ui.painter().rect(
        rect,
        11.0,
        bg,
        Stroke::new(
            1.0_f32,
            if resp.hovered() || protected {
                pal.accent
            } else {
                pal.card_border
            },
        ),
        egui::StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley(pos, galley, fg);
    ui_kit::focus_ring(ui, &resp, rect, 11.0);
    ui_kit::a11y_name(&resp, label, true, Some(protected));
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 格式筛选颜色徽章（带 10×10 色块与 `×` 清除按钮）。
fn find_color_chip(
    ui: &mut egui::Ui,
    swatch: Option<[u8; 3]>,
    label: &str,
    tip: &str,
) -> egui::Response {
    let pal = theme::palette();
    let text = format!("{label} ×");
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), FontId::proportional(ui_kit::T_SMALL), pal.text);
    let swatch_space = if swatch.is_some() { 15.0 } else { 0.0 };
    let size = Vec2::new(galley.size().x + swatch_space + 14.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.hover
    } else {
        pal.card_bg
    };
    ui.painter().rect(
        rect,
        11.0,
        bg,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                pal.accent
            } else {
                pal.card_border
            },
        ),
        egui::StrokeKind::Inside,
    );
    let mut text_x = rect.left() + 7.0;
    if let Some([r, g, b]) = swatch {
        let sq = Rect::from_center_size(
            egui::pos2(rect.left() + 12.0, rect.center().y),
            Vec2::splat(10.0),
        );
        ui.painter().rect(
            sq,
            2.0,
            Color32::from_rgb(r, g, b),
            Stroke::new(1.0_f32, pal.card_border),
            egui::StrokeKind::Inside,
        );
        text_x += swatch_space;
    }
    let pos = egui::pos2(text_x, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, pal.text);
    ui_kit::focus_ring(ui, &resp, rect, 11.0);
    ui_kit::a11y_name(&resp, &text, true, None);
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 在 `text` 中定位待高亮的匹配字节区间 `(start, end)`（保证落在 UTF-8 字符边界上）。
pub(crate) fn find_highlight_span(
    text: &str,
    needle: &str,
    match_case: bool,
    use_wildcards: bool,
) -> Option<(usize, usize)> {
    if text.is_empty() || needle.is_empty() {
        return None;
    }
    let target: std::borrow::Cow<'_, str> = if use_wildcards {
        let mut best = String::new();
        let mut cur = String::new();
        let mut chars = needle.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '~' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    } else {
                        cur.push('~');
                    }
                }
                '*' | '?' => {
                    if cur.len() > best.len() {
                        best = std::mem::take(&mut cur);
                    } else {
                        cur.clear();
                    }
                }
                other => cur.push(other),
            }
        }
        if cur.len() > best.len() {
            best = cur;
        }
        if best.is_empty() {
            return None;
        }
        std::borrow::Cow::Owned(best)
    } else {
        std::borrow::Cow::Borrowed(needle)
    };
    let needle_ref = target.as_ref();
    if match_case {
        return text.find(needle_ref).map(|i| (i, i + needle_ref.len()));
    }
    if text.is_ascii() && needle_ref.is_ascii() {
        let tb = text.as_bytes();
        let nb = needle_ref.as_bytes();
        if tb.len() < nb.len() {
            return None;
        }
        let b0 = nb[0].to_ascii_lowercase();
        for i in 0..=(tb.len() - nb.len()) {
            if tb[i].to_ascii_lowercase() == b0 && tb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
                return Some((i, i + nb.len()));
            }
        }
        return None;
    }
    let pat = needle_ref.to_lowercase();
    if pat.is_empty() {
        return None;
    }
    let mut lower = String::with_capacity(text.len());
    let mut map: Vec<usize> = Vec::with_capacity(text.len() + 1);
    for (idx, ch) in text.char_indices() {
        map.resize(lower.len(), idx);
        let before = lower.len();
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
        let added = lower.len() - before;
        map.resize(map.len() + added, idx);
    }
    map.resize(lower.len() + 1, text.len());
    let found = lower.find(&pat)?;
    let start = *map.get(found)?;
    let end = *map.get(found + pat.len())?;
    (start < end
        && end <= text.len()
        && text.is_char_boundary(start)
        && text.is_char_boundary(end))
        .then_some((start, end))
}

/// 围绕命中关键词绘制单行结果摘录：长文本中关键词偏后时自动前加 `…` 保留上下文，
/// 保证命中的关键字始终出现在可视列内并清晰高亮。
#[allow(clippy::too_many_arguments)]
fn paint_highlighted_snippet(
    p: &egui::Painter,
    rect: Rect,
    text: &str,
    suffix: Option<&str>,
    highlight: Option<(usize, usize)>,
    font: FontId,
    bold_font: FontId,
    color: Color32,
    suffix_color: Color32,
    hl_fg: Color32,
    hl_bg: Color32,
) {
    if rect.width() <= 0.0 {
        return;
    }
    let mut owned_display = None;
    let mut span = highlight;
    if let Some((hs, he)) = span
        && rect.width() > 40.0
        && hs > 0
    {
        let prefix_w = p
            .layout_no_wrap(text[..he].to_owned(), font.clone(), color)
            .size()
            .x;
        if prefix_w > rect.width() - 12.0 {
            let prefix_chars: Vec<(usize, char)> = text[..hs].char_indices().collect();
            let keep = 10usize;
            let slice_start = if prefix_chars.len() > keep {
                prefix_chars[prefix_chars.len() - keep].0
            } else {
                0
            };
            if slice_start > 0 {
                let lead = '…'.len_utf8();
                owned_display = Some(format!("…{}", &text[slice_start..]));
                span = Some((hs - slice_start + lead, he - slice_start + lead));
            }
        }
    }
    let display = owned_display.as_deref().unwrap_or(text);
    let mut job = egui::text::LayoutJob::default();
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width());
    let normal_fmt = egui::text::TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    let hl_fmt = egui::text::TextFormat {
        font_id: bold_font,
        color: hl_fg,
        background: hl_bg,
        ..Default::default()
    };
    if let Some((hs, he)) = span
        && hs < he
        && he <= display.len()
        && display.is_char_boundary(hs)
        && display.is_char_boundary(he)
    {
        if hs > 0 {
            job.append(&display[..hs], 0.0, normal_fmt.clone());
        }
        job.append(&display[hs..he], 0.0, hl_fmt);
        if he < display.len() {
            job.append(&display[he..], 0.0, normal_fmt);
        }
    } else {
        job.append(display, 0.0, normal_fmt);
    }
    if let Some(sfx) = suffix
        && !sfx.is_empty()
    {
        job.append(
            sfx,
            0.0,
            egui::text::TextFormat {
                font_id: font,
                color: suffix_color,
                ..Default::default()
            },
        );
    }
    let galley = p.layout_job(job);
    let top = egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5);
    p.with_clip_rect(rect.intersect(p.clip_rect()))
        .galley(top, galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, CellRef, Value};
    use sheetcore::notes::Note;

    struct MockHost {
        wb: Workbook,
        sheet_idx: usize,
        sel: (u32, u32),
        doc_gen: u64,
        find: FindState,
        status: String,
        plan: std::cell::RefCell<Option<SingleReplacePlan>>,
        preflight_ok: bool,
        broadcast_ok: bool,
        note_attempts: Vec<(Option<Note>, Option<Note>)>,
        find_next_calls: usize,
        recalc_keys: Vec<(usize, u32, u32)>,
        txn_labels: Vec<String>,
        meta_commits: Vec<String>,
        replace_scan_started: usize,
        replace_all_comments_calls: usize,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                sheet_idx: 0,
                sel: (0, 0),
                doc_gen: 1,
                find: FindState::default(),
                status: String::new(),
                plan: std::cell::RefCell::new(None),
                preflight_ok: true,
                broadcast_ok: true,
                note_attempts: Vec::new(),
                find_next_calls: 0,
                recalc_keys: Vec::new(),
                txn_labels: Vec::new(),
                meta_commits: Vec::new(),
                replace_scan_started: 0,
                replace_all_comments_calls: 0,
            }
        }
    }

    impl FindReplaceHost for MockHost {
        fn ctx_mut(&mut self) -> FindReplaceCtx<'_> {
            FindReplaceCtx {
                wb: &mut self.wb,
                sheet_idx: self.sheet_idx,
                sel: self.sel,
                find: &mut self.find,
                status: &mut self.status,
                has_net: false,
            }
        }

        fn plan_single_replace(&self, _sheet: usize, _r: u32, _c: u32) -> SingleReplacePlan {
            self.plan
                .borrow_mut()
                .take()
                .unwrap_or(SingleReplacePlan::NotAMatch)
        }

        fn find_next(&mut self, _backwards: bool) {
            self.find_next_calls += 1;
            self.status = "找到下一处".into();
        }

        fn write_preflight_on(&mut self, _sheet: usize, _keys: &[(u32, u32)], _action: &str) -> bool {
            self.preflight_ok
        }

        fn comment_write_preflight_on(
            &mut self,
            sheet: usize,
            _keys: &[(u32, u32)],
            _action: &str,
        ) -> bool {
            self.preflight_ok
                && self
                    .wb
                    .sheets
                    .get(sheet)
                    .and_then(|s| s.protection.as_ref())
                    .is_none_or(|p| p.can(sheetcore::protection::ProtOp::EditObjects))
        }

        fn execute_single_replace(
            &mut self,
            sheet: usize,
            r: u32,
            c: u32,
            new_cell: sheetcore::Cell,
            new_style: Option<u16>,
        ) -> Result<bool, sheetcore::tx::TxError> {
            if !self.preflight_ok {
                return Err(sheetcore::tx::TxError::WriteBlocked);
            }
            self.wb.sheets[sheet].set(r, c, new_cell);
            if let Some(sid) = new_style {
                self.wb.sheets[sheet].set_style(r, c, sid);
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.txn_labels.push("替换".into());
            self.recalc_keys.push((sheet, r, c));
            Ok(true)
        }

        fn start_replace_scan(&mut self) {
            self.replace_scan_started += 1;
        }

        fn replace_comment_text_at(
            &mut self,
            _sheet: usize,
            _r: u32,
            _c: u32,
            _needle: &str,
            _replace: &str,
            _whole_cell: bool,
            _match_case: bool,
        ) -> Result<bool, String> {
            Ok(true)
        }

        fn replace_all_comments_with_opts(&mut self) -> usize {
            self.replace_all_comments_calls += 1;
            1
        }

        fn thread_change_allowed(&mut self, _needed: bool) -> bool {
            true
        }

        fn validate_thread_limits(
            &self,
            _total_entries: usize,
            _texts: &[&str],
            _authors: &[&str],
        ) -> Result<(), String> {
            Ok(())
        }

        fn submit_comment_replacement(&mut self, change: CommentReplacement) -> bool {
            let ((sheet, r, c), edit) = change.into_parts();
            let old = self.wb.sheet(sheet).notes.get(&CellRef::new(r, c)).cloned();
            let proposed = edit.notes.first().and_then(|(_, _, after)| after.clone());
            self.note_attempts.push((old, proposed));
            if !self.broadcast_ok {
                return false;
            }
            self.wb.apply_accepted_comments(&edit);
            self.meta_commits.push("替换批注".to_owned());
            true
        }
    }

    #[test]
    fn replace_ignore_case_handles_case_sensitivity_and_empty_needle() {
        assert_eq!(replace_ignore_case("Foo bar FOO", "foo", "baz", false), "baz bar baz");
        assert_eq!(replace_ignore_case("Foo bar FOO", "Foo", "baz", true), "baz bar FOO");
        assert_eq!(replace_ignore_case("unchanged", "", "x", false), "unchanged");
    }

    #[test]
    fn visible_scope_badge_tracks_workbook_and_locked_rectangles() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(sheetcore::Sheet::new("Other"));
        wb.sheets[0].hidden_cols.insert(2);
        wb.sheets[1].hidden_rows_user.insert(3);
        let mut find = FindState::default();
        let main = (4, 0, 0, 0);
        assert_eq!(hidden_in_scope(&wb, 0, &find, main, &[]), (false, true));
        find.scope = 1;
        assert_eq!(hidden_in_scope(&wb, 0, &find, main, &[]), (true, true));
        find.scope = 2;
        assert_eq!(hidden_in_scope(&wb, 0, &find, main, &[]), (false, false));
        assert_eq!(hidden_in_scope(&wb, 0, &find, main, &[(0, 3, 1, 2)]), (false, true));
        find.session_rects = vec![(0, 0, 1, 1), (2, 2, 2, 2)];
        let (rows, cols) = hidden_in_scope(&wb, 0, &find, main, &[]);
        assert_eq!(hidden_scope_label(rows, cols, true, false), Some("已跳过隐藏列"));
        assert_eq!(hidden_scope_label(rows, cols, false, false), Some("含隐藏列"));
    }

    #[test]
    fn find_state_history_and_scope_sync_narrow_unit() {
        let mut find = FindState {
            find: "alpha".into(),
            ..Default::default()
        };
        find.record_history();
        find.find = "beta".into();
        find.record_history();
        find.find = "alpha".into();
        find.record_history();
        assert_eq!(find.history, vec!["alpha", "beta"]);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].hidden_rows.insert(3);
        let mut jobs = FindJobsState::default();
        open_new_session(&mut find, &mut jobs, &wb, 0, (1, 1, 5, 1), &[]);
        assert!(find.open);
        assert!(find.skip_hidden, "筛选隐藏行存在时应默认开启仅可见单元格");
        assert_eq!(find.scope, 2);
        assert!(find.auto_selection_scope);
        assert_eq!(find.active_rects((1, 1, 5, 1), &[]), vec![(1, 1, 5, 1)]);

        // 在网格点单格时，未锁定选区自动退回当前工作表
        sync_find_scope_with_grid_selection(&mut find, &mut jobs, &wb, 0, (0, 0, 0, 0), &[]);
        assert_eq!(find.scope, 0);
        assert!(!find.auto_selection_scope);
    }

    #[test]
    fn narrow_host_replace_current_and_comment_rollback() {
        let mut host = MockHost::new();
        host.find.find = "old".into();
        host.find.replace = "new".into();
        host.sel = (2, 1);
        *host.plan.borrow_mut() = Some(SingleReplacePlan::Ready(Cell {
            value: Value::Text("new".into()),
            ..Default::default()
        }));
        replace_current(&mut host);
        assert_eq!(host.wb.sheet(0).value(2, 1), Value::Text("new".into()));
        assert!(host.wb.dirty);
        assert_eq!(host.doc_gen, 2);
        assert_eq!(host.txn_labels, vec!["替换"]);
        assert_eq!(host.recalc_keys, vec![(0, 2, 1)]);
        assert_eq!(host.find_next_calls, 1);

        // Formula protection preserves rejection message even after find_next()
        *host.plan.borrow_mut() = Some(SingleReplacePlan::FormulaResultProtected);
        replace_current(&mut host);
        assert!(host.status.contains("是公式结果"));

        // Rejected comment broadcasts must leave the local workbook untouched.
        let key = CellRef::new(4, 2);
        host.wb.sheets[0].notes.insert(
            key,
            Note {
                r: 4,
                c: 2,
                text: "hello-123-world".into(),
                author: "tester".into(),
            },
        );
        host.broadcast_ok = false;
        let opts = SearchOpts {
            use_wildcards: true,
            ..Default::default()
        };
        host.wb.dirty = false;
        let original = host.wb.sheet(0).notes.get(&key).unwrap().clone();
        let proposed = Note { text: "hello-999".into(), ..original.clone() };
        let state = |h: &MockHost| {
            let s = h.wb.sheet(0);
            (h.doc_gen, h.wb.dirty, s.notes_dirty, s.threads_dirty, s.display_style_revision())
        };
        let before = state(&host);
        let err = replace_comment_text_at_opts(&mut host, 0, 4, 2, "12*", "999", &opts)
            .expect_err("sync failure must reject the edit before local mutation");
        assert_eq!(err, "C5 的批注替换未能同步到协作成员，已保留原批注");
        assert_eq!(host.status, err);
        assert_eq!(state(&host), before);
        assert!(host.meta_commits.is_empty());
        assert_eq!(host.wb.sheet(0).notes.get(&key), Some(&original));
        let attempted = (Some(original.clone()), Some(proposed.clone()));
        assert_eq!(host.note_attempts.as_slice(), std::slice::from_ref(&attempted));
        assert_eq!(host.wb.sheets[0].notes.get(&key).unwrap().text, "hello-123-world");

        // Broadcast success commits meta transaction
        host.broadcast_ok = true;
        assert_eq!(
            replace_comment_text_at_opts(&mut host, 0, 4, 2, "12*", "999", &opts).unwrap(),
            true
        );
        assert_eq!(host.wb.sheets[0].notes.get(&key).unwrap().text, "hello-999");
        assert_eq!(host.meta_commits, vec!["替换批注"]);
        assert_eq!(host.note_attempts, [attempted.clone(), attempted]);
        assert_eq!(host.wb.sheet(0).notes.get(&key), Some(&proposed));
        assert!(host.wb.sheet(0).notes_dirty);

        // replace_all dispatches cleanly for cell vs comment modes
        host.find.in_comments = false;
        replace_all(&mut host);
        assert_eq!(host.replace_scan_started, 1);
        host.find.in_comments = true;
        replace_all(&mut host);
        assert_eq!(host.replace_all_comments_calls, 1);
    }

    #[test]
    fn find_state_format_active_scope_matches_active_rects_on_sparse_5869() {
        let mut find = FindState {
            scope: 2,
            ..Default::default()
        };

        // 0 extra rects
        assert_eq!(
            find.format_active_scope((4, 2, 1, 0), &[]),
            format_find_scope_rects(&find.active_rects((4, 2, 1, 0), &[]))
        );

        // 2 strictly sorted extra rects + main_rect present / absent
        let two = vec![(0, 0, 0, 0), (2, 0, 2, 0)];
        assert_eq!(
            find.format_active_scope((0, 0, 0, 0), &two),
            format_find_scope_rects(&find.active_rects((0, 0, 0, 0), &two))
        );
        assert_eq!(
            find.format_active_scope((5, 0, 5, 0), &two),
            format_find_scope_rects(&find.active_rects((5, 0, 5, 0), &two))
        );

        // Unsorted / duplicate / unnormalized fallback parity
        let unsorted = vec![(5, 1, 3, 1), (0, 0, 0, 0), (5, 1, 3, 1)];
        assert_eq!(
            find.format_active_scope((2, 0, 2, 0), &unsorted),
            format_find_scope_rects(&find.active_rects((2, 0, 2, 0), &unsorted))
        );

        // 5,869 sorted sparse ranges (matching Chain C scale): both main_rect earlier & later
        let sparse: Vec<(u32, u32, u32, u32)> =
            (1..5_869u32).map(|i| (2 + i * 2, 1, 2 + i * 2, 1)).collect();
        for main in [(2, 1, 2, 1), (4, 1, 4, 1), (99_999, 1, 99_999, 1)] {
            assert_eq!(
                find.format_active_scope(main, &sparse),
                format_find_scope_rects(&find.active_rects(main, &sparse)),
                "mismatch for main={main:?}"
            );
        }

        // Locked session_rects takes precedence without cloning
        find.session_rects = vec![(1, 0, 1, 0), (3, 0, 3, 0), (5, 0, 5, 0)];
        assert_eq!(
            find.format_active_scope((0, 0, 0, 0), &sparse),
            format_find_scope_rects(&find.active_rects((0, 0, 0, 0), &sparse))
        );
    }

    #[test]
    fn find_hit_row_context_and_split_helpers_stay_identical() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 1, Cell { value: Value::Text("  单价\n含税  ".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("客户甲\r\n一区".into()), formula: None });
            sh.merge_range(2, 0, 4, 0);
            sh.set(3, 1, Cell { value: Value::Number(42.0), formula: None });
        }
        let (hdr, col_a) = find_hit_row_context(&wb, 0, 3, 1);
        assert_eq!(hdr.as_deref(), Some("单价 含税"));
        assert_eq!(col_a.as_deref(), Some("客户甲  一区"));
        assert_eq!(find_hit_col_header_context(&wb, 0, 3, 1), hdr);
        assert_eq!(find_hit_col_a_context(&wb, 0, 3, 1), col_a);
        assert_eq!(find_hit_col_a_context(&wb, 0, 3, 0), None);
        assert_eq!(find_hit_col_header_context(&wb, 0, 0, 1), None);
    }

    #[test]
    fn compact_find_bar_mode_toggle_counter_and_navigation() {
        let ctx = egui::Context::default();
        assert!(!is_compact_find_bar(&ctx), "default find mode must stay full dialog");
        assert!(toggle_compact_find_bar(&ctx));
        assert!(is_compact_find_bar(&ctx));

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 800.0));
        let bar_rect = compute_compact_find_bar_rect(screen);
        assert!(bar_rect.right() <= screen.right());
        assert!(bar_rect.left() >= screen.left());
        assert!(bar_rect.top() >= screen.top());
        assert!(bar_rect.bottom() <= screen.bottom());
        // Narrow viewport still clamps inside screen
        let narrow = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(300.0, 120.0));
        let narrow_rect = compute_compact_find_bar_rect(narrow);
        assert!(narrow_rect.left() >= narrow.left());
        assert!(narrow_rect.right() <= narrow.right());
        assert!(narrow_rect.top() >= narrow.top());
        assert!(narrow_rect.bottom() <= narrow.bottom());

        // Match counter formatting
        let hits = vec![
            Hit { sheet: 0, row: 0, col: 0 },
            Hit { sheet: 0, row: 2, col: 1 },
            Hit { sheet: 0, row: 5, col: 0 },
        ];
        assert_eq!(
            format_compact_match_counter(Some(&hits), hits[0], SearchOrder::RowMajor, true),
            Some(("1/3".into(), false))
        );
        assert_eq!(
            format_compact_match_counter(Some(&hits), hits[1], SearchOrder::RowMajor, true),
            Some(("2/3".into(), false))
        );
        assert_eq!(
            format_compact_match_counter(
                Some(&hits),
                Hit { sheet: 0, row: 9, col: 9 },
                SearchOrder::RowMajor,
                true
            ),
            Some(("–/3".into(), false))
        );
        assert_eq!(
            format_compact_match_counter(Some(&[]), hits[0], SearchOrder::RowMajor, true),
            Some(("0/0".into(), true))
        );
        assert_eq!(
            format_compact_match_counter(Some(&hits), hits[0], SearchOrder::RowMajor, false),
            None
        );

        // Render compact bar & verify Enter / Shift+Enter navigation + Escape close
        let wb = Workbook::new_blank();
        let mut find = FindState {
            open: true,
            tab: 0,
            find: "revenue".into(),
            results_collapsed: true,
            ..Default::default()
        };
        let mut jobs = FindJobsState::default();
        assert!(
            should_refresh_inline_hits(&ctx, &mut find, &jobs, 1.0, false, false),
            "compact bar must still refresh hit counter even if results_collapsed is true"
        );
        assert_eq!(
            consume_find_result_step_key(&ctx, false, &find),
            None,
            "compact bar must not steal arrow keys for hidden inline list"
        );

        let hits_arc = Arc::new(hits);
        let run_bar = |events: Vec<egui::Event>, find: &mut FindState, jobs: &mut FindJobsState| {
            let mut out = Vec::new();
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(2.0),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let mut ui_ctx = FindUiCtx {
                        is_editing: false,
                        wb: &wb,
                        sheet_idx: 0,
                        sel: (0, 0),
                        sel_rect: (0, 0, 0, 0),
                        extra_sel: &[],
                        find,
                        find_jobs: jobs,
                        current_hits: Some(Arc::clone(&hits_arc)),
                        is_indexing: false,
                        indexing_summary: false,
                    };
                    out = show_find_dialog(ctx, &mut ui_ctx);
                },
            );
            out
        };

        // Frame 1-2 settle & focus input
        let _ = run_bar(vec![], &mut find, &mut jobs);
        let _ = run_bar(vec![], &mut find, &mut jobs);

        // Press Enter -> FindNext { backwards: false }
        let acts_next = run_bar(
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut find,
            &mut jobs,
        );
        assert!(
            acts_next
                .iter()
                .any(|a| matches!(a, FindUiAction::FindNext { backwards: false })),
            "Enter in compact find bar should emit FindNext(false)"
        );

        // Press Shift+Enter -> FindNext { backwards: true }
        let acts_prev = run_bar(
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
            &mut find,
            &mut jobs,
        );
        assert!(
            acts_prev
                .iter()
                .any(|a| matches!(a, FindUiAction::FindNext { backwards: true })),
            "Shift+Enter in compact find bar should emit FindNext(true)"
        );

        // Replace tab (tab == 1) falls back cleanly to full dialog without losing compact preference
        find.tab = 1;
        let _ = run_bar(vec![], &mut find, &mut jobs);
        assert!(find.open);
        assert!(is_compact_find_bar(&ctx));

        // Return to Find tab and press Escape -> closes compact bar cleanly
        find.tab = 0;
        let _ = run_bar(vec![], &mut find, &mut jobs);
        let _ = run_bar(
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut find,
            &mut jobs,
        );
        assert!(!find.open, "Escape should close compact find bar");

        // Toggle back to full dialog mode
        assert!(!toggle_compact_find_bar(&ctx));
        assert!(!is_compact_find_bar(&ctx));
    }

    #[test]
    fn copy_cell_ctrl_f_ctrl_v_pastes_clean_query_and_matches_cell() {
        let _env = crate::test_env::TestEnv::new("copy-cell-ctrl-f-ctrl-v-clean");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets[0].set(
            2,
            1,
            Cell {
                value: Value::Text("愉悦-F6789".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("r1c1".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("r1c2".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Text("r2c1".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Text("r2c2".into()),
                formula: None,
            },
        );

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0));
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 1.0_f64;
        let mut step = |app: &mut crate::SheetApp,
                        events: Vec<egui::Event>,
                        modifiers: egui::Modifiers|
         -> egui::FullOutput {
            time += 0.05;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };

        for _ in 0..2 {
            let _ = step(&mut app, vec![], egui::Modifiers::NONE);
        }

        // 1) Copy cell B3 ("愉悦-F6789") -> clipboard TSV ends with '\n'.
        app.sel = (2, 1);
        app.sel_end = (2, 1);
        app.clip_copy(false, &ctx);
        let copied_tsv = app
            .clipboard
            .clip_stamp
            .clone()
            .expect("clip_copy must populate clip_stamp");
        assert_eq!(copied_tsv, "愉悦-F6789\n");

        // Move away to D6, press Ctrl+F, settle focus on "查找内容".
        app.sel = (5, 3);
        app.sel_end = (5, 3);
        let _ = step(
            &mut app,
            vec![egui::Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            egui::Modifiers::COMMAND,
        );
        assert!(app.find.open, "Ctrl+F must open Find & Replace dialog");
        let _ = step(&mut app, vec![], egui::Modifiers::NONE);
        let _ = step(&mut app, vec![], egui::Modifiers::NONE);

        // 2) Ctrl+V (egui-winit emits Event::Paste with trailing '\n') into Find & Replace dialog.
        let out_paste = step(
            &mut app,
            vec![egui::Event::Paste(copied_tsv)],
            egui::Modifiers::COMMAND,
        );
        assert_eq!(
            app.find.find, "愉悦-F6789",
            "Find query must strip trailing newline from copied cell instead of rendering a square glyph"
        );
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::epaint::Shape::Vec(v) => collect_texts(v, out),
                    _ => {}
                }
            }
        }
        let mut rendered = Vec::new();
        for cs in &out_paste.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut rendered);
        }
        assert!(
            rendered.iter().any(|t| t == "愉悦-F6789"),
            "Find input must render clean '愉悦-F6789' without trailing newline"
        );
        assert!(
            !rendered.iter().any(|t| t.contains("愉悦-F6789\n")),
            "Rendered shapes must not contain '愉悦-F6789\\n'"
        );

        // Press Enter -> must jump to matching cell B3 (2, 1), not 0 matches.
        let _ = step(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, (2, 1), "Find Next must hit cell B3 after pasting copied cell");

        // 3) Compact Find bar with CRLF clipboard (as produced by Excel/WPS).
        set_compact_find_bar(&ctx, true);
        app.find.find.clear();
        app.sel = (5, 3);
        app.sel_end = (5, 3);
        let _ = step(&mut app, vec![], egui::Modifiers::NONE);
        let _ = step(&mut app, vec![], egui::Modifiers::NONE);
        let _ = step(
            &mut app,
            vec![egui::Event::Paste("愉悦-F6789\r\n".into())],
            egui::Modifiers::COMMAND,
        );
        assert_eq!(app.find.find, "愉悦-F6789");
        let _ = step(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, (2, 1), "Compact Find bar must also hit B3 after pasting CRLF cell");

        // 4) Close Find and verify multi-row grid Event::Paste still receives untouched TSV
        //    even though unfocused singleline inputs (e.g. Name Box) rendered earlier in the frame.
        app.find.open = false;
        set_compact_find_bar(&ctx, false);
        let _ = step(&mut app, vec![], egui::Modifiers::NONE);
        app.sel = (8, 0);
        app.sel_end = (8, 0);
        let _ = step(
            &mut app,
            vec![egui::Event::Paste("x1\tx2\ny1\ty2\n".into())],
            egui::Modifiers::COMMAND,
        );
        assert_eq!(app.wb.sheet(0).value(8, 0), Value::Text("x1".into()));
        assert_eq!(app.wb.sheet(0).value(8, 1), Value::Text("x2".into()));
        assert_eq!(app.wb.sheet(0).value(9, 0), Value::Text("y1".into()));
        assert_eq!(app.wb.sheet(0).value(9, 1), Value::Text("y2".into()));
    }

    #[test]
    fn ctrl_f_reopen_keeps_and_selects_previous_query_for_immediate_replace() {
        let _env = crate::test_env::TestEnv::new("ctrl-f-reopen-select-all");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0));
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 1.0_f64;
        let mut step = |app: &mut crate::SheetApp,
                        dt: f64,
                        events: Vec<egui::Event>,
                        modifiers: egui::Modifiers| {
            time += dt;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            );
        };
        let key_ev = |key: Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let selected_char_span = |ctx: &egui::Context| -> (egui::Id, Option<(usize, usize)>) {
            let id = ctx
                .data(|d| d.get_temp::<egui::Id>(egui::Id::new(FIND_INPUT_ID_KEY)))
                .expect("find query input id must be recorded");
            let span = egui::TextEdit::load_state(ctx, id)
                .and_then(|st| st.cursor.char_range())
                .map(|r| {
                    (
                        r.primary.index.min(r.secondary.index),
                        r.primary.index.max(r.secondary.index),
                    )
                });
            (id, span)
        };

        for _ in 0..2 {
            step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        }

        // 1) Open Find with Ctrl+F, paste "愉悦-F6789\n", then close with Esc.
        step(&mut app, 0.05, vec![key_ev(Key::F, egui::Modifiers::COMMAND)], egui::Modifiers::COMMAND);
        step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        step(
            &mut app,
            0.05,
            vec![egui::Event::Paste("愉悦-F6789\n".into())],
            egui::Modifiers::COMMAND,
        );
        assert_eq!(app.find.find, "愉悦-F6789");

        step(&mut app, 0.05, vec![key_ev(Key::Escape, egui::Modifiers::NONE)], egui::Modifiers::NONE);
        assert!(!app.find.open, "Esc must close Find & Replace dialog");
        assert_eq!(app.find.find, "愉悦-F6789", "Closing Find must preserve previous query");

        // 2) Wait well past dlg_born autofocus window (>0.6s), then reopen with Ctrl+F.
        step(&mut app, 2.0, vec![key_ev(Key::F, egui::Modifiers::COMMAND)], egui::Modifiers::COMMAND);
        assert!(app.find.open, "Ctrl+F must reopen Find & Replace dialog");
        step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        assert_eq!(app.find.find, "愉悦-F6789");
        let (qid, span) = selected_char_span(&ctx);
        assert!(ctx.memory(|m| m.has_focus(qid)), "Reopened Find input must have focus");
        let expected_len = "愉悦-F6789".chars().count();
        assert_eq!(
            span,
            Some((0, expected_len)),
            "Reopened Find input must select the entire previous query"
        );

        // Immediately pasting a newly copied cell replaces the whole selected query,
        // and subsequent typing appends normally without re-selecting.
        step(
            &mut app,
            0.05,
            vec![egui::Event::Paste("新客户-999\n".into())],
            egui::Modifiers::COMMAND,
        );
        assert_eq!(app.find.find, "新客户-999");
        step(&mut app, 0.05, vec![egui::Event::Text("!".into())], egui::Modifiers::NONE);
        assert_eq!(app.find.find, "新客户-999!");

        // 3) Close and reopen via Ctrl+H: must keep intact text (no Emacs Ctrl+H backspace)
        //    and select the entire previous query.
        step(&mut app, 0.05, vec![key_ev(Key::Escape, egui::Modifiers::NONE)], egui::Modifiers::NONE);
        assert!(!app.find.open);
        step(&mut app, 2.0, vec![key_ev(Key::H, egui::Modifiers::COMMAND)], egui::Modifiers::COMMAND);
        assert!(app.find.open && app.find.tab == 1);
        step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        assert_eq!(
            app.find.find, "新客户-999!",
            "Ctrl+H reopen must not delete the last character"
        );
        let (qid_h, span_h) = selected_char_span(&ctx);
        assert!(ctx.memory(|m| m.has_focus(qid_h)));
        assert_eq!(span_h, Some((0, "新客户-999!".chars().count())));

        // Pressing Ctrl+F while already open & focused switches back to Find tab and re-selects all.
        step(&mut app, 0.05, vec![key_ev(Key::ArrowRight, egui::Modifiers::NONE)], egui::Modifiers::NONE);
        let (_, collapsed) = selected_char_span(&ctx);
        assert_eq!(collapsed, Some(("新客户-999!".chars().count(), "新客户-999!".chars().count())));
        step(&mut app, 0.05, vec![key_ev(Key::F, egui::Modifiers::COMMAND)], egui::Modifiers::COMMAND);
        step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        assert_eq!(app.find.tab, 0);
        let (_, reselected) = selected_char_span(&ctx);
        assert_eq!(reselected, Some((0, "新客户-999!".chars().count())));

        // 4) Compact Find bar: close and reopen with Ctrl+F must also select the entire previous query.
        set_compact_find_bar(&ctx, true);
        step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        step(&mut app, 0.05, vec![key_ev(Key::Escape, egui::Modifiers::NONE)], egui::Modifiers::NONE);
        assert!(!app.find.open, "Esc must close compact find bar");
        step(&mut app, 2.0, vec![key_ev(Key::F, egui::Modifiers::COMMAND)], egui::Modifiers::COMMAND);
        assert!(app.find.open);
        step(&mut app, 0.05, vec![], egui::Modifiers::NONE);
        let (qid_c, span_c) = selected_char_span(&ctx);
        assert!(ctx.memory(|m| m.has_focus(qid_c)));
        assert_eq!(span_c, Some((0, "新客户-999!".chars().count())));
        step(&mut app, 0.05, vec![egui::Event::Text("Z".into())], egui::Modifiers::NONE);
        assert_eq!(
            app.find.find, "Z",
            "Typing immediately after reopening compact find bar must replace selected previous query"
        );

        ctx.memory_mut(|m| m.surrender_focus(qid_c));
        app.begin_edit(None);
        assert!(app.editing.is_some());
        step(&mut app, 0.05, vec![key_ev(Key::Escape, egui::Modifiers::NONE)], egui::Modifiers::NONE);
        assert!(app.editing.is_none(), "Esc must cancel the active cell edit");
        assert!(app.find.open, "the compact find bar must not steal the editor's Esc");
    }

    #[test]
    fn h9_find_results_redact_hidden_formula_and_h10_blocks_comment_replace() {
        let _env = crate::test_env::TestEnv::new("h9-h10-find-replace");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let hidden_unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            locked: false,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Number(42.0),
                    formula: Some("=SECRET_FIND_FML+1".into()),
                },
            );
            sh.set_style(0, 0, hidden_unlocked);
            sh.notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    text: "alpha-note".into(),
                    author: "Tester".into(),
                },
            );
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.perms.edit_objects = false;
            sh.protection = Some(prot);
        }

        // H9(e): Find in values finds A1 (value 42), but rendered results list must NOT leak "=SECRET_FIND_FML+1".
        app.find.open = true;
        app.find.find = "42".into();
        app.find.in_formula = false;
        let hits = app.find_hits();
        assert_eq!(hits.len(), 1);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 768.0),
                )),
                ..Default::default()
            },
            |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    let _ = render_find_results_list(
                        ui,
                        c,
                        &app.wb,
                        0,
                        (0, 0),
                        (0, 0, 0, 0),
                        &[],
                        &mut app.find,
                        &hits,
                        100.0,
                        false,
                    );
                });
            },
        );
        fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(ts) => out.push(ts.galley.text().to_owned()),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect_texts(s, out)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        out.shapes.iter().for_each(|cs| collect_texts(&cs.shape, &mut texts));
        let joined = texts.join("\n");
        assert!(
            !joined.contains("SECRET_FIND_FML"),
            "find results list leaked hidden formula: {joined}"
        );

        // H10: replace_comment_text_at_opts on unlocked A1 must fail when EditObjects == false!
        let opts = SearchOpts::default();
        assert!(replace_comment_text_at_opts(&mut *app, 0, 0, 0, "alpha", "beta", &opts).is_err());
        assert_eq!(
            app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).unwrap().text,
            "alpha-note"
        );
    }
}
