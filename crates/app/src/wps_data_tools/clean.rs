//! 「行列与空值处理」弹窗：批量填充空单元格、高级批量插行、按条件批量删行。
//!
//! 这里只读工作簿快照并在后台线程生成精确计划与预览；真正的写入、撤销、保护校验与协作同步
//! 由宿主经统一事务入口提交。

use super::split::{POLL, SplitJob, SplitView, column_caption};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::col_label;
use sheetcore::row_col_clean::{
    self, DeleteCondition, DeletePlan, DeleteRequest, FillPlan, FillRequest, FillStrategy,
    InsertKind, InsertPlan, InsertRequest, RowScope, TextMatchKind,
};
use sheetcore::sheet_split::SplitColumn;

pub(super) type Rect = (u32, u32, u32, u32);

pub(super) enum CleanEvent {
    None,
    Close,
    Commit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CleanMode {
    #[default]
    FillBlanks,
    InsertRows,
    DeleteRows,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum InsertSubMode {
    #[default]
    EveryNRows,
    OnKeyChange,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DeleteCondKind {
    #[default]
    AllBlank,
    ColBlank,
    ColTextMatch,
    ColZero,
    ColError,
    HiddenByFilter,
}

impl DeleteCondKind {
    fn needs_col(self) -> bool {
        matches!(
            self,
            Self::ColBlank | Self::ColTextMatch | Self::ColZero | Self::ColError
        )
    }
}

pub(super) enum CleanPlan {
    FillBlanks(FillPlan),
    InsertRows(InsertPlan),
    DeleteRows(DeletePlan),
}

#[derive(Clone, PartialEq)]
struct SheetStamp {
    index: usize,
    identity: u64,
    cell_rev: u64,
    style_rev: u64,
    hidden_rev: u64,
    hidden_user_rev: u64,
    merges_rev: u64,
    date_system: sheetcore::model::DateSystem,
    protection: Option<sheetcore::protection::SheetProtection>,
    protected_ranges_len: usize,
    tables_len: usize,
    arrays_len: usize,
    pivots_len: usize,
    ext_pivots_len: usize,
}

impl SheetStamp {
    fn capture(view: &SplitView<'_>, sheet: usize) -> Option<Self> {
        let sh = view.book.sheets.get(sheet)?;
        Some(Self {
            index: sheet,
            identity: sh.identity,
            cell_rev: sh.cell_revision(),
            style_rev: sh.display_style_revision(),
            hidden_rev: sh.hidden_rows.revision(),
            hidden_user_rev: sh.hidden_rows_user.revision(),
            merges_rev: sh.merges.revision(),
            date_system: view.book.date_system,
            protection: sh.protection.clone(),
            protected_ranges_len: sh.protected_ranges.len(),
            tables_len: sh.tables.len(),
            arrays_len: sh.arrays.len(),
            pivots_len: view.book.pivots.len(),
            ext_pivots_len: view.book.external_pivots.len(),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
enum PlanSpec {
    Fill(FillRequest),
    Insert(InsertRequest),
    Delete(DeleteRequest),
}

#[derive(Clone, PartialEq)]
struct PlanKey {
    sheet: SheetStamp,
    active: (u32, u32),
    rects: Vec<Rect>,
    recalc: bool,
    room: bool,
    spec: PlanSpec,
}

struct Preview {
    key: PlanKey,
    plan: Result<CleanPlan, String>,
}

#[derive(Clone, PartialEq)]
struct ScopeStamp {
    sheet_id: u64,
    cell_rev: u64,
    style_rev: u64,
    hidden_rev: u64,
    hidden_user_rev: u64,
    merges_rev: u64,
    date_system: sheetcore::model::DateSystem,
    has_filter: bool,
    include_trailing_hidden: bool,
    active: (u32, u32),
    rects: Vec<Rect>,
    skip_header: bool,
}

struct ScopeInfo {
    scope: RowScope,
    columns: Vec<SplitColumn>,
    has_filter_or_hidden: bool,
}

pub(super) struct CleanPanel {
    pub mode: CleanMode,
    // Mode 1: 批量填充空单元格
    pub fill_strategy: FillStrategy,
    pub fixed_value: String,
    pub fixed_as_text: bool,
    pub copy_number_format: bool,
    // Mode 2: 高级批量插行
    pub insert_mode: InsertSubMode,
    pub every_n: f64,
    pub insert_count_n: f64,
    pub insert_key_col: u32,
    pub insert_count_key: f64,
    pub insert_skip_header: bool,
    pub insert_visible_only: bool,
    insert_visible_user_set: bool,
    // Mode 3: 按条件批量删行
    pub delete_cond: DeleteCondKind,
    pub delete_col: u32,
    pub text_match_kind: TextMatchKind,
    pub match_needle: String,
    pub case_sensitive: bool,
    pub delete_skip_header: bool,
    pub invert_delete: bool,
    pub delete_visible_only: bool,
    delete_visible_user_set: bool,

    scope_cache: Option<(ScopeStamp, Option<ScopeInfo>)>,
    preview: Option<Preview>,
    planning: Option<(PlanKey, SplitJob<CleanPlan>)>,
    focused_fixed: bool,
    focused_needle: bool,
    pub error: String,
}

impl CleanPanel {
    pub(super) fn new(active: (u32, u32)) -> Self {
        Self {
            mode: CleanMode::FillBlanks,
            fill_strategy: FillStrategy::Down,
            fixed_value: String::new(),
            fixed_as_text: false,
            copy_number_format: true,
            insert_mode: InsertSubMode::EveryNRows,
            every_n: 1.0,
            insert_count_n: 1.0,
            insert_key_col: active.1,
            insert_count_key: 1.0,
            insert_skip_header: true,
            insert_visible_only: false,
            insert_visible_user_set: false,
            delete_cond: DeleteCondKind::AllBlank,
            delete_col: active.1,
            text_match_kind: TextMatchKind::Contains,
            match_needle: String::new(),
            case_sensitive: false,
            delete_skip_header: true,
            invert_delete: false,
            delete_visible_only: false,
            delete_visible_user_set: false,
            scope_cache: None,
            preview: None,
            planning: None,
            focused_fixed: false,
            focused_needle: false,
            error: String::new(),
        }
    }

    fn current_skip_header(&self) -> bool {
        match self.mode {
            CleanMode::InsertRows => self.insert_skip_header,
            CleanMode::DeleteRows => self.delete_skip_header,
            CleanMode::FillBlanks => true,
        }
    }

    fn refresh_scope(
        &mut self,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) {
        let Some(sh) = view.book.sheets.get(sheet) else {
            self.scope_cache = None;
            return;
        };
        let skip_header = self.current_skip_header();
        let include_trailing_hidden =
            self.mode == CleanMode::DeleteRows && self.delete_cond == DeleteCondKind::HiddenByFilter;
        let has_filter = sh.filter.is_some();
        let stamp = ScopeStamp {
            sheet_id: sh.identity,
            cell_rev: sh.cell_revision(),
            style_rev: sh.display_style_revision(),
            hidden_rev: sh.hidden_rows.revision(),
            hidden_user_rev: sh.hidden_rows_user.revision(),
            merges_rev: sh.merges.revision(),
            date_system: view.book.date_system,
            has_filter,
            include_trailing_hidden,
            active,
            rects: rects.to_vec(),
            skip_header,
        };
        if self.scope_cache.as_ref().is_some_and(|(s, _)| *s == stamp) {
            return;
        }
        let fresh_sheet = self
            .scope_cache
            .as_ref()
            .is_none_or(|(s, _)| s.sheet_id != sh.identity);
        let default_visible = row_col_clean::default_visible_only(sh);
        let has_filter_or_hidden =
            has_filter || !sh.hidden_rows.is_empty() || !sh.hidden_rows_user.is_empty();
        if fresh_sheet {
            self.insert_visible_only = default_visible;
            self.delete_visible_only = default_visible;
            self.insert_visible_user_set = false;
            self.delete_visible_user_set = false;
        } else {
            if !self.insert_visible_user_set {
                self.insert_visible_only = default_visible;
            }
            if !self.delete_visible_user_set {
                self.delete_visible_only = default_visible;
            }
        }
        let info = row_col_clean::resolve_row_scope_ex(sh, active, rects, include_trailing_hidden)
            .map(|scope| {
                let columns = row_col_clean::scope_columns(
                    sh,
                    &view.book.styles,
                    view.book.date_system,
                    &scope,
                    skip_header,
                );
                ScopeInfo {
                    scope,
                    columns,
                    has_filter_or_hidden,
                }
            });
        if let Some(info) = &info
            && !info.columns.is_empty()
        {
            let has = |col: u32| info.columns.iter().any(|c| c.col == col);
            let default_col = if has(active.1) {
                active.1
            } else {
                info.columns[0].col
            };
            if fresh_sheet || !has(self.insert_key_col) {
                self.insert_key_col = default_col;
            }
            if fresh_sheet || !has(self.delete_col) {
                self.delete_col = default_col;
            }
        }
        self.scope_cache = Some((stamp, info));
    }

    fn scope_info(&self) -> Option<&ScopeInfo> {
        self.scope_cache.as_ref()?.1.as_ref()
    }

    fn fill_request(&self) -> FillRequest {
        FillRequest {
            strategy: self.fill_strategy,
            fixed_value: self.fixed_value.clone(),
            fixed_as_text: self.fixed_as_text,
            copy_number_format: self.copy_number_format
                && self.fill_strategy != FillStrategy::Fixed,
        }
    }

    fn insert_request(&self, scope: &RowScope) -> InsertRequest {
        let kind = match self.insert_mode {
            InsertSubMode::EveryNRows => InsertKind::EveryNRows {
                every: (self.every_n.round() as u32).clamp(1, 100),
                count: (self.insert_count_n.round() as u32).clamp(1, 20),
            },
            InsertSubMode::OnKeyChange => InsertKind::OnKeyChange {
                col: self.insert_key_col,
                count: (self.insert_count_key.round() as u32).clamp(1, 10),
            },
        };
        InsertRequest {
            row_range: scope.row_range,
            col_range: scope.col_range,
            header_row: scope.header_row,
            skip_header: self.insert_skip_header,
            kind,
            visible_only: self.insert_visible_only,
        }
    }

    fn delete_request(&self, scope: &RowScope) -> DeleteRequest {
        let condition = match self.delete_cond {
            DeleteCondKind::AllBlank => DeleteCondition::AllBlank,
            DeleteCondKind::ColBlank => DeleteCondition::ColBlank {
                col: self.delete_col,
            },
            DeleteCondKind::ColTextMatch => DeleteCondition::ColTextMatch {
                col: self.delete_col,
                kind: self.text_match_kind,
                needle: self.match_needle.clone(),
                case_sensitive: self.case_sensitive,
            },
            DeleteCondKind::ColZero => DeleteCondition::ColZero {
                col: self.delete_col,
            },
            DeleteCondKind::ColError => DeleteCondition::ColError {
                col: self.delete_col,
            },
            DeleteCondKind::HiddenByFilter => DeleteCondition::HiddenByFilter,
        };
        DeleteRequest {
            row_range: scope.row_range,
            col_range: scope.col_range,
            header_row: scope.header_row,
            skip_header: self.delete_skip_header,
            condition,
            invert: self.invert_delete,
            visible_only: self.delete_visible_only
                && self.delete_cond != DeleteCondKind::HiddenByFilter,
        }
    }

    fn plan_key(
        &self,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) -> Option<PlanKey> {
        let stamp = SheetStamp::capture(view, sheet)?;
        let spec = match self.mode {
            CleanMode::FillBlanks => PlanSpec::Fill(self.fill_request()),
            CleanMode::InsertRows => {
                let scope = self.scope_info()?.scope.clone();
                PlanSpec::Insert(self.insert_request(&scope))
            }
            CleanMode::DeleteRows => {
                let scope = self.scope_info()?.scope.clone();
                PlanSpec::Delete(self.delete_request(&scope))
            }
        };
        Some(PlanKey {
            sheet: stamp,
            active,
            rects: rects.to_vec(),
            recalc: view.recalc,
            room: view.room,
            spec,
        })
    }

    fn spec_is_blank(spec: &PlanSpec) -> bool {
        match spec {
            PlanSpec::Fill(r) => r.is_blank(),
            PlanSpec::Insert(_) => false,
            PlanSpec::Delete(r) => r.condition.is_blank(),
        }
    }

    fn refresh_preview(
        &mut self,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) {
        self.refresh_scope(view, sheet, active, rects);
        let wanted = self
            .plan_key(view, sheet, active, rects)
            .filter(|k| !Self::spec_is_blank(&k.spec));
        if let Some((key, plan)) = SplitJob::take_preview(&mut self.planning, wanted.as_ref()) {
            self.preview = Some(Preview { key, plan });
        } else if self.planning.is_some() {
            return;
        }
        let Some(key) = wanted else {
            self.preview = None;
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        let book = view.book.clone();
        let recalc = view.recalc;
        let rects_owned = key.rects.clone();
        let spec = key.spec.clone();
        let job = SplitJob::spawn(move |ctl| {
            let book = sheetcore::other_book::from_open(book, recalc);
            let cancelled = || ctl.is_cancelled();
            match &spec {
                PlanSpec::Fill(req) => {
                    let sh = book
                        .sheets
                        .get(sheet)
                        .ok_or_else(|| anyhow::anyhow!("工作表已被删除"))?;
                    row_col_clean::plan_fill_blanks(
                        sh,
                        &book.styles,
                        book.date_system,
                        &rects_owned,
                        req,
                        &cancelled,
                    )
                    .map(CleanPlan::FillBlanks)
                }
                PlanSpec::Insert(req) => {
                    row_col_clean::plan_insert_rows(&book, sheet, req, &cancelled)
                        .map(CleanPlan::InsertRows)
                }
                PlanSpec::Delete(req) => {
                    let runs = (rects_owned.len() > 1)
                        .then(|| crate::ctx_menu_ops::selected_axis_intervals(&rects_owned, false));
                    row_col_clean::plan_delete_rows_in_intervals(
                        &book,
                        sheet,
                        req,
                        runs.as_deref(),
                        &cancelled,
                    )
                        .map(CleanPlan::DeleteRows)
                }
            }
        });
        self.planning = Some((key, job));
    }

    /// 返回当前可提交的精确计划，或尚不可提交的原因。
    pub(super) fn ready(
        &self,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) -> Result<&CleanPlan, String> {
        let text = |zh: &str, en: &str| Err(pick(zh, en).to_owned());
        if view.book.sheets.get(sheet).is_none() {
            return text("工作表已被删除", "The sheet was deleted");
        }
        if matches!(self.mode, CleanMode::InsertRows | CleanMode::DeleteRows)
            && self.scope_info().is_none()
        {
            return text("当前工作表没有可处理的数据行", "No data rows to process on this sheet");
        }
        let Some(key) = self.plan_key(view, sheet, active, rects) else {
            return text("正在准备范围…", "Preparing range…");
        };
        if Self::spec_is_blank(&key.spec) {
            return match self.mode {
                CleanMode::FillBlanks => text("请输入要填充的固定值", "Enter a fixed value to fill"),
                CleanMode::DeleteRows => text("请输入要匹配的文本", "Enter text to match"),
                CleanMode::InsertRows => text("请设置插行参数", "Configure row insertion"),
            };
        }
        let Some(preview) = self.preview.as_ref().filter(|p| p.key == key) else {
            return text("正在计算预览…", "Calculating preview…");
        };
        let plan = preview.plan.as_ref().map_err(Clone::clone)?;
        match plan {
            CleanPlan::FillBlanks(p) => {
                if p.writes.is_empty() {
                    if p.skipped_locked > 0 {
                        return text(
                            "选区内的空白单元格已受工作表保护锁定，无法写入",
                            "Blank cells in the selection are locked by sheet protection",
                        );
                    }
                    if p.skipped_hidden > 0 {
                        return text(
                            "选区内的空白单元格均位于筛选隐藏行中",
                            "Blank cells in the selection are in filter-hidden rows",
                        );
                    }
                    if p.skipped_no_source > 0 {
                        return text(
                            "选区内沿所选方向找不到可用的非空来源值",
                            "No non-empty neighbor value found in the chosen direction",
                        );
                    }
                    return text(
                        "选区里没有可填充的空白单元格",
                        "No blank cells to fill in the selection",
                    );
                }
            }
            CleanPlan::InsertRows(p) => {
                if p.positions.is_empty() {
                    return text(
                        "当前设置下没有需要插入空行的位置",
                        "No insertion points for the current settings",
                    );
                }
                if view.room && p.single_spot().is_none() {
                    return text(
                        "当前协作会话暂不支持一次在多处同时插入行，请分次操作或先在本地编辑",
                        "Multi-spot row insertion is not supported in a live collaboration room; insert one spot at a time or edit locally",
                    );
                }
            }
            CleanPlan::DeleteRows(p) => {
                if p.intervals.is_empty() {
                    if self.delete_cond == DeleteCondKind::HiddenByFilter && !self.invert_delete {
                        return text(
                            "当前作用范围内没有筛选隐藏的行",
                            "No filter-hidden rows in range",
                        );
                    }
                    return text(
                        "没有符合条件的待删除行",
                        "No rows match the delete condition",
                    );
                }
            }
        }
        Ok(plan)
    }

    /// 取走经 `ready` 确认后的精确计划；若提交失败，下一帧预览会自动重算。
    pub(super) fn take_plan(&mut self) -> Option<CleanPlan> {
        self.preview.take()?.plan.ok()
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) -> CleanEvent {
        self.refresh_preview(view, sheet, active, rects);
        if self.planning.is_some() {
            ctx.request_repaint_after(POLL);
        }
        let mut open = true;
        let mut event = CleanEvent::None;
        ui_kit::window(ctx, pick("行列与空值处理", "Fill Blanks & Rows"), 560.0)
            .id_salt("row_col_clean")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view, sheet, active, rects);
            });
        if open { event } else { CleanEvent::Close }
    }

    fn body(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) -> CleanEvent {
        let chrome_h = 184.0 + if !self.error.is_empty() { 96.0 } else { 0.0 };
        let body_max_h = (ui.ctx().screen_rect().height() - chrome_h).clamp(160.0, 560.0);
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("clean_body_scroll")
            .max_height(body_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let prev_mode = self.mode;
                ui_kit::field(ui, pick("处理工具", "Tool"), |ui| {
                    if let Some(m) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.mode),
                        &[
                            (CleanMode::FillBlanks, pick("填充空单元格", "Fill Blanks")),
                            (CleanMode::InsertRows, pick("批量插行", "Insert Rows")),
                            (CleanMode::DeleteRows, pick("按条件删行", "Delete Rows")),
                        ],
                    ) {
                        self.mode = m;
                    }
                });
                if self.mode != prev_mode {
                    self.error.clear();
                    self.focused_fixed = false;
                    self.focused_needle = false;
                    self.refresh_scope(view, sheet, active, rects);
                }

                let before = self.plan_key(view, sheet, active, rects);
                match self.mode {
                    CleanMode::FillBlanks => self.fill_body(ui, rects),
                    CleanMode::InsertRows => self.insert_body(ui),
                    CleanMode::DeleteRows => self.delete_body(ui),
                }
                if self.plan_key(view, sheet, active, rects) != before {
                    self.error.clear();
                }

                ui.add_space(2.0);
                self.summary_card(ui, view);
            });

        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("未执行操作", "Action not applied"),
                &self.error,
            );
        }

        let ready = self.ready(view, sheet, active, rects);
        let failed = self.preview.as_ref().is_some_and(|p| p.plan.is_err());
        if let Err(reason) = &ready
            && !failed
        {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(reason).color(crate::theme::palette().text_weak),
                )
                .wrap(),
            );
        }

        let action = match (&ready, is_en()) {
            (Ok(CleanPlan::FillBlanks(p)), false) => format!("填充 {} 格", p.writes.len()),
            (Ok(CleanPlan::FillBlanks(p)), true) => format!("Fill {} Cells", p.writes.len()),
            (Ok(CleanPlan::InsertRows(p)), false) => format!("插入 {} 行", p.total_rows),
            (Ok(CleanPlan::InsertRows(p)), true) => format!("Insert {} Rows", p.total_rows),
            (Ok(CleanPlan::DeleteRows(p)), false) => format!("删除 {} 行", p.matched_rows),
            (Ok(CleanPlan::DeleteRows(p)), true) => format!("Delete {} Rows", p.matched_rows),
            (Err(_), false) => match self.mode {
                CleanMode::FillBlanks => "填充".into(),
                CleanMode::InsertRows => "插行".into(),
                CleanMode::DeleteRows => "删行".into(),
            },
            (Err(_), true) => match self.mode {
                CleanMode::FillBlanks => "Fill".into(),
                CleanMode::InsertRows => "Insert".into(),
                CleanMode::DeleteRows => "Delete".into(),
            },
        };

        let (ok, cancel) =
            ui_kit::footer_ok_cancel(ui, &action, ready.is_ok(), pick("取消", "Cancel"));
        if cancel {
            CleanEvent::Close
        } else if ok {
            self.error.clear();
            CleanEvent::Commit
        } else {
            CleanEvent::None
        }
    }

    fn fill_body(&mut self, ui: &mut egui::Ui, rects: &[Rect]) {
        let range = range_text(rects);
        ui_kit::field(ui, pick("处理范围", "Range"), |ui| {
            ui.add(egui::Label::new(&range).truncate())
                .on_hover_text(&range);
        });
        ui_kit::field(ui, pick("填充方式", "Fill With"), |ui| {
            if let Some(s) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.fill_strategy),
                &[
                    (FillStrategy::Down, pick("向下", "Down")),
                    (FillStrategy::Up, pick("向上", "Up")),
                    (FillStrategy::Right, pick("向右", "Right")),
                    (FillStrategy::Left, pick("向左", "Left")),
                    (FillStrategy::Fixed, pick("固定值", "Fixed")),
                ],
            ) {
                self.fill_strategy = s;
                if s == FillStrategy::Fixed {
                    self.focused_fixed = false;
                }
            }
        });
        let hint = match self.fill_strategy {
            FillStrategy::Down => pick(
                "用上方最近非空值向下填充空白格（取消合并或导入报表后最常用）",
                "Fill blank cells with the nearest non-empty value above",
            ),
            FillStrategy::Up => pick(
                "用下方最近非空值向上填充空白格",
                "Fill blank cells with the nearest non-empty value below",
            ),
            FillStrategy::Right => pick(
                "用左侧最近非空值向右填充空白格",
                "Fill blank cells with the nearest non-empty value to the left",
            ),
            FillStrategy::Left => pick(
                "用右侧最近非空值向左填充空白格",
                "Fill blank cells with the nearest non-empty value to the right",
            ),
            FillStrategy::Fixed => pick(
                "仅向空白格写入固定值，绝不覆盖已有数据、公式或合并从属格",
                "Write a fixed value into blank cells only; never overwrites values or formulas",
            ),
        };
        ui_kit::field(ui, "", |ui| {
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(hint)
                            .size(ui_kit::T_SMALL)
                            .color(crate::theme::palette().text_weak),
                    )
                    .wrap(),
                );
            });
        });
        if self.fill_strategy == FillStrategy::Fixed {
            ui_kit::field(ui, pick("固定值", "Value"), |ui| {
                let r = ui_kit::text_input(
                    ui,
                    &mut self.fixed_value,
                    pick("例如 0、- 或 无", "e.g. 0, -, or N/A"),
                );
                if !std::mem::replace(&mut self.focused_fixed, true) {
                    r.request_focus();
                }
            });
            ui_kit::field(ui, "", |ui| {
                ui_kit::checkbox(
                    ui,
                    &mut self.fixed_as_text,
                    pick("按文本写入（保留前导零）", "Write as text (keep leading zeros)"),
                );
            });
        } else {
            ui_kit::field(ui, "", |ui| {
                ui_kit::checkbox(
                    ui,
                    &mut self.copy_number_format,
                    pick("同步来源单元格数字格式", "Copy source number format"),
                )
                .on_hover_text(pick(
                    "保留空白格原有的字体与边框，仅同步日期、金额或百分比等数字格式",
                    "Keeps each blank cell's font and borders while copying date/number formatting",
                ));
            });
        }
    }

    fn insert_body(&mut self, ui: &mut egui::Ui) {
        self.scope_row(ui);
        ui_kit::field(ui, pick("插行方式", "Rule"), |ui| {
            if let Some(m) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.insert_mode),
                &[
                    (InsertSubMode::EveryNRows, pick("按固定间隔插空行", "Every N Rows")),
                    (InsertSubMode::OnKeyChange, pick("按列值变化分组", "On Value Change")),
                ],
            ) {
                self.insert_mode = m;
            }
        });
        match self.insert_mode {
            InsertSubMode::EveryNRows => {
                ui_kit::field(ui, pick("间隔设置", "Interval"), |ui| {
                    ui.label(pick("每隔", "Every"));
                    ui_kit::spin(ui, &mut self.every_n, 1.0, 100.0, 1.0, 72.0);
                    ui.label(pick("行，插入", "rows, insert"));
                    ui_kit::spin(ui, &mut self.insert_count_n, 1.0, 20.0, 1.0, 68.0);
                    ui.label(pick("个空行", "blank row(s)"));
                });
            }
            InsertSubMode::OnKeyChange => {
                let cols = self
                    .scope_info()
                    .map(|s| s.columns.clone())
                    .unwrap_or_default();
                ui_kit::field(ui, pick("分组列", "Key Column"), |ui| {
                    column_combo(ui, "clean_insert_key_col", &mut self.insert_key_col, &cols);
                });
                ui_kit::field(ui, pick("插入行数", "Blank Rows"), |ui| {
                    ui.label(pick("列值变化时插入", "Insert"));
                    ui_kit::spin(ui, &mut self.insert_count_key, 1.0, 10.0, 1.0, 68.0);
                    ui.label(pick("个空行", "blank row(s) between groups"));
                });
            }
        }
        let has_header = self.scope_info().is_some_and(|s| s.scope.header_row.is_some());
        if has_header {
            let hdr_1 = self
                .scope_info()
                .and_then(|s| s.scope.header_row)
                .unwrap_or(0)
                + 1;
            let label = if is_en() {
                format!("Skip header row (Row {hdr_1})")
            } else {
                format!("跳过表头行（第 {hdr_1} 行）")
            };
            ui_kit::field(ui, "", |ui| {
                ui_kit::checkbox(ui, &mut self.insert_skip_header, &label);
            });
        }
        if self.scope_info().is_some_and(|s| s.has_filter_or_hidden) {
            ui_kit::field(ui, "", |ui| {
                if ui_kit::checkbox(
                    ui,
                    &mut self.insert_visible_only,
                    pick(
                        "仅处理可见行（跳过筛选与手动隐藏行）",
                        "Visible rows only (skip filtered & hidden rows)",
                    ),
                )
                .changed()
                {
                    self.insert_visible_user_set = true;
                }
            });
        }
    }

    fn delete_body(&mut self, ui: &mut egui::Ui) {
        self.scope_row(ui);
        ui_kit::field(ui, pick("删行条件", "Condition"), |ui| {
            let prev = self.delete_cond;
            let _ = ui_kit::combo_box(
                ui,
                "clean_delete_cond",
                &mut self.delete_cond,
                &[
                    (DeleteCondKind::AllBlank, pick("整行为空", "Entire row is blank")),
                    (DeleteCondKind::ColBlank, pick("指定列为空", "Column is blank")),
                    (
                        DeleteCondKind::ColTextMatch,
                        pick("指定列等于 / 包含文本", "Column matches text"),
                    ),
                    (DeleteCondKind::ColZero, pick("指定列数值为 0", "Column equals 0")),
                    (
                        DeleteCondKind::ColError,
                        pick("指定列含错误值 (#N/A 等)", "Column has error (#N/A, #DIV/0!, …)"),
                    ),
                    (
                        DeleteCondKind::HiddenByFilter,
                        pick("当前筛选隐藏的行", "Rows hidden by AutoFilter"),
                    ),
                ],
                280.0,
            );
            if self.delete_cond != prev && self.delete_cond == DeleteCondKind::ColTextMatch {
                self.focused_needle = false;
            }
        });
        if self.delete_cond.needs_col() {
            let cols = self
                .scope_info()
                .map(|s| s.columns.clone())
                .unwrap_or_default();
            ui_kit::field(ui, pick("判断列", "Column"), |ui| {
                column_combo(ui, "clean_delete_col", &mut self.delete_col, &cols);
            });
        }
        if self.delete_cond == DeleteCondKind::ColTextMatch {
            ui_kit::field(ui, pick("匹配方式", "Match"), |ui| {
                let _ = ui_kit::combo_box(
                    ui,
                    "clean_text_match_kind",
                    &mut self.text_match_kind,
                    &[
                        (TextMatchKind::Contains, pick("包含", "Contains")),
                        (TextMatchKind::Equals, pick("等于", "Equals")),
                        (TextMatchKind::StartsWith, pick("开头为", "Starts with")),
                        (TextMatchKind::EndsWith, pick("结尾为", "Ends with")),
                    ],
                    118.0,
                );
                ui_kit::checkbox(
                    ui,
                    &mut self.case_sensitive,
                    pick("区分大小写", "Case sensitive"),
                );
            });
            ui_kit::field(ui, pick("目标文本", "Text"), |ui| {
                let r = ui_kit::text_input(
                    ui,
                    &mut self.match_needle,
                    pick("例如 作废、测试", "e.g. VOID, Draft"),
                );
                if !std::mem::replace(&mut self.focused_needle, true) {
                    r.request_focus();
                }
            });
        }
        if let Some(hdr) = self.scope_info().and_then(|s| s.scope.header_row) {
            let hdr_1 = hdr + 1;
            let label = if is_en() {
                format!("Skip header row (Row {hdr_1})")
            } else {
                format!("跳过表头行（第 {hdr_1} 行）")
            };
            ui_kit::field(ui, "", |ui| {
                ui_kit::checkbox(ui, &mut self.delete_skip_header, &label);
            });
        }
        ui_kit::field(ui, "", |ui| {
            ui_kit::checkbox(
                ui,
                &mut self.invert_delete,
                pick(
                    "反向删除（保留匹配行，删除其余行）",
                    "Invert (keep matching, delete others)",
                ),
            );
        });
        if self.delete_cond != DeleteCondKind::HiddenByFilter
            && self.scope_info().is_some_and(|s| s.has_filter_or_hidden)
        {
            ui_kit::field(ui, "", |ui| {
                if ui_kit::checkbox(
                    ui,
                    &mut self.delete_visible_only,
                    pick(
                        "仅处理可见行（保护筛选与手动隐藏行）",
                        "Visible rows only (protect filtered & hidden rows)",
                    ),
                )
                .changed()
                {
                    self.delete_visible_user_set = true;
                }
            });
        }
    }

    fn scope_row(&self, ui: &mut egui::Ui) {
        let text = match self.scope_info() {
            Some(info) => {
                let (r1, r2) = (info.scope.row_range.0 + 1, info.scope.row_range.1 + 1);
                match (info.scope.from_selection, info.scope.clamped, is_en()) {
                    (true, true, false) => format!("第 {r1} 行 至 第 {r2} 行（选区已裁剪至数据区）"),
                    (true, true, true) => format!("Rows {r1}–{r2} (selection clamped to used data)"),
                    (true, false, false) => format!("第 {r1} 行 至 第 {r2} 行（当前选区）"),
                    (true, false, true) => format!("Rows {r1}–{r2} (current selection)"),
                    (false, _, false) => format!("第 {r1} 行 至 第 {r2} 行（自动识别数据表）"),
                    (false, _, true) => format!("Rows {r1}–{r2} (detected table)"),
                }
            }
            None => pick("当前工作表没有数据", "Sheet has no data").to_owned(),
        };
        ui_kit::field(ui, pick("作用范围", "Scope"), |ui| {
            ui.add(egui::Label::new(&text).truncate())
                .on_hover_text(&text);
        });
    }

    fn summary_card(&self, ui: &mut egui::Ui, view: &SplitView<'_>) {
        if self.planning.as_ref().is_some_and(|(_, j)| j.slow()) {
            ui.spinner();
        }
        let pal = crate::theme::palette();
        match self.preview.as_ref().map(|p| &p.plan) {
            Some(Ok(CleanPlan::FillBlanks(p))) => {
                if !p.samples.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let header = if is_en() {
                            format!("Fill Preview ({} cell(s))", p.writes.len())
                        } else {
                            format!("填充预览（共 {} 格）", p.writes.len())
                        };
                        ui_kit::dialog_section_title(ui, &header);
                        fill_sample_rows(ui, p);
                    });
                }
                for line in fill_summary_lines(p) {
                    ui.add(egui::Label::new(egui::RichText::new(line).color(pal.text_weak)).wrap());
                }
            }
            Some(Ok(CleanPlan::InsertRows(p))) => {
                if !p.samples.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let header = if is_en() {
                            format!(
                                "Preview: insert {} row(s) at {} location(s)",
                                p.total_rows, p.spot_count
                            )
                        } else {
                            format!(
                                "预览：将在 {} 处共插入 {} 个空行",
                                p.spot_count, p.total_rows
                            )
                        };
                        ui_kit::dialog_section_title(ui, &header);
                        insert_sample_rows(ui, p);
                    });
                }
                if p.skipped_hidden > 0 {
                    let line = if is_en() {
                        format!("Skipped {} hidden row(s)", p.skipped_hidden)
                    } else {
                        format!("已跳过 {} 个隐藏行", p.skipped_hidden)
                    };
                    ui.add(egui::Label::new(egui::RichText::new(line).color(pal.text_weak)).wrap());
                }
                if view.room && p.single_spot().is_none() && !p.positions.is_empty() {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Warn,
                        pick("协作会话限制", "Collaboration limit"),
                        pick(
                            "多处同时插行暂仅支持本地工作簿；如需协作编辑，请先在本地完成或逐处插入。",
                            "Multi-spot row insert is available offline only; edit locally or insert one spot at a time.",
                        ),
                    );
                }
            }
            Some(Ok(CleanPlan::DeleteRows(p))) => {
                if !p.samples.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let header = if is_en() {
                            format!(
                                "Preview: delete {} row(s) ({} interval(s))",
                                p.matched_rows,
                                p.intervals.len()
                            )
                        } else {
                            format!(
                                "预览：将删除 {} 行（合并为 {} 个区间）",
                                p.matched_rows,
                                p.intervals.len()
                            )
                        };
                        ui_kit::dialog_section_title(ui, &header);
                        delete_sample_rows(ui, p);
                    });
                }
                for line in delete_warning_lines(p) {
                    ui.add(egui::Label::new(egui::RichText::new(line).color(pal.text_weak)).wrap());
                }
            }
            Some(Err(e)) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法执行", "Cannot apply these settings"),
                    e,
                );
            }
            None => {}
        }
    }
}

