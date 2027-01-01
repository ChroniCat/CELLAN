//! Cell editor lifecycle, validation and committed edits.

use super::*;

use crate::app_dialogs::range_picker::{DialogRangePick, FieldPick, Owner, PickField, PickStep, RangePickOutcome, Scope, Shape};
use crate::sheet_edit_target::SheetEditTarget;
use crate::workbook_views::{DraftSource, WindowReturn};

mod cse_validation;
pub(crate) use cse_validation::CseReview;

#[derive(Clone)]
struct ValidationDestination {
    sheet: usize,
    identity: u64,
    coordinates: u64,
    source: DraftSource,
    at: (u32, u32),
    visible: bool,
    rule: Option<sheetcore::dv::DataValidation>,
}

// The visible coordinate can be a covered cell on a different sheet. Resolve
// the anchor once, then use it for inspection, validation, writing and undo.
fn grouped_destination(sh: &sheetcore::Sheet, pos: (u32, u32)) -> ((u32, u32), bool) {
    let at = sh.merge_at(pos.0, pos.1).map_or(pos, |v| (v.0, v.1));
    let visible =
        !sh.is_hidden() && !sh.hidden_rows.contains(&pos.0) && !sh.hidden_rows.contains(&at.0);
    (at, visible)
}

type EditStyle = Option<(u16, sheetcore::style::CellStyle)>;
type PlannedInputStyle = Option<(sheetcore::style::CellStyle, bool)>;

struct SecondaryEdit {
    sheet: usize,
    row: u32,
    col: u32,
    cell: Cell,
    style: EditStyle,
    external: Option<String>,
}

#[derive(Clone)]
pub(crate) struct ValidationTarget {
    edit: SheetEditTarget,
    selection: GridSelection,
    group: std::collections::BTreeSet<usize>,
    destinations: Vec<ValidationDestination>,
    rule: Option<sheetcore::dv::DataValidation>,
    // Ctrl+Enter can fill a large selection. Keep the original projection
    // and a write generation, not a second copy of every cell.
    fill: Option<(u64, Vec<grid::CellRect>)>,
    cse: Option<Box<CseReview>>,
    pub(crate) window: Option<WindowReturn>,
    pub(crate) moved: bool,
}

impl ValidationTarget {
    fn capture(app: &SheetApp, alert: &DvAlert) -> Self {
        let group = app.interaction.selected_sheets.clone();
        let other = group.iter().copied().filter(|&si| {
            group.contains(&app.sheet_idx) && si != app.sheet_idx
        });
        let destinations = std::iter::once(app.sheet_idx).chain(other).filter_map(|si| {
            let sh = app.wb.sheets.get(si)?;
            let (at, visible) = grouped_destination(sh, app.sel);
            Some(ValidationDestination {
                at,
                visible,
                rule: sheetcore::dv::find(&sh.dv, at.0, at.1).cloned(),
                sheet: si,
                identity: sh.identity,
                coordinates: sh.coordinate_revision(),
                source: DraftSource::capture(&app.wb, sh, at),
            })
        }).collect();
        let rule = sheetcore::dv::find(&app.wb.sheet(app.sheet_idx).dv, alert.r, alert.c).cloned();
        Self {
            edit: SheetEditTarget::current(app, app.sel),
            selection: GridSelection::capture(app),
            destinations,
            group,
            rule,
            fill: alert.fill_selection.then(|| (app.doc_gen, app.visible_rects_for_filter(&app.sel_rects()))),
            cse: None,
            window: None,
            moved: false,
        }
    }

    pub(crate) fn moved_by(&self, touched: impl Fn(usize, u32, u32) -> bool) -> bool {
        self.destinations.iter().any(|d| touched(d.sheet, d.at.0, d.at.1))
    }

