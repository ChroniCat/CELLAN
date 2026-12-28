//! Resume exactly the operation which raised a data validation warning.

use super::*;
use crate::sheet_edit_target::SheetEditTarget;
use crate::workbook_views::{DraftSource, WindowReturn};

type Rect = (u32, u32, u32, u32);

#[derive(Clone, Debug)]
pub(crate) struct GridSelection {
    doc: u64,
    start: (u32, u32),
    end: (u32, u32),
    extra: Vec<Rect>,
    nav: Option<Rect>,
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

    pub(crate) fn restore_in(self, app: &mut SheetApp, sheet: u64) {
        if app.doc_uid != self.doc {
            return;
        }
        if app.wb.sheet(app.sheet_idx).identity == sheet {
            self.restore(app);
        } else if let Some(view) = app.doc.view.sheet_views.get_mut(&sheet) {
            view.sel = self.start;
            view.sel_end = self.end;
            view.extra_sel = self.extra;
            view.selection_bounds = self.nav;
        }
    }

    pub(crate) fn restore(self, app: &mut SheetApp) {
        if app.doc_uid != self.doc {
            return;
        }
        app.sel = self.start;
        app.sel_end = self.end;
        app.interaction.nav_rect = self.nav;
        if app.doc.view.extra_sel != self.extra {
            app.doc.view.extra_sel = self.extra;
            app.doc.view.bump_extra_sel_rev();
        }
    }
}

#[derive(Clone)]
struct Destination {
    sheet: usize,
    identity: u64,
    coordinates: u64,
    source: DraftSource,
}

#[derive(Clone)]
pub(crate) struct ValidationTarget {
    edit: SheetEditTarget,
    selection: GridSelection,
    group: std::collections::BTreeSet<usize>,
    destinations: Vec<Destination>,
    rule: Option<sheetcore::dv::DataValidation>,
    // Ctrl+Enter can fill a large selection. Keep the original projection
    // and a write generation, not a second copy of every cell.
    fill: Option<(u64, Vec<Rect>)>,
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
            Some(Destination {
                sheet: si,
                identity: sh.identity,
                coordinates: sh.coordinate_revision(),
                source: DraftSource::capture(&app.wb, sh, app.sel),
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
            window: None,
            moved: false,
        }
    }

    pub(crate) fn moved_by(&self, touched: impl Fn(usize, u32, u32) -> bool) -> bool {
        self.destinations.iter().any(|d| touched(d.sheet, self.edit.at.0, self.edit.at.1))
    }

    fn valid(&self, app: &SheetApp, alert: &DvAlert) -> bool {
        !self.moved
            && self.edit.is_current(app)
            && self.destinations.iter().all(|d| {
                app.wb.sheets.get(d.sheet).is_some_and(|sh| {
                    sh.identity == d.identity && !sh.hidden
                        && sh.coordinate_revision() == d.coordinates
                        && d.source == DraftSource::capture(&app.wb, sh, self.edit.at)
                })
            })
            && self.rule.as_ref() == sheetcore::dv::find(&app.wb.sheet(app.sheet_idx).dv, alert.r, alert.c)
            && self.fill.as_ref().is_none_or(|(gen_before, _)| *gen_before == app.doc_gen)
            && self.window.as_ref().is_none_or(|w| w.matches(app, &alert.buf))
    }
}

impl SheetApp {
    pub(super) fn defer_validation(&mut self, mut alert: DvAlert) {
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
                window.finish(self, &a.buf, false);
            }
            return;
        }
        let Some(mut target) = a.target.take() else {
            self.editor.dv_alert = Some(a);
            return;
        };
        let current = target.valid(self, &a);
        if current {
            target.selection.clone().restore(self);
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
            window.finish(self, &a.buf, true);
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
        } else {
            self.commit_edit(None)
        };
        self.editor.dv_force_once = false;
        self.interaction.selected_sheets = current_group;
        if let Some(window) = target.window {
            if !committed {
                self.cancel_edit();
            }
            window.finish(self, &a.buf, !committed);
        }
    }
}