fn column_combo(ui: &mut egui::Ui, id_salt: &str, selected: &mut u32, cols: &[SplitColumn]) {
    let cur_text = cols
        .iter()
        .find(|c| c.col == *selected)
        .map(column_caption)
        .unwrap_or_else(|| {
            if is_en() {
                format!("Column {}", col_label(*selected))
            } else {
                format!("{} 列", col_label(*selected))
            }
        });
    let mut picked = None;
    let _ = ui_kit::combo_box_custom(ui, id_salt, &cur_text, 260.0, |ui, close| {
        for c in cols {
            let label = column_caption(c);
            if ui_kit::combo_option_row(ui, &label, c.col == *selected, 248.0).clicked() {
                picked = Some(c.col);
                *close = true;
            }
        }
    });
    if let Some(col) = picked {
        *selected = col;
    }
}

fn range_text(rects: &[Rect]) -> String {
    match rects {
        &[(r, c, rr, cc)] if (r, c) == (rr, cc) => sheetcore::model::cell_name(r, c),
        &[(r, c, rr, cc)] => crate::range_label((r, c), (rr, cc)),
        _ if is_en() => format!("{} selections", rects.len()),
        _ => format!("{} 个选区", rects.len()),
    }
}

fn fill_sample_rows(ui: &mut egui::Ui, plan: &FillPlan) {
    let weak = crate::theme::palette().text_weak;
    ui.spacing_mut().item_spacing.y = 4.0;
    let val_w = (ui.available_width() - 60.0 - 24.0 - 3.0 * ui.spacing().item_spacing.x).max(80.0);
    for s in &plan.samples {
        ui.horizontal(|ui| {
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            let addr = sheetcore::model::cell_name(s.row, s.col);
            ui.allocate_ui_with_layout(egui::vec2(60.0, 20.0), layout, |ui| {
                ui.set_min_width(60.0);
                ui.add(egui::Label::new(egui::RichText::new(addr).color(weak)).truncate());
            });
            ui.allocate_ui_with_layout(egui::vec2(24.0, 20.0), layout, |ui| {
                ui.set_min_width(24.0);
                ui.add(egui::Label::new(egui::RichText::new("→").color(weak)));
            });
            ui.allocate_ui_with_layout(egui::vec2(val_w, 20.0), layout, |ui| {
                ui.set_min_width(val_w);
                ui.add(egui::Label::new(&s.display).truncate())
                    .on_hover_text(&s.display);
            });
        });
    }
    if plan.writes.len() > plan.samples.len() {
        let more = plan.writes.len() - plan.samples.len();
        let line = if is_en() {
            format!("… and {more} more cell(s)")
        } else {
            format!("… 其余还有 {more} 个空单元格")
        };
        ui.label(egui::RichText::new(line).size(ui_kit::T_SMALL).color(weak));
    }
}