    fn valid(&self, app: &SheetApp, alert: &DvAlert) -> bool {
        !self.moved
            && self.edit.is_current(app)
            && self.destinations.iter().all(|d| {
                app.wb.sheets.get(d.sheet).is_some_and(|sh| {
                    sh.identity == d.identity && !sh.hidden
                        && (d.at, d.visible) == grouped_destination(sh, self.edit.at)
                        && d.rule.as_ref() == sheetcore::dv::find(&sh.dv, d.at.0, d.at.1)
                        && sh.coordinate_revision() == d.coordinates
                        && d.source == DraftSource::capture(&app.wb, sh, d.at)
                })
            })
            && self.rule.as_ref() == sheetcore::dv::find(&app.wb.sheet(app.sheet_idx).dv, alert.r, alert.c)
            && self.fill.as_ref().is_none_or(|(gen_before, _)| *gen_before == app.doc_gen)
            && self.cse.as_ref().is_none_or(|review| review.current(app.doc_gen, app.wb.sheets.get(app.sheet_idx)))
            && self.window.as_ref().is_none_or(|w| w.matches(app, &alert.buf))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GridSelection {
    doc: u64,
    start: (u32, u32),
    end: (u32, u32),
    extra: Vec<grid::CellRect>,
    nav: Option<grid::CellRect>,
}

impl GridSelection {
    pub(crate) fn capture(app: &SheetApp) -> Self {
        Self {
            doc: app.doc_uid,
            start: app.sel,
            end: app.sel_end,
            extra: app.doc.view.extra_sel.clone(),
            nav: app.interaction.nav_rect,
        }
    }
}

/// Keep the original Lamport order (active cell, anchor, table fills, then the
/// rectangle in row order). The rectangle never repeats a coordinate, so only
/// the prefix needs an index, even for a million-cell array.
fn cse_broadcast_keys(
    touched: &[(usize, u32, u32)],
    sheet: usize,
    (top, left, bottom, right): grid::CellRect,
) -> Vec<(usize, u32, u32)> {
    let mut prefix = std::collections::HashSet::with_capacity(touched.len());
    let area = (bottom - top + 1) as usize * (right - left + 1) as usize;
    let mut keys = Vec::with_capacity(area.min(sheetcore::undo::MAX_DENSE_RECT_KEYS));
    keys.extend(touched.iter().copied().filter(|&key| prefix.insert(key)));
    for row in top..=bottom {
        for col in left..=right {
            let key = (sheet, row, col);
            if !prefix.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

/// State touched by registering the workbooks of an external formula.
struct LinkRegistration {
    links: (Vec<sheetcore::xlinks::ExternalBook>, bool),
    tab_uids: std::collections::HashMap<(u64, usize), u64>,
    resolved: std::collections::HashMap<(u64, usize), Option<std::path::PathBuf>>,
}

impl SheetApp {
    fn field_owner_open(&self, owner: Owner) -> bool {
        match owner {
            Owner::Wizard => self.chart_studio.wizard.is_some(),
            Owner::Studio => true,
            Owner::Dv => self.dialogs.data.dv_edit.is_some(),
            Owner::Cascade => self.dialogs.data.cascade_dv_wizard.is_some(),
            Owner::Advanced => self.dialogs.data.adv_filter_dlg.is_some(),
            Owner::Consolidate => self.dialogs.data.cs_dlg.is_some(),
            Owner::Split => self.dialogs.data.data_dlg.is_some(),
            Owner::Forecast => self.dialogs.data.fc_dlg.is_some(),
            Owner::Subtotal => self.dialogs.data.st_dlg.is_some(),
            Owner::Flash => self.dialogs.data.ff_dlg.is_some(),
            Owner::Goal => self.dialogs.what_if.goal_dlg,
            Owner::Table => self.dialogs.what_if.dtable_dlg,
            Owner::Scenario => self.dialogs.what_if.scen_dlg,
            Owner::Solver => self.dialogs.what_if.solver.is_some(),
            Owner::Names => self.dialogs.formula.name_mgr,
            Owner::Hyperlink => self.dialogs.cell_sheet.hyper_dlg.is_some(),
            Owner::Manage => self.dialogs.data.wps_data_dialog.is_some(),
        }
    }

    // A parent which has lost its original coordinate system must never
    // reappear over the temporary source sheet and submit to that sheet.
    fn invalidate_field_pick(&mut self, owner: Owner) {
        match owner {
            Owner::Wizard => self.chart_studio.wizard = None,
            Owner::Studio => {},
            Owner::Dv => self.dialogs.data.dv_edit = None,
            Owner::Cascade => self.dialogs.data.cascade_dv_wizard = None,
            Owner::Advanced => self.dialogs.data.adv_filter_dlg = None,
            Owner::Consolidate => self.dialogs.data.cs_dlg = None,
            Owner::Split => self.dialogs.data.data_dlg = None,
            Owner::Forecast => self.dialogs.data.fc_dlg = None,
            Owner::Subtotal => self.dialogs.data.st_dlg = None,
            Owner::Flash => self.dialogs.data.ff_dlg = None,
            Owner::Goal => self.dialogs.what_if.goal_dlg = false,
            Owner::Table => self.dialogs.what_if.dtable_dlg = false,
            Owner::Scenario => self.dialogs.what_if.scen_dlg = false,
            Owner::Solver => self.dialogs.what_if.solver = None,
            Owner::Names => self.dialogs.formula.name_mgr = false,
            Owner::Hyperlink => self.dialogs.cell_sheet.hyper_dlg = None,
            Owner::Manage => self.dialogs.data.wps_data_dialog = None,
        }
        self.chrome.dialog_modal = true;
        self.clear_grid_press();
        self.set_status_warn(i18n::pick(
            "原工作表已改变，请重新打开窗口", "The original sheet changed. Reopen the dialog.",
        ));
    }

    pub(crate) fn start_field_pick(&mut self, ctx: &egui::Context, field: PickField) {
        let owner = field.spec().0;
        if self.dialogs.picking_dialog_range() || !self.field_owner_open(owner)
            || !self.finish_edit_for_selection_command()
        {
            return;
        }
        let origin = SheetEditTarget::current(self, self.sel);
        let chart = if owner == Owner::Studio {
            let Some(state) = self.pause_chart_pick() else { return };
            Some(state)
        } else {
            None
        };
        self.dialogs.field_pick = Some(Box::new(FieldPick {
            field, origin, chart, step: PickStep::Selecting(self.begin_dialog_range_pick()),
        }));
        if owner == Owner::Cascade && let Some(draft) = &self.dialogs.data.cascade_dv_wizard {
            let sheet = match field {
                PickField::CascadeSource => draft.source_sheet,
                PickField::CascadeGroup => draft.source_l23_sheet,
                PickField::CascadeHelper => draft.helper_area_sheet,
                _ => draft.target_sheet,
            };
            self.switch_sheet_view(sheet);
        }
        self.clear_grid_press();
        ctx.request_repaint();
    }

    fn field_pick_preview(
        &self, field: PickField, origin: &SheetEditTarget, chart: Option<&crate::chart_ui::ChartPickState>,
    ) -> Result<String, &'static str> {
        let tr = i18n::pick;
        let (_, shape, scope, _) = field.spec();
        if scope == Scope::Origin && self.sheet_idx != origin.sheet {
            return Err(tr("请返回原工作表选择", "Select on the original sheet"));
        }
        let blocked = tr("工作表保护禁止选取该区域", "Selection blocked by sheet protection");
        if shape == Shape::Areas {
            let rects = self.sel_rects();
            if rects.iter().any(|&(r,c,b,d)| self.rect_sel_blocked((r,c), (b,d))) {
                return Err(blocked);
            }
            return field.format_areas(&rects);
        }
        if !self.doc.view.extra_sel.is_empty() {
            return Err(tr("请选择一个连续区域", "Select one continuous range"));
        }
        let rect = self.expand_single_merge_rect(self.sel_rect());
        if self.rect_sel_blocked((rect.0, rect.1), (rect.2, rect.3)) {
            return Err(blocked);
        }
        if matches!(field, PickField::ChartWizard | PickField::ChartSource) {
            self.chart_pick_valid(field, rect, chart)?;
        }
        let sheet = self.wb.sheet(self.sheet_idx);
        let local = if field == PickField::ValidationList {
            self.dialogs.data.dv_edit_meta.target.map_or(self.sheet_idx == origin.sheet,
                |(id, _)| id == sheet.identity)
        } else {
            self.sheet_idx == origin.sheet
        };
        field.format_rect(rect, &sheet.name, local)
    }

    /// Leave one frame between consuming Enter/Esc and drawing the parent
    /// so neither keystroke can also submit or close the parent.
    pub(crate) fn update_field_pick(&mut self, ctx: &egui::Context) {
        let Some(mut session) = self.dialogs.field_pick.take() else { return };
        let field = session.field;
        let owner = field.spec().0;
        if !session.origin.valid(self) || self.wb.sheet(session.origin.sheet).hidden {
            self.invalidate_field_pick(owner);
            return;
        }
        let open = self.field_owner_open(owner);
        match session.step {
            PickStep::Selecting(pick) => {
                let preview = self.field_pick_preview(field, &session.origin, session.chart.as_ref());
                session.step = match self.update_dialog_range_pick(
                    ctx, pick, &session.origin, field.title(), field.hint(), preview,
                ) {
                    RangePickOutcome::Pending(pick) if open => PickStep::Selecting(pick),
                    RangePickOutcome::Accepted { address, source } => {
                        let name = self.wb.sheet(source.sheet).name.clone();
                        PickStep::Returning(Some((address, source, name)))
                    }
                    RangePickOutcome::Cancelled => PickStep::Returning(None),
                    RangePickOutcome::Invalidated | RangePickOutcome::Pending(_) => {
                        self.invalidate_field_pick(owner);
                        return;
                    }
                };
                self.dialogs.field_pick = Some(session);
            }
            PickStep::Returning(value) => {
                if !session.origin.is_current(self) || !open {
                    self.invalidate_field_pick(owner);
                    return;
                }
                if let Some(chart) = session.chart && !self.resume_chart_pick(chart) {
                    return;
                }
                let value = value.and_then(|(address, source, name)| {
                    if source.valid(self) && !self.wb.sheet(source.sheet).hidden
                        && self.wb.sheet(source.sheet).name == name
                    {
                        Some((address, source))
                    } else {
                        self.set_status_warn(i18n::pick("来源表已改变，请重新拾取", "Source changed. Pick again."));
                        None
                    }
                });
                ui_kit::return_pick(ctx, field, value);
                ctx.request_repaint();
            }
        }
    }

    pub(crate) fn begin_dialog_range_pick(&self) -> DialogRangePick {
        DialogRangePick::new(GridSelection::capture(self))
    }

    /// A tab switch can discard a pick before its next UI frame. Restore the
    /// old view before it is parked, but never move a replacement workbook.
    pub(crate) fn restore_pick_before_doc_switch(&mut self) {
        let active = self.dialogs.field_pick.as_ref().and_then(|session| match &session.step {
            PickStep::Selecting(pick) => Some((&session.origin, pick)),
            PickStep::Returning(_) => None,
        }).or_else(|| {
            let (origin, draft) = self.dialogs.formula.link_dlg.as_ref()?;
            Some((origin, draft.picking.as_ref()?))
        }).or_else(|| self.dialogs.cell_sheet.spark_dlg.as_ref()?.active_pick());
        if let Some((origin, pick)) = active && self.editing.is_none() && origin.valid(self) {
            let original = pick.original.clone();
            if self.switch_sheet_view(origin.sheet) {
                self.restore_grid_selection(original);
            }
        }
    }

    /// Omit the sheet qualifier only on the field's own sheet. A link always needs it.
    pub(crate) fn dialog_range_preview(
        &self,
        local_sheet: Option<usize>,
        limit: Option<(u64, &'static str)>,
    ) -> Result<String, &'static str> {
        let tr = i18n::pick;
        if !self.doc.view.extra_sel.is_empty() {
            return Err(tr("请选择一个连续区域", "Select one continuous range"));
        }
        let (r1, c1, r2, c2) = self.expand_single_merge_rect(self.sel_rect());
        let cells = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
        if let Some((max, reason)) = limit && cells > max {
            return Err(reason);
        }
        if self.rect_sel_blocked((r1, c1), (r2, c2)) {
            return Err(tr("工作表保护禁止选取该区域", "Selection blocked by sheet protection"));
        }
        let name = (local_sheet != Some(self.sheet_idx))
            .then(|| sheet_ref_name(&self.wb.sheet(self.sheet_idx).name));
        Ok(pick_qualified_range_label(name.as_deref(), false, (r1, c1), (r2, c2)))
    }

    pub(crate) fn picked_range_valid(&self, source: &SheetEditTarget, text: &str) -> bool {
        source.valid(self) && sheetcore::sparkline::parse_ref(text)
            .is_some_and(|(name, (r1, c1, r2, c2))| {
                let sheet = self.wb.sheet(source.sheet);
                !sheet.hidden
                    && name.as_ref().map_or(source.sheet == self.sheet_idx, |n| n == &sheet.name)
                    && !self.rect_sel_blocked_on(source.sheet, (r1, c1), (r2, c2))
            })
    }

    /// The caller validates its destination before displaying either dialog.
    /// An invalid preview stays open so the user can correct it or cancel.
    pub(crate) fn update_dialog_range_pick(
        &mut self,
        ctx: &egui::Context,
        mut pick: DialogRangePick,
        origin: &SheetEditTarget,
        title: &str,
        hint: &str,
        preview: Result<String, &str>,
    ) -> RangePickOutcome {
        use ui_kit::RangePickAction;

        if self.editing.is_some() {
            // Switching back must never submit an edit started on the source.
            self.chrome.dialog_modal = true;
            self.clear_grid_press();
            self.set_status_warn(i18n::pick(
                "已开始编辑，拾取已取消",
                "Cell editing started. Selection canceled.",
            ));
            return RangePickOutcome::Invalidated;
        }
        if self.chrome.dialog_modal || self.dialogs.cell_sheet.sheet_list_open
            || ui_kit::is_dialog_blocking(ctx)
        {
            return RangePickOutcome::Pending(pick);
        }
        let action = pick.action(ctx, title, hint, preview.as_deref().map_err(|e| *e), self.interaction.grid_press.is_some());
        let outcome = match (action, preview) {
            (RangePickAction::Cancel, _) => RangePickOutcome::Cancelled,
            (RangePickAction::Accept, Ok(address)) => RangePickOutcome::Accepted {
                address,
                source: SheetEditTarget::current(self, self.sel),
            },
            _ => return RangePickOutcome::Pending(pick),
        };

        // Holding Enter/Esc through the return frame must not submit or close
        // the parent. The same repeat filter also guards ribbon KeyTips.
        let key = if matches!(outcome, RangePickOutcome::Cancelled) {
            egui::Key::Escape
        } else {
            egui::Key::Enter
        };
        if ctx.input(|i| i.key_down(key)) && !self.chrome.held_command_keys.contains(&key) {
            self.chrome.held_command_keys.push(key);
        }
        self.chrome.dialog_modal = true;
        self.clear_grid_press();
        if !self.switch_sheet_view(origin.sheet) || !origin.is_current(self) {
            self.set_status_warn(i18n::pick(
                "无法返回原表，请重新拾取",
                "Cannot return to the original sheet. Start again.",
            ));
            return RangePickOutcome::Invalidated;
        }
        self.restore_grid_selection(pick.original);
        ctx.request_repaint();
        outcome
    }

    fn link_registration_snapshot(&self) -> LinkRegistration {
        LinkRegistration {
            links: self.wb.capture_external_links(),
            tab_uids: self.app.xlink_tab_uids.clone(),
            resolved: self.app.xlink_resolved.clone(),
        }
    }

    /// Take back a registration whose formula was refused. Peers have already received the
    /// new links, so send them the previous list too.
    fn revert_link_registration(&mut self, before: LinkRegistration) {
        let was_shared = self.only_shared_cell_edits();
        let registered = self.wb.capture_external_links();
        (self.wb.links, self.wb.links_removed) = before.links;
        self.app.xlink_tab_uids = before.tab_uids;
        self.app.xlink_resolved = before.resolved;
        let _ = self.sync_external_links_meta(registered, was_shared);
    }
}

impl SheetApp {
    pub(crate) fn restore_grid_selection_in(&mut self, selection: GridSelection, sheet: u64) {
        if self.doc_uid != selection.doc {
            return;
        }
        if self.wb.sheet(self.sheet_idx).identity == sheet {
            self.restore_grid_selection(selection);
        } else if let Some(view) = self.doc.view.sheet_views.get_mut(&sheet) {
            view.sel = selection.start;
            view.sel_end = selection.end;
            view.extra_sel = selection.extra;
            view.selection_bounds = selection.nav;
        }
    }

    pub(crate) fn restore_grid_selection(&mut self, selection: GridSelection) {
        if self.doc_uid != selection.doc {
            return;
        }
        self.sel = selection.start;
        self.sel_end = selection.end;
        self.interaction.nav_rect = selection.nav;
        if self.doc.view.extra_sel != selection.extra {
            self.doc.view.extra_sel = selection.extra;
            self.doc.view.bump_extra_sel_rev();
        }
    }

    fn defer_validation(&mut self, mut alert: DvAlert) {
        alert.target = Some(Box::new(ValidationTarget::capture(self, &alert)));
        self.editor.dv_alert = Some(alert);
    }

    pub(crate) fn resolve_dv_alert(&mut self, choice: DvAlertChoice) {
        let Some(mut a) = self.editor.dv_alert.take() else { return };
        self.editor.cse_pending = false;
        if choice == DvAlertChoice::Cancel {
            self.release_lock();
            self.status = format!("已取消输入：{}", a.msg);
            if let Some(window) = a.target.and_then(|t| t.window) {
                self.finish_window_return(window, &a.buf, false);
            }
            return;
        }
        let Some(mut target) = a.target.take() else {
            self.editor.dv_alert = Some(a);
            return;
        };
        let current = target.valid(self, &a);
        if current {
            self.restore_grid_selection(target.selection.clone());
        }
        if !current || target.fill.as_ref().is_some_and(|(_, rects)| {
            rects != &self.visible_rects_for_filter(&self.sel_rects())
        }) {
            target.moved = true;
            a.msg = crate::i18n::pick(
                "目标或输入已变更，请复制草稿后取消并重新选择。",
                "The target or input has changed. Copy the draft, cancel and reselect the cell.",
            ).into();
            self.status.clone_from(&a.msg);
            a.target = Some(target);
            self.editor.dv_alert = Some(a);
            return;
        }
        if choice == DvAlertChoice::Secondary && let Some(window) = target.window.take() {
            self.release_lock();
            self.finish_window_return(window, &a.buf, true);
            return;
        }
        self.editing = Some(a.draft.unwrap_or_else(|| EditState::new(a.buf.clone())));
        self.restore_edit_origin_markers();
        if choice == DvAlertChoice::Secondary {
            self.restore_editor_focus_after_popup();
            self.status = a.msg;
            return;
        }
        let current_group = std::mem::replace(&mut self.interaction.selected_sheets, target.group);
        self.editor.dv_force_once = true;
        let committed = if a.fill_selection {
            self.commit_edit_fill_selection()
        } else if let Some(review) = target.cse.take() {
            self.editor.cse_pending = true;
            self.editor.reviewed_array = Some(review);
            let committed = self.commit_edit(None);
            self.editor.cse_pending = false;
            committed
        } else {
            self.commit_edit(None)
        };
        self.editor.dv_force_once = false;
        self.interaction.selected_sheets = current_group;
        if let Some(window) = target.window {
            if !committed {
                self.cancel_edit();
            }
            self.finish_window_return(window, &a.buf, !committed);
        }
    }

    fn formula_input_at(&self, row: u32, col: u32, draft: &str) -> Option<String> {
        self.formula_input_on(self.sheet_idx, row, col, draft)
    }

    fn formula_input_on(&self, si: usize, row: u32, col: u32, draft: &str) -> Option<String> {
        let trimmed = draft.trim_end();
        let input = if trimmed.starts_with('=') {
            auto_close_formula_parens(trimmed)
        } else {
            sheetcore::input_parse::normalize_formula_input(draft)?
        };
        // The editor shows Excel's readable spelling. Accepting that same text
        // must keep the imported distinction between a callback and a built-in.
        if let Some(original) = self.wb.sheet(si).formula_of(row, col)
            && (original.as_bytes().windows(6).any(|p| p.eq_ignore_ascii_case(b"_xlpm."))
                || (self.editor.edit_picked_books.is_empty()
                    && sheetcore::xlinks::is_external_formula(original)))
            && input == sheetcore::xlinks::display_formula(&self.wb, original)
        {
            return Some(original.to_owned());
        }
        Some(input)
    }

    pub(crate) fn begin_edit(&mut self, initial: Option<String>) {
        self.begin_edit_at(initial, EditSpot::Grid);
    }

    /// 进入编辑并指定焦点位置。没在编辑时按当前格进；已在编辑时只搬焦点、不重置缓冲
    /// （在编辑栏点一下不能把刚打的字清掉）。
    pub(crate) fn focus_edit(&mut self, spot: EditSpot) {
        if let Some(ed) = self.editing.as_mut() {
            if ed.spot != spot {
                ed.clear_prediction();
            }
            ed.spot = spot;
            ed.focus_requested = true;
            return;
        }
        self.begin_edit_at(None, spot);
    }

    pub(crate) fn toggle_ai_from_ui(&mut self, ctx: &egui::Context) {
        let hidden = self.ai.open && !ui_kit::workspace_panels::visible(ctx, self.doc_uid, true);
        if self.toggle_ai_assistant(hidden.then_some(true)) && hidden {
            ui_kit::workspace_panels::reveal(ctx, self.doc_uid, true);
        }
    }

    pub(crate) fn toggle_ai_assistant(&mut self, force_open: Option<bool>) -> bool {
        let next = force_open.unwrap_or(!self.ai.open);
        if next {
            self.dialogs.data.filter_popup = None;
            if !self.finish_pending_edit() {
                return false;
            }
            self.ai.request_input_focus = true;
        } else if self.ai.open {
            self.ai.attach_menu_open = false;
            self.ai.confirm_new_chat = false;
            self.ai.pending_turbo_confirm = None;
            self.ai.ai_panel_rect = None;
            self.ai.clear_render_caches();
        }
        self.ai.open = next;
        true
    }

    pub(crate) fn begin_edit_at(&mut self, initial: Option<String>, spot: EditSpot) {
        self.clear_flash_ghost();
        self.editor.idle_ime_composing = false;
        if self.edit_blocked() {
            return;
        }
        // 落在合并单元格内部被覆盖格时，自动归位到左上角主格，避免盲打写进不可见格
        let (r, c) = self.merge_anchor_at(self.sel.0, self.sel.1);
        if let Err(msg) =
            crate::doc_io::xls_bounds_guard::check_cell_coord(&self.wb, r, c, "编辑单元格")
        {
            self.status = msg.clone();
            self.doc.load.push_notice(
                crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
            );
            return;
        }
        if self.wb.sheet(self.sheet_idx).hidden_rows.contains(&r) {
            self.status = "当前单元格位于筛选隐藏行，无法编辑（筛选隐藏行已保留）".into();
            return;
        }
        self.begin_nav_rect();
        if (r, c) != self.sel {
            self.sel = (r, c);
            if self.interaction.nav_rect.is_none() {
                self.sel_end = (r, c);
            }
        }
        if self.cell_in_any_pivot(self.sheet_idx, r, c)
            && self.pivot_inline_rename_target(self.sheet_idx, r, c).is_none()
        {
            self.status = "不能直接修改数据透视表的局部内容（请通过右侧字段列表或更改数据源调整）".into();
            return;
        }
        {
            if self
                .wb
                .sheet(self.sheet_idx)
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet)
                && self.cell_locked_on(self.sheet_idx, r, c)
            {
                self.status = "工作表已受保护，该单元格已锁定，无法编辑".into();
                return;
            }
        }
        // UI-11.6：编辑会话记住所属文档、工作表与目标格，跨工作簿/跨表取引用后仍写回原格
        if let Some(net) = self.net.as_ref() {
            if let Some((_, holder, _, _)) = net.host_lock_conflict_cells(self.sheet_idx, &[(r, c)]) {
                self.status = format!("{} 正在编辑 {}，请稍后", holder, cell_name(r, c));
                return;
            }
        }
        if let Some(holder) = self.lock_holder(r, c) {
            self.status = format!("{} 正在编辑 {}，请稍后", holder, cell_name(r, c));
            return;
        }
        self.clear_formula_pick_state();
        self.dismiss_last_paste();
        self.editor.edit_doc_uid = Some(self.doc_uid);
        self.editor.edit_sheet = Some(self.sheet_idx);
        self.editor.edit_sel = Some((r, c));
        self.editor.edit_origin_locks = None;
        self.editor.edit_picked_books.clear();
        let target_lock = (self.sheet_idx, r, c);
        if self.doc.collab.my_lock.is_some_and(|prev| prev != target_lock)
            || self.doc.collab.requested_lock.is_some_and(|prev| prev != target_lock)
        {
            self.release_lock();
        }
        // 乐观零延迟立即开启编辑框（消除按回车切到下一格时的网络往返等待与漏字），
        // 同时强制将 TextEdit 光标锚定在当前缓冲末尾（杜绝复用上一格旧光标导致倒序或覆盖）。
        let mode = if initial.is_some() && spot == EditSpot::Grid {
            EditMode::Enter
        } else {
            EditMode::Edit
        };
        let rich = initial.is_none().then(|| self.wb.sheet(self.sheet_idx).rich.get(&(r, c)).cloned()).flatten();
        let from_cell = initial.is_none();
        let buf = initial.unwrap_or_else(|| {
            let sh = self.wb.sheet(self.sheet_idx);
            let fx_hidden = sh.protection.as_ref().is_some_and(|p| p.sheet)
                && self.wb.styles.get(sh.style_of(r, c)).hidden
                && sh.get(r, c).is_some_and(|cell| cell.formula.is_some());
            if fx_hidden {
                String::new()
            } else {
                self.format_cell_edit_text(r, c)
            }
        });
        let caret = buf.chars().count();
        self.editing = Some(EditState {
            opened_text: from_cell.then(|| buf.clone()),
            buf,
            rich: std::cell::RefCell::new(rich),
            spot,
            complete_idx: 0,
            alt_frame: u64::MAX,
            caret,
            caret_override: Some(caret),
            focus_requested: true,
            mode,
            autocomplete_suffix: None,
            ime_composing: false,
            ..Default::default()
        });
        self.doc.collab.pending_edit = None;
        if let Some(net) = self.net.as_ref().filter(|n| n.is_live()) {
            let name = self.app.my_name.clone();
            self.doc.collab.requested_lock = Some(target_lock);
            net.request_lock(self.sheet_idx, r, c, &name);
        }
        self.status = format!("正在编辑 {}", cell_name(r, c));
    }

    /// 警告/信息提示框。信息样式是“确定/取消”（Excel：取消则不写入），
    /// 警告样式是“是/否/取消”。Esc 一律等于取消。
    pub(crate) fn dv_alert_window(&mut self, ctx: &egui::Context) {
        let Some(a) = self.editor.dv_alert.as_ref() else { return };
        let mut choice: Option<DvAlertChoice> = None;
        // 模态框期间 handle_keys 让路（dialog_modal），键盘在这里收：
        // Enter = 默认按钮（是/确定），Esc = 取消（三种样式一致，都不写入）。
        let key_choice = if ctx.input(|i| i.key_pressed(Key::Escape)) {
            Some(DvAlertChoice::Cancel)
        } else if ctx.input(|i| i.key_pressed(Key::Enter)) {
            Some(DvAlertChoice::Primary)
        } else {
            None
        };
        let en = crate::i18n::is_en();
        let mut win_open = true;
        ui_kit::window(ctx, a.title.clone(), 420.0)
            .open(&mut win_open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if a.target.as_ref().is_some_and(|target| target.moved) {
                    ui.label(&a.msg);
                    ui.add(egui::Label::new(a.draft.as_ref().map_or(a.buf.as_str(), |ed| ed.buf.as_str())).selectable(true));
                    if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" }).clicked() {
                        choice = Some(DvAlertChoice::Cancel);
                    }
                    return;
                }
                ui_kit::state_banner(
                    ui,
                    if a.info_only {
                        ui_kit::StateKind::Empty
                    } else {
                        ui_kit::StateKind::Warn
                    },
                    &a.msg,
                    if a.info_only {
                        if en {
                            "Click OK to accept this value, or Cancel to discard."
                        } else {
                            "点击「确定」接受此输入值，或点击「取消」放弃写入。"
                        }
                    } else if en {
                        "Click Yes to accept this value, No to continue editing, or Cancel to discard."
                    } else {
                        "点击「是」接受此输入值，「否」返回继续修改，「取消」放弃写入。"
                    },
                );
                ui.add_space(10.0);
                ui_kit::footer(ui, |ui| {
                    if a.info_only {
                        if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" })
                            .clicked()
                        {
                            choice = Some(DvAlertChoice::Cancel);
                        }
                        if ui_kit::primary_button(ui, if en { "OK" } else { "确定" }).clicked() {
                            choice = Some(DvAlertChoice::Primary);
                        }
                    } else {
                        if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" })
                            .clicked()
                        {
                            choice = Some(DvAlertChoice::Cancel);
                        }
                        if ui_kit::secondary_button(ui, if en { "No" } else { "否" }).clicked() {
                            choice = Some(DvAlertChoice::Secondary);
                        }
                        if ui_kit::primary_button(ui, if en { "Yes" } else { "是" }).clicked() {
                            choice = Some(DvAlertChoice::Primary);
                        }
                    }
                });
            });
        if !win_open && choice.is_none() {
            choice = Some(DvAlertChoice::Cancel);
        }
        if let Some(c) = choice.or(key_choice) {
            self.resolve_dv_alert(c);
        }
    }

    /// The title bar and Ctrl+W run before the grid has read the current frame.
    /// Leave text and composition events for the same editor that normally handles them.
    pub(crate) fn incoming_cell_text(ctx: &egui::Context) -> bool {
        ctx.input(|input| input.events.iter().any(|event| match event {
            egui::Event::Text(text) => text.chars().next().is_some_and(|c| !c.is_control()),
            egui::Event::Paste(text) => !text.is_empty(),
            egui::Event::Ime(egui::ImeEvent::Enabled | egui::ImeEvent::Commit(_)) => true,
            egui::Event::Ime(egui::ImeEvent::Preedit(text)) => !text.is_empty(),
            _ => false,
        }))
    }

    pub(crate) fn defer_close_for_cell_input(
        &mut self, closes_owner: impl FnOnce(&Self, u64) -> bool,
    ) -> bool {
        if !self.caches.ui_ctx.as_ref().is_some_and(Self::incoming_cell_text)
            || !closes_owner(self, self.editor.edit_doc_uid.unwrap_or(self.doc_uid))
        {
            return false;
        }
        // A pointer press outside egui's TextEdit can also collapse an IME selection.
        // Restore the range before the editor receives the final text.
        self.restore_editor_focus_after_popup();
        true
    }

    pub(crate) fn finish_pending_edit(&mut self) -> bool {
        if self.editor.dv_alert.is_none() && let Some(ed) = self.editing.as_mut() {
            ed.skip_unchanged_formula = ed.spot == EditSpot::FormulaBar;
            self.commit_edit(None);
        }
        self.editing.is_none() && self.editor.dv_alert.is_none()
    }

    /// A command belongs to the sheet where it was invoked. Finishing a formula
    /// can validly switch back to its origin, but must not move the command too.
    pub(crate) fn finish_edit_for_sheet_command(&mut self) -> bool {
        if self.editor.dv_alert.is_some() || self.editor.idle_ime_composing {
            return false;
        }
        let Some(ed) = self.editing.as_ref() else { return true };
        if ed.ime_composing || self.caches.ui_ctx.as_ref().is_some_and(|ctx| {
            ctx.input(|i| crate::edit_input::correction_before_press(i)
                || i.events.iter().any(crate::edit_input::process_composition))
        }) {
            self.restore_editor_focus_after_popup();
            return false;
        }
        let Some((uid, sheet)) = self.editor.edit_doc_uid.zip(self.editor.edit_sheet) else {
            return false;
        };
        let origin_exists = if uid == self.doc_uid {
            sheet < self.wb.sheets.len()
        } else {
            self.workspace.tabs.iter().any(|tab| matches!(tab,
                TabSlot::Parked(doc) if doc.core.doc_uid == uid && sheet < doc.core.wb.sheets.len()
            ))
        };
        if !origin_exists || self.editor.edit_sel.is_none() {
            self.status = "无法确认原输入位置，已保留草稿".into();
            return false;
        }
        if !self.is_on_edit_origin()
            && formula_accepts_mouse_ref_pick(&ed.buf, ed.buf.chars().count(), None, None, false)
        {
            self.status = "请先完成公式引用".into();
            return false;
        }
        let target = crate::sheet_edit_target::SheetEditTarget::current(self, self.sel);
        self.finish_pending_edit() && target.is_current(self)
    }

    pub(crate) fn finish_edit_for_selection_command(&mut self) -> bool {
        if self.editing.is_none() {
            return self.finish_edit_for_sheet_command();
        }
        let selection = self.paste_selection_stamp();
        self.finish_edit_for_sheet_command() && self.paste_selection_stamp() == selection
    }

    /// 校验单个单元格输入是否满足数据验证规则（供 `commit_edit` 与 `Ctrl+Enter` 共用）。
    pub(crate) fn check_dv_for_cell(
        &mut self,
        r: u32,
        c: u32,
        buf: &str,
        fill_selection: bool,
    ) -> Result<(), (Option<String>, Option<DvAlert>)> {
        let mut status_note = None;
        let res = Self::check_dv_for_cell_in(
            &self.wb,
            self.sheet_idx,
            r,
            c,
            buf,
            fill_selection,
            None,
            &mut status_note,
        );
        if let Some(msg) = status_note {
            self.status = msg;
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_dv_for_cell_in(
        wb: &Workbook,
        sheet_idx: usize,
        r: u32,
        c: u32,
        buf: &str,
        fill_selection: bool,
        precomputed_probe: Option<Value>,
        status_note: &mut Option<String>,
    ) -> Result<(), (Option<String>, Option<DvAlert>)> {
        let sheet = wb.sheet(sheet_idx);
        let Some(dv) = sheetcore::dv::find(&sheet.dv, r, c) else {
            return Ok(());
        };
        Self::check_matched_dv_for_cell_in(
            wb, sheet_idx, dv, r, c, buf, fill_selection, precomputed_probe, status_note,
        )
    }

    /// A batch may have already located the first matching rule via DvIndex.
    /// Keep single-cell and indexed checks on the same validation path.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_matched_dv_for_cell_in(
        wb: &Workbook,
        sheet_idx: usize,
        dv: &sheetcore::dv::DataValidation,
        r: u32,
        c: u32,
        buf: &str,
        fill_selection: bool,
        precomputed_probe: Option<Value>,
        status_note: &mut Option<String>,
    ) -> Result<(), (Option<String>, Option<DvAlert>)> {
        let existing_fmt = || &wb.styles.get(wb.sheet(sheet_idx).style_of(r, c)).format;
        let has_precomputed_probe = precomputed_probe.is_some();
        let mut candidate_formula: Option<&str> = None;
        let probe = if let Some(val) = precomputed_probe {
            val
        } else if buf.starts_with('=') && existing_fmt().trim() != "@" {
            let expr = buf.trim_start_matches('=');
            match sheetcore::formula::parse(expr) {
                Ok(node) => {
                    candidate_formula = Some(buf);
                    // With no calculation pending every cached value is current, so evaluate the
                    // candidate against caches instead of recursively recomputing every formula it
                    // reaches (e.g. a VLOOKUP over a formula column) on the UI thread.
                    let mut calc = if wb.calc_pending {
                        sheetcore::formula::Calc::new(wb)
                    } else {
                        sheetcore::formula::Calc::new_cached(wb)
                    };
                    match calc.eval_node_at(&node, sheet_idx, (r, c)) {
                        sheetcore::formula::FValue::Empty => Value::Empty,
                        sheetcore::formula::FValue::Number(n) => Value::Number(n),
                        sheetcore::formula::FValue::Text(t) => Value::Text(t),
                        sheetcore::formula::FValue::Bool(b) => Value::Bool(b),
                        sheetcore::formula::FValue::Error(e) => Value::Error(e),
                        sheetcore::formula::FValue::Array(a) => match a.data.first() {
                            Some(sheetcore::formula::FValue::Number(n)) => Value::Number(*n),
                            Some(sheetcore::formula::FValue::Text(t)) => Value::Text(t.clone()),
                            Some(sheetcore::formula::FValue::Bool(b)) => Value::Bool(*b),
                            Some(sheetcore::formula::FValue::Error(e)) => Value::Error(*e),
                            _ => Value::Empty,
                        },
                        sheetcore::formula::FValue::Lambda(_) => {
                            Value::Error(sheetcore::formula::ErrKind::Value)
                        }
                    }
                }
                Err(_) => Value::Text(buf.into()),
            }
        } else {
            sheetcore::input_parse::parse_cell_input(buf, existing_fmt(), wb.date_system).value
        };
        let mut config_err: Option<String> = None;
        let ok = if dv.kind == sheetcore::dv::DvKind::List {
            if sheetcore::dv::cached_list_set_wb(wb, sheet_idx, dv, r, c).is_none() {
                config_err = Some(format!("列表来源无法解析：{}", dv.f1));
            }
            // 手输 `13%` 这类选项会存成数字，按输入的原文再比一次，与从下拉里选取一致。
            let typed_option = !has_precomputed_probe
                && !dv.multi_select
                && candidate_formula.is_none()
                && !matches!(probe, Value::Empty)
                && sheetcore::dv::cached_list_set_wb(wb, sheet_idx, dv, r, c).is_some_and(|set| set.contains(buf));
            typed_option
                || sheetcore::dv::validate_wb(wb, sheet_idx, dv, &probe, r, c, |_,_,_| unreachable!("list validation"))
        } else {
            // 自定义公式（如「拒绝录入重复项」的 =COUNTIF($I:$I,I1)<=1）和公式阈值
            // 必须按 Excel 语义在「目标单元格已写入本次候选值」后的预览工作簿上求值；
            // 仅在单格预检（wb 尚未写入候选值）且规则确实需要公式求值时按需做 CoW 克隆。
            let mut preview_wb = if !has_precomputed_probe
                && !matches!(probe, Value::Empty)
                && dv.needs_formula_eval(wb.date_system)
            {
                use sheetcore::tx::{CellWrite, TxIntent, WorkbookTx};
                let mut cloned = wb.clone();
                let cell = Cell {
                    value: probe.clone(),
                    formula: candidate_formula.map(Into::into),
                };
                let intent = TxIntent::from_cell_batch(sheet_idx, vec![CellWrite::cell(r, c, cell)]);
                WorkbookTx::execute(&mut cloned, intent, (sheet_idx, r, c))
                    .map_err(|e| (Some(e.message().to_owned()), None))?;
                Some(cloned)
            } else {
                None
            };
            let eval_wb = preview_wb.as_ref().unwrap_or(wb);
            // Most validation rules have constant bounds and never call the
            // evaluator. For formula bounds, share one evaluator per candidate.
            let mut calc = None;
            let valid = sheetcore::dv::validate_wb(eval_wb, sheet_idx, dv, &probe, r, c, |f, rr, cc| {
                let calc = calc.get_or_insert_with(|| sheetcore::formula::Calc::new(eval_wb));
                let (ar, ac) = sheetcore::dv::range_anchor(dv, rr, cc);
                let shifted = sheetcore::cf::shift_formula(
                    f.trim_start_matches('='),
                    rr.saturating_sub(ar),
                    cc.saturating_sub(ac),
                );
                match sheetcore::formula::parse(&shifted) {
                    Ok(node) => calc.eval_node_at(&node, sheet_idx, (rr, cc)),
                    Err(e) => {
                        config_err = Some(format!("公式阈值无法解析：{f}（{e}）"));
                        sheetcore::formula::FValue::Error(sheetcore::formula::ErrKind::Value)
                    }
                }
            });
            drop(calc);
            if let Some(cloned) = preview_wb.take() {
                crate::drop_large_workbook_and_collect(cloned);
            }
            valid
        };
        if !ok {
            let msg = match &config_err {
                Some(e) => format!("数据验证配置无效：{e}"),
                None => sheetcore::dv::error_text(dv),
            };
            match dv.verdict(false) {
                sheetcore::dv::DvVerdict::Reject => return Err((Some(msg), None)),
                sheetcore::dv::DvVerdict::AcceptSilently => {
                    if let Some(e) = &config_err {
                        *status_note = Some(format!("数据验证配置无效：{e}"));
                    }
                }
                sheetcore::dv::DvVerdict::AskWarning => {
                    return Err((
                        None,
                        Some(DvAlert {
                            target: None,
                            draft: None,
                            r,
                            c,
                            buf: buf.to_string(),
                            info_only: false,
                            fill_selection,
                            title: dv.error_title.clone(),
                            msg,
                        }),
                    ));
                }
                sheetcore::dv::DvVerdict::InformThenAccept => {
                    return Err((
                        None,
                        Some(DvAlert {
                            target: None,
                            draft: None,
                            r,
                            c,
                            buf: buf.to_string(),
                            info_only: true,
                            fill_selection,
                            title: dv.error_title.clone(),
                            msg,
                        }),
                    ));
                }
                sheetcore::dv::DvVerdict::Accept => {}
            }
        }
        Ok(())
    }

    fn restore_edit_origin_markers(&mut self) {
        self.editor.edit_doc_uid = Some(self.doc_uid);
        self.editor.edit_sheet = Some(self.sheet_idx);
        self.editor.edit_sel = Some(self.sel);
    }

    fn finish_large_calc_cow_commit(
        &mut self,
        before_sheet: sheetcore::Sheet,
        r: u32,
        c: u32,
        buf: &str,
        has_ext_formula: bool,
        advance: Option<(i32, i32)>,
    ) {
        let si = self.sheet_idx;
        self.caches.cf_inputs.grid.mark_cells_dirty([(r, c)]);
        self.commit_cow_batch_tx(
            "设置表格计算列",
            si,
            &before_sheet,
            (si, r, c),
            sheetcore::tx::RecalcScope::Full,
            true,
        );
        self.set_repeat_action(RepeatAction::CommitText(buf.to_owned()));
        self.tasks.last_edit = Some(std::time::Instant::now());
        if has_ext_formula {
            self.sync_external_links_after_formula_write();
        }
        self.editor.edit_picked_books.clear();
        self.release_lock();
        if let Some((dr, dc)) = advance {
            self.advance_active(dr, dc);
        }
        crate::recalc_sched::dispose_large_value(before_sheet);
    }

    fn picked_sources_ready(&mut self, formula: Option<&str>, fill: bool) -> bool {
        let Some(formula) = formula else { return true; };
        if self.editor.edit_picked_books.is_empty() {
            return true;
        }
        for name in sheetcore::xlinks::books_in_formula(formula) {
            let key = name.to_lowercase();
            let Some(pick) = self.editor.edit_picked_books.get(&key) else { continue; };
            if self.find_tab_by_uid(pick.uid).is_none()
                && (crate::doc_io::xlinks::is_offline_binary_xlinks(&self.wb)
                    || !pick.covers(formula, &key, fill))
            {
                self.status = crate::i18n::pick(
                    "引用的源工作簿已关闭，无法确认取值范围。已保留草稿，请重新打开源文件并选取引用。",
                    "The source workbook was closed and the reference cannot be confirmed. Your draft was kept. Open the source and pick the reference again.",
                ).into();
                return false;
            }
        }
        true
    }

    fn raw_edited_formula(&self, text: &str) -> String {
        sheetcore::xlinks::raw_formula_with_bindings(&self.wb, text, |name| {
            if self.editor.edit_picked_books.is_empty() {
                return None;
            }
            let key = sheetcore::path_norm::normalize_nfc(name).to_lowercase();
            self.editor.edit_picked_books.get(&key)?.slot(self)
        })
    }

    // Validation and commit parse the same proposed input. Keep proposed
    // formats out of the live style table until all stop rules have passed.
    pub(crate) fn plan_input_for_cell(
        &self,
        sheet_idx: usize,
        r: u32,
        c: u32,
        raw: &str,
    ) -> (Value, PlannedInputStyle) {
        let old_sid = self.wb.sheet(sheet_idx).style_of(r, c);
        let old_st = self.wb.styles.get(old_sid).clone();
        let old_quote = self.wb.styles.quote_of(old_sid);
        let parsed = sheetcore::input_parse::parse_cell_input(raw, &old_st.format, self.wb.date_system);
        let wants_fmt = parsed.auto_format.filter(|_| {
            old_st.format.is_empty() || old_st.format.eq_ignore_ascii_case("General")
        });
        let quote_changed = parsed.quote_prefix != old_quote;
        let style_update = if wants_fmt.is_some() || quote_changed {
            let mut next_st = old_st;
            if let Some(fmt) = wants_fmt {
                next_st.format = fmt.into();
            }
            Some((next_st, parsed.quote_prefix))
        } else {
            None
        };
        (parsed.value, style_update)
    }

    /// A cross-sheet rule can observe every proposed change, even on an
    /// unvalidated sheet. Do no preview work for ordinary grouped entry.
    fn grouped_validation_preview<'a>(
        &self,
        ed: &EditState,
        targets: impl Clone + Iterator<Item = (usize, u32, u32, Option<&'a str>, bool)>,
    ) -> Result<Option<Workbook>, String> {
        use sheetcore::tx::{CellBatchIntent, CellWrite, WorkbookTx};
        let mut need_preview = false;
        let mut refresh_sources = false;
        for (si, row, col, formula, option) in targets.clone() {
            if !option && let Some(dv) = sheetcore::dv::find(&self.wb.sheet(si).dv, row, col) {
                let list_source = dv.kind == sheetcore::dv::DvKind::List
                    && sheetcore::dv::inline_list_literal(&dv.f1).is_none();
                if list_source && !refresh_sources {
                    refresh_sources = parse_static_dv_list_range(&self.wb, si, &dv.f1)
                        .is_none_or(|(src, rect)| !sheet_rect_has_no_formulas(self.wb.sheet(src), rect));
                }
                need_preview |= self.wb.precision_as_displayed || formula.is_some()
                    || list_source || dv.needs_formula_eval(self.wb.date_system);
            }
        }
        if !need_preview {
            return Ok(None);
        }
        let mut preview = self.wb.clone();
        let mut batches = Vec::new();
        for (si, row, col, formula, option) in targets {
            let (cell, style, _) =
                self.plan_edit_target(si, (row, col), ed, formula.map(str::to_owned), option);
            let mut write = CellWrite::cell(row, col, cell);
            write.style = style.map(|(st, quote)| preview.styles.intern_with_quote(st, quote));
            batches.push(CellBatchIntent::new(si, vec![write]));
        }
        WorkbookTx::preview_cell_batches(
            preview, batches, (self.sheet_idx, self.sel.0, self.sel.1), refresh_sources,
        ).map(Some).map_err(|e| e.message().to_owned())
    }

    /// A column picker supplies a literal, not an expression. Use the same
    /// proposed input, style, and live DV rule as a normal single-cell edit.
    pub(super) fn plan_column_choice(
        &mut self,
        r: u32,
        c: u32,
        raw: &str,
    ) -> Option<(Value, PlannedInputStyle)> {
        let si = self.sheet_idx;
        let draft = EditState::new(raw.into());
        let (cell, style, _) = self.plan_edit_target(si, (r, c), &draft, None, false);
        let preview = match self
            .grouped_validation_preview(&draft, std::iter::once((si, r, c, None, false)))
        {
            Ok(p) => p,
            Err(msg) => {
                self.status = msg;
                return None;
            }
        };
        let mut note = None;
        let result = Self::check_dv_for_cell_in(
            preview.as_ref().unwrap_or(&self.wb),
            si,
            r,
            c,
            raw,
            false,
            Some(cell.value.clone()),
            &mut note,
        );
        if let Some(book) = preview {
            crate::drop_large_workbook_and_collect(book);
        }
        if let Err((reason, warning)) = result {
            if let Some(mut alert) = warning
                && self.sel == (r, c)
                && self.interaction.selected_sheets.len() <= 1
                && self.editing.is_none()
                && !raw.starts_with('=')
            {
                alert.draft = Some(draft);
                self.interaction.dv_open = None;
                self.defer_validation(alert);
            } else {
                self.status = reason.unwrap_or_else(|| "请在目标单元格中单独编辑并确认该值".into());
            }
            return None;
        }
        if let Some(note) = note {
            self.status = note;
        }
        Some((cell.value, style))
    }

    fn parse_edit_target(
        &mut self,
        si: usize,
        (r, c): (u32, u32),
        ed: &EditState,
        normalized_formula: Option<String>,
        cascade_option: bool,
    ) -> (Cell, EditStyle, Option<String>) {
        let (cell, style, external) =
            self.plan_edit_target(si, (r, c), ed, normalized_formula, cascade_option);
        let style = style.map(|(st, quote)| (self.wb.styles.intern_with_quote(st.clone(), quote), st));
        (cell, style, external)
    }

    fn plan_edit_target(
        &self,
        si: usize,
        (r, c): (u32, u32),
        ed: &EditState,
        normalized_formula: Option<String>,
        cascade_option: bool,
    ) -> (Cell, PlannedInputStyle, Option<String>) {
        let old_sid_for_fmt = self.wb.sheet(si).style_of(r, c);
        let mut style_update: PlannedInputStyle = None;
        let mut pending_ext_formula: Option<String> = None;
        let cell_st_for_rich = self.wb.styles.get(old_sid_for_fmt).clone();
        let cell = if let Some(mut text) = normalized_formula {
            // 跨工作簿引用（点选或手输 `[货柜跟踪表.xlsx]Sheet1!$A:$A`）：
            // 延迟到全部门禁/房间预检通过后再登记外部工作簿，避免被拒编辑污染 `wb.links` 或误广播。
            if sheetcore::xlinks::is_external_formula(&text) {
                pending_ext_formula = Some(text.clone());
                text = self.raw_edited_formula(&text);
            }
            let old_sid = self.wb.sheet(si).style_of(r, c);
            if self.wb.styles.quote_of(old_sid) {
                style_update = Some((self.wb.styles.get(old_sid).clone(), false));
            }
            Cell {
                value: Value::Text(text.as_str().into()),
                formula: Some(text.as_str().into()),
            }
        } else {
            let (mut val, mut st_upd) = if cascade_option {
                (Value::Text(ed.buf.as_str().into()), None)
            } else {
                self.plan_input_for_cell(si, r, c, &ed.buf)
            };
            if ed.resolved_runs(&ed.buf, &cell_st_for_rich).is_some()
                && !ed.buf.is_empty()
                && !matches!(val, Value::Text(_))
            {
                val = Value::Text(ed.buf.as_str().into());
                st_upd = None;
            }
            // Alt+Enter 多行文本自动开启自动换行（随后自动撑高行高）
            if ed.buf.contains('\n') {
                let (mut st, quote) = st_upd.clone().unwrap_or_else(|| {
                    (cell_st_for_rich, self.wb.styles.quote_of(old_sid_for_fmt))
                });
                if !st.wrap {
                    st.wrap = true;
                    st_upd = Some((st, quote));
                }
            }
            if self.wb.precision_as_displayed && let Value::Number(n) = &mut val {
                let format = st_upd.as_ref().map_or_else(
                    || self.wb.styles.get(old_sid_for_fmt).format.as_str(),
                    |(style, _)| style.format.as_str(),
                );
                *n = sheetcore::style::displayed_precision(*n, format);
            }
            style_update = st_upd;
            Cell {
                value: val,
                formula: None,
            }
        };
        (cell, style_update, pending_ext_formula)
    }

    pub(crate) fn commit_edit(&mut self, advance: Option<(i32, i32)>) -> bool {
        let reviewed = self.editor.reviewed_array.take();
        // Save and pointer commands can reach this point before the grid
        // editor draws. An idle IME candidate has no authored value yet.
        if let Some(ed) = self.editing.as_ref().filter(|ed| ed.preedit_only) {
            if !ed.ime_composing && ed.pending_keys.is_none() {
                self.cancel_edit();
            }
            return false;
        }
        let mut wrote = false;
        self.editor.idle_ime_composing = false;
        // UI-11.6：跨工作簿/跨表取引用时视图停在别的标签页或工作表上，提交前必须先回到编辑所属文档、表与原格，
        // 再读取所属文档的协作模式、网络句柄与外部链接计数。
        self.return_to_edit_origin();
        let shared_cells_only = self.only_shared_or_pending_outbox_edits()
            && self.net.as_ref().is_some_and(|n| !n.hosting);
        let link_count = self.wb.links.len();
        // 编辑结束（或退回重试）都清掉点选引用的细框与拖拽状态
        self.clear_formula_pick_state();
        // 用户在警告框里点了“是”：这一笔跳过验证（一次性）
        let force = std::mem::replace(&mut self.editor.dv_force_once, false);
        let cse_requested = std::mem::replace(&mut self.editor.cse_pending, false);
        let preview_example = (self.app.prefs.flash_fill_preview && advance == Some((1, 0))
            && !force && !cse_requested && self.sel == self.sel_end
            && self.editing.as_ref().is_some_and(|ed| !ed.ime_composing && !ed.buf.trim().is_empty())
            && self.wb.sheet(self.sheet_idx).input_state(self.sel.0, self.sel.1).is_empty())
            .then_some(self.sel);
        if let Some(mut ed) = self.editing.take() {
            // Resolve passive confirmation before parsing the projection, DV,
            // secondary sheets, formula ownership or any other write intent.
            if !cse_requested && !ed.rich_format_changed && !force
                && self.editor.edit_picked_books.is_empty()
                && ed.opened_text.as_deref() == Some(ed.buf.as_str())
            {
                self.release_lock();
                self.clear_editing_session_status();
                if let Some((dr, dc)) = advance { self.advance_active(dr, dc); }
                return true;
            }
            let skip_unchanged_formula = std::mem::take(&mut ed.skip_unchanged_formula);
            let (r, c) = self.sel;
            if let Err(msg) =
                crate::doc_io::xls_bounds_guard::check_cell_coord(&self.wb, r, c, "输入单元格")
            {
                self.status = msg.clone();
                self.doc.load.push_notice(
                    crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
                );
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            if let Some(target) = self.pivot_inline_rename_target(self.sheet_idx, r, c) {
                if !self.commit_pivot_inline_rename(target, &ed.buf) {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                self.release_lock();
                self.clear_editing_session_status();
                return true;
            }
            if !self.write_preflight_on(self.sheet_idx, &[(r, c)], "编辑单元格") {
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            let old_sid_for_fmt = self.wb.sheet(self.sheet_idx).style_of(r, c);
            let target_format = &self.wb.styles.get(old_sid_for_fmt).format;
            let is_text_fmt = target_format.trim() == "@";
            let predicted = ed.preserve_prediction_text(target_format, self.wb.date_system);
            if predicted {
                let target = crate::tx_exec::AccessRequirements::for_sheet(self.sheet_idx)
                    .with_content_rect((r, c, r, c));
                if self.preflight_access(&target, "预判输入").is_err() {
                    ed.dv_error = Some(self.status.clone());
                    ed.focus_requested = true;
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
            }
            let balanced_buf;
            let effective_buf: &str = if !is_text_fmt && ed.buf.starts_with('=') {
                balanced_buf = auto_close_formula_parens(&ed.buf);
                &balanced_buf
            } else {
                &ed.buf
            };
            let normalized_formula = if is_text_fmt {
                None
            } else {
                self.formula_input_at(r, c, effective_buf)
            };
            if !self.picked_sources_ready(normalized_formula.as_deref(), false) {
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            // 数据验证：停止样式留在编辑框（Excel 的「重试」）；警告/信息样式先弹框，
            // 确认后才写入；showErrorMessage=0 时按 Excel 语义静默放行。
            // 公式先完成括号自动配平与规范化再送入 DV 校验，避免 `=SUM(A1:A5` 在补全右括号前被误判为文本拒绝。
            // 联动上级的选项按原文保存，它本来就在列表里，不必再按数值校验。
            let cascade_option =
                normalized_formula.is_none() && self.typed_cascade_option(r, c, &ed.buf);
            let is_cse = !is_text_fmt && cse_requested && normalized_formula.is_some();
            let (cse_r1, cse_c1, cse_r2, cse_c2) = self.sel_rect();
            if reviewed.is_some() && !is_cse {
                self.status = crate::i18n::pick(
                    "数组输入已变更，已保留草稿。请重新确认。",
                    "The array input changed. The draft was kept. Review it again.",
                )
                .to_owned();
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            // Filtering can hide every projected secondary. The operation is
            // still grouped, so it must not expand a table or clear dependants
            // outside the selected cell on the primary.
            let mut grouped = false;
            let extra_sheets = if is_cse {
                Vec::new()
            } else {
                crate::cell_edit_ops::grouped_extra_sheets(
                    &self.wb,
                    &self.interaction.selected_sheets,
                    self.sheet_idx,
                )
                .filter_map(|si| {
                    grouped = true;
                    let sheet = self.wb.sheet(si);
                    let ((row, col), visible) = grouped_destination(sheet, (r, c));
                    if !visible {
                        return None;
                    }
                    let as_text = self.wb.styles.get(sheet.style_of(row, col)).format.trim() == "@";
                    let formula = if as_text {
                        None
                    } else if is_text_fmt && ed.buf.starts_with('=') {
                        self.formula_input_on(si, row, col, &auto_close_formula_parens(&ed.buf))
                    } else {
                        self.formula_input_on(si, row, col, effective_buf)
                    };
                    let option =
                        formula.is_none() && self.typed_cascade_option_on(si, row, col, &ed.buf);
                    Some((si, row, col, formula, option))
                })
                .collect()
            };
            // First check every stop rule on the actual sheet and anchor. Confirmation
            // can acknowledge the displayed warnings, never an additional stop.
            let mut warning: Option<DvAlert> = None;
            let primary = (
                self.sheet_idx,
                r,
                c,
                normalized_formula.as_deref(),
                cascade_option,
            );
            let others = extra_sheets
                .iter()
                .map(|(si, row, col, f, opt)| (*si, *row, *col, f.as_deref(), *opt));
            let targets = std::iter::once(primary).chain(others);
            let header = targets.clone().any(|(si, row, col, _, _)| {
                crate::table_growth::includes_header(self.wb.sheet(si), (row, col, row, col))
            });
            if header
                && (grouped
                    || is_cse
                    || normalized_formula.is_some()
                    || ed
                        .buf
                        .strip_prefix('\'')
                        .unwrap_or(&ed.buf)
                        .trim()
                        .is_empty())
            {
                self.status = crate::i18n::pick(
                    "表头需要单独输入非空文字，公式请作为文字输入",
                    "Enter a non-empty column name on one sheet. Enter formulas as literal text.",
                )
                .into();
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            for (_, _, _, formula, _) in targets.clone().skip(1) {
                if !self.picked_sources_ready(formula, false) {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
            }
            let preview = if grouped || (!is_cse && self.wb.precision_as_displayed) {
                match self.grouped_validation_preview(&ed, targets.clone()) {
                    Ok(preview) => preview,
                    Err(msg) => {
                        self.status = msg.clone();
                        ed.dv_error = Some(msg);
                        ed.focus_requested = true;
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                }
            } else {
                None
            };
            for (si, row, col, formula, option) in targets {
                if option || is_cse {
                    continue;
                }
                let mut note = None;
                let probe = formula.unwrap_or(if si == self.sheet_idx {
                    effective_buf
                } else {
                    &ed.buf
                });
                let proposed = preview.as_ref().and_then(|book| {
                    let sh = book.sheet(si);
                    let rule = sheetcore::dv::find(&sh.dv, row, col)?;
                    // Preserve exact typed list labels (including leading zeroes).
                    if rule.kind == sheetcore::dv::DvKind::List && formula.is_none() {
                        None
                    } else {
                        Some(sh.value(row, col))
                    }
                });
                let result = Self::check_dv_for_cell_in(
                    preview.as_ref().unwrap_or(&self.wb), si, row, col, probe,
                    false, proposed, &mut note,
                );
                if let Some(msg) = note {
                    self.status = msg;
                }
                if let Err((rejected, alert)) = result {
                    let describe = |msg: String| {
                        if extra_sheets.is_empty() {
                            msg
                        } else {
                            format!(
                                "{}!{}  {msg}",
                                self.wb.sheet(si).name,
                                sheetcore::cell_name(row, col)
                            )
                        }
                    };
                    if let Some(msg) = rejected {
                        let msg = describe(msg);
                        self.status = msg.clone();
                        ed.dv_error = Some(msg);
                        ed.focus_requested = true;
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                    if !force && let Some(mut alert) = alert {
                        alert.msg = describe(alert.msg);
                        if let Some(first) = &mut warning {
                            first.info_only &= alert.info_only;
                            first.msg.push('\n');
                            first.msg.push_str(&alert.msg);
                        } else {
                            warning = Some(alert);
                        }
                    }
                }
            }
            if let Some(book) = preview {
                crate::drop_large_workbook_and_collect(book);
            }
            if let Some(mut alert) = warning {
                // The draft and its selection belong to the primary. The secondary
                // can have a different merged anchor, captured by ValidationTarget.
                alert.r = r;
                alert.c = c;
                alert.buf = ed.buf.clone();
                alert.draft = Some(ed);
                self.defer_validation(alert);
                return false;
            }
            // 成组多表写入与 CSE 数组写入都必须在修改前通过保护与协作锁门禁
            let mut registration = None;
            let mut before_arrays_canonical = None;
            if is_cse {
                if let Err(msg) = crate::doc_io::xls_bounds_guard::check_rect_target(
                    &self.wb,
                    (cse_r1, cse_c1, cse_r2, cse_c2),
                    "写入数组公式",
                ) {
                    self.status = msg.clone();
                    self.doc.load.push_notice(
                        crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
                    );
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                if self.rect_overlaps_any_pivot(self.sheet_idx, (cse_r1, cse_c1, cse_r2, cse_c2)) {
                    self.status = "不能在数据透视表区域内写入数组公式".into();
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                if self
                    .wb
                    .sheet(self.sheet_idx)
                    .hidden_rows
                    .intersects_range(cse_r1, cse_r2)
                {
                    self.status = "不能跨越筛选隐藏行写入数组公式".into();
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                if !self
                    .wb
                    .sheet(self.sheet_idx)
                    .merges
                    .overlapping_rect(cse_r1, cse_c1, cse_r2, cse_c2)
                    .is_empty()
                {
                    self.status = "不能在包含合并单元格的区域写入数组公式".into();
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                // rect_keys truncates dense selections. Check even empty cells and
                // leases beyond that cutoff before changing the first input.
                let cse_has_rich = {
                    let sh = self.wb.sheet(self.sheet_idx);
                    !sh.rich.is_empty()
                        && sh.rich.keys().any(|&(rr, cc)| {
                            rr >= cse_r1 && rr <= cse_r2 && cc >= cse_c1 && cc <= cse_c2
                        })
                };
                let mut access = crate::tx_exec::AccessRequirements::for_sheet(self.sheet_idx)
                    .with_content_rect((cse_r1, cse_c1, cse_r2, cse_c2));
                if cse_has_rich {
                    access = access.with_format_cells();
                }
                if self.preflight_access(&access, "写入数组公式").is_err() {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                let area = (cse_r1, cse_c1, cse_r2, cse_c2);
                let plan = match sheetcore::undo::ArrayEdit::plan_registration(
                    self.sheet_idx,
                    self.wb.sheet(self.sheet_idx),
                    area,
                ) {
                    Ok(plan) => plan,
                    Err(why) => {
                        self.status = format!("{why}，不能写入数组公式");
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                };
                let Ok(before) = self.preflight_array_registration(&plan, "数组公式") else {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                };
                before_arrays_canonical = Some(before);
                let Some(formula) = normalized_formula.as_deref() else {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                };
                let si = self.sheet_idx;
                let proposed = cse_validation::CseValidation::inspect(
                    &self.wb,
                    self.doc_gen,
                    self.sel,
                    area,
                    &plan,
                    || self.plan_edit_target(si, self.sel, &ed, Some(formula.to_owned()), false),
                    |book, rule, row, col, value, status| {
                        Self::check_matched_dv_for_cell_in(
                            book, si, rule, row, col, formula, false, Some(value), status,
                        )
                    },
                );
                match proposed {
                    Err(reason) => {
                        self.status.clone_from(&reason);
                        ed.dv_error = Some(reason);
                        ed.focus_requested = true;
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                    Ok(result) => {
                        if let Some(note) = result.note {
                            self.status = note;
                        }
                        if let Some((mut alert, review)) = result.warning
                            && reviewed.as_deref() != Some(review.as_ref())
                        {
                            alert.r = r;
                            alert.c = c;
                            alert.buf = ed.buf.clone();
                            alert.draft = Some(ed);
                            self.defer_validation(alert);
                            if let Some(target) = self
                                .editor
                                .dv_alert
                                .as_mut()
                                .and_then(|a| a.target.as_deref_mut())
                            {
                                target.cse = Some(review);
                            }
                            return false;
                        }
                    }
                }
                registration = Some(plan);
            } else {
                if !self.wb.sheet(self.sheet_idx).arrays.is_empty()
                    && self.preflight_cell_write_access(
                        self.sheet_idx, "编辑单元格", [((r, c), true, false)],
                    ).is_err()
                {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                for &(si, r, c, _, _) in &extra_sheets {
                    if self.cell_in_any_pivot(si, r, c) {
                        self.status = "成组工作表的目标单元格位于数据透视表内，不能修改".into();
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                    if self.preflight_cell_write_access(
                        si, "多表成组编辑", [((r, c), true, false)],
                    ).is_err() {
                        self.status = format!(
                            "{}!{}  {}", self.wb.sheet(si).name, sheetcore::cell_name(r, c), self.status
                        );
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                }
            }
            let target_sheets = std::iter::once((self.sheet_idx, r, c))
                .chain(extra_sheets.iter().map(|x| (x.0, x.1, x.2)));
            if ed.rich_format_changed
                && target_sheets.clone().any(|(si, _, _)| {
                    self.wb.sheet(si).protection.as_ref().is_some_and(|p| {
                        p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells)
                    })
                })
            {
                self.status = "工作表受保护，不能更改文字格式".into();
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            let rich_edit = !is_cse
                && (ed.rich.borrow().is_some()
                    || target_sheets
                        .clone()
                        .any(|(si, r, c)| self.wb.sheet(si).rich.contains_key(&(r, c))));
            let (mut cell, style_update, mut pending_ext_formula) = if header {
                let name = ed.buf.strip_prefix('\'').unwrap_or(&ed.buf).to_owned();
                (
                    Cell {
                        value: Value::Text(name.into()),
                        formula: None,
                    },
                    None,
                    None,
                )
            } else {
                self.parse_edit_target(
                    self.sheet_idx,
                    (r, c),
                    &ed,
                    normalized_formula,
                    cascade_option,
                )
            };
            let mut extra_edits = Vec::with_capacity(extra_sheets.len());
            for (sheet, row, col, formula, option) in extra_sheets {
                let (cell, style, external) =
                    self.parse_edit_target(sheet, (row, col), &ed, formula, option);
                extra_edits.push(SecondaryEdit {
                    sheet,
                    row,
                    col,
                    cell,
                    style,
                    external,
                });
            }
            let has_ext_formula =
                pending_ext_formula.is_some() || extra_edits.iter().any(|e| e.external.is_some());
            let mut cell_clone = cell.clone();
            // 统一事务：把主表、CSE 锚点与所有成组工作表的改动收进同一条撤销步骤
            let mut growth = if !is_cse && !cell_clone.is_blank() && !grouped {
                if self.wb.sheet(self.sheet_idx).protection.is_none() {
                    let extend_dv = self.net.as_ref().is_none_or(|n| n.supports_validation_sync())
                        && !self.doc.collab.room_lost;
                    table_growth::TableGrowth::plan_with_dv(
                        self.wb.sheet(self.sheet_idx),
                        r,
                        c,
                        &cell_clone,
                        extend_dv,
                    )
                    .filter(|g| g.permitted(&self.wb, self.sheet_idx))
                } else {
                    table_growth::TableGrowth::plan_calculated_column(
                        self.wb.sheet(self.sheet_idx),
                        r,
                        c,
                        &cell_clone,
                    )
                }
            } else {
                None
            };
            if let Some(ref g) = growth {
                let si = self.sheet_idx;
                if g.is_calculated_column_only() {
                    let calc_rect = g.calc_col_rect().unwrap_or((r, c, r, c));
                    let prev_status = self.status.clone();
                    let calc_access = crate::tx_exec::AccessRequirements::for_sheet(si)
                        .with_content_rect(calc_rect);
                    if self.preflight_access(&calc_access, "延续表格计算列").is_err() {
                        let cell_access = crate::tx_exec::AccessRequirements::for_sheet(si)
                            .with_content_rect((r, c, r, c));
                        if self.preflight_access(&cell_access, "编辑单元格").is_err() {
                            self.editing = Some(ed);
                            self.restore_edit_origin_markers();
                            return false;
                        }
                        self.status = prev_status;
                        growth = None;
                    } else if self.net.is_some()
                        && g.calc_col_fill_count()
                            >= sheetcore::cell_shift_patch::MAX_CONDITIONAL_PASTE_ENTRIES
                    {
                        growth = None;
                    }
                } else {
                    let expand_keys: Vec<_> = g.additional_cells().collect();
                    if !expand_keys.is_empty() {
                        let mut expand_access = crate::tx_exec::AccessRequirements::for_sheet(si);
                        expand_access.content_cells = expand_keys;
                        if self.preflight_access(&expand_access, "延续表格计算列").is_err() {
                            self.editing = Some(ed);
                            self.restore_edit_origin_markers();
                            return false;
                        }
                    }
                }
            }
            let table_grew = growth.is_some();
            let same_pending_cse = registration.as_ref().is_some_and(|plan| {
                self.doc.calc.manual_calc
                    && self.wb.calc_pending
                    && !has_ext_formula
                    && self.editor.edit_picked_books.is_empty()
                    && style_update.is_none()
                    && plan.matches_pending_cse(
                        self.wb.sheet(self.sheet_idx),
                        (cse_r1, cse_c1, cse_r2, cse_c2),
                        &cell,
                    )
            });
            if same_pending_cse || (predicted && !is_cse && extra_edits.is_empty() && !table_grew
                && !rich_edit
                && self.wb.sheet(self.sheet_idx).authored_input(r, c).as_deref() == Some(&cell))
            {
                self.editor.edit_picked_books.clear();
                self.release_lock();
                self.clear_editing_session_status();
                if let Some((dr, dc)) = advance { self.advance_active(dr, dc); }
                return true;
            }
            // Explicit confirmation of a local formula still recalculates. Confirming
            // an unchanged external draft must not register or retarget any link.
            let untouched_link = has_ext_formula && matches!(ed.mode, EditMode::Edit)
                && self.editor.edit_picked_books.is_empty();
            if ((skip_unchanged_formula && !has_ext_formula) || untouched_link)
                && !is_cse && extra_edits.is_empty() && !table_grew
                && !rich_edit && style_update.is_none()
                && let Some(input) = cell.formula.as_deref()
                && self.wb.sheet(self.sheet_idx).formula_of(r, c) == Some(input)
            {
                self.editor.edit_picked_books.clear();
                self.release_lock();
                self.clear_editing_session_status();
                if let Some((dr, dc)) = advance { self.advance_active(dr, dc); }
                return true;
            }
            if let Some(input) = cell.formula.as_deref() {
                self.note_committed_formula_fns(input);
            }
            // 改表格标题行的文字 = 原子重命名该列（含跨表结构化引用改写、1步撤销与全对等协作同步）
            if !is_cse
                && !grouped
                && growth.is_none()
                && cell.formula.is_none()
                && let Value::Text(ref new_hdr) = cell.value
            {
                let rename_target = self
                    .wb
                    .sheet(self.sheet_idx)
                    .tables
                    .iter()
                    .find(|t| t.header_row && r == t.range.0 && c >= t.range.1 && c <= t.range.3)
                    .and_then(|tb| {
                        let col_index = (c - tb.range.1) as usize;
                        let old_col = tb.columns.get(col_index)?.clone();
                        (old_col != new_hdr.as_ref() && !new_hdr.trim().is_empty())
                            .then_some((tb.name.clone(), col_index, old_col))
                    });
                if let Some((table_name, col_index, old_col)) = rename_target {
                    let intent = sheetcore::table_sync::TableIntent::RenameColumn {
                        sheet: self.sheet_idx,
                        table_name,
                        col_index,
                        new_name: new_hdr.to_string(),
                        header_style: style_update.as_ref().map(|(_, st)| st.clone()),
                    };
                    // Prepare TablePatch ONCE and reuse it across validation + commit.
                    match self.execute_table_intent_once(intent) {
                        Ok(Some(applied_offline)) => {
                            if applied_offline {
                                self.status =
                                    format!("已重命名表格列：{old_col} → {new_hdr}");
                            }
                            self.set_repeat_action(RepeatAction::CommitText(ed.buf.clone()));
                            self.editor.edit_picked_books.clear();
                            self.release_lock();
                            self.clear_editing_session_status();
                            if let Some((dr, dc)) = advance {
                                self.advance_active(dr, dc);
                            }
                            return true;
                        }
                        Ok(None) => {} // TablePatchError::NoChange: fall through to ordinary edit
                        Err(_) => {
                            self.editing = Some(ed);
                            self.restore_edit_origin_markers();
                            return false;
                        }
                    }
                }
            }
            let mut rich_changes = Vec::new();
            if rich_edit {
                let primary = (self.sheet_idx, r, c, &cell, &style_update);
                let others = extra_edits
                    .iter()
                    .map(|e| (e.sheet, e.row, e.col, &e.cell, &e.style));
                for (si, r, c, cell, style) in std::iter::once(primary).chain(others) {
                    let sheet = self.wb.sheet(si);
                    let next_runs = if let (None, Value::Text(text)) = (&cell.formula, &cell.value)
                    {
                        let st = style
                            .as_ref()
                            .map(|(_, s)| s)
                            .unwrap_or_else(|| self.wb.styles.get(sheet.style_of(r, c)));
                        ed.resolved_runs(text, st)
                    } else {
                        None
                    };
                    let previous = sheet.rich.get(&(r, c));
                    if previous != next_runs.as_ref() {
                        rich_changes.push(sheetcore::tx::CellRichDelta {
                            sheet: si,
                            row: r,
                            col: c,
                            before_cell: sheet
                                .authored_input(r, c)
                                .map(|v| v.into_owned())
                                .unwrap_or_default(),
                            after_cell: cell.clone(),
                            before_runs: previous.cloned(),
                            after_runs: next_runs,
                        });
                    }
                }
            }
            // Multi-level cascade parent-change hook (M6 atomic single-step batch via tx_exec):
            // evaluate formula preview cleanly so typing e.g. `="北京市"` never falsely wipes valid
            // children while genuinely stale downstream `cascade_clear` cells auto-clear in 1 step.
            if !is_cse
                && !grouped
                && growth.is_none()
                && !rich_edit
                && !has_ext_formula
                && let Some(probe_val) = sheetcore::cascade_dv::preview_cell_value_for_cascade(
                    &self.wb,
                    self.sheet_idx,
                    r,
                    c,
                    &cell,
                )
                && !sheetcore::cascade_dv::find_stale_cascade_children(
                    &self.wb,
                    self.sheet_idx,
                    &[(r, c, probe_val)],
                )
                .is_empty()
            {
                let style_id = style_update.as_ref().map(|(sid, _)| *sid);
                match self.commit_single_cell_with_cascade_clear(
                    r,
                    c,
                    cell,
                    style_id,
                    "编辑单元格",
                ) {
                    Ok((cleared, skipped_locked)) => {
                        if skipped_locked > 0 {
                            self.status = format!(
                                "已更新上级（自动清空 {cleared} 个失效下级，另有 {skipped_locked} 个下级受保护或被他人锁定未清空）"
                            );
                        } else if cleared > 0 {
                            self.status = format!("已更新上级并自动清空 {cleared} 个失效下级");
                        }
                        self.set_repeat_action(RepeatAction::CommitText(ed.buf.clone()));
                        self.tasks.last_edit = Some(std::time::Instant::now());
                        self.editor.edit_picked_books.clear();
                        self.release_lock();
                        self.clear_editing_session_status();
                        if let Some((dr, dc)) = advance {
                            self.advance_active(dr, dc);
                        }
                        return true;
                    }
                    Err(()) => {
                        self.editing = Some(ed);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                }
            }
            let submit_via_room = (self.net.is_some() || self.doc.collab.room_lost)
                && (table_grew || !rich_changes.is_empty() || !extra_edits.is_empty());
            if submit_via_room && (self.net.is_none() || self.doc.collab.room_lost) {
                self.status = "协作会话已关闭，已保留输入".into();
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            if submit_via_room
                && (has_ext_formula || !extra_edits.is_empty())
                && self.net.as_ref().is_some_and(|n| !n.supports_conditional_paste())
            {
                self.status = "协作主持人版本较旧，请升级后再执行此编辑".into();
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            let before_ext_links = has_ext_formula.then(|| self.link_registration_snapshot());
            let primary_link = pending_ext_formula.clone();
            if let Some(ext_text) = pending_ext_formula.take() {
                let added = self.register_external_books_for_formula(&ext_text);
                if added > 0 {
                    self.status = format!("已登记 {added} 个外部工作簿");
                }
                let rewritten = self.raw_edited_formula(&ext_text);
                let formula_arc: std::sync::Arc<str> = rewritten.as_str().into();
                cell = Cell {
                    value: Value::Text(formula_arc.clone().into()),
                    formula: Some(formula_arc),
                };
                cell_clone = cell.clone();
                if growth.is_some() {
                    growth = if self.wb.sheet(self.sheet_idx).protection.is_none() {
                        let extend_dv = self.net.as_ref().is_none_or(|n| n.supports_validation_sync())
                            && !self.doc.collab.room_lost;
                        table_growth::TableGrowth::plan_with_dv(
                            self.wb.sheet(self.sheet_idx),
                            r,
                            c,
                            &cell_clone,
                            extend_dv,
                        )
                        .filter(|g| g.permitted(&self.wb, self.sheet_idx))
                    } else {
                        table_growth::TableGrowth::plan_calculated_column(
                            self.wb.sheet(self.sheet_idx),
                            r,
                            c,
                            &cell_clone,
                        )
                    };
                }
            }
            for e in &mut extra_edits {
                if let Some(text) = e.external.take() {
                    if primary_link.as_ref() != Some(&text) {
                        self.register_external_books_for_formula(&text);
                    }
                    let formula: std::sync::Arc<str> = self.raw_edited_formula(&text).into();
                    e.cell = Cell {
                        value: Value::Text(formula.clone().into()),
                        formula: Some(formula),
                    };
                }
            }
            // Large offline Table calculated column (> COW_BATCH_THRESHOLD = 16,384 rows): commit
            // via CoW batch + SharedFormula slabs instead of materializing 200k+ `fill_keys` & `CellDelta`s.
            let large_calc_cow_before = if !submit_via_room
                && self.net.is_none()
                && !self.doc.collab.room_lost
                && !is_cse
                && extra_edits.is_empty()
                && growth.as_ref().and_then(|g| g.large_calc_col_rect()).is_some()
            {
                Some(self.wb.sheet(self.sheet_idx).clone())
            } else {
                None
            };
            let room_original = submit_via_room.then(|| self.wb.clone());
            let fill_keys: Vec<_> = if large_calc_cow_before.is_some() || submit_via_room {
                Vec::new()
            } else {
                growth.iter().flat_map(|g| g.additional_cells()).collect()
            };
            let (before_main, before_extras) = if large_calc_cow_before.is_some() || submit_via_room {
                (Vec::new(), Vec::new())
            } else {
                let mut main_keys: Vec<(u32, u32)> = if is_cse {
                    // Only the anchor, the active cell (possible quote-style change)
                    // and existing inputs can change. Capture all of them without
                    // allocating undo deltas for millions of already empty cells.
                    let rect = (cse_r1, cse_c1, cse_r2, cse_c2);
                    let anchor = (cse_r1, cse_c1);
                    let mut keys = vec![anchor];
                    keys.extend(self.wb.sheet(self.sheet_idx).iter_rect_views(rect)
                        .map(|(p, _)| (p.row, p.col))
                        .filter(|&p| p != anchor && p != (r, c)));
                    if (r, c) != anchor {
                        keys.push((r, c));
                    }
                    keys
                } else {
                    vec![(r, c)]
                };
                main_keys.extend_from_slice(&fill_keys);
                let before_main = sheetcore::undo::capture(
                    self.wb.sheet(self.sheet_idx),
                    self.sheet_idx,
                    &main_keys,
                );
                let before_extras: Vec<(usize, Vec<sheetcore::undo::CellDelta>)> = extra_edits
                    .iter()
                    .map(|e| {
                        (
                            e.sheet,
                            sheetcore::undo::capture(
                                self.wb.sheet(e.sheet),
                                e.sheet,
                                &[(e.row, e.col)],
                            ),
                        )
                    })
                    .collect();
                (before_main, before_extras)
            };
            let prior_history = self.undo.top_undo_id();
            let native = before_main.iter().chain(before_extras.iter().flat_map(|(_, v)| v))
                .filter_map(|d| sheetcore::undo::NoteUndoEdit::vm_before(
                    self.wb.sheet(d.sheet), d.sheet, d.row, d.col,
                ))
                .collect::<Vec<_>>();
            let retired = (is_cse && self.doc.calc.manual_calc && !submit_via_room)
                .then(|| sheetcore::undo::PasteResults::for_registration(
                    self.sheet_idx, self.wb.sheet(self.sheet_idx), (cse_r1,cse_c1,cse_r2,cse_c2),
                ));
            let cse_before_rich: Vec<((u32, u32), Vec<sheetcore::richtext::RichRun>)> = if is_cse {
                let sh = self.wb.sheet(self.sheet_idx);
                if sh.rich.is_empty() {
                    Vec::new()
                } else {
                    let mut entries: Vec<_> = sh
                        .rich
                        .iter()
                        .filter(|&(&(rr, cc), _)| {
                            rr >= cse_r1 && rr <= cse_r2 && cc >= cse_c1 && cc <= cse_c2
                        })
                        .map(|(&pos, runs)| (pos, runs.clone()))
                        .collect();
                    entries.sort_unstable_by_key(|(pos, _)| *pos);
                    entries
                }
            } else {
                Vec::new()
            };

            if let Some(plan) = &registration {
                self.wb
                    .apply_cse_entry(plan, (cse_r1, cse_c1, cse_r2, cse_c2), cell, None);
            } else {
                self.wb.sheet_mut(self.sheet_idx).set(r, c, cell);
            }
            if let Some(g) = &growth { g.apply(self.wb.sheet_mut(self.sheet_idx)); }
            if let Some((new_sid, _)) = &style_update {
                self.wb.sheet_mut(self.sheet_idx).set_style(r, c, *new_sid);
            }
            for e in &extra_edits {
                let (si, r, c) = (e.sheet, e.row, e.col);
                let cell_clone = &e.cell;
                let style_update = e.style.as_ref().map(|(sid, st)| {
                    let old = self.wb.sheet(si).style_of(r, c);
                    (self.paste_only_format_id_on(si, old, *sid), st)
                });
                let sh = self.wb.sheet_mut(si);
                sh.set(r, c, cell_clone.clone());
                if let Some((new_sid, _)) = &style_update {
                    sh.set_style(r, c, *new_sid);
                }
            }
            for change in &rich_changes {
                let sheet = self.wb.sheet_mut(change.sheet);
                let (r, c) = (change.row, change.col);
                if let Some(runs) = &change.after_runs { sheet.rich.insert((r,c), runs.clone()); }
                else { sheet.rich.remove(&(r,c)); }
                sheet.rich_dirty = true;
                sheet.bump_display_style_revision();
            }
            if let Some(before_sheet) = large_calc_cow_before {
                self.finish_large_calc_cow_commit(
                    before_sheet,
                    r,
                    c,
                    &ed.buf,
                    has_ext_formula,
                    advance,
                );
                self.clear_editing_session_status();
                return true;
            }
            if let Some(original) = room_original {
                if !self.submit_room_paste(original, false, !rich_changes.is_empty()) {
                    if let Some(before) = before_ext_links {
                        self.revert_link_registration(before);
                    }
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                self.release_lock();
                self.clear_editing_session_status();
                if let Some((dr,dc)) = advance { self.advance_active(dr, dc); }
                return true;
            }
            self.caches.cf_inputs.grid.mark_cells_dirty([(r, c)]);
            wrote = true;

            let mut all_deltas = sheetcore::undo::finish(before_main, self.wb.sheet(self.sheet_idx));
            for (si, b) in before_extras {
                all_deltas.extend(sheetcore::undo::finish(b, self.wb.sheet(si)));
            }
            if let Some(plan) = registration {
                let mut refs = sheetcore::undo::MoveReferences::default();
                refs.record_arrays([plan]);
                if let Some(before) = retired {
                    let after = sheetcore::undo::PasteResults::for_registration(
                        self.sheet_idx, self.wb.sheet(self.sheet_idx), (cse_r1,cse_c1,cse_r2,cse_c2),
                    );
                    refs.record_paste_results(before, after);
                }
                let mut rich_edit = sheetcore::undo::NoteUndoEdit::default();
                let si = self.sheet_idx;
                let sh = self.wb.sheet(si);
                for (pos, before_runs) in cse_before_rich {
                    let after_runs = sh.rich.get(&pos).cloned();
                    if Some(&before_runs) != after_runs.as_ref() {
                        rich_edit.rich.push((si, pos, Some(before_runs), after_runs));
                    }
                }
                self.commit_editor_array_tx(
                    sheetcore::undo::Action {
                        label: "写入数组公式".into(),
                        merges: None,
                        deltas: all_deltas,
                        focus: (self.sheet_idx, r, c),
                        snap_before: None,
                        snap_after: None,
                        by_site: 0,
                        pictures: None,
                        shapes: None,
                        refresh_sizes: None,
                    },
                    refs,
                    rich_edit,
                );
                self.status = format!(
                    "已按数组公式写入 {}{}:{}{}",
                    sheetcore::model::col_label(cse_c1),
                    cse_r1 + 1,
                    sheetcore::model::col_label(cse_c2),
                    cse_r2 + 1
                );
            } else if let Some(growth) = growth {
                self.record_table_growth(growth, all_deltas, rich_changes);
            } else if !rich_changes.is_empty() {
                self.record_rich_edit("编辑富文本", all_deltas, rich_changes);
            } else {
                self.record_deltas("编辑单元格", all_deltas);
            }
            if !native.is_empty() && self.undo.top_undo_id() != prior_history {
                let vm = sheetcore::undo::NoteUndoEdit::finish_vm_in(native, &self.wb);
                self.undo.attach_notes_to_last(sheetcore::undo::NoteUndoEdit {
                    vm, ..Default::default()
                });
            }
            if let Some((_, st)) = &style_update {
                let _ = self.enqueue_collab_styles(self.sheet_idx, vec![(r, c, st.clone())]);
            }
            for e in &extra_edits {
                if let Some((_, st)) = &e.style {
                    let _ = self.enqueue_collab_styles(e.sheet, vec![(e.row, e.col, st.clone())]);
                }
            }
            if !is_cse {
                self.finish_post_mutation_effects(
                    &sheetcore::tx::RecalcScope::None, false, false, false, None,
                );
            }
            let key = (self.sheet_idx, r, c);
            let mut touched_keys = vec![key];
            touched_keys.extend(fill_keys.iter().map(|&(row,col)| (self.sheet_idx,row,col)));
            if is_cse && (cse_r1, cse_c1) != (r, c) {
                touched_keys.push((self.sheet_idx, cse_r1, cse_c1));
            }
            touched_keys.extend(extra_edits.iter().map(|e| (e.sheet, e.row, e.col)));
            self.set_repeat_action(RepeatAction::CommitText(ed.buf.clone()));
            if has_ext_formula {
                self.sync_external_links_after_formula_write();
            }
            self.editor.edit_picked_books.clear();
            // 与 `fast_recalc_cells_with_deadline` 共用同一份 8ms 帧预算：
            // - 离线非 CSE 编辑跳过广播前预求值，避免对同一公式种子重复求值两次（2×8ms）；
            // - 在线协作或 CSE 数组公式在广播前先更新增量依赖图（确保新建 `OFFSET`/`INDIRECT` 先登记到
            //   `runtime_refs`/`volatile_refs` 再记录动态监听，且下游不再二次 `update_dependency` 冲掉监听），
            //   按同一 deadline 预算先求种子值，再把剩余预算、`seeds_already_evaluated` 与 `deps_updated` 传给下游。
            let recalc_deadline =
                std::time::Instant::now() + sheetcore::formula::INTERACTIVE_FRAME_BUDGET;
            let pre_broadcast_eval = !self.doc.calc.manual_calc && (self.net.is_some() || is_cse);
            let mut deps_updated = false;
            let mut pre_eval_deps_ready = false;
            let seed_ok = if pre_broadcast_eval {
                let open_bg_loading_deps = self.tasks.open_rx.is_some()
                    && !self.doc.calc.deps_built
                    && !self.doc.collab.joined_doc
                    && !self.doc.collab.in_snapshot;
                if !open_bg_loading_deps
                    && !touched_keys.is_empty()
                    && touched_keys.len() <= 2_000
                {
                    self.flush_pending_dep_updates();
                    self.ensure_deps_ready_or_bg();
                    if self.doc.calc.deps_built {
                        crate::recalc_sched::update_dependencies_batch(self, &touched_keys);
                        deps_updated = true;
                    }
                }
                pre_eval_deps_ready = self.doc.calc.deps_built && self.doc.calc.pending_dep_updates.is_empty();
                sheetcore::formula::eval_formula_seeds_until_deadline(
                    &mut self.wb,
                    &touched_keys,
                    recalc_deadline,
                    pre_eval_deps_ready.then_some(&self.doc.calc.deps),
                )
            } else {
                true
            };
            let seeds_already_evaluated =
                pre_broadcast_eval && seed_ok && (!self.doc.calc.deps_built || pre_eval_deps_ready);
            if is_cse {
                // 自动计算先更新锚点和溢出归属。手动模式只登记依赖和待算标记。
                self.fast_recalc_cells_with_deadline(
                    &touched_keys,
                    recalc_deadline,
                    seeds_already_evaluated,
                    deps_updated,
                );
            }
            if self.doc.collab.peer.is_some() && self.net.is_some() {
                let array_keys = is_cse.then(|| cse_broadcast_keys(
                    &touched_keys, self.sheet_idx, (cse_r1, cse_c1, cse_r2, cse_c2),
                ));
                let _ = self.enqueue_collab_cell_ops(array_keys.as_deref().unwrap_or(&touched_keys));
                let arrays_synced = match before_arrays_canonical {
                    Some(before_arr) => {
                        self.sync_legacy_arrays_meta(
                            self.sheet_idx,
                            before_arr,
                            shared_cells_only,
                        )
                    }
                    None => true,
                };
                if shared_cells_only
                    && arrays_synced
                    && (self.wb.links.len() == link_count || self.external_links_covered_for_collab())
                {
                    let _ = self.certify_delegated_edit(true);
                }
            }
            self.release_lock();
            if table_grew { self.recalc_all_and_deps_adaptive(); }
            else if !is_cse {
                if seed_ok || self.wb.sheets.iter().map(|s| s.len()).sum::<usize>() <= 1_200 {
                    self.fast_recalc_cells_with_deadline(
                        &touched_keys,
                        recalc_deadline,
                        seeds_already_evaluated,
                        deps_updated,
                    );
                } else if self.doc.calc.deps_built
                    && !self.doc.calc.deps.requires_full_recalc()
                    && !self.tasks.needs_full
                {
                    if self.tasks.open_rx.is_some() {
                        self.doc.calc.open_edited_keys_overflow = true;
                    }
                    if !deps_updated {
                        crate::recalc_sched::update_dependencies_batch(self, &touched_keys);
                    }
                    self.tasks.dirty_recalc_seeds.extend(touched_keys.iter().copied());
                    self.wb.calc_pending = true;
                    crate::recalc_sched::record_concurrent_inputs(self, &touched_keys);
                } else {
                    if self.tasks.open_rx.is_some() {
                        self.doc.calc.open_edited_keys_overflow = true;
                    }
                    if self.doc.calc.deps_built && !deps_updated {
                        crate::recalc_sched::update_dependencies_batch(self, &touched_keys);
                    }
                    self.request_silent_bg_recalc();
                }
            }
            // 自动换行单元格输入/缩短/清空多行文本（或公式重算后得到多行/缩短文本）时同步自动行高，
            // 挂接到本次编辑的 Undo 条目以实现一步撤销，并避免同行未编辑格误撑高当前行。
            let (wr, wc) = if is_cse { (cse_r1, cse_c1) } else { (r, c) };
            let undo_id = self.undo.top_undo_id();
            let _ = self.sync_edited_cells_for_wrap(&[(wr, wc)], None, undo_id);
        }
        if wrote {
            self.clear_editing_session_status();
            if let Some((dr, dc)) = advance {
                self.advance_active(dr as i32, dc as i32);
            }
            if let Some((row, col)) = preview_example
                && self.flash_ghost_context_available()
                && !self.editor.last_flash_fill.as_ref().is_some_and(|session| {
                    session.target.sheet == self.sheet_idx && session.target.valid(self)
                        && session.columns().any(|s| s.dst_col == col && s.contains_row(row))
                })
            {
                self.editor.flash_ghost = crate::flash_ghost::Ghost::start(
                    &self.wb, crate::sheet_edit_target::SheetEditTarget::current(self, self.sel),
                    self.flash_stamp(), row, col,
                );
            }
        }
        wrote
    }

    fn flash_ghost_context_available(&self) -> bool {
        self.app.prefs.flash_fill_preview
            && self.editing.is_none()
            && self.editor.dv_alert.is_none()
            && self.interaction.dv_open.is_none()
            && self.editor.flash_job.is_none()
            && self.editor.flash_pending.is_none()
            && !self.chrome.dialog_modal
            && !self.chrome.keytips
            && !self.chrome.palette_open
            && self.dialogs.data.filter_popup.is_none()
            && self.interaction.ctx_menu.is_none()
            && self.doc.view.extra_sel.is_empty()
            && self.sel == self.sel_end
            && self.interaction.nav_rect.is_none()
            && self.interaction.selected_sheets.len() <= 1
            && matches!(
                self.interaction.canvas_focus(),
                crate::app_state::CanvasFocus::Grid
            )
            && self.interaction.fill_drag.is_none()
            && self.interaction.cell_move.is_none()
            && self.interaction.tb_inline_edit.is_none()
            && self.clipboard.format_painter.is_none()
            && !self.workspace.detached_canvas
            && !self.doc.view.show_formulas
    }

    pub(crate) fn clear_flash_ghost(&mut self) {
        self.editor.flash_ghost = None;
        if self.status == crate::flash_ghost::hint() {
            self.status.clear();
        }
    }

    pub(crate) fn flash_ghost_current(&self) -> bool {
        self.editor.flash_ghost.as_ref().is_some_and(|g| {
            self.flash_ghost_context_available()
                && g.target.sheet == self.sheet_idx
                && g.target.valid(self)
                && g.stamp == self.flash_stamp()
        })
    }

    /// Consume candidate keys before the navigation snapshot is taken. Preserve
    /// the IME text itself for the normal inline editor on the current cell.
    pub(crate) fn guard_flash_ghost_ime(&mut self, ctx: &egui::Context) {
        if !self.flash_ghost_current() || ctx.wants_keyboard_input() || ctx.is_context_menu_open() {
            return;
        }
        let ime = ctx.input_mut(|input| {
            if !input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_))
                )
            }) {
                return false;
            }
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: Key::Enter | Key::Escape | Key::Tab,
                        pressed: true,
                        ..
                    }
                )
            });
            true
        });
        if ime {
            self.clear_flash_ghost();
        }
    }

    pub(crate) fn handle_flash_ghost_key(&mut self, ctx: &egui::Context) -> bool {
        use crate::flash_ghost::KeyAction;
        let Some(ghost) = self.editor.flash_ghost.as_ref() else {
            return false;
        };
        if !self.flash_ghost_current() {
            self.clear_flash_ghost();
            return false;
        }
        let key = match crate::flash_ghost::key_action(ctx, ghost.shown) {
            KeyAction::Wait => return false,
            KeyAction::Dismiss => {
                self.clear_flash_ghost();
                return false;
            }
            KeyAction::Escape => Key::Escape,
            KeyAction::Accept => Key::Enter,
        };
        ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
        let ready = self
            .editor
            .flash_ghost
            .as_mut()
            .and_then(|g| g.ready.take());
        self.clear_flash_ghost();
        if key == Key::Enter
            && let Some((req, plan)) = ready
            && let Err(reason) = self.finish_flash_fill(req, Ok(plan))
        {
            self.status = reason;
        }
        true
    }

    /// 取消编辑：丢弃缓冲、交还租约，不碰模型、不记撤销、不改 dirty。
    /// Ctrl+Enter：把当前编辑缓冲一次性填满所有选中区域（含不连续多块选区），
    /// 公式相对活动单元格自动偏移，跳过筛选隐藏行，保持当前选区不变且合并为单步撤销。
    pub(crate) fn commit_edit_fill_selection(&mut self) -> bool {
        self.return_to_edit_origin();
        self.clear_formula_pick_state();
        self.editor.idle_ime_composing = false;
        self.editor.cse_pending = false;
        let force = std::mem::replace(&mut self.editor.dv_force_once, false);
        let Some(ed) = self.editing.take() else {
            return false;
        };
        let rects = self.visible_rects_for_filter(&self.sel_rects());
        let mut total_area = 0u64;
        for &(r1, c1, r2, c2) in &rects {
            if let Err(msg) = crate::doc_io::xls_bounds_guard::check_rect_target(
                &self.wb,
                (r1, c1, r2, c2),
                "批量填充输入",
            ) {
                self.status = msg.clone();
                self.doc.load.push_notice(
                    crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
                );
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            total_area = total_area.saturating_add(u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1));
            if total_area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
                self.status = "Ctrl+Enter 选区过大（超过 50 万格）".into();
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
        }
        let mut keys: Vec<(u32, u32)> = Vec::with_capacity(total_area as usize);
        for &(r1, c1, r2, c2) in &rects {
            keys.extend(sheetcore::undo::rect_keys(r1, c1, r2, c2));
        }
        if !keys.windows(2).all(|w| w[0] < w[1]) {
            keys.sort_unstable();
            keys.dedup();
        }
        let compute_bbox = |ks: &[(u32, u32)]| -> (u32, u32, u32, u32) {
            let mut min_r = u32::MAX;
            let mut min_c = u32::MAX;
            let mut max_r = 0u32;
            let mut max_c = 0u32;
            for &(r, c) in ks {
                min_r = min_r.min(r);
                min_c = min_c.min(c);
                max_r = max_r.max(r);
                max_c = max_c.max(c);
            }
            (min_r, min_c, max_r, max_c)
        };
        let mut keys_bbox = compute_bbox(&keys);
        // 排除合并区域内的非左上角隐藏格，避免污染合并被遮盖单元格；
        // 先用选区包围盒粗筛合并清单，无重叠时跳过全部 O(N log M) 单格查表。
        {
            let sh = self.wb.sheet(self.sheet_idx);
            if !sh.merges.is_empty() && !keys.is_empty() {
                let (min_r, min_c, max_r, max_c) = keys_bbox;
                let any_merge_overlap = sh.merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
                    mr1 <= max_r && mr2 >= min_r && mc1 <= max_c && mc2 >= min_c
                });
                if any_merge_overlap {
                    let before_len = keys.len();
                    keys.retain(|&(r, c)| match sh.merges.at(r, c) {
                        Some((mr1, mc1, _, _)) => (r, c) == (mr1, mc1),
                        None => true,
                    });
                    if keys.len() != before_len && !keys.is_empty() {
                        keys_bbox = compute_bbox(&keys);
                    }
                }
            }
        }
        if keys.is_empty() {
            self.release_lock();
            return false;
        }
        let (ar, ac) = self.sel;
        let si = self.sheet_idx;
        let anchor_is_text = self
            .wb
            .styles
            .get(self.wb.sheet(si).style_of(ar, ac))
            .format
            .trim()
            == "@";
        let balanced_buf;
        let effective_buf: &str = if !anchor_is_text && ed.buf.starts_with('=') {
            balanced_buf = auto_close_formula_parens(&ed.buf);
            &balanced_buf
        } else {
            &ed.buf
        };
        let normalized_formula = if anchor_is_text {
            None
        } else {
            self.formula_input_at(ar, ac, effective_buf)
        };
        if !self.picked_sources_ready(normalized_formula.as_deref(), keys.len() > 1) {
            self.editing = Some(ed);
            self.restore_edit_origin_markers();
            return false;
        }
        let anchor_style = self.wb.styles.get(self.wb.sheet(si).style_of(ar, ac)).clone();
        let fill_runs = normalized_formula.is_none().then(|| ed.resolved_runs(&ed.buf, &anchor_style)).flatten();
        let source = self.wb.sheet(si);
        let possible_rich = fill_runs.is_some()
            || (!source.rich.is_empty() && keys.iter().any(|key| source.rich.contains_key(key)));
        let multiline = ed.buf.contains('\n');
        let plan_literal = |app: &Self, r, c| {
            let (mut val, mut st_upd) = app.plan_input_for_cell(si, r, c, &ed.buf);
            if fill_runs.is_some() && !matches!(val, Value::Text(_)) {
                val = Value::Text(ed.buf.as_str().into());
                st_upd = None;
            }
            if multiline {
                let sid = app.wb.sheet(si).style_of(r, c);
                let (mut st, quote) = st_upd.clone().unwrap_or_else(|| {
                    (app.wb.styles.get(sid).clone(), app.wb.styles.quote_of(sid))
                });
                if !st.wrap {
                    st.wrap = true;
                    st_upd = Some((st, quote));
                }
            }
            if app.wb.precision_as_displayed
                && let Value::Number(n) = &mut val
            {
                let sid = app.wb.sheet(si).style_of(r, c);
                let fmt = st_upd.as_ref().map_or_else(
                    || app.wb.styles.get(sid).format.as_str(),
                    |(style, _)| style.format.as_str(),
                );
                *n = sheetcore::style::displayed_precision(*n, fmt);
            }
            (val, st_upd)
        };
        let parse_literal = |app: &mut Self, r, c| {
            let (value, st) = plan_literal(app, r, c);
            let update = st.map(|(style, quote)| {
                (app.wb.styles.intern_with_quote(style.clone(), quote), style)
            });
            (value, update)
        };
        // 富文本分支不经过 CellBatchIntent。用同一份输入解析预演实际格式变化，
        // 在数据验证、登记外部链接或写入任一目标前统一检查整组选区。
        let mut access = crate::tx_exec::AccessRequirements::for_sheet(si);
        access.content_cells = keys;
        access.format_cells = ed.rich_format_changed;
        if possible_rich && !access.format_cells && source.protection.as_ref()
            .is_some_and(|p| p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells))
        {
            let original_styles = self.wb.styles.clone();
            access.format_cells = access.content_cells.iter().any(|&(r, c)| {
                let sid = self.wb.sheet(si).style_of(r, c);
                if normalized_formula.is_some() && self.wb.styles.get(sid).format.trim() != "@" {
                    return self.wb.sheet(si).rich.contains_key(&(r, c));
                }
                let (value, style) = parse_literal(self, r, c);
                let runs = match value {
                    Value::Text(t) if fill_runs.is_some() => {
                        let dst_st = style
                            .as_ref()
                            .map(|(_, s)| s)
                            .unwrap_or_else(|| self.wb.styles.get(self.wb.sheet(si).style_of(r, c)));
                        ed.resolved_runs(&t, dst_st)
                    }
                    _ => None,
                };
                style.is_some() || self.wb.sheet(si).rich.get(&(r, c)) != runs.as_ref()
            });
            self.wb.styles = original_styles;
        }
        if self.preflight_access(&access, "批量填充选区").is_err() {
            self.editing = Some(ed);
            self.restore_edit_origin_markers();
            return false;
        }
        let keys = access.content_cells;
        // 批量填充数据验证：
        // 1) 在写时复制预览工作簿上先一次性写入整批目标格并求值（覆盖组内互相引用的链式公式，如 B2=B1+1、B3=B2+1）；
        // 2) 停止型规则拥有最高优先级，即使 `force == true`（确认了其他格警告）也绝不允许绕过任何格的停止型校验。
        let (mut dv_targets, dv_index): (Vec<(u32, u32)>, Option<sheetcore::dv::DvIndex>) =
            if self.wb.sheet(si).dv.is_empty() {
                (Vec::new(), None)
            } else {
                let dv_list = &self.wb.sheet(si).dv;
                let (min_r, min_c, max_r, max_c) = keys_bbox;
                let any_overlap = dv_list.iter().any(|d| {
                    d.ranges.iter().any(|&(a, b, c2, d2)| {
                        let (ra1, ra2) = (a.min(c2), a.max(c2));
                        let (ca1, ca2) = (b.min(d2), b.max(d2));
                        ra1 <= max_r && ra2 >= min_r && ca1 <= max_c && ca2 >= min_c
                    })
                });
                if !any_overlap {
                    (Vec::new(), None)
                } else {
                    let dv_index = sheetcore::dv::DvIndex::new(dv_list);
                    let targets = keys
                        .iter()
                        .copied()
                        .filter(|&(r, c)| dv_index.find(dv_list, r, c).is_some())
                        .collect();
                    (targets, Some(dv_index))
                }
            };
        // Fast no-clone DV path:
        // 1) Literal fill: skip cloning the whole workbook whenever every matched DV rule needs no
        //    formula eval and any List rule's source is guaranteed independent of `keys`.
        // 2) Formula fill: skip cloning when matched DV rules need no formula eval, List sources are
        //    independent of `keys`, and the formula AST only reads static non-formula cells outside `keys`
        //    (no intra-batch chain dependency like B2=B1+1, B3=B2+1).
        if !dv_targets.is_empty()
            && let Some(dv_index) = dv_index.as_ref()
        {
            let dv_list = &self.wb.sheet(si).dv;
            let auto_format = normalized_formula.is_none()
                && fill_runs.is_none()
                && sheetcore::input_parse::parse_cell_input(&ed.buf, "", self.wb.date_system)
                    .auto_format.is_some();
            let rules_safe_no_clone = !self.wb.precision_as_displayed && dv_targets.iter().all(|&(r, c)| {
                dv_index.find(dv_list, r, c).is_none_or(|dv| {
                    !dv.needs_formula_eval(self.wb.date_system)
                        && (dv.kind != sheetcore::dv::DvKind::List
                            || !auto_format && dv_list_source_independent_of_keys(
                                &self.wb, si, dv, &keys, keys_bbox,
                            ))
                })
            });
            if rules_safe_no_clone && normalized_formula.is_none() {
                let mut seen_rule_fmt: std::collections::HashSet<(usize, u16)> =
                    std::collections::HashSet::new();
                let mut first_alert: Option<DvAlert> = None;
                let mut status_note: Option<String> = None;
                let mut rejected_msg: Option<String> = None;
                for &(r, c) in &dv_targets {
                    let Some(dv_id) = dv_index.find_idx(r, c) else {
                        continue;
                    };
                    let sid = self.wb.sheet(si).style_of(r, c);
                    if !seen_rule_fmt.insert((dv_id, sid)) {
                        continue;
                    }
                    let existing_fmt = &self.wb.styles.get(sid).format;
                    let parsed = sheetcore::input_parse::parse_cell_input(
                        &ed.buf,
                        existing_fmt,
                        self.wb.date_system,
                    );
                    let probe = if fill_runs.is_some() && !matches!(parsed.value, Value::Text(_)) {
                        Value::Text(ed.buf.as_str().into())
                    } else {
                        parsed.value
                    };
                    if let Err((rejected, pending_alert)) = Self::check_matched_dv_for_cell_in(
                        &self.wb,
                        si,
                        &dv_list[dv_id],
                        r,
                        c,
                        &ed.buf,
                        true,
                        Some(probe),
                        &mut status_note,
                    ) {
                        if let Some(msg) = rejected {
                            rejected_msg = Some(msg);
                            break;
                        }
                        if !force && first_alert.is_none() {
                            if let Some(mut alert) = pending_alert {
                                alert.buf = ed.buf.clone();
                                first_alert = Some(alert);
                            }
                        }
                    }
                }
                if let Some(msg) = rejected_msg {
                    self.status = msg.clone();
                    let mut again = ed;
                    again.dv_error = Some(msg);
                    again.focus_requested = true;
                    self.editing = Some(again);
                    self.restore_edit_origin_markers();
                    return false;
                }
                if let Some(note) = status_note {
                    self.status = note;
                }
                if let Some(mut alert) = first_alert {
                    alert.draft = Some(ed);
                    self.defer_validation(alert);
                    self.editing = None;
                    return false;
                }
                dv_targets.clear();
            } else if rules_safe_no_clone
                && let Some(base_fml) = normalized_formula.as_deref()
                && let Some(base_ast) = parse_independent_fill_formula_ast(
                    &self.wb,
                    si,
                    base_fml,
                    (ar, ac),
                    &dv_targets,
                    &keys,
                    keys_bbox,
                )
            {
                let mut calc = sheetcore::formula::Calc::new(&self.wb);
                let mut first_alert: Option<DvAlert> = None;
                let mut status_note: Option<String> = None;
                let mut rejected_msg: Option<String> = None;
                let mut fast_completed = true;
                for &(r, c) in &dv_targets {
                    let Some(dv_id) = dv_index.find_idx(r, c) else {
                        continue;
                    };
                    let sid = self.wb.sheet(si).style_of(r, c);
                    let existing_fmt = &self.wb.styles.get(sid).format;
                    let probe = if existing_fmt.trim() == "@" {
                        let parsed = sheetcore::input_parse::parse_cell_input(
                            &ed.buf,
                            existing_fmt,
                            self.wb.date_system,
                        );
                        if fill_runs.is_some() && !matches!(parsed.value, Value::Text(_)) {
                            Value::Text(ed.buf.as_str().into())
                        } else {
                            parsed.value
                        }
                    } else {
                        let dr = i64::from(r) - i64::from(ar);
                        let dc = i64::from(c) - i64::from(ac);
                        let shifted = if dr == 0 && dc == 0 {
                            base_ast.clone()
                        } else {
                            shift_formula_node(&base_ast, dr, dc)
                        };
                        let Some(val) = fvalue_to_scalar_dv_probe(calc.eval_node_at(&shifted, si, (r, c))) else {
                            fast_completed = false;
                            break;
                        };
                        val
                    };
                    if let Err((rejected, pending_alert)) = Self::check_matched_dv_for_cell_in(
                        &self.wb,
                        si,
                        &dv_list[dv_id],
                        r,
                        c,
                        &ed.buf,
                        true,
                        Some(probe),
                        &mut status_note,
                    ) {
                        if let Some(msg) = rejected {
                            rejected_msg = Some(msg);
                            break;
                        }
                        if !force && first_alert.is_none() {
                            if let Some(mut alert) = pending_alert {
                                alert.buf = ed.buf.clone();
                                first_alert = Some(alert);
                            }
                        }
                    }
                }
                drop(calc);
                if fast_completed {
                    if let Some(msg) = rejected_msg {
                        self.status = msg.clone();
                        let mut again = ed;
                        again.dv_error = Some(msg);
                        again.focus_requested = true;
                        self.editing = Some(again);
                        self.restore_edit_origin_markers();
                        return false;
                    }
                    if let Some(note) = status_note {
                        self.status = note;
                    }
                    if let Some(mut alert) = first_alert {
                        alert.draft = Some(ed);
                        self.defer_validation(alert);
                        self.editing = None;
                        return false;
                    }
                    dv_targets.clear();
                }
            }
        }
        if !dv_targets.is_empty() {
            let mut preview_wb = self.wb.clone();
            let mut preview_formulas = sheetcore::refs::FillFormulas::default();
            use sheetcore::tx::{CellBatchIntent, CellWrite, WorkbookTx};
            let mut writes = Vec::with_capacity(keys.len());
            let mut preview_inputs: std::collections::HashMap<(u32, u32), String> =
                std::collections::HashMap::with_capacity(dv_targets.len());
            let dv_target_set: std::collections::HashSet<(u32, u32)> =
                dv_targets.iter().copied().collect();
            for &(r, c) in &keys {
                let sid = preview_wb.sheet(si).style_of(r, c);
                let existing_fmt = preview_wb.styles.get(sid).format.clone();
                let cell_is_text = existing_fmt.trim() == "@";
                if let Some(base) = normalized_formula.as_deref()
                    && !cell_is_text
                {
                    let dr = i64::from(r) - i64::from(ar);
                    let dc = i64::from(c) - i64::from(ac);
                    let ftxt = if dr == 0 && dc == 0 {
                        base.to_string()
                    } else {
                        preview_formulas.translate(base, dr, dc)
                    };
                    if dv_target_set.contains(&(r, c)) {
                        preview_inputs.insert((r, c), ftxt.clone());
                    }
                    writes.push(CellWrite::cell(
                        r,
                        c,
                        Cell {
                            value: Value::Empty,
                            formula: Some(ftxt.into()),
                        },
                    ));
                } else {
                    let (value, style) = plan_literal(self, r, c);
                    let mut write = CellWrite::cell(
                        r,
                        c,
                        Cell {
                            value,
                            formula: None,
                        },
                    );
                    write.style =
                        style.map(|(st, quote)| preview_wb.styles.intern_with_quote(st, quote));
                    writes.push(write);
                }
            }
            let mut seen = std::collections::HashSet::new();
            let rules = &self.wb.sheet(si).dv;
            let refresh_sources = dv_targets.iter().any(|&(r, c)| {
                let Some(id) = dv_index.as_ref().and_then(|idx| idx.find_idx(r, c)) else {
                    return false;
                };
                let dv = &rules[id];
                dv.kind == sheetcore::dv::DvKind::List
                    && seen.insert(id)
                    && list_requires_refresh(&self.wb, si, &dv.f1)
            });
            let cells: usize = preview_wb.sheets.iter().map(|s| s.len()).sum();
            let budget = (cells.saturating_add(keys.len()) > 4_096)
                .then_some(std::time::Duration::from_millis(50));
            let preview_wb = match WorkbookTx::preview_cell_batches_bounded(
                preview_wb,
                vec![CellBatchIntent::new(si, writes)],
                (si, ar, ac),
                refresh_sources,
                budget,
            ) {
                Ok(Some(book)) => book,
                incomplete => {
                    let msg = incomplete
                        .err()
                        .map_or(
                            "验证计算尚未完成，未填充。请缩小选区后重试。",
                            |err| err.message(),
                        )
                        .to_owned();
                    self.status = msg.clone();
                    let mut again = ed;
                    again.dv_error = Some(msg);
                    again.focus_requested = true;
                    self.editing = Some(again);
                    self.restore_edit_origin_markers();
                    return false;
                }
            };
            let mut first_alert: Option<DvAlert> = None;
            let mut status_note: Option<String> = None;
            let mut rejected_msg: Option<String> = None;
            for &(r, c) in &dv_targets {
                let cell_input = preview_inputs
                    .get(&(r, c))
                    .map(String::as_str)
                    .unwrap_or(ed.buf.as_str());
                let probe = preview_wb.sheet(si).value(r, c);
                if let Err((rejected, pending_alert)) = Self::check_dv_for_cell_in(
                    &preview_wb,
                    si,
                    r,
                    c,
                    cell_input,
                    true,
                    Some(probe),
                    &mut status_note,
                ) {
                    if let Some(msg) = rejected {
                        rejected_msg = Some(msg);
                        break;
                    }
                    if !force && first_alert.is_none() {
                        if let Some(mut alert) = pending_alert {
                            // 确认弹窗后会用 alert.buf 重跑整块填充，必须保留原始锚点缓冲 ed.buf
                            alert.buf = ed.buf.clone();
                            first_alert = Some(alert);
                        }
                    }
                }
            }
            crate::drop_large_workbook_and_collect(preview_wb);
            if let Some(msg) = rejected_msg {
                self.status = msg.clone();
                let mut again = ed;
                again.dv_error = Some(msg);
                again.focus_requested = true;
                self.editing = Some(again);
                self.restore_edit_origin_markers();
                return false;
            }
            if let Some(note) = status_note {
                self.status = note;
            }
            if let Some(mut alert) = first_alert {
                alert.draft = Some(ed);
                self.defer_validation(alert);
                self.editing = None;
                return false;
            }
        }
        let before_rich = possible_rich.then(|| self.wb.sheet(si).clone());
        let mut room_original = self.room_paste_original(possible_rich);
        let mut rich_changes = Vec::new();
        let is_formula = normalized_formula.is_some();
        let mut has_ext_formula = false;
        let mut pending_ext_formula: Option<String> = None;
        let mut base_formula = if let Some(text) = normalized_formula {
            if sheetcore::xlinks::is_external_formula(&text) {
                has_ext_formula = true;
                pending_ext_formula = Some(text.clone());
                self.raw_edited_formula(&text)
            } else {
                text
            }
        } else {
            String::new()
        };
        let mut formulas = sheetcore::refs::FillFormulas::default();
        if !possible_rich {
            let any_text_fmt_style = if is_formula {
                let sh_ref = self.wb.sheet(si);
                if sh_ref.styles.is_empty()
                    && sh_ref.row_styles.is_empty()
                    && sh_ref.col_styles.is_empty()
                {
                    self.wb.styles.get(0).format.trim() == "@"
                } else {
                    (0..self.wb.styles.len())
                        .any(|id| self.wb.styles.get(id as u16).format.trim() == "@")
                }
            } else {
                false
            };
            let before_ext_links = if let Some(ext_text) = pending_ext_formula.take() {
                // Validate bounds, preflight, protection, locks, and batch constraints BEFORE
                // registering external workbooks so rejected fills never pollute `wb.links`
                // or broadcast `SheetMetaKind::ExternalLinks`.
                let mut probe_cache = sheetcore::refs::FillFormulas::default();
                let mut probe_writes = Vec::with_capacity(keys.len());
                for &(r, c) in &keys {
                    let cell_is_text = any_text_fmt_style
                        && self
                            .wb
                            .styles
                            .get(self.wb.sheet(si).style_of(r, c))
                            .format
                            .trim()
                            == "@";
                    if !cell_is_text {
                        let dr = i64::from(r) - i64::from(ar);
                        let dc = i64::from(c) - i64::from(ac);
                        let ftxt = if dr == 0 && dc == 0 {
                            base_formula.clone()
                        } else {
                            probe_cache.translate(&base_formula, dr, dc)
                        };
                        let formula_arc: std::sync::Arc<str> = ftxt.into();
                        let cell = Cell {
                            value: Value::Text(formula_arc.clone().into()),
                            formula: Some(formula_arc),
                        };
                        probe_writes.push(sheetcore::tx::CellWrite::cell(r, c, cell));
                    } else {
                        probe_writes.push(sheetcore::tx::CellWrite::cell(
                            r,
                            c,
                            Cell {
                                value: Value::Text(ed.buf.as_str().into()),
                                formula: None,
                            },
                        ));
                    }
                }
                if self
                    .prepare_cell_batch_tx(
                        sheetcore::tx::CellBatchIntent {
                            sheet: si,
                            writes: probe_writes,
                        },
                        "批量填充选区",
                        None,
                    )
                    .is_err()
                {
                    self.editing = Some(ed);
                    self.restore_edit_origin_markers();
                    return false;
                }
                let snap = self.link_registration_snapshot();
                let _ = self.register_external_books_for_formula(&ext_text);
                base_formula = self.raw_edited_formula(&ext_text);
                Some(snap)
            } else {
                None
            };
            if is_formula {
                self.note_committed_formula_fns(&base_formula);
            }
            let mut writes = Vec::with_capacity(keys.len());
            for &(r, c) in &keys {
                let cell_is_text = any_text_fmt_style
                    && self
                        .wb
                        .styles
                        .get(self.wb.sheet(si).style_of(r, c))
                        .format
                        .trim()
                        == "@";
                if is_formula && !cell_is_text {
                    let dr = i64::from(r) - i64::from(ar);
                    let dc = i64::from(c) - i64::from(ac);
                    let ftxt = if dr == 0 && dc == 0 {
                        base_formula.clone()
                    } else {
                        formulas.translate(&base_formula, dr, dc)
                    };
                    let formula_arc: std::sync::Arc<str> = ftxt.into();
                    let cell = Cell {
                        value: Value::Text(formula_arc.clone().into()),
                        formula: Some(formula_arc),
                    };
                    writes.push(sheetcore::tx::CellWrite::cell(r, c, cell));
                } else {
                    let (val, st_upd) = parse_literal(self, r, c);
                    writes.push(sheetcore::tx::CellWrite {
                        row: r,
                        col: c,
                        cell: Some(Cell { value: val, formula: None }),
                        style: st_upd.map(|(sid, _)| sid),
                    });
                }
            }
            let intent = sheetcore::tx::CellBatchIntent { sheet: si, writes };
            if self
                .execute_cell_batch_tx_opts(
                    intent,
                    Some("批量填充选区".into()),
                    (si, ar, ac),
                    false,
                    true,
                )
                .is_err()
            {
                if let Some(before) = before_ext_links {
                    self.revert_link_registration(before);
                }
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            let undo_id = self.undo.top_undo_id();
            let _ = self.sync_edited_cells_for_wrap(&keys, None, undo_id);
            self.caches.cf_inputs.grid.mark_cells_dirty(keys.iter().copied());
            self.set_repeat_action(RepeatAction::CommitFillSelection(ed.buf.clone()));
            if has_ext_formula {
                self.sync_external_links_after_formula_write();
            }
            self.editor.edit_picked_books.clear();
            self.release_lock();
            self.status = format!("已按 Ctrl+Enter 填满 {} 个单元格", keys.len());
            return true;
        }
        if room_original.is_some() && (self.net.is_none() || self.doc.collab.room_lost) {
            self.status = "协作会话已关闭，已保留输入".into();
            self.editing = Some(ed);
            self.restore_edit_origin_markers();
            return false;
        }
        let before_ext_links = if let Some(ext_text) = pending_ext_formula.take() {
            let snap = self.link_registration_snapshot();
            let _ = self.register_external_books_for_formula(&ext_text);
            base_formula = self.raw_edited_formula(&ext_text);
            // Links travel apart from the cell patch, which restores this copy while it waits.
            if let Some(original) = &mut room_original {
                (original.links, original.links_removed) = self.wb.capture_external_links();
            }
            Some(snap)
        } else {
            None
        };
        if is_formula {
            self.note_committed_formula_fns(&base_formula);
        }
        let txn = self.txn_begin(&keys);
        let mut touched = Vec::with_capacity(keys.len());
        let mut style_wire: Vec<(u32, u32, sheetcore::style::CellStyle)> = Vec::new();
        for &(r, c) in &keys {
            let cell_is_text = self
                .wb
                .styles
                .get(self.wb.sheet(si).style_of(r, c))
                .format
                .trim()
                == "@";
            if is_formula && !cell_is_text {
                let dr = i64::from(r) - i64::from(ar);
                let dc = i64::from(c) - i64::from(ac);
                let ftxt = if dr == 0 && dc == 0 {
                    base_formula.clone()
                } else {
                    formulas.translate(&base_formula, dr, dc)
                };
                let cell = Cell {
                    value: Value::Text(ftxt.as_str().into()),
                    formula: Some(ftxt.as_str().into()),
                };
                self.wb.sheet_mut(si).set(r, c, cell);
            } else {
                let (val, st_upd) = parse_literal(self, r, c);
                self.wb.sheet_mut(si).set(r, c, Cell { value: val, formula: None });
                if let Some((sid, st)) = st_upd {
                    self.wb.sheet_mut(si).set_style(r, c, sid);
                    style_wire.push((r, c, st));
                }
            }
            if let Some(before) = &before_rich {
                let dst_style = self.wb.styles.get(self.wb.sheet(si).style_of(r, c)).clone();
                let sh = self.wb.sheet_mut(si);
                let previous = before.rich.get(&(r,c));
                let cell = sh.authored_input(r, c).map(|v| v.into_owned()).unwrap_or_default();
                let after_runs = match &cell.value {
                    Value::Text(t) if cell.formula.is_none() && fill_runs.is_some() => ed.resolved_runs(t, &dst_style),
                    _ => None,
                };
                if previous != after_runs.as_ref() {
                    if let Some(runs) = &after_runs { sh.rich.insert((r,c),runs.clone()); }
                    else { sh.rich.remove(&(r,c)); }
                    sh.rich_dirty = true;
                    sh.bump_display_style_revision();
                    rich_changes.push(sheetcore::tx::CellRichDelta {
                        sheet:si,row:r,col:c,before_cell:before.authored_input(r, c).map(|v| v.into_owned()).unwrap_or_default(),
                        after_cell:cell,before_runs:previous.cloned(),after_runs,
                    });
                }
            }
            touched.push((si, r, c));
        }
        if let Some(original) = room_original && !rich_changes.is_empty() {
            if !self.submit_room_paste(original, false, true) {
                if let Some(before) = before_ext_links {
                    self.revert_link_registration(before);
                }
                self.editing = Some(ed);
                self.restore_edit_origin_markers();
                return false;
            }
            self.release_lock();
            self.clear_editing_session_status();
            return true;
        }
        let _ = &mut base_formula;
        let link_count = self.wb.links.len();
        let delegated_eligible = self.tasks.saving.is_none()
            && self.room_gets_edit(false)
            && self.only_shared_or_pending_outbox_edits();
        let rich_changes_empty = rich_changes.is_empty();
        self.caches.cf_inputs.grid.mark_cells_dirty(keys.iter().copied());
        if rich_changes_empty {
            self.txn_end("批量填充选区", txn);
        } else {
            self.wb.sheet_mut(si).bump_display_style_revision();
            let deltas = sheetcore::undo::finish(txn,self.wb.sheet(si));
            self.record_rich_edit("批量填充选区",deltas,rich_changes);
        }
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.set_repeat_action(RepeatAction::CommitFillSelection(ed.buf.clone()));
        self.tasks.last_edit = Some(std::time::Instant::now());
        if !style_wire.is_empty() {
            let _ = self.enqueue_collab_styles(si, style_wire);
        }
        if has_ext_formula {
            self.sync_external_links_after_formula_write();
        }
        self.editor.edit_picked_books.clear();
        self.release_lock();
        self.recalc_and_broadcast(&touched);
        if delegated_eligible
            && rich_changes_empty
            && (self.wb.links.len() == link_count || self.external_links_covered_for_collab())
        {
            let _ = self.certify_delegated_edit(!touched.is_empty());
        }
        let undo_id = self.undo.top_undo_id();
        let _ = self.sync_edited_cells_for_wrap(&keys, None, undo_id);
        self.status = format!("已按 Ctrl+Enter 填满 {} 个单元格", keys.len());
        true
    }

    fn clear_editing_session_status(&mut self) {
        if is_editing_session_status(&self.status) {
            self.status.clear();
        }
    }

    pub(crate) fn cancel_edit(&mut self) {
        self.return_to_edit_origin();
        self.editing = None;
        self.editor.idle_ime_composing = false;
        self.editor.cse_pending = false;
        self.editor.edit_picked_books.clear();
        self.clear_formula_pick_state();
        self.release_lock();
        self.clear_editing_session_status();
    }

    /// UI-11.6：把视图切回编辑会话所属的工作簿、工作表与原格（跨工作簿/跨表取引用后提交/取消时用）。
    pub(crate) fn return_to_edit_origin(&mut self) {
        if let Some(origin_uid) = self.editor.edit_doc_uid
            && origin_uid != self.doc_uid
            && let Some(ti) = self.find_tab_by_uid(origin_uid)
        {
            let _ = self.swap_active_tab_preserving_edit(ti);
        }
        if let Some(es) = self.editor.edit_sheet {
            if es != self.sheet_idx && es < self.wb.sheets.len() {
                self.remember_sheet_view();
                self.load_sheet_view(es);
            }
        }
        if let Some(sel) = self.editor.edit_sel {
            self.sel = sel;
        }
        self.editor.edit_doc_uid = None;
        self.editor.edit_sheet = None;
        self.editor.edit_sel = None;
        self.editor.edit_origin_locks = None;
    }

    /// 打开一个新文档时把编辑态清干净
    pub(crate) fn reset_editor_state(&mut self) {
        self.clear_transient_state_on_doc_switch(false);
        self.invalidate_caches_on_doc_switch();
        self.clear_cancelled_offline_drafts();
        self.reset_struct_history();
        if self
            .doc.load.notice
            .as_ref()
            .is_some_and(|n| n.target_doc_uid == Some(self.doc_uid))
        {
            self.doc.load.notice = None;
        }
        // 无界面验收：SC_SEL/SC_SEL2 给定了选区就保留（否则打开文件后会被清掉）。
        // 格式是「行,列」（0 起），和别处的钩子一致。
        let rc = |name: &str| -> Option<(u32, u32)> {
            let v = std::env::var(name).ok()?;
            let (a, b) = v.split_once(',')?;
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
        };
        let requested_sel = rc("SC_SEL");
        self.probes.reveal_probe_selection = requested_sel.is_some() && std::env::var("SC_SCROLL_Y").is_err();
        let sel = requested_sel.unwrap_or((0, 0));
        self.sel = sel;
        self.sel_end = rc("SC_SEL2").unwrap_or(sel);
        self.doc.view.extra_sel.clear();
        self.doc.view.bump_extra_sel_rev();
        self.sheet_idx = 0;
        self.doc.view.scroll = Vec2::ZERO;
        self.cancel_edit();
        self.workspace.confirm_close_target = None;
        self.doc_gen = 0;
        self.doc.calc.last_seen_coord_epoch = 0;
        self.undo = sheetcore::undo::UndoStack::new();
        self.doc.audit.audit_state = audit_ui::DocAuditState::new_for_blank(&self.wb);
        self.set_deps(sheetcore::formula::deps::Deps::empty().into());
        self.doc.calc.deps_built = true;
        self.doc.calc.bg_deps_rx = None;
        if let Some(c) = self.doc.calc.bg_recalc_cancel.take() {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.doc.calc.bg_recalc_rx = None;
        self.doc.calc.bg_recalc_concurrent_edits.clear();
        self.doc.calc.bg_recalc_first_dirty = None;
        self.doc.calc.deps_pending = false;
    }
}

/// 判断状态栏文案是否为当前编辑会话产生的临时「正在编辑 <单元格>」提示
/// （不包含协同占用提示「<用户名> 正在编辑 <单元格>，请稍后」或真实错误/结果消息）。
pub(crate) fn is_editing_session_status(status: &str) -> bool {
    status.starts_with("正在编辑 ")
}

/// 判断有序单元格列表 `keys` 与矩形 `(r1, c1, r2, c2)` 是否存在交集（先包围盒 O(1) 排除，再二分行段扫描）。
fn keys_overlap_rect(
    keys: &[(u32, u32)],
    keys_bbox: (u32, u32, u32, u32),
    rect: (u32, u32, u32, u32),
) -> bool {
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    let (min_r, min_c, max_r, max_c) = keys_bbox;
    if keys.is_empty() || r1 > max_r || r2 < min_r || c1 > max_c || c2 < min_c {
        return false;
    }
    let start = keys.partition_point(|&(r, _)| r < r1);
    for &(r, c) in &keys[start..] {
        if r > r2 {
            break;
        }
        if c >= c1 && c <= c2 {
            return true;
        }
    }
    false
}

/// 确认目标矩形在只读工作表内不包含任何公式格（排除经由第三方公式传递依赖 `keys` 的隐式耦合）。
fn sheet_rect_has_no_formulas(
    sh: &sheetcore::Sheet,
    rect: (u32, u32, u32, u32),
) -> bool {
    if !sh.spilled.is_empty() || !sh.arrays.is_empty() {
        return false;
    }
    if sh.formula_cells().next().is_none() {
        return true;
    }
    let mut visited = 0usize;
    for (_, cell) in sh.iter_rect_views(rect) {
        if cell.formula().is_some() {
            return false;
        }
        visited += 1;
        if visited > 8_192 {
            return false;
        }
    }
    true
}

/// 仅接受纯静态单元格/区域引用（如 `=$F$1:$F$10`、`=Sheet2!$A$1:$A$5`），不含函数或相对偏移；
/// 任何复杂表达式或未知工作表一律返回 `None` 回退全量 `preview_wb`。
fn parse_static_dv_list_range(
    wb: &Workbook,
    sheet_idx: usize,
    raw: &str,
) -> Option<(usize, (u32, u32, u32, u32))> {
    let mut t = raw.trim();
    if let Some(rest) = t.strip_prefix('=') {
        t = rest.trim();
    }
    if t.is_empty() || t.bytes().any(|b| matches!(b, b'(' | b')' | b',' | b'+' | b'-' | b'*' | b'/')) {
        return None;
    }
    let (target_si, range_part) = if let Some((head, tail)) = t.rsplit_once('!') {
        let h = head.trim();
        let unquoted = if let Some(inner) = h.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            inner.replace("''", "'")
        } else {
            h.to_owned()
        };
        let si = wb
            .sheets
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(&unquoted))?;
        (si, tail.trim())
    } else {
        (sheet_idx, t)
    };
    let parse_abs_cell = |tok: &str| -> Option<(u32, u32)> {
        let mut s = tok.trim();
        // 要求行列均带 `$` 绝对锁定（或不含相对偏移），避免按单元格位置变化。
        if !s.starts_with('$') {
            return None;
        }
        s = &s[1..];
        let col_end = s.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if col_end == 0 {
            return None;
        }
        let col_str = &s[..col_end];
        let rest = &s[col_end..];
        let row_str = rest.strip_prefix('$')?;
        if row_str.is_empty() || !row_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut col = 0u32;
        for b in col_str.bytes() {
            col = col.checked_mul(26)?.checked_add(u32::from(b.to_ascii_uppercase() - b'A' + 1))?;
        }
        let row = row_str.parse::<u32>().ok()?;
        let c = col.checked_sub(1)?;
        let r = row.checked_sub(1)?;
        (r <= 1_048_575 && c <= 16_383).then_some((r, c))
    };
    let (a, b) = match range_part.split_once(':') {
        Some((x, y)) => (parse_abs_cell(x)?, parse_abs_cell(y)?),
        None => {
            let p = parse_abs_cell(range_part)?;
            (p, p)
        }
    };
    Some((target_si, (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))))
}

/// Only whole, absolute, formula-free list ranges can use the proposed cells
/// without recalculating the list's source. Call once per distinct rule.
pub(crate) fn list_requires_refresh(wb: &Workbook, si: usize, raw: &str) -> bool {
    sheetcore::dv::inline_list_literal(raw).is_none()
        && parse_static_dv_list_range(wb, si, raw)
            .is_none_or(|(src, rect)| !sheet_rect_has_no_formulas(wb.sheet(src), rect))
}

/// 判断 `DvKind::List` 规则的下拉选项集是否与写入 `keys` 完全无关（无需克隆工作簿）。
fn dv_list_source_independent_of_keys(
    wb: &Workbook,
    sheet_idx: usize,
    dv: &sheetcore::dv::DataValidation,
    keys: &[(u32, u32)],
    keys_bbox: (u32, u32, u32, u32),
) -> bool {
    if sheetcore::dv::inline_list_literal(&dv.f1).is_some() {
        return true;
    }
    if dv.multi_select {
        return false;
    }
    let Some((src_si, rect)) = parse_static_dv_list_range(wb, sheet_idx, &dv.f1) else {
        return false;
    };
    if src_si == sheet_idx && keys_overlap_rect(keys, keys_bbox, rect) {
        return false;
    }
    sheet_rect_has_no_formulas(wb.sheet(src_si), rect)
}

/// 将 `Ctrl+Enter` 公式填充的锚点公式解析为 AST，并严格证明其对 `dv_targets` 中所有偏移后的引用均：
/// 1) 不含动态/间接/名称/溢出/外部簿引用；
/// 2) 不与本次写入集合 `keys` 重叠（零组内链式依赖）；
/// 3) 所读单元格均不含公式（零经由其他公式的传递依赖）。
/// 满足全部前置条件时可直接复用只读 `Calc::new(&wb)` 求值，完全免除 `Workbook::clone()`。
fn parse_independent_fill_formula_ast(
    wb: &Workbook,
    sheet_idx: usize,
    base_formula: &str,
    anchor: (u32, u32),
    dv_targets: &[(u32, u32)],
    keys: &[(u32, u32)],
    keys_bbox: (u32, u32, u32, u32),
) -> Option<sheetcore::formula::Node> {
    if wb.precision_as_displayed {
        return None;
    }
    let expr = base_formula.trim_start_matches('=');
    let ast = sheetcore::formula::parse(expr).ok()?;
    let mut dr_min = i64::MAX;
    let mut dr_max = i64::MIN;
    let mut dc_min = i64::MAX;
    let mut dc_max = i64::MIN;
    for &(r, c) in dv_targets {
        let dr = i64::from(r) - i64::from(anchor.0);
        let dc = i64::from(c) - i64::from(anchor.1);
        dr_min = dr_min.min(dr);
        dr_max = dr_max.max(dr);
        dc_min = dc_min.min(dc);
        dc_max = dc_max.max(dc);
    }
    let check_ref_sheet = |re: &sheetcore::formula::RefExpr| -> Option<usize> {
        if re.book.is_some() || re.sheet2.is_some() {
            return None;
        }
        match re.sheet.as_deref() {
            None => Some(sheet_idx),
            Some(name) => wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(name)),
        }
    };
    let shifted_bounds = |re: &sheetcore::formula::RefExpr| -> Option<(u32, u32, u32, u32)> {
        let (r_lo, r_hi) = if re.row_abs {
            (re.row, re.row)
        } else {
            (re.row.checked_add(dr_min)?, re.row.checked_add(dr_max)?)
        };
        let (c_lo, c_hi) = if re.col_abs {
            (re.col, re.col)
        } else {
            (re.col.checked_add(dc_min)?, re.col.checked_add(dc_max)?)
        };
        if r_lo < 0 || c_lo < 0 || r_hi > 1_048_575 || c_hi > 16_383 {
            return None;
        }
        Some((r_lo as u32, c_lo as u32, r_hi as u32, c_hi as u32))
    };
    let check_box_safe = |ref_si: usize, rect: (u32, u32, u32, u32)| -> bool {
        if ref_si == sheet_idx && keys_overlap_rect(keys, keys_bbox, rect) {
            return false;
        }
        sheet_rect_has_no_formulas(wb.sheet(ref_si), rect)
    };
    fn walk_node(
        node: &sheetcore::formula::Node,
        check_ref_sheet: &impl Fn(&sheetcore::formula::RefExpr) -> Option<usize>,
        shifted_bounds: &impl Fn(&sheetcore::formula::RefExpr) -> Option<(u32, u32, u32, u32)>,
        check_box_safe: &impl Fn(usize, (u32, u32, u32, u32)) -> bool,
    ) -> bool {
        use sheetcore::formula::Node;
        match node {
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Array(_, _, _) => true,
            Node::Name(_)
            | Node::ScopedName { .. }
            | Node::Spill(_)
            | Node::DynRange(_, _)
            | Node::Intersect(_, _)
            | Node::Union(_) => false,
            Node::Ref(re) => {
                let Some(ref_si) = check_ref_sheet(re) else {
                    return false;
                };
                let Some(rect) = shifted_bounds(re) else {
                    return false;
                };
                check_box_safe(ref_si, rect)
            }
            Node::Range(a, b) => {
                let (Some(sa), Some(sb)) = (check_ref_sheet(a), check_ref_sheet(b)) else {
                    return false;
                };
                if sa != sb {
                    return false;
                }
                let (Some(ba), Some(bb)) = (shifted_bounds(a), shifted_bounds(b)) else {
                    return false;
                };
                let rect = (
                    ba.0.min(bb.0),
                    ba.1.min(bb.1),
                    ba.2.max(bb.2),
                    ba.3.max(bb.3),
                );
                check_box_safe(sa, rect)
            }
            Node::Implicit(inner) | Node::Unary(_, inner) | Node::Percent(inner) => {
                walk_node(inner, check_ref_sheet, shifted_bounds, check_box_safe)
            }
            Node::Binary(_, l, r) => {
                walk_node(l, check_ref_sheet, shifted_bounds, check_box_safe)
                    && walk_node(r, check_ref_sheet, shifted_bounds, check_box_safe)
            }
            Node::Func(name, args) => {
                let upper = name.to_ascii_uppercase();
                let base = upper.strip_prefix("_XLETA.").unwrap_or(upper.as_str());
                let base = base.strip_prefix("_XLFN.").unwrap_or(base);
                let base = base.strip_prefix("_XLWS.").unwrap_or(base);
                if matches!(
                    base,
                    "INDIRECT"
                        | "OFFSET"
                        | "INDEX"
                        | "LAMBDA"
                        | "LET"
                        | "MAP"
                        | "REDUCE"
                        | "SCAN"
                        | "BYROW"
                        | "BYCOL"
                        | "MAKEARRAY"
                        | "CELL"
                        | "INFO"
                        | "ISFORMULA"
                        | "FORMULATEXT"
                        | "GETPIVOTDATA"
                        | "SUBTOTAL"
                        | "AGGREGATE"
                        | "HYPERLINK"
                        | "EVALUATE"
                        | "CALL"
                        | "__CALL__"
                        | "RAND"
                        | "RANDBETWEEN"
                        | "RANDARRAY"
                ) {
                    return false;
                }
                args.iter()
                    .all(|a| walk_node(a, check_ref_sheet, shifted_bounds, check_box_safe))
            }
        }
    }
    walk_node(&ast, &check_ref_sheet, &shifted_bounds, &check_box_safe).then_some(ast)
}

fn shift_ref_expr(re: &sheetcore::formula::RefExpr, dr: i64, dc: i64) -> sheetcore::formula::RefExpr {
    let mut out = re.clone();
    if !out.row_abs {
        out.row += dr;
    }
    if !out.col_abs {
        out.col += dc;
    }
    out
}

fn shift_formula_node(node: &sheetcore::formula::Node, dr: i64, dc: i64) -> sheetcore::formula::Node {
    use sheetcore::formula::Node;
    match node {
        Node::Ref(re) => Node::Ref(shift_ref_expr(re, dr, dc)),
        Node::Range(a, b) => Node::Range(shift_ref_expr(a, dr, dc), shift_ref_expr(b, dr, dc)),
        Node::Implicit(inner) => Node::Implicit(Box::new(shift_formula_node(inner, dr, dc))),
        Node::Unary(neg, inner) => Node::Unary(*neg, Box::new(shift_formula_node(inner, dr, dc))),
        Node::Percent(inner) => Node::Percent(Box::new(shift_formula_node(inner, dr, dc))),
        Node::Binary(op, l, r) => Node::Binary(
            *op,
            Box::new(shift_formula_node(l, dr, dc)),
            Box::new(shift_formula_node(r, dr, dc)),
        ),
        Node::Func(name, args) => Node::Func(
            name.clone(),
            args.iter().map(|a| shift_formula_node(a, dr, dc)).collect(),
        ),
        other => other.clone(),
    }
}

fn fvalue_to_scalar_dv_probe(fv: sheetcore::formula::FValue) -> Option<Value> {
    use sheetcore::formula::FValue;
    match fv {
        FValue::Empty => Some(Value::Empty),
        FValue::Number(n) => Some(Value::Number(n)),
        FValue::Text(t) => Some(Value::Text(t)),
        FValue::Bool(b) => Some(Value::Bool(b)),
        FValue::Error(e) => Some(Value::Error(e)),
        // 数组/Lambda 语义交由完整 preview_wb 路径处理，确保溢出边界完全一致。
        FValue::Array(_) | FValue::Lambda(_) => None,
    }
}

#[cfg(test)]
mod ctrl_enter_tests {
    use super::*;
    use sheetcore::richtext::RichRun;

    #[test]
    fn cse_room_broadcast_is_unique_and_preserves_active_anchor_and_row_order() {
        let _env = crate::test_env::TestEnv::new("cse-broadcast-order");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.net = Some(net::host_for_test(1, "A", "CSE", "pw").0);
        app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
        app.doc.calc.manual_calc = true;
        app.sel = (255, 15);
        app.sel_end = (0, 0);
        app.editing = Some(EditState::new("=1+2".into()));
        app.editor.cse_pending = true;
        assert!(app.commit_edit(None), "{}", app.status);
        let peer = app.doc.collab.peer.as_ref().unwrap();
        assert_eq!(peer.clock, 4096);
        assert_eq!(peer.cells.get_overlay(&(0, 255, 15)).unwrap().ts, 1);
        let anchor = peer.cells.get_overlay(&(0, 0, 0)).unwrap();
        assert_eq!(anchor.ts, 2);
        assert_eq!(anchor.formula.as_deref(), Some("=1+2"));
        assert_eq!(peer.cells.get_overlay(&(0, 0, 1)).unwrap().ts, 3);
        assert_eq!(peer.cells.get_overlay(&(0, 255, 14)).unwrap().ts, 4096);
        assert_eq!(app.undo.depth(), (1, 0));

        // A calculated-column fill may add a key already present in the prefix.
        assert_eq!(
            cse_broadcast_keys(&[(2, 1, 1), (2, 0, 0), (2, 0, 0), (2, 3, 1)], 2, (0, 0, 1, 1)),
            [(2, 1, 1), (2, 0, 0), (2, 3, 1), (2, 0, 1), (2, 1, 0)],
        );
    }

    #[test]
    fn cse_full_rect_preflight_and_undo_cover_sparse_tail_across_dense_limit() {
        let _env = crate::test_env::TestEnv::new("cse-full-rect");
        let limit = sheetcore::undo::MAX_DENSE_RECT_KEYS as u32;
        for rows in [limit - 1, limit, limit + 1] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            app.doc.calc.manual_calc = true;
            app.wb.calc_manual = true;
            let last = rows - 1;
            app.sel = (0, 0);
            app.sel_end = (last, 0);
            app.wb.sheet_mut(0).set(last, 0, Cell { value: Value::Number(42.0), formula: None });
            app.wb.dirty = false;
            let generation = app.doc_gen;
            let now = app.lock_now();
            app.doc.collab.locks.request(0, last, 0, 2, "B", now);
            app.editing = Some(EditState::new("=1+2".into()));
            app.editor.cse_pending = true;
            assert!(!app.commit_edit(None));
            assert_eq!(app.doc_gen, generation);
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);
            assert_eq!(app.wb.sheet(0).value(last, 0), Value::Number(42.0));
            assert!(app.wb.sheet(0).arrays.is_empty());

            assert!(app.doc.collab.locks.release(0, last, 0, 2));
            app.editor.cse_pending = true;
            assert!(app.commit_edit(None), "{}", app.status);
            assert_eq!(app.wb.sheet(0).arrays[0].1, (0, 0, last, 0));
            assert!(app.wb.sheet(0).authored_input(last, 0).is_none());
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).value(last, 0), Value::Number(42.0));
            assert!(app.wb.sheet(0).arrays.is_empty());
            assert!(app.apply_undo(true));
            assert!(app.wb.sheet(0).authored_input(last, 0).is_none());
        }
    }

    fn rich_selection(text: &str) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        let runs = vec![RichRun { bold: true, ..RichRun::plain(text) }];
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text(text), formula: None });
        sh.rich.insert((0, 0), runs);
        app.wb.dirty = false;
        app
    }

    #[test]
    fn m5_audit_ctrl_enter_rich_rejects_partial_array_before_writes() {
        let _env = crate::test_env::TestEnv::new("ctrl-enter-rich-array");
        let mut app = rich_selection("old");
        let sh = app.wb.sheet_mut(0);
        sh.set(1, 0, Cell { value: Value::Number(1.0), formula: Some("=ROW(A1:A2)".into()) });
        sh.arrays.push((sheetcore::model::CellRef::new(1, 0), (1, 0, 2, 0)));
        let before = sh.clone();
        let generation = app.doc_gen;
        app.editing = Some(EditState::new("new".into()));
        assert!(!app.commit_edit_fill_selection());
        assert!(app.status.contains("数组公式"), "{}", app.status);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::text("old"));
        assert_eq!(sh.formula_of(1, 0), before.formula_of(1, 0));
        assert_eq!(sh.arrays, before.arrays);
        assert_eq!(sh.rich, before.rich);
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.doc_gen, generation);
        assert!(!app.wb.dirty);
        assert_eq!(app.editing.as_ref().unwrap().buf, "new");
    }

    #[test]
    fn m5_audit_ctrl_enter_rich_checks_implicit_format_and_auto_wrap_separately() {
        let _env = crate::test_env::TestEnv::new("ctrl-enter-rich-format");
        for text in ["old", "a\nb"] {
            let mut app = rich_selection(text);
            let mut style = app.wb.styles.get(0).clone();
            style.locked = false;
            let sid = app.wb.styles.intern(style);
            let sh = app.wb.sheet_mut(0);
            sh.protection = Some(Default::default());
            sh.set_style(0, 0, sid);
            sh.set_style(1, 0, sid);
            let draft = if text == "old" { "new" } else { text };
            let ed = EditState::new(draft.into());
            if text == draft {
                // Both destinations already have exactly these runs. Only auto-wrap changes.
                let runs = sh.rich.get(&(0, 0)).unwrap().clone();
                sh.set(1, 0, Cell { value: Value::text(text), formula: None });
                sh.rich.insert((1, 0), runs.clone());
                *ed.rich.borrow_mut() = Some(runs);
            }
            let before = sh.clone();
            let styles = app.wb.styles.clone();
            let generation = app.doc_gen;
            app.editing = Some(ed);
            assert!(!app.commit_edit_fill_selection(), "{text}");
            assert!(app.status.contains("保护"), "{}", app.status);
            let sh = app.wb.sheet(0);
            for r in 0..2 {
                assert_eq!(sh.value(r, 0), before.value(r, 0));
                assert_eq!(sh.style_of(r, 0), sid);
            }
            assert_eq!(sh.rich, before.rich);
            assert!(app.wb.styles.ptr_eq(&styles));
            assert_eq!(app.undo.depth(), (0, 0));
            assert_eq!(app.doc_gen, generation);
            assert!(!app.wb.dirty);
            assert_eq!(app.editing.as_ref().unwrap().buf, draft);
            app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
            assert!(app.commit_edit_fill_selection(), "{}", app.status);
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::text(draft));
            if text == draft {
                assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).wrap);
            } else {
                assert!(app.wb.sheet(0).rich.is_empty());
            }
        }
    }