fn fill_summary_lines(plan: &FillPlan) -> Vec<String> {
    let en = is_en();
    let mut lines = Vec::new();
    if plan.clamped {
        lines.push(
            pick(
                "选区包含整列/整行，已自动裁剪至已用数据区域",
                "Whole-column/row selection was clamped to used data bounds",
            )
            .to_owned(),
        );
    }
    let notes: Vec<String> = [
        (plan.skipped_hidden, "格筛选隐藏行", "filter-hidden blanks"),
        (plan.skipped_locked, "格受保护锁定", "locked blanks"),
        (plan.skipped_merge_interior, "格合并从属格", "merged interior cells"),
        (plan.skipped_no_source, "格无相邻来源值", "blanks without neighbor source"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, zh, en_lbl)| format!("{n} {}", if en { en_lbl } else { zh }))
    .collect();
    if !notes.is_empty() {
        let joined = notes.join(pick("，", ", "));
        lines.push(if en {
            format!("Skipped: {joined}")
        } else {
            format!("已跳过：{joined}")
        });
    }
    lines
}

fn insert_sample_rows(ui: &mut egui::Ui, plan: &InsertPlan) {
    let weak = crate::theme::palette().text_weak;
    ui.spacing_mut().item_spacing.y = 4.0;
    let badge_w = if is_en() { 84.0_f32 } else { 78.0_f32 };
    let desc_w = (ui.available_width() - badge_w - ui.spacing().item_spacing.x - 4.0).max(100.0);
    for s in &plan.samples {
        let row_1 = s.after_row + 1;
        let badge = if is_en() {
            format!("After row {row_1}")
        } else {
            format!("第 {row_1} 行后")
        };
        let desc = match (s.detail.is_empty(), is_en()) {
            (true, false) => format!("插入 {} 行", s.count),
            (true, true) => format!("Insert {} row(s)", s.count),
            (false, false) => format!("插入 {} 行（{}）", s.count, s.detail),
            (false, true) => format!("Insert {} row(s) ({})", s.count, s.detail),
        };
        ui.horizontal(|ui| {
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(egui::vec2(badge_w, 20.0), layout, |ui| {
                ui.set_min_width(badge_w);
                ui.add(egui::Label::new(egui::RichText::new(&badge).color(weak)).truncate());
            });
            ui.allocate_ui_with_layout(egui::vec2(desc_w, 20.0), layout, |ui| {
                ui.set_min_width(desc_w);
                ui.add(egui::Label::new(&desc).truncate())
                    .on_hover_text(&desc);
            });
        });
    }
    if plan.spot_count > plan.samples.len() {
        let more = plan.spot_count - plan.samples.len();
        let line = if is_en() {
            format!("… and {more} more location(s)")
        } else {
            format!("… 其余还有 {more} 处插行位置")
        };
        ui.label(egui::RichText::new(line).size(ui_kit::T_SMALL).color(weak));
    }
}

fn delete_sample_rows(ui: &mut egui::Ui, plan: &DeletePlan) {
    let weak = crate::theme::palette().text_weak;
    ui.spacing_mut().item_spacing.y = 4.0;
    let sum_w = (ui.available_width() - 72.0 - ui.spacing().item_spacing.x - 4.0).max(100.0);
    for s in &plan.samples {
        let row_lbl = if is_en() {
            format!("Row {}", s.row + 1)
        } else {
            format!("第 {} 行", s.row + 1)
        };
        ui.horizontal(|ui| {
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(egui::vec2(72.0, 20.0), layout, |ui| {
                ui.set_min_width(72.0);
                ui.add(egui::Label::new(egui::RichText::new(row_lbl).color(weak)).truncate());
            });
            ui.allocate_ui_with_layout(egui::vec2(sum_w, 20.0), layout, |ui| {
                ui.set_min_width(sum_w);
                ui.add(egui::Label::new(&s.summary).truncate())
                    .on_hover_text(&s.summary);
            });
        });
    }
    if plan.matched_rows > plan.samples.len() {
        let more = plan.matched_rows - plan.samples.len();
        let line = if is_en() {
            format!("… and {more} more row(s)")
        } else {
            format!("… 其余还有 {more} 行待删除")
        };
        ui.label(egui::RichText::new(line).size(ui_kit::T_SMALL).color(weak));
    }
}