    #[test]
    fn ctrl_enter_dv_fast_path_matches_preview_for_list_and_formula_and_chains() {
        use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};

        let _env = crate::test_env::TestEnv::new("ctrl-enter-dv-fast-path");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // Setup static source cells A1:A4 and static list F1:F3
        {
            let sh = app.wb.sheet_mut(0);
            for (r, v) in [(0, 10.0), (1, 20.0), (2, 150.0), (3, 30.0)] {
                sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
            }
            for (r, s) in [(0, "A"), (1, "B"), (2, "C")] {
                sh.set(r, 5, Cell { value: Value::Text(s.into()), formula: None });
            }
            // Rule 1: Static non-overlapping List DV on B1:B4 referencing $F$1:$F$3 (Stop)
            sh.dv.push(DataValidation {
                ranges: vec![(0, 1, 3, 1)],
                kind: DvKind::List,
                op: DvOp::Between,
                f1: "=$F$1:$F$3".into(),
                f2: String::new(),
                allow_blank: true,
                show_dropdown: true,
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
                error_style: DvStyle::Stop,
                show_error: true,
                error_title: String::new(),
                error_msg: "仅允许 A/B/C".into(),
                show_prompt: false,
                prompt_title: String::new(),
                prompt_msg: String::new(),
            });
            // Rule 2: Whole number <= 100 on C1:C4 (Stop)
            sh.dv.push(DataValidation {
                ranges: vec![(0, 2, 3, 2)],
                kind: DvKind::Whole,
                op: DvOp::LessEq,
                f1: "100".into(),
                f2: String::new(),
                allow_blank: true,
                show_dropdown: false,
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
                error_style: DvStyle::Stop,
                show_error: true,
                error_title: String::new(),
                error_msg: "不能超过100".into(),
                show_prompt: false,
                prompt_title: String::new(),
                prompt_msg: String::new(),
            });
        }

        // Case 1: Static List DV helper accepts non-overlapping $F$1:$F$3 and rejects overlapping
        let list_dv = &app.wb.sheet(0).dv[0];
        let b_keys = vec![(0, 1), (1, 1), (2, 1), (3, 1)];
        assert!(dv_list_source_independent_of_keys(&app.wb, 0, list_dv, &b_keys, (0, 1, 3, 1)));
        let f_keys = vec![(0, 5), (1, 5)];
        assert!(!dv_list_source_independent_of_keys(&app.wb, 0, list_dv, &f_keys, (0, 5, 1, 5)));

        // Commit invalid literal into B1:B4 -> blocked by Stop DV without mutating cells
        app.sel = (0, 1);
        app.sel_end = (3, 1);
        app.editing = Some(EditState::new("Z".into()));
        assert!(!app.commit_edit_fill_selection(), "invalid literal must be rejected by List Stop DV");
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);

        // Commit valid literal "B" into B1:B4 -> succeeds via no-clone fast path
        app.editing = Some(EditState::new("B".into()));
        assert!(app.commit_edit_fill_selection(), "valid literal must pass List DV: {}", app.status);
        for r in 0..=3 {
            assert_eq!(app.wb.sheet(0).value(r, 1), Value::Text("B".into()));
        }

        // Case 2: Independent formula fill `=A1` on C1:C4 -> C3 reads A3=150 > 100 -> rejected without wb.clone()
        let c_keys = vec![(0, 2), (1, 2), (2, 2), (3, 2)];
        assert!(
            parse_independent_fill_formula_ast(&app.wb, 0, "=A1", (0, 2), &c_keys, &c_keys, (0, 2, 3, 2))
                .is_some(),
            "simple non-overlapping formula =A1 must qualify for fast AST evaluation"
        );
        app.sel = (0, 2);
        app.sel_end = (3, 2);
        app.editing = Some(EditState::new("=A1".into()));
        assert!(!app.commit_edit_fill_selection(), "C3=A3=150 must fail Whole <= 100 Stop DV");
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);

        // Fix A3 to 50 -> `=A1` across C1:C4 succeeds
        app.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Number(50.0), formula: None });
        app.editing = Some(EditState::new("=A1".into()));
        assert!(app.commit_edit_fill_selection(), "valid formula fill must pass DV: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(50.0));

        // Case 3: Intra-batch chain formula `=C1+40` filled into C2:C4 overlaps keys -> must fall back
        // to preview_wb (C2=50, C3=90, C4=130 > 100 -> rejected!)
        let chain_keys = vec![(1, 2), (2, 2), (3, 2)];
        assert!(
            parse_independent_fill_formula_ast(
                &app.wb,
                0,
                "=C1+40",
                (1, 2),
                &chain_keys,
                &chain_keys,
                (1, 2, 3, 2),
            )
            .is_none(),
            "intra-batch chain formula must fall back to preview_wb"
        );
        app.sel = (1, 2);
        app.sel_end = (3, 2);
        app.editing = Some(EditState::new("=C1+40".into()));
        assert!(!app.commit_edit_fill_selection(), "chained C4=130 must be rejected via preview_wb fallback");
        // Original C2..C4 values untouched
        assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(50.0));

        // Case 4: `_xlfn.` / `_xlws.` prefixed volatile/dynamic functions must be rejected by fast AST
        for prefixed in [
            "=_xlfn.RANDARRAY(1,1,1,100,TRUE)",
            "=_xlfn.LET(x,A1,x)",
            "=_xlfn.ISFORMULA(A1)",
            "=_xlfn.FORMULATEXT(A1)",
            "=_xlfn._xlws.INDIRECT(\"A1\")",
        ] {
            assert!(
                parse_independent_fill_formula_ast(
                    &app.wb,
                    0,
                    prefixed,
                    (0, 2),
                    &c_keys,
                    &c_keys,
                    (0, 2, 3, 2),
                )
                .is_none(),
                "prefixed builtin {prefixed} must fall back to preview_wb"
            );
        }

        // Case 5: Sheet with CSE array (`sh.arrays`) must conservatively fall back to preview_wb
        app.wb
            .sheet_mut(0)
            .arrays
            .push((sheetcore::model::CellRef::new(10, 0), (10, 0, 12, 0)));
        assert!(
            !sheet_rect_has_no_formulas(app.wb.sheet(0), (0, 0, 3, 0)),
            "sheet with CSE array ranges must not assume rect has no indirect formula dependencies"
        );
        assert!(
            parse_independent_fill_formula_ast(&app.wb, 0, "=A1", (0, 2), &c_keys, &c_keys, (0, 2, 3, 2))
                .is_none(),
            "formula fill on sheet with CSE arrays must fall back to preview_wb"
        );
    }
}