fn delete_warning_lines(plan: &DeletePlan) -> Vec<String> {
    let en = is_en();
    let mut lines = Vec::new();
    if plan.skipped_hidden > 0 {
        lines.push(if en {
            format!("Protected {} hidden row(s) (visible rows only)", plan.skipped_hidden)
        } else {
            format!("已跳过并保护 {} 个隐藏行（仅处理可见行）", plan.skipped_hidden)
        });
    }
    if plan.partial_merges > 0 {
        lines.push(if en {
            format!(
                "Note: {} vertical merged range(s) partially overlap deleted rows and will shrink",
                plan.partial_merges
            )
        } else {
            format!(
                "提示：涉及 {} 处纵向合并单元格，删行后将自动收缩",
                plan.partial_merges
            )
        });
    }
    if plan.removed_pivots > 0 {
        lines.push(if en {
            format!(
                "Note: {} PivotTable(s) fall entirely inside deleted rows and will be removed",
                plan.removed_pivots
            )
        } else {
            format!(
                "提示：{} 个数据透视表的报表区将随删行一并移除",
                plan.removed_pivots
            )
        });
    }
    lines
}

/// 状态栏完成提示文案。
pub(super) fn done_message(plan: &CleanPlan) -> String {
    match (plan, is_en()) {
        (CleanPlan::FillBlanks(p), false) => {
            let skipped = p.skipped_hidden + p.skipped_locked + p.skipped_merge_interior;
            if skipped == 0 {
                format!("批量填充空单元格：已填充 {} 格", p.writes.len())
            } else {
                format!(
                    "批量填充空单元格：已填充 {} 格，跳过 {} 格",
                    p.writes.len(),
                    skipped
                )
            }
        }
        (CleanPlan::FillBlanks(p), true) => {
            let skipped = p.skipped_hidden + p.skipped_locked + p.skipped_merge_interior;
            if skipped == 0 {
                format!("Filled {} blank cells", p.writes.len())
            } else {
                format!("Filled {} blank cells ({skipped} skipped)", p.writes.len())
            }
        }
        (CleanPlan::InsertRows(p), false) => {
            format!("批量插行：已在 {} 处共插入 {} 行（可 Ctrl+Z 撤销）", p.spot_count, p.total_rows)
        }
        (CleanPlan::InsertRows(p), true) => {
            format!("Inserted {} row(s) at {} location(s)", p.total_rows, p.spot_count)
        }
        (CleanPlan::DeleteRows(p), false) => {
            format!(
                "按条件删行：已删除 {} 行（{} 个区间，可 Ctrl+Z 撤销）",
                p.matched_rows,
                p.intervals.len()
            )
        }
        (CleanPlan::DeleteRows(p), true) => {
            format!(
                "Deleted {} row(s) across {} interval(s)",
                p.matched_rows,
                p.intervals.len()
            )
        }
    }
}