#[cfg(test)]
mod wrap_autofit_tests {
    use super::*;
    use eframe::App as _;

    fn run_app_frame(
        ctx: &egui::Context,
        app: &mut SheetApp,
        frame: &mut eframe::Frame,
        time: &mut f64,
        events: Vec<egui::Event>,
    ) {
        *time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 800.0),
            )),
            time: Some(*time),
            focused: true,
            events,
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            app.update(ctx, frame);
        });
    }

    fn key_press(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn formula_enter_on_wrapped_cells_measures_evaluated_result_without_inflating_single_line_rows() {
        let _env = crate::test_env::TestEnv::new("formula-enter-wrap-row-height");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 1.0;

        let wrap_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        });
        let wrap_num_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            format: "#,##0.00".into(),
            ..Default::default()
        });

        // Seed numeric inputs in A1:A5 and apply wrap=true across B1:B8 (default row height = 18px).
        for r in 0..5u32 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64 * 100.0),
                    formula: None,
                },
            );
        }
        for r in 0..8u32 {
            app.wb.sheet_mut(0).set_style(r, 1, wrap_sid);
        }
        app.wb.sheet_mut(0).set_style(0, 1, wrap_num_sid);
        // Settle initial layout so grid/formula bar rects are active.
        run_app_frame(&ctx, &mut app, &mut frame, &mut time, vec![]);
        run_app_frame(&ctx, &mut app, &mut frame, &mut time, vec![]);

        let default_h = sheetcore::layout::DEFAULT_ROW_H;

        // 1) Long formula in inline grid editor + real Key::Enter -> numeric result (formatted wide
        //    number "1,234,567.89") must NOT insert '\n' and must NOT inflate row 0 height.
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.begin_edit_at(
            Some("=SUM(A1:A5)+AVERAGE(A1:A5)+1232767.89".into()),
            EditSpot::Grid,
        );
        run_app_frame(&ctx, &mut app, &mut frame, &mut time, vec![]);
        run_app_frame(&ctx, &mut app, &mut frame, &mut time, vec![key_press(Key::Enter)]);
        assert!(app.editing.is_none(), "Enter must commit grid formula edit");
        assert_eq!(
            app.wb.sheet(0).formula_of(0, 1),
            Some("=SUM(A1:A5)+AVERAGE(A1:A5)+1232767.89")
        );
        assert!(
            !app.wb.sheet(0).formula_of(0, 1).unwrap().contains('\n'),
            "plain Enter must never insert newline into formula"
        );
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(1_234_567.89));
        assert!(
            (app.wb.sheet(0).rows.size(0) - default_h).abs() < 0.01,
            "numeric formula in wrapped cell must keep default row height {default_h}, got {}",
            app.wb.sheet(0).rows.size(0)
        );

        // 2) Short formula in formula bar + real Key::Enter -> single-line result must NOT inflate
        //    18px row to 22px.
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        app.begin_edit_at(Some("=A1+A2".into()), EditSpot::FormulaBar);
        run_app_frame(&ctx, &mut app, &mut frame, &mut time, vec![]);
        run_app_frame(&ctx, &mut app, &mut frame, &mut time, vec![key_press(Key::Enter)]);
        assert!(app.editing.is_none(), "Enter must commit formula bar edit");
        assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A1+A2"));
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(300.0));
        assert!(
            (app.wb.sheet(0).rows.size(1) - default_h).abs() < 0.01,
            "short single-line formula must keep default row height {default_h}, got {}",
            app.wb.sheet(0).rows.size(1)
        );

        // 3) Long formula evaluating to short 1-line text -> row 2 height stays at 18px.
        app.sel = (2, 1);
        app.sel_end = (2, 1);
        app.begin_edit(Some("=IF(SUM(A1:A5)>100,\"OK\",\"NO\")".into()));
        assert!(app.commit_edit(None));
        assert_eq!(app.wb.sheet(0).value(2, 1), Value::Text("OK".into()));
        assert!(
            (app.wb.sheet(0).rows.size(2) - default_h).abs() < 0.01,
            "long formula returning short 1-line text must keep row height {default_h}, got {}",
            app.wb.sheet(0).rows.size(2)
        );

        // 4) Formula evaluating to multi-line text via CHAR(10) -> row 3 DOES grow after recalc.
        app.sel = (3, 1);
        app.sel_end = (3, 1);
        app.begin_edit(Some("=\"第一行\"&CHAR(10)&\"第二行\"&CHAR(10)&\"第三行\"".into()));
        assert!(app.commit_edit(None));
        assert_eq!(
            app.wb.sheet(0).value(3, 1),
            Value::Text("第一行\n第二行\n第三行".into())
        );
        assert!(
            app.wb.sheet(0).rows.size(3) > default_h + 15.0,
            "multi-line formula result must grow row height, got {}",
            app.wb.sheet(0).rows.size(3)
        );

        // 5) Formula evaluating to long wrapped text -> row 4 DOES grow after recalc.
        app.sel = (4, 1);
        app.sel_end = (4, 1);
        app.begin_edit(Some("=REPT(\"自动换行说明\",4)".into()));
        assert!(app.commit_edit(None));
        assert!(
            app.wb.sheet(0).rows.size(4) > default_h + 10.0,
            "long wrapped text formula result must grow row height, got {}",
            app.wb.sheet(0).rows.size(4)
        );

        // 6) Untouched sibling cell A6 has long wrapped text on a compact 18px row; committing a
        //    single-line formula in B6 must NOT expand row 5 because of untouched A6.
        app.wb.sheet_mut(0).set(
            5,
            0,
            Cell {
                value: Value::Text("未编辑同行长文本第一行\n第二行\n第三行".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(5, 0, wrap_sid);
        app.sel = (5, 1);
        app.sel_end = (5, 1);
        app.begin_edit(Some("=A1*2".into()));
        assert!(app.commit_edit(None));
        assert!(
            (app.wb.sheet(0).rows.size(5) - default_h).abs() < 0.01,
            "editing B6 must not inflate row 5 due to untouched sibling A6, got {}",
            app.wb.sheet(0).rows.size(5)
        );

        // 7) Manual calculation mode: committing a long formula whose value is still the
        //    unevaluated formula placeholder must NOT inflate row 6 height.
        app.doc.calc.manual_calc = true;
        app.sel = (6, 1);
        app.sel_end = (6, 1);
        app.begin_edit(Some("=SUM(A1:A5)+AVERAGE(A1:A5)+MAX(A1:A5)".into()));
        assert!(app.commit_edit(None));
        assert!(
            (app.wb.sheet(0).rows.size(6) - default_h).abs() < 0.01,
            "unevaluated manual-calc formula placeholder must not inflate row height, got {}",
            app.wb.sheet(0).rows.size(6)
        );
        app.doc.calc.manual_calc = false;

        // 8) Horizontal merge uses combined column width, vertical merge & hidden col are skipped,
        //    and Ribbon WrapText toggle (autofit_sel_rows_for_wrap) leaves 1-line rows at 18px.
        app.wb.sheet_mut(0).merges.push((8, 0, 8, 3));
        app.wb.sheet_mut(0).set(
            8,
            0,
            Cell {
                value: Value::Text("横跨四列合并的单行文本长度超过单列宽".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(8, 0, wrap_sid);
        app.wb.sheet_mut(0).merges.push((9, 0, 11, 0));
        app.wb.sheet_mut(0).set(
            9,
            0,
            Cell {
                value: Value::Text("纵向合并\n多行内容\n不应压到首行".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(9, 0, wrap_sid);
        app.wb.sheet_mut(0).set(
            12,
            4,
            Cell {
                value: Value::Text("隐藏列里极长文本\n第二行\n第三行\n第四行".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(12, 4, wrap_sid);
        app.wb.sheet_mut(0).hidden_cols.insert(4);
        app.wb.sheet_mut(0).set(
            12,
            0,
            Cell {
                value: Value::Text("单行".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(12, 0, wrap_sid);
        app.sel = (8, 0);
        app.sel_end = (12, 0);
        app.autofit_sel_rows_for_wrap();
        for check_r in [8u32, 9, 12] {
            assert!(
                (app.wb.sheet(0).rows.size(check_r) - default_h).abs() < 0.01,
                "row {check_r} must stay at default height {default_h}, got {}",
                app.wb.sheet(0).rows.size(check_r)
            );
        }
        // Hiding a column inside the 4-col horizontal merge shrinks its visible width below
        // the 17-char CJK line width (~249px > 3*72-12=204px), so wrap autofit must expand row 8.
        app.wb.sheet_mut(0).hidden_cols.insert(2);
        app.sel = (8, 0);
        app.sel_end = (8, 0);
        app.autofit_sel_rows_for_wrap();
        assert!(
            app.wb.sheet(0).rows.size(8) > default_h + 10.0,
            "horizontal merge narrowed by hidden inner col must expand row 8, got {}",
            app.wb.sheet(0).rows.size(8)
        );
    }
}

#[cfg(test)]
mod f09_calculated_column_tests {
    use super::*;
    use sheetcore::{Cell, Value, table::Table};

    fn make_table_app(rows: u32) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.has_open_workbook = true;
        {
            let sh = app.wb.sheet_mut(0);
            sh.tables.push(Table {
                name: "Sales".into(),
                display: "Sales".into(),
                range: (0, 0, rows, 1),
                columns: vec!["数量".into(), "金额".into()],
                column_ids: vec![1, 2],
                header_row: true,
                totals_row: false,
                ..Default::default()
            });
            sh.set(0, 0, Cell { value: Value::Text("数量".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for r in 1..=rows {
                sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            }
        }
        app
    }

    #[test]
    fn f09_protected_sheet_calc_col_skips_locked_blanks_and_fills_when_column_unlocked() {
        let _env = crate::test_env::TestEnv::new("f09-prot-calc-col");

        // 1) Protected sheet with ONLY B2 unlocked and B3:B6 blank locked:
        //    entering a formula in B2 must write B2 only and NEVER write locked cells B3:B6.
        {
            let mut app = make_table_app(5);
            let mut unlocked = app.wb.styles.get(0).clone();
            unlocked.locked = false;
            let unlocked_sid = app.wb.styles.intern(unlocked);
            {
                let sh = app.wb.sheet_mut(0);
                sh.set_style(1, 1, unlocked_sid);
                sh.protection = Some(sheetcore::protection::SheetProtection::default());
            }
            app.sel = (1, 1);
            app.sel_end = (1, 1);
            app.begin_edit(Some("=A2*2".into()));
            assert!(app.commit_edit(None), "unlocked B2 commit must succeed: {}", app.status);
            assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A2*2"));
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(2.0));
            for rr in 2..=5 {
                assert!(
                    app.wb.sheet(0).authored_input(rr, 1).is_none(),
                    "locked blank cell row {rr} must never be written on protected sheet"
                );
            }
            assert!(
                app.wb.sheet(0).tables[0].calculated_columns.is_empty(),
                "calculated_columns metadata must not be recorded when auto-fill was skipped"
            );
            assert_eq!(app.undo.depth(), (1, 0));
            assert!(app.apply_undo(false));
            assert!(app.wb.sheet(0).authored_input(1, 1).is_none());
        }

        // 2) Protected sheet where the entire column B2:B6 IS unlocked:
        //    auto-fill succeeds via unified TableGrowth with single-step undo/redo.
        {
            let mut app = make_table_app(5);
            let mut unlocked = app.wb.styles.get(0).clone();
            unlocked.locked = false;
            let unlocked_sid = app.wb.styles.intern(unlocked);
            {
                let sh = app.wb.sheet_mut(0);
                for rr in 1..=5 {
                    sh.set_style(rr, 1, unlocked_sid);
                }
                sh.protection = Some(sheetcore::protection::SheetProtection::default());
            }
            app.sel = (1, 1);
            app.sel_end = (1, 1);
            app.begin_edit(Some("=A2*2".into()));
            assert!(app.commit_edit(None), "unlocked column commit must succeed: {}", app.status);
            for rr in 1..=5 {
                let expected = format!("=A{}*2", rr + 1);
                assert_eq!(app.wb.sheet(0).formula_of(rr, 1), Some(expected.as_str()));
                assert_eq!(app.wb.sheet(0).value(rr, 1), Value::Number((rr as f64) * 2.0));
            }
            assert_eq!(app.wb.sheet(0).tables[0].calculated_columns["金额"], "A2*2");
            assert_eq!(app.undo.depth(), (1, 0));
            assert!(app.apply_undo(false));
            assert!(app.wb.sheet(0).tables[0].calculated_columns.is_empty());
            for rr in 1..=5 {
                assert!(app.wb.sheet(0).authored_input(rr, 1).is_none());
            }
            assert!(app.apply_undo(true));
            assert_eq!(app.wb.sheet(0).tables[0].calculated_columns["金额"], "A2*2");
            assert_eq!(app.wb.sheet(0).formula_of(5, 1), Some("=A6*2"));
        }

        // 3) Collaborator lock on another row of the column (B4): B2 commits cleanly without writing B3:B6.
        {
            let mut app = make_table_app(5);
            let now = app.lock_now();
            app.doc.collab.locks.request(0, 3, 1, 2, "PeerB", now);
            app.sel = (1, 1);
            app.sel_end = (1, 1);
            app.begin_edit(Some("=A2*2".into()));
            assert!(app.commit_edit(None), "B2 must commit even when B4 is peer-locked: {}", app.status);
            assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A2*2"));
            for rr in 2..=5 {
                assert!(
                    app.wb.sheet(0).authored_input(rr, 1).is_none(),
                    "peer-locked column row {rr} must not be overwritten"
                );
            }
            assert!(app.wb.sheet(0).tables[0].calculated_columns.is_empty());
        }

        // 4) Pivot table overlapping B5: B2 commits cleanly without writing into pivot cells.
        {
            let mut app = make_table_app(5);
            let sid0 = app.wb.sheet(0).identity;
            let mut pt = sheetcore::pivot_engine::PivotTableModel::new(
                "PT1".into(),
                app.wb.sheet(0).name.clone(),
                Some(sid0),
                0,
                (4, 1),
                sheetcore::pivot_multi::PivotSpec2 {
                    source: (0, 5, 2, 6),
                    rows: Vec::new(),
                    cols: Vec::new(),
                    values: Vec::new(),
                    filters: Vec::new(),
                    layout: sheetcore::pivot_multi::PivotLayout::default(),
                },
            );
            pt.rect = (4, 1, 5, 2);
            app.wb.pivots.push(pt);
            app.sel = (1, 1);
            app.sel_end = (1, 1);
            app.begin_edit(Some("=A2*2".into()));
            assert!(app.commit_edit(None), "B2 must commit when B5 overlaps pivot: {}", app.status);
            assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A2*2"));
            for rr in 2..=5 {
                assert!(
                    app.wb.sheet(0).authored_input(rr, 1).is_none(),
                    "pivot-overlapping column row {rr} must not be overwritten"
                );
            }
            assert!(app.wb.sheet(0).tables[0].calculated_columns.is_empty());
        }
    }

    #[test]
    fn f09_large_calc_col_uses_cow_with_rich_text_adjacent_table_and_single_undo() {
        let _env = crate::test_env::TestEnv::new("f09-large-cow-calc-col");
        let rows = (sheetcore::undo::COW_BATCH_THRESHOLD + 2) as u32;
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.has_open_workbook = true;
        app.doc.calc.manual_calc = true;
        app.wb.calc_manual = true;
        let old_runs = vec![sheetcore::richtext::RichRun {
            text: "旧富文本".into(),
            font: None,
            size: None,
            color: Some([200, 0, 0]),
            bold: true,
            italic: false,
            underline: false,
            strikethrough: false,
            vert_align: 0,
        }];
        {
            let sh = app.wb.sheet_mut(0);
            // Adjacent Table0 at cols A..=A directly left of Table1 at cols B..=C
            // verifies editing col B (adjacent to Table0's right edge) falls back cleanly to Table1's calculated_column.
            sh.tables.push(Table {
                name: "LeftTbl".into(),
                display: "LeftTbl".into(),
                range: (0, 0, 5, 0),
                columns: vec!["左列".into()],
                column_ids: vec![1],
                header_row: true,
                totals_row: false,
                ..Default::default()
            });
            sh.tables.push(Table {
                name: "BigTbl".into(),
                display: "BigTbl".into(),
                range: (0, 1, rows, 2),
                columns: vec!["金额".into(), "数量".into()],
                column_ids: vec![1, 2],
                header_row: true,
                totals_row: false,
                ..Default::default()
            });
            sh.set(0, 0, Cell { value: Value::Text("左列".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("数量".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("旧富文本".into()), formula: None });
            sh.rich.insert((1, 1), old_runs.clone());
        }
        // Enter formula into B2 (row 1, col 1), adjacent to LeftTbl and previously holding rich text (`rich_edit == true`).
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        app.begin_edit(Some("=C2*3".into()));
        assert!(app.commit_edit(None), "large calc-col CoW commit failed: {}", app.status);
        {
            let sh = app.wb.sheet(0);
            assert!(sh.rich.get(&(1, 1)).is_none(), "rich runs on B2 must be cleared by formula commit");
            assert_eq!(sh.tables[1].calculated_columns["金额"], "C2*3");
            assert_eq!(sh.formula_of(1, 1), Some("=C2*3"));
            assert_eq!(sh.formula_of(8_000, 1), Some("=C8001*3"));
            assert_eq!(sh.formula_of(rows, 1), Some(format!("=C{}*3", rows + 1).as_str()));
        }
        assert_eq!(app.undo.depth(), (1, 0), "CoW calc-col commit must produce a single undo entry");
        let cow_keys = app
            .undo
            .top_cow_batch_recalc_keys(rows as usize + 16)
            .expect("large calc-col must commit via Entry::CowBatch");
        assert_eq!(cow_keys.len(), rows as usize);
        // Single Undo restores rich text, clears all 16,386 formulas, and clears calculated_columns.
        assert!(app.apply_undo(false), "undo failed");
        {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.value(1, 1), Value::Text("旧富文本".into()));
            assert_eq!(sh.rich.get(&(1, 1)), Some(&old_runs));
            assert!(sh.authored_input(8_000, 1).is_none());
            assert!(sh.authored_input(rows, 1).is_none());
            assert!(sh.tables[1].calculated_columns.is_empty(), "CoW undo must restore table metadata");
        }
        // Single Redo restores all 16,386 formulas, removes rich text, and restores calculated_columns.
        assert!(app.apply_undo(true), "redo failed");
        {
            let sh = app.wb.sheet(0);
            assert!(sh.rich.get(&(1, 1)).is_none());
            assert_eq!(sh.tables[1].calculated_columns["金额"], "C2*3");
            assert_eq!(sh.formula_of(1, 1), Some("=C2*3"));
            assert_eq!(sh.formula_of(rows, 1), Some(format!("=C{}*3", rows + 1).as_str()));
        }

        // Grouped sheets & CSE must NOT auto-fill calculated columns.
        let mut grouped = make_table_app(5);
        grouped.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        grouped.interaction.selected_sheets.extend([0, 1]);
        grouped.sel = (1, 1);
        grouped.sel_end = (1, 1);
        grouped.begin_edit(Some("=A2*2".into()));
        assert!(grouped.commit_edit(None));
        assert_eq!(grouped.wb.sheet(0).formula_of(1, 1), Some("=A2*2"));
        assert_eq!(grouped.wb.sheet(1).formula_of(1, 1), Some("=A2*2"));
        assert!(grouped.wb.sheet(0).authored_input(2, 1).is_none(), "grouped edit must not auto-fill table column");

        let mut cse = make_table_app(5);
        cse.sel = (1, 1);
        cse.sel_end = (1, 1);
        cse.begin_edit(Some("=A2*2".into()));
        cse.editor.cse_pending = true;
        assert!(cse.commit_edit(None));
        assert_eq!(cse.wb.sheet(0).formula_of(1, 1), Some("=A2*2"));
        assert!(cse.wb.sheet(0).authored_input(2, 1).is_none(), "CSE array edit must not auto-fill table column");
    }

    #[test]
    fn m3_rejected_external_formula_edit_and_fill_do_not_pollute_wb_links() {
        use sheetcore::richtext::RichRun;

        let _env = crate::test_env::TestEnv::new("m3-rejected-ext-formula-links");
        let ctx = egui::Context::default();

        // (a) commit_edit rejected because room_lost blocks rich-text-clearing submit_via_room:
        //     `wb.links` must remain completely untouched!
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            {
                let sh = app.wb.sheet_mut(0);
                sh.set(0, 0, Cell { value: Value::Text("OldRich".into()), formula: None });
                sh.rich.insert((0, 0), vec![RichRun { bold: true, ..RichRun::plain("OldRich") }]);
            }
            app.doc.collab.room_lost = true;
            app.sel = (0, 0);
            app.sel_end = (0, 0);
            app.begin_edit(Some("=[NeverRegisteredA.xlsx]Sheet1!A1".into()));
            assert_eq!(
                app.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=[NeverRegisteredA.xlsx]Sheet1!A1")
            );
            assert!(!app.commit_edit(None), "room_lost must reject rich-clearing commit_edit");
            assert_eq!(
                app.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=[NeverRegisteredA.xlsx]Sheet1!A1"),
                "rejected commit_edit must preserve draft buffer"
            );
            assert!(
                app.status.contains("协作"),
                "case (a) must reject at disconnected-room stage, got: {}",
                app.status
            );
            assert!(
                app.wb.links.is_empty(),
                "rejected commit_edit must NOT pollute wb.links: {:?}",
                app.wb.links
            );
        }

        // (b1) Pre-edit `.xls` OOB start (`A65537`): `begin_edit` itself aborts before buffering.
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.wb.path = Some(std::path::PathBuf::from("legacy.xls"));
            app.sel = (65_536, 0);
            app.sel_end = (65_537, 0);
            app.begin_edit(Some("=[NeverRegisteredOobStart.xlsx]Sheet1!A1".into()));
            assert!(
                app.editing.is_none(),
                "out-of-bounds `.xls` start cell must abort in begin_edit without opening an edit buffer"
            );
            assert!(
                app.status.contains(".xls") && app.status.contains("65536"),
                "case (b1) must report `.xls` bounds rejection at begin_edit, got: {}",
                app.status
            );
            assert!(app.wb.links.is_empty());
        }

        // (b2) Valid `.xls` start (`A65536`, row 65_535) with OOB end (`A65537`, row 65_536):
        //      `begin_edit` genuinely buffers `NeverRegisteredB`, then `commit_edit_fill_selection`
        //      rejects at the `.xls` rect bounds check without polluting `wb.links`.
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.wb.path = Some(std::path::PathBuf::from("legacy.xls"));
            app.sel = (65_535, 0);
            app.sel_end = (65_536, 0);
            app.begin_edit(Some("=[NeverRegisteredB.xlsx]Sheet1!A1".into()));
            assert_eq!(
                app.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=[NeverRegisteredB.xlsx]Sheet1!A1"),
                "valid `.xls` anchor must buffer NeverRegisteredB"
            );
            assert!(
                !app.commit_edit_fill_selection(),
                "BIFF8 rect bounds guard must reject commit_edit_fill_selection"
            );
            assert_eq!(
                app.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=[NeverRegisteredB.xlsx]Sheet1!A1"),
                "rejected fill must preserve NeverRegisteredB draft"
            );
            assert!(
                app.status.contains(".xls") && app.status.contains("65536"),
                "case (b2) must report `.xls` rect bounds rejection, got: {}",
                app.status
            );
            assert!(
                app.wb.links.is_empty(),
                "rejected commit_edit_fill_selection must NOT pollute wb.links: {:?}",
                app.wb.links
            );
        }

        // (c) Rejection genuinely inside transaction preparation (`prepare_cell_batch_tx` ->
        //     `preflight_clear_covered_arrays_in_room`), AFTER `begin_edit`, `check_rect_target`,
        //     and `preflight_access` all pass: `wb.links` must remain untouched!
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            {
                let sh = app.wb.sheet_mut(0);
                sh.set(0, 0, Cell { value: Value::Number(1.0), formula: Some("=1".into()) });
                sh.set(1, 0, Cell { value: Value::Number(1.0), formula: Some("=1".into()) });
                sh.arrays.push((sheetcore::CellRef::new(0, 0), (0, 0, 1, 0)));
            }
            app.doc.collab.room_lost = true;
            app.sel = (0, 0);
            app.sel_end = (1, 0); // Full coverage of the 2-cell array passes preflight_access
            app.begin_edit(Some("=[NeverRegisteredC.xlsx]Sheet1!A1".into()));
            assert_eq!(
                app.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=[NeverRegisteredC.xlsx]Sheet1!A1")
            );
            assert!(
                !app.commit_edit_fill_selection(),
                "prepare_cell_batch_tx must reject clearing covered CSE array in lost room"
            );
            assert_eq!(
                app.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=[NeverRegisteredC.xlsx]Sheet1!A1"),
                "prepare_cell_batch_tx rejection must preserve NeverRegisteredC draft"
            );
            assert!(
                app.status.contains("同步清除数组公式"),
                "case (c) must reject inside prepare_cell_batch_tx array-clear admission, got: {}",
                app.status
            );
            assert!(
                app.wb.links.is_empty(),
                "prepare_cell_batch_tx rejection must NOT pollute wb.links: {:?}",
                app.wb.links
            );
            assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=1"));
            assert_eq!(app.wb.sheet(0).formula_of(1, 0), Some("=1"));
        }
    }

    #[test]
    fn v216_refused_room_formula_takes_back_registered_links_on_every_peer() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::richtext::RichRun;

        let env = crate::test_env::TestEnv::new("v216-refused-room-formula-links");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            sh.set(4, 0, Cell { value: Value::Text("Rich".into()), formula: None });
            sh.rich.insert((4, 0), vec![RichRun { bold: true, ..RichRun::plain("Rich") }]);
        });
        guest.net.as_ref().unwrap().set_conditional_paste_for_test(false);
        let maps = guest.app.xlink_resolved.len() + guest.app.xlink_tab_uids.len();

        // One cell: refused before anything is registered.
        guest.sel = (4, 0);
        guest.sel_end = (4, 0);
        guest.begin_edit(Some("=[Alone.xlsx]Sheet1!A1".into()));
        assert!(!guest.commit_edit(None), "{}", guest.status);
        assert!(guest.wb.links.is_empty());
        guest.editing = None;

        // Ctrl+Enter: refused at submission, after peers were told about the new link.
        guest.sel = (4, 0);
        guest.sel_end = (5, 0);
        guest.begin_edit(Some("=[Filled.xlsx]Sheet1!A1".into()));
        assert!(!guest.commit_edit_fill_selection(), "{}", guest.status);
        assert!(guest.wb.links.is_empty());
        assert_eq!(guest.app.xlink_resolved.len() + guest.app.xlink_tab_uids.len(), maps);
        guest.editing = None;

        // Accepted, the same edit keeps the link on both sides.
        guest.net.as_ref().unwrap().set_conditional_paste_for_test(true);
        guest.begin_edit(Some("=[Kept.xlsx]Sheet1!A1".into()));
        assert!(guest.commit_edit_fill_selection(), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| {
                a.wb.sheet(0).formula_of(5, 0) == Some("=[1]Sheet1!A2")
                    && a.wb.links.len() == 1
                    && a.wb.links[0].target == "Kept.xlsx"
            })
        });
    }

    #[test]
    fn m4_cse_array_entry_rejects_hidden_rows_and_merges_and_restores_rich_on_undo() {
        use sheetcore::richtext::RichRun;

        let _env = crate::test_env::TestEnv::new("m4-cse-hidden-merge-rich-undo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // (a) Hidden rows inside CSE range -> rejected with zero mutation.
        app.wb.sheet_mut(0).hidden_rows.insert(1);
        app.sel = (0, 0);
        app.sel_end = (2, 1);
        app.begin_edit(Some("={1,2;3,4;5,6}".into()));
        app.editor.cse_pending = true;
        assert!(!app.commit_edit(None), "CSE over hidden_rows must reject");
        assert!(app.status.contains("隐藏行"), "{}", app.status);
        assert!(app.wb.sheet(0).arrays.is_empty());
        app.wb.sheet_mut(0).hidden_rows.clear();

        // (b) Merge overlapping CSE range -> rejected with zero mutation.
        app.wb.sheet_mut(0).merges.push((1, 0, 1, 1));
        app.sel = (0, 0);
        app.sel_end = (2, 1);
        app.begin_edit(Some("={1,2;3,4;5,6}".into()));
        app.editor.cse_pending = true;
        assert!(!app.commit_edit(None), "CSE over merges must reject");
        assert!(app.status.contains("合并"), "{}", app.status);
        assert!(app.wb.sheet(0).arrays.is_empty());
        app.wb.sheet_mut(0).merges.clear();

        // (c) CSE over cells with Sheet::rich -> Do clears rich, Undo restores rich, Redo clears again!
        let runs_anchor = vec![RichRun { bold: true, ..RichRun::plain("Anchor") }];
        let runs_other = vec![RichRun { italic: true, ..RichRun::plain("Other") }];
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Anchor".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("Other".into()), formula: None });
            sh.rich.insert((0, 0), runs_anchor.clone());
            sh.rich.insert((1, 1), runs_other.clone());
        }
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        app.begin_edit(Some("=A5:B6".into()));
        app.editor.cse_pending = true;
        assert!(app.commit_edit(None), "CSE commit failed: {}", app.status);
        assert_eq!(app.wb.sheet(0).arrays.len(), 1);
        assert!(app.wb.sheet(0).rich.is_empty(), "CSE must clear overwritten rich runs");

        assert!(app.apply_undo(false), "undo CSE");
        assert!(app.wb.sheet(0).arrays.is_empty());
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&runs_anchor));
        assert_eq!(app.wb.sheet(0).rich.get(&(1, 1)), Some(&runs_other));

        assert!(app.apply_undo(true), "redo CSE");
        assert_eq!(app.wb.sheet(0).arrays.len(), 1);
        assert!(app.wb.sheet(0).rich.is_empty());
    }
}