#[cfg(test)]
impl CleanPanel {
    /// 阻塞到后台预览完成，供测试稳定断言使用。
    pub(super) fn settle(
        &mut self,
        view: &SplitView<'_>,
        sheet: usize,
        active: (u32, u32),
        rects: &[Rect],
    ) {
        let start = std::time::Instant::now();
        loop {
            self.refresh_preview(view, sheet, active, rects);
            if self.planning.is_none() {
                return;
            }
            assert!(start.elapsed().as_secs() < 60, "行列与空值处理预览超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

#[cfg(test)]
#[test]
fn preview_aba_retries_cancelled_delete_rows() {
    let env = crate::test_env::TestEnv::new("preview-retry");
    let _display_guard = env.chinese_controls();

    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.detached_canvas = false;
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a
    };
    use sheetcore::{Cell, Value};

    let num = |x| Cell {
        value: Value::Number(x),
        formula: None,
    };
    let mut a = mk();
    for r in 0..5000 {
        a.wb.sheet_mut(0)
            .set(r, 0, num(if r % 3 == 0 { 0. } else { 1. }));
    }
    a.sel = (0, 0);
    a.sel_end = (4999, 0);
    let rects = a.sel_rects();
    let v = a.split_view();
    let mut p = CleanPanel::new(a.sel);
    p.mode = CleanMode::DeleteRows;
    p.delete_cond = DeleteCondKind::ColZero;
    p.delete_skip_header = false;
    p.refresh_scope(&v, 0, a.sel, &rects);
    let key = p.plan_key(&v, 0, a.sel, &rects).unwrap();
    let req = p.delete_request(&p.scope_info().unwrap().scope);
    let book = a.wb.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let job = SplitJob::spawn(move |ctl| {
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        row_col_clean::plan_delete_rows(&book, 0, &req, &|| ctl.is_cancelled())
            .map(CleanPlan::DeleteRows)
    });
    p.planning = Some((key, job));
    p.invert_delete = true;
    p.refresh_preview(&v, 0, a.sel, &rects);
    p.invert_delete = false;
    p.refresh_preview(&v, 0, a.sel, &rects);
    tx.send(()).unwrap();
    p.settle(&v, 0, a.sel, &rects);
    for _ in 0..10 {
        p.refresh_preview(&v, 0, a.sel, &rects);
    }

    assert!(p.planning.is_none());
    let CleanPlan::DeleteRows(plan) = p.ready(&v, 0, a.sel, &rects).unwrap() else {
        panic!()
    };
    assert_eq!(plan.intervals.len(), 1667);
    assert_eq!(plan.intervals[0], (0, 0));
    let expected = plan.intervals.clone();
    p.invert_delete = true;
    p.settle(&v, 0, a.sel, &rects);
    let CleanPlan::DeleteRows(rev) = p.ready(&v, 0, a.sel, &rects).unwrap() else {
        panic!()
    };
    assert_ne!(rev.intervals, expected);
    p.invert_delete = false;
    p.settle(&v, 0, a.sel, &rects);
    let CleanPlan::DeleteRows(current) = p.ready(&v, 0, a.sel, &rects).unwrap() else {
        panic!()
    };
    assert_eq!(current.intervals, expected);
    assert_eq!(a.undo.depth(), (0, 0));
}

#[cfg(test)]
#[test] // #1439
fn multi_area_zero_row_cleanup_does_not_fill_the_gap_between_selections() {
    use sheetcore::{Cell, Value, Workbook, xlsx};
    let env = crate::test_env::TestEnv::new("m2x04-clean-gap");
    env.sc("SC_AUTO_SHARE", "0");
    for (reverse, multi) in [(false, false), (false, true), (true, true)] {
        let ctx = eframe::egui::Context::default();
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        for i in 1..=22 {
            let n = |x| Cell {
                value: Value::Number(x),
                formula: None,
            };
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                i,
                0,
                n(if matches!(i, 3 | 9 | 11 | 16) { 0. } else { 1. }),
            );
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                i,
                1,
                n(if i == 11 { 7011. } else { 100. + f64::from(i) }),
            );
        }
        let (x, y) = ((1, 0, 7, 0), (14, 0, 19, 0));
        crate::cell_shift_band_tests::select(&mut a, if reverse { y } else { x });
        if multi {
            a.doc.view.extra_sel.push(if reverse { x } else { y });
            a.doc.view.bump_extra_sel_rev();
        }
        a.ribbon_action("RowColClean", &ctx);
        let mut d = a.dialogs.data.wps_data_dialog.take().unwrap();
        let p = d.clean.as_mut().unwrap();
        let rects = a.sel_rects();
        p.settle(&a.split_view(), 0, a.sel, &rects);
        p.mode = CleanMode::DeleteRows;
        p.delete_col = 0;
        p.delete_cond = DeleteCondKind::ColZero;
        p.delete_skip_header = false;
        p.settle(&a.split_view(), 0, a.sel, &rects);
        let snapshot = |w: &Workbook| (1..=22).map(|r| w.sheet(0).value(r, 1)).collect::<Vec<_>>();
        let before = snapshot(&a.wb);
        let mut expected = before.clone();
        if multi {
            expected.remove(15);
        }
        expected.remove(2);
        expected.resize(22, Value::Empty);
        let CleanPlan::DeleteRows(plan) = p.ready(&a.split_view(), 0, a.sel, &rects).unwrap()
        else {
            panic!("expected row deletion");
        };
        assert_eq!(plan.matched_rows, if multi { 2 } else { 1 });
        a.commit_clean(d.document, p).unwrap();
        assert_eq!(snapshot(&a.wb), expected);
        let file = env.path(&format!("clean-{reverse}-{multi}.xlsx"));
        xlsx::save_atomic(&file, &a.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", file.file_stem().unwrap().to_str().unwrap()),
            &file,
        );
        assert_eq!(snapshot(&xlsx::load(&file).unwrap()), expected);
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        assert_eq!(snapshot(&a.wb), before);
    }
}
