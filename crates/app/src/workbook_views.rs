use crate::{SheetApp, TabSlot};
use eframe::egui::{self, Pos2, Rect, Sense, Vec2};
use sheetcore::model::{Sheet, Workbook, cell_name};

pub(crate) struct WorkbookWindow {
    id: egui::ViewportId,
    doc: u64,
    sheet: u64,
    selected: (u32, u32),
    draft: Option<(DraftSource, crate::EditState)>,
    focus_input: bool,
    canvas: Option<Box<SheetApp>>,
    notice: String,
}

#[derive(Clone, PartialEq)]
pub(super) struct DraftSource {
    display: String,
    merge: Option<(u32, u32, u32, u32)>,
    cell: Option<sheetcore::model::Cell>,
    rich: Option<Vec<sheetcore::richtext::RichRun>>,
}

impl DraftSource {
    pub(crate) fn capture(book: &Workbook, sheet: &Sheet, pos: (u32, u32)) -> Self {
        let merge = sheet.merge_at(pos.0, pos.1);
        let pos = merge.map_or(pos, |m| (m.0, m.1));
        let cell = sheet.get(pos.0, pos.1).map(|cell| {
            let mut source = cell.into_owned();
            if source.formula.is_some() {
                source.value = sheetcore::model::Value::Empty;
            }
            source
        });
        Self {
            merge,
            display: input_text(book, sheet, pos),
            cell,
            rich: sheet.rich.get(&pos).cloned(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct WindowReturn {
    doc: u64,
    previous_doc: u64,
    previous_sheet: u64,
    selection: crate::cell_edit::GridSelection,
    scroll: (Vec2, Option<Vec2>),
    id: egui::ViewportId,
    source: DraftSource,
    sheet: u64,
    pos: (u32, u32),
}

impl WindowReturn {
    fn owns(&self, window: &WorkbookWindow, buf: &str) -> bool {
        window.id == self.id && window.doc == self.doc && window.sheet == self.sheet
            && window.selected == self.pos
            && window.draft.as_ref().is_some_and(|(src, edit)| *src == self.source && edit.buf == buf)
    }

    pub(crate) fn matches(&self, app: &SheetApp, buf: &str) -> bool {
        app.workspace.workbook_windows.iter().any(|w| self.owns(w, buf))
    }
}

impl WorkbookWindow {
    fn show_unavailable_draft(&mut self, ctx: &egui::Context) -> bool {
        let Some((_, input)) = &mut self.draft else {
            return false;
        };
        let mut discard = false;
        ctx.show_viewport_immediate(
            self.id,
            egui::ViewportBuilder::default().with_title(crate::i18n::pick("工作簿窗口 · 单元格草稿", "Workbook window · Cell draft")),
            |ctx, _| {
                let pal = crate::theme::palette();
                egui::CentralPanel::default().show(ctx, |ui| {
                    crate::ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        crate::ui_kit::dialog_section_title(ui, crate::i18n::pick("工作表暂不可用", "Worksheet unavailable"));
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(crate::i18n::format_ui!(
                                "{} 所在的工作表已隐藏、删除或关闭，草稿仍可复制。", "The worksheet containing {} is hidden, deleted or closed. You can still copy the draft.",
                                cell_name(self.selected.0, self.selected.1)
                            ))
                            .size(crate::ui_kit::T_SMALL)
                            .color(pal.text_weak),
                        );
                        ui.add_space(6.0);
                        ui.scope(|ui| {
                            let base_widgets = ui.visuals().widgets.clone();
                            crate::ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt(("wb_draft_scroll", self.id))
                                .max_height(260.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.visuals_mut().widgets = base_widgets;
                                    crate::ui_kit::multiline_edit(ui, &mut input.buf, |te| {
                                        te.desired_rows(6).desired_width(f32::INFINITY)
                                    });
                                });
                        });
                    });
                    crate::ui_kit::footer(ui, |ui| {
                        if crate::ui_kit::secondary_button(ui, crate::i18n::pick("丢弃草稿", "Discard draft")).clicked() {
                            discard = true;
                        }
                        if crate::ui_kit::primary_button(ui, crate::i18n::pick("复制草稿", "Copy draft")).clicked() {
                            ctx.copy_text(input.buf.clone());
                        }
                    });
                });
                if ctx.input(|i| i.viewport().close_requested()) && !discard {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
            },
        );
        if discard {
            self.draft = None;
        }
        true
    }
}

fn input_text(book: &Workbook, sheet: &Sheet, pos: (u32, u32)) -> String {
    let (r, c) = pos;
    let Some(cell) = sheet.get(r, c) else {
        return String::new();
    };
    let sid = sheet.style_of(r, c);
    let style = book.styles.get(sid);
    if let Some(formula) = cell.formula.as_deref() {
        if sheet.protection.is_some() && style.hidden {
            return String::new();
        }
        sheetcore::xlinks::display_formula(book, formula)
    } else {
        sheetcore::input_parse::format_cell_for_edit(
            book.date_system,
            &cell.value,
            &style.format,
            book.styles.quote_of(sid),
        )
    }
}

impl SheetApp {
    pub(crate) fn finish_window_return(&mut self, origin: WindowReturn, buf: &str, retry: bool) {
        if let Some(w) = self.workspace.workbook_windows.iter_mut().find(|w| origin.owns(w, buf)) {
            w.notice.clear();
            w.focus_input = retry;
            if !retry {
                w.draft = None;
            }
        }
        if origin.doc == self.doc_uid {
            if let Some(si) = self.wb.sheets.iter().position(|s| s.identity == origin.previous_sheet && !s.hidden) {
                self.sheet_idx = si;
                self.restore_grid_selection(origin.selection);
                (self.doc.view.scroll, self.interaction.scroll_target) = origin.scroll;
            }
            if let Some(slot) = self.find_tab_by_uid(origin.previous_doc) {
                self.switch_tab(slot);
            }
        }
    }

    pub(super) fn workbook_draft_window(&self, doc: Option<u64>) -> Option<egui::ViewportId> {
        self.workspace.workbook_windows
            .iter()
            .find(|w| {
                doc.is_none_or(|id| id == w.doc)
                    && w.draft
                        .as_ref()
                        .is_some_and(|(original, draft)| original.display != draft.buf)
            })
            .map(|w| w.id)
    }

    pub(crate) fn open_workbook_window(&mut self, doc: u64) {
        let Some(slot) = self.find_tab_by_uid(doc) else {
            return;
        };
        let (sheet, selected) = match &self.workspace.tabs[slot] {
            TabSlot::Active => (self.wb.sheet(self.sheet_idx).identity, self.sel),
            TabSlot::Parked(p) => (p.core.wb.sheet(p.core.sheet_idx).identity, p.core.sel),
        };
        self.workspace.workbook_windows.push(WorkbookWindow {
            id: egui::ViewportId::from_hash_of(("workbook", crate::next_doc_uid())),
            doc,
            sheet,
            selected,
            draft: None,
            focus_input: false,
            canvas: None,
            notice: String::new(),
        });
    }

    pub(super) fn show_workbook_windows(&mut self, ctx: &egui::Context) {
        let mut windows = std::mem::take(&mut self.workspace.workbook_windows);
        let finish_only = self.app.update_ui.required();
        windows.retain_mut(|w| {
            if finish_only && !w.draft.as_ref().is_some_and(|(old, edit)| old.display != edit.buf) {
                return true;
            }
            let Some(slot) = self.find_tab_by_uid(w.doc) else {
                return w.show_unavailable_draft(ctx);
            };
            let title = crate::i18n::format_ui!("{} · 工作簿窗口", "{} · Workbook window", self.tab_title(slot));
            let book = match &self.workspace.tabs[slot] {
                TabSlot::Active => &self.wb,
                TabSlot::Parked(p) => &p.core.wb,
            };
            let Some(first) = book.sheets.iter().find(|s| !s.hidden) else {
                return w.show_unavailable_draft(ctx);
            };
            if !book
                .sheets
                .iter()
                .any(|s| !s.hidden && s.identity == w.sheet)
            {
                if w.draft.is_some() {
                    return w.show_unavailable_draft(ctx);
                }
                w.sheet = first.identity;
                w.selected = (0, 0);
            }
            let mut commit = None;
            let mut undo = None;
            let mut close = false;
            ctx.show_viewport_immediate(
                w.id,
                egui::ViewportBuilder::default()
                    .with_title(title)
                    .with_inner_size([960., 680.])
                    .with_min_inner_size([360., 240.]),
                |ctx, _| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let (book, generation) = match &mut self.workspace.tabs[slot] {
                            TabSlot::Active => (&mut self.wb, self.doc_gen),
                            TabSlot::Parked(p) => (&mut p.core.wb, p.core.doc_gen),
                        };
                        let sheet_idx = book
                            .sheets
                            .iter()
                            .position(|s| s.identity == w.sheet)
                            .unwrap();
                        let sheet = &book.sheets[sheet_idx];
                        let pal = crate::theme::palette();
                        crate::ui_kit::dialog_card_frame(pal)
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let old = w.sheet;
                                    ui.add_enabled_ui(w.draft.is_none(), |ui| {
                                        let _ = crate::ui_kit::combo_box_custom(
                                            ui,
                                            ("wb_win_sheet", w.id),
                                            &sheet.name,
                                            148.0,
                                            |ui, close| {
                                                for s in book.sheets.iter().filter(|s| !s.hidden) {
                                                    if crate::ui_kit::combo_option_row(
                                                        ui,
                                                        &s.name,
                                                        w.sheet == s.identity,
                                                        136.0,
                                                    )
                                                    .clicked()
                                                    {
                                                        w.sheet = s.identity;
                                                        *close = true;
                                                    }
                                                }
                                            },
                                        );
                                    });
                                    if old != w.sheet {
                                        w.selected = (0, 0);
                                    }
                                    ui.label(
                                        egui::RichText::new(cell_name(w.selected.0, w.selected.1))
                                            .font(crate::ui_kit::medium_in(ctx, crate::ui_kit::T_BODY))
                                            .color(pal.text),
                                    );
                                    if let Some((_, input)) = &mut w.draft {
                                        input.guard_ime_keys(ctx);
                                        let field = ui
                                            .push_id(("window_input", w.id), |ui| {
                                                crate::ui_kit::singleline_edit(
                                                    ui,
                                                    &mut input.buf,
                                                    |te| te,
                                                )
                                            })
                                            .inner;
                                        if std::mem::take(&mut w.focus_input) {
                                            field.request_focus();
                                        }
                                        if crate::ui_kit::compact_button(ui, crate::i18n::pick("确定", "OK")).clicked()
                                            || ui.input(|i| i.key_pressed(egui::Key::Enter))
                                        {
                                            commit = w.draft.as_ref().map(|(original, ed)| {
                                                (original.clone(), ed.buf.clone())
                                            });
                                        } else if crate::ui_kit::compact_button(ui, crate::i18n::pick("取消", "Cancel")).clicked()
                                            || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                        {
                                            w.draft = None;
                                        }
                                    } else {
                                        let value = input_text(book, sheet, w.selected);
                                        if crate::ui_kit::compact_button(ui, crate::i18n::pick("编辑", "Edit")).clicked()
                                            || ui.input(|i| i.key_pressed(egui::Key::F2))
                                        {
                                            w.draft = Some((
                                                DraftSource::capture(book, sheet, w.selected),
                                                crate::EditState::new(value.clone()),
                                            ));
                                            w.focus_input = true;
                                        }
                                        ui.label(value);
                                        if crate::ui_kit::compact_button(ui, crate::i18n::pick("撤销", "Undo")).clicked()
                                            || ui.input_mut(|i| {
                                                i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)
                                            })
                                        {
                                            undo = Some(false);
                                        }
                                        if crate::ui_kit::compact_button(ui, crate::i18n::pick("重做", "Redo")).clicked()
                                            || ui.input_mut(|i| {
                                                i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y)
                                            })
                                        {
                                            undo = Some(true);
                                        }
                                    }
                                });
                            });
                        if !w.notice.is_empty() {
                            ui.label(
                                egui::RichText::new(&w.notice)
                                    .color(crate::theme::palette().warn_fg),
                            );
                        }
                        if !finish_only && w.sheet == sheet.identity {
                            let canvas = w.canvas.get_or_insert_with(|| {
                                SheetApp::new_with_prefs(
                                    ctx,
                                    None,
                                    Some(self.app.prefs.clone()),
                                )
                            });
                            canvas.doc_gen = generation;
                            canvas.doc_uid = w.doc;
                            canvas.sheet_idx = sheet_idx;
                            canvas.sel = w.selected;
                            canvas.sel_end = w.selected;
                            canvas.workspace.detached_pick = None;
                            // All viewport state, input, image caches and paint geometry belong to this canvas.
                            // Borrow the live model just for drawing; writes use the owning document's transaction pipeline.
                            std::mem::swap(book, &mut canvas.wb);
                            std::mem::swap(&mut self.caches.image_links, &mut canvas.caches.image_links);
                            canvas.draw_grid_contents(ui, ctx, true);
                            std::mem::swap(&mut self.caches.image_links, &mut canvas.caches.image_links);
                            std::mem::swap(book, &mut canvas.wb);
                            if let Some((pos, edit)) =
                                canvas.workspace.detached_pick.take().filter(|_| w.draft.is_none())
                            {
                                w.selected = pos;
                                if edit {
                                    let source =
                                        DraftSource::capture(book, &book.sheets[sheet_idx], pos);
                                    let input = crate::EditState::new(source.display.clone());
                                    w.draft = Some((source, input));
                                    w.focus_input = true;
                                    ctx.request_repaint();
                                }
                            }
                        }
                    });
                    close = ctx.input(|i| i.viewport().close_requested());
                    if close
                        && w.draft
                            .as_ref()
                            .is_some_and(|(before, after)| before.display != after.buf)
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                        close = false;
                        w.notice = crate::i18n::pick("请确认或取消当前单元格编辑后再关闭窗口", "Finish or cancel the current edit before closing this window").into();
                    }
                },
            );
            if let Some(redo) = undo {
                let previous = self.doc_uid;
                if self.editing.is_some() || self.editor.dv_alert.is_some() {
                    w.notice = crate::i18n::pick("请先完成主窗口中正在编辑的单元格", "Finish editing the cell in the main window first").into();
                } else {
                    self.switch_tab(slot);
                    if self.doc_uid == w.doc {
                        let main_sheet = self.wb.sheet(self.sheet_idx).identity;
                        self.remember_sheet_view_for(main_sheet);
                        let main_view = self.doc.view.sheet_views[&main_sheet].clone();
                        self.do_undo(redo);
                        w.notice.clone_from(&self.status);
                        if let Some(idx) = self
                            .wb
                            .sheets
                            .iter()
                            .position(|sh| sh.identity == main_sheet && !sh.hidden)
                        {
                            self.doc.view.sheet_views.insert(main_sheet, main_view);
                            self.load_sheet_view(idx);
                        }
                    }
                    if let Some(old) = self.find_tab_by_uid(previous) {
                        self.switch_tab(old);
                    }
                    ctx.request_repaint();
                }
            }
            if let Some((before, after)) = commit {
                match self.commit_window_input_from(w.doc, w.sheet, w.selected, &before, after, Some(w.id)) {
                    Ok(()) => {
                        w.draft = None;
                        w.notice.clear();
                    }
                    Err(message) => w.notice = message,
                }
                ctx.request_repaint();
            }
            !close
        });
        self.workspace.workbook_windows = windows;
    }

    #[cfg(test)]
    pub(super) fn commit_window_input(
        &mut self,
        doc: u64,
        sheet: u64,
        pos: (u32, u32),
        old: &DraftSource,
        input: String,
    ) -> Result<(), String> {
        self.commit_window_input_from(doc, sheet, pos, old, input, None)
    }

    fn commit_window_input_from(
        &mut self,
        doc: u64,
        sheet: u64,
        pos: (u32, u32),
        old: &DraftSource,
        input: String,
        viewport: Option<egui::ViewportId>,
    ) -> Result<(), String> {
        if self.editing.is_some() || self.editor.dv_alert.is_some() {
            return Err(crate::i18n::pick("请先完成主窗口中正在编辑的单元格", "Finish editing the cell in the main window first").into());
        }
        let previous = self.doc_uid;
        let slot = self.find_tab_by_uid(doc).ok_or(crate::i18n::pick("工作簿已关闭", "Workbook closed"))?;
        self.switch_tab(slot);
        if self.doc_uid != doc {
            return Err(self.status.clone());
        }
        let previous_si = self.sheet_idx;
        let previous_sel = crate::cell_edit::GridSelection::capture(self);
        if !self.doc.view.extra_sel.is_empty() {
            self.doc.view.extra_sel.clear();
            self.doc.view.bump_extra_sel_rev();
        }
        self.interaction.nav_rect = None;
        let grouped = std::mem::take(&mut self.interaction.selected_sheets);
        let scroll = (self.doc.view.scroll, self.interaction.scroll_target);
        let result = (|| {
            let si = self
                .wb
                .sheets
                .iter()
                .position(|s| s.identity == sheet && !s.hidden)
                .ok_or(crate::i18n::pick("工作表已关闭或隐藏", "Worksheet closed or hidden"))?;
            if DraftSource::capture(&self.wb, self.wb.sheet(si), pos) != *old {
                return Err(crate::i18n::pick("该单元格已被修改，请取消后重新编辑", "The cell has changed. Cancel and edit it again.").into());
            }
            self.sheet_idx = si;
            self.sel = old.merge.map_or(pos, |m| (m.0, m.1));
            self.sel_end = self.sel;
            if !self.write_preflight(&[self.sel], "独立窗口编辑") {
                return Err(self.status.clone());
            }
            if input == old.display {
                return Ok(());
            }
            self.begin_edit(None);
            let Some(ed) = &mut self.editing else {
                return Err(self.status.clone());
            };
            ed.buf = input;
            if !self.commit_edit(None) {
                // A validation confirmation stays attached to the document and cell that opened it.
                if self.editor.dv_alert.is_none() {
                    self.cancel_edit();
                }
                return Err(self.status.clone());
            }
            Ok(())
        })();
        self.interaction.selected_sheets = grouped;
        let previous_sheet = self.wb.sheet(previous_si).identity;
        if let Some(alert) = self.editor.dv_alert.as_mut() {
            if let (Some(id), Some(target)) = (viewport, alert.target.as_mut()) {
                target.window = Some(WindowReturn {
                    doc, previous_doc: previous, previous_sheet, selection: previous_sel, scroll,
                    id, source: old.clone(), sheet, pos,
                });
            }
        } else {
            self.sheet_idx = previous_si;
            (self.doc.view.scroll, self.interaction.scroll_target) = scroll;
            self.restore_grid_selection(previous_sel);
            if let Some(slot) = self.find_tab_by_uid(previous) {
                self.switch_tab(slot);
            }
        }
        result
    }

    pub(super) fn move_page_break(&mut self, horizontal: bool, old: u32, new: u32) {
        if new == old || !self.finish_edit_for_selection_command() || self.edit_blocked() {
            return;
        }
        let si = self.sheet_idx;
        let Some(before) = self.wb.capture_page_setup(si) else {
            return;
        };
        let mut after = before.clone();
        let breaks = if horizontal {
            &mut after.row_breaks
        } else {
            &mut after.col_breaks
        };
        breaks.retain(|&n| n != old);
        breaks.push(new);
        breaks.sort_unstable();
        breaks.dedup();
        if self
            .commit_peer_eq_meta(
                si,
                "移动分页符",
                sheetcore::sync::SheetMetaKind::PageSetup {
                    before: Box::new(before),
                    after: Box::new(after),
                },
            )
            .unwrap_or(false)
        {
            self.status = crate::i18n::format_ui!(
                "已移动分页符至第 {} {}前", "Page break moved before {1} {0}",
                new + 1,
                if horizontal { crate::i18n::pick("行", "row") } else { crate::i18n::pick("列", "column") }
            );
        }
    }
}

pub(crate) struct SplitGrid {
    sizes: Vec2,
    offsets: [Vec2; 4],
    active: usize,
}

impl SplitGrid {
    pub(crate) fn active_and_offsets(&self) -> (usize, [Vec2; 4]) {
        (self.active, self.offsets)
    }

    pub(crate) fn set_offsets(&mut self, offsets: [Vec2; 4]) {
        self.offsets = offsets;
    }
}

impl SheetApp {
    pub(super) fn draw_split_grid(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        split: (u32, u32),
    ) {
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let key = (self.doc_uid, self.wb.sheet(self.sheet_idx).identity);
        let (cols, rows) = self.view_axes();
        let mut panes = self
            .workspace.split_grids
            .remove(&key)
            .map(|mut panes| {
                panes.offsets[panes.active] = self.doc.view.scroll;
                panes
            })
            .unwrap_or_else(|| {
                let displacement = Vec2::new(
                    (cols.pos(split.1) - self.doc.view.scroll.x).clamp(0., rect.width().max(0.)),
                    (rows.pos(split.0) - self.doc.view.scroll.y).clamp(0., rect.height().max(0.)),
                );
                let offsets = [
                    self.doc.view.scroll,
                    self.doc.view.scroll + Vec2::new(displacement.x, 0.),
                    self.doc.view.scroll + Vec2::new(0., displacement.y),
                    self.doc.view.scroll + displacement,
                ];
                SplitGrid {
                    sizes: displacement + Vec2::new(crate::HEAD_W, crate::HEAD_H),
                    offsets,
                    active: 3,
                }
            });
        let mut split = split;
        let mut bars = vec![];
        for vertical in [true, false] {
            let (axis, dimension, offset) = if vertical {
                (&mut split.1, rect.width(), &mut panes.sizes.x)
            } else {
                (&mut split.0, rect.height(), &mut panes.sizes.y)
            };
            if *axis == 0 {
                continue;
            }
            *offset = offset.clamp(
                (dimension * 0.3).min(70.),
                (dimension * 0.7).max(dimension - 70.),
            );
            let bar = if vertical {
                Rect::from_min_max(
                    Pos2::new(rect.left() + *offset - 3., rect.top()),
                    Pos2::new(rect.left() + *offset + 3., rect.bottom()),
                )
            } else {
                Rect::from_min_max(
                    Pos2::new(rect.left(), rect.top() + *offset - 3.),
                    Pos2::new(rect.right(), rect.top() + *offset + 3.),
                )
            };
            let handle = ui.interact(
                bar,
                ui.make_persistent_id(("split_separator", vertical)),
                Sense::click_and_drag(),
            );
            if handle.hovered() || handle.dragged() {
                ctx.set_cursor_icon(if vertical {
                    egui::CursorIcon::ResizeHorizontal
                } else {
                    egui::CursorIcon::ResizeVertical
                });
            }
            if handle.double_clicked() {
                *axis = 0;
            } else if handle.dragged() {
                *offset += if vertical {
                    handle.drag_delta().x
                } else {
                    handle.drag_delta().y
                };
                ctx.request_repaint();
            }
            bars.push(bar);
        }
        if split == (0, 0) {
            ctx.request_repaint();
            return;
        }
        let x = rect.left() + panes.sizes.x;
        let y = rect.top() + panes.sizes.y;
        let mut tiles = Vec::new();
        for i in 0..4 {
            let left = i % 2 == 0;
            let top = i < 2;
            if (left && split.1 == 0) || (top && split.0 == 0) {
                continue;
            }
            let tile = Rect::from_min_max(
                Pos2::new(
                    if left || split.1 == 0 {
                        rect.left()
                    } else {
                        x + 3.
                    },
                    if top || split.0 == 0 {
                        rect.top()
                    } else {
                        y + 3.
                    },
                ),
                Pos2::new(
                    if left { x - 3. } else { rect.right() },
                    if top { y - 3. } else { rect.bottom() },
                ),
            );
            if tile.is_positive() {
                tiles.push((i, tile));
            }
        }
        if !tiles.iter().any(|(i, _)| *i == panes.active) {
            panes.active = 3;
        }
        let picking_formula = self.can_mouse_pick_formula_ref(false);
        if !self.chrome.dialog_modal
            && !self.chrome.palette_open
            && !self.chrome.file_menu_open
            && self.interaction.ctx_menu.is_none()
            && let Some(pos) = ctx.input(|i| {
                i.pointer
                    .any_pressed()
                    .then(|| i.pointer.interact_pos())
                    .flatten()
            })
            && !self.interaction.ctx_rects.iter().any(|r| r.contains(pos))
            && !crate::ui_kit::pointer_over_floating_window(ctx, pos)
            && ctx
                .layer_id_at(pos)
                .is_none_or(|lid| lid.order <= ui.layer_id().order)
            && let Some(&(i, _)) = tiles.iter().find(|(_, tile)| tile.contains(pos))
            && i != panes.active
            && (picking_formula || self.finish_pending_edit())
        {
            panes.active = i;
        }
        // The active pane renders last so keyboard navigation and the formula editor retain its geometry.
        tiles.sort_by_key(|(i, _)| *i == panes.active);
        let tile_count = tiles.len();
        self.caches.cf_inputs.prepare_split_frame(&mut self.caches.cf_cache);
        let mut other_hits = Vec::with_capacity(tile_count - 1);
        for (order_idx, (i, tile)) in tiles.into_iter().enumerate() {
            let is_last = order_idx + 1 == tile_count;
            self.caches.cf_inputs.enter_split_slot(i, &mut self.caches.cf_cache);
            self.doc.view.scroll = panes.offsets[i];
            self.interaction.scroll_target = None;
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("split_grid", key, i))
                    .max_rect(tile),
            );
            child.set_clip_rect(tile.intersect(ui.clip_rect()));
            self.draw_grid_contents(&mut child, ctx, i != panes.active);
            // Keep wheel scrolling responsive when another quadrant has keyboard focus.
            panes.offsets[i] = self.interaction.scroll_target.take().unwrap_or(self.doc.view.scroll);
            self.caches.cf_inputs.leave_split_slot(i, is_last, &mut self.caches.cf_cache);
            if !is_last {
                other_hits.extend(self.interaction.last_grid_hit.take());
            }
        }
        self.caches.cf_inputs.finish_split_frame();
        self.interaction.split_grid_hits = other_hits;
        let split_bar_col = crate::theme::palette().card_border;
        for bar in bars {
            ui.painter().rect_filled(bar, 0., split_bar_col);
        }
        self.doc.view.scroll = panes.offsets[panes.active];
        self.doc.view.split_scroll = panes.offsets[0];
        self.workspace.split_grids.insert(key, panes);
        self.doc.view.split_panes = Some(split);
    }
}

#[cfg(test)]
mod window_and_object_review {
    use super::*;
    use crate::chart_view::{ChartInteractionOut, ChartQuickAction};
    use sheetcore::{
        charts::{Chart, Series},
        model::Value,
    };

    #[test]
    fn editing_another_window_updates_the_original_workbook_and_rejects_a_stale_draft() {
        let _env = crate::test_env::TestEnv::new("edit-detached-workbook");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.open_workbook_window(app.doc_uid);
        let original = DraftSource::capture(&app.wb, &app.wb.sheets[0], (1, 1));
        let doc = app.doc_uid;
        let sheet = app.wb.sheets[0].identity;
        app.sel = (8, 4);
        app.sel_end = app.sel;
        app.open_in_new_tab(Default::default());
        let another = app.doc_uid;
        app.commit_window_input(doc, sheet, (1, 1), &original, "=1+2".into())
            .unwrap();
        assert_eq!(app.doc_uid, another);
        assert!(app.wb.sheets[0].get(1, 1).is_none());
        assert!(
            app.commit_window_input(doc, sheet, (1, 1), &original, "4".into())
                .is_err()
        );
        app.switch_tab(0);
        assert_eq!(app.sel, (8, 4));
        assert_eq!(app.wb.sheets[0].value(1, 1), Value::Number(3.));
        app.do_undo(false);
        assert!(app.wb.sheets[0].get(1, 1).is_none());
    }

    #[test]
    fn detached_draft_compares_cell_type_and_runs_and_survives_removal_of_its_sheet() {
        use sheetcore::{model::Cell, richtext::RichRun};
        let _env = crate::test_env::TestEnv::new("unavailable-window-draft");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let doc = app.doc_uid;
        let sheet = app.wb.sheets[0].identity;
        let pos = (0, 0);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(1.),
                formula: None,
            },
        );
        let numeric = DraftSource::capture(&app.wb, &app.wb.sheets[0], pos);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("1".into()),
                formula: None,
            },
        );
        let text = DraftSource::capture(&app.wb, &app.wb.sheets[0], pos);
        assert_eq!(numeric.display, text.display);
        assert!(
            app.commit_window_input(doc, sheet, pos, &numeric, "2".into())
                .is_err()
        );
        let mut run = RichRun::plain("1");
        run.bold = true;
        app.wb.sheets[0].rich.insert(pos, vec![run]);
        assert!(
            app.commit_window_input(doc, sheet, pos, &text, "2".into())
                .is_err()
        );
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("1".into()));

        app.open_workbook_window(doc);
        let source = DraftSource::capture(&app.wb, &app.wb.sheets[0], pos);
        app.workspace.workbook_windows[0].draft = Some((source, crate::EditState::new("未提交".into())));
        let window = app.workspace.workbook_windows[0].id;
        app.wb.sheets.push(Sheet::new("其它"));
        app.wb.sheets[0].hidden = true;
        let frame = |app: &mut SheetApp| {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                app.show_workbook_windows(ctx)
            });
        };
        frame(&mut app);
        assert_eq!(app.workbook_draft_window(Some(doc)), Some(window));
        app.wb.sheets.remove(0);
        frame(&mut app);
        assert_eq!(
            app.workspace.workbook_windows[0].draft.as_ref().unwrap().1.buf,
            "未提交"
        );
        app.request_close_tab(0);
        assert_eq!(app.doc_uid, doc);
        app.doc_uid = crate::next_doc_uid(); // Simulate an owner removed outside the tab UI.
        frame(&mut app);
        assert_eq!(
            app.workspace.workbook_windows[0].draft.as_ref().unwrap().1.buf,
            "未提交"
        );
    }

    #[test]
    fn independent_viewport_renders_shared_cells_and_commits_after_ime_confirmation() {
        use std::{cell::RefCell, rc::Rc};
        let _env = crate::test_env::TestEnv::new("independent-grid-editor");
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let events = Rc::new(RefCell::new(Vec::new()));
        let queued = events.clone();
        egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
            let mut raw = egui::RawInput {
                viewport_id: viewport.ids.this,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(940., 660.))),
                events: queued.borrow_mut().drain(..).collect(),
                ..Default::default()
            };
            raw.viewports.insert(
                viewport.ids.this,
                egui::ViewportInfo {
                    parent: Some(viewport.ids.parent),
                    focused: Some(true),
                    ..Default::default()
                },
            );
            let _ = ctx.run(raw, |ctx| (viewport.viewport_ui_cb)(ctx));
        });
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.open_workbook_window(app.doc_uid);
        app.sel = (8, 9);
        app.sel_end = app.sel;
        let frame = |app: &mut SheetApp, next: Vec<egui::Event>| {
            events.replace(next);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                app.show_workbook_windows(ctx)
            });
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        frame(&mut app, vec![key(egui::Key::F2, Default::default())]);
        frame(&mut app, vec![]);
        assert!(app.workspace.workbook_windows[0].draft.is_some());
        frame(
            &mut app,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit("jin".into())),
                key(egui::Key::Enter, Default::default()),
            ],
        );
        assert!(app.workspace.workbook_windows[0].draft.is_some());
        frame(
            &mut app,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("金".into())),
                key(egui::Key::Enter, Default::default()),
            ],
        );
        assert!(app.workspace.workbook_windows[0].draft.is_some());
        frame(&mut app, vec![key(egui::Key::Enter, Default::default())]);
        assert!(app.workspace.workbook_windows[0].draft.is_none());
        assert_eq!(app.sel, (8, 9));
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("金".into()));
        frame(&mut app, vec![key(egui::Key::Z, egui::Modifiers::COMMAND)]);
        assert!(app.wb.sheets[0].get(0, 0).is_none());
        frame(&mut app, vec![key(egui::Key::Y, egui::Modifiers::COMMAND)]);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("金".into()));
    }

    #[test]
    fn page_breaks_and_chart_transforms_undo_and_roundtrip_through_xlsx() {
        let env = crate::test_env::TestEnv::new("objects-save-reopen");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].page.row_breaks = vec![3, 7, 9];
        app.move_page_break(true, 7, 5);
        assert_eq!(app.wb.sheets[0].page.row_breaks, [3, 5, 9]);
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].page.row_breaks, [3, 7, 9]);
        app.do_undo(true);
        for name in ["First", "Second"] {
            app.insert_chart_in_memory(Chart {
                title: name.into(),
                series: vec![Series {
                    vals: vec![3., 8.],
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        let mut img = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 4)
            .write_to(&mut img, image::ImageFormat::Png)
            .unwrap();
        app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            part: "xl/media/test.png".into(),
            data: Some(std::sync::Arc::new(img.into_inner())),
            rect: (0, 0, 6, 4),
            ..Default::default()
        });
        app.wb.sheets[0].pictures_dirty = true;
        let path = env.path("objects.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(app.wb.sheets[0].pictures.len(), 1);
        assert_eq!(
            app.wb.sheets[0]
                .charts
                .iter()
                .map(|ch| ch.picture_depth)
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
        app.pic_zorder(0, true);
        assert_eq!(app.undo.undo_label(), Some("图片置顶"));
        assert!(app.wb.sheets[0].charts.iter().all(|c| c.picture_depth == 0));
        app.do_undo(false);
        assert!(
            app.wb.sheets[0].charts.iter().all(|c| c.picture_depth >= 1),
            "status={}, depths={:?}",
            app.status,
            app.wb.sheets[0]
                .charts
                .iter()
                .map(|c| c.picture_depth)
                .collect::<Vec<_>>()
        );
        app.do_undo(true);
        let anchors: Vec<_> = app.wb.sheets[0].charts.iter().map(|c| c.anchor).collect();
        app.reorder_chart(0, true);
        app.apply_chart_ctx_action(1, crate::chart_ctx_menu::ChartCtxAction::Rotate90Cw);
        app.copy_selection_as_picture(&ctx);
        let (w, h, bytes) = app.clipboard.clip_pic.as_ref().expect("chart PNG");
        assert!(*w > 100 && *h > 100 && bytes.starts_with(b"\x89PNG"));
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].charts[1].rotation, 0);
        app.do_undo(true);
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let wb = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].page.row_breaks, [3, 5, 9]);
        let charts = &wb.sheets[0].charts;
        assert_eq!(
            (
                charts[0].title.as_str(),
                charts[0].anchor,
                charts[0].picture_depth
            ),
            ("Second", anchors[1], 0)
        );
        assert_eq!(charts[1].picture_depth, 1);
        assert_eq!(wb.sheets[0].pictures.len(), 1);
        assert_eq!(
            (
                charts[1].title.as_str(),
                charts[1].anchor,
                charts[1].rotation
            ),
            ("First", anchors[0], 90 * 60_000)
        );
    }

    fn pointer(pos: Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            },
        ]
    }

    #[test]
    fn all_picture_resize_handles_change_only_their_own_edges_and_undo() {
        let _env = crate::test_env::TestEnv::new("eight-picture-handles");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (3, 2, 9, 6),
            ..Default::default()
        });
        let frame = |app: &mut SheetApp, events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 720.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        frame(&mut app, vec![]);
        let edges = |app: &SheetApp| {
            let sh = &app.wb.sheets[0];
            let pic = &sh.pictures[0];
            let (r1, c1, r2, c2) = pic.rect;
            [
                sh.cols.pos(c1),
                sh.rows.pos(r1),
                sh.cols.pos(c2),
                sh.rows.pos(r2),
            ]
            .into_iter()
            .zip(pic.off)
            .map(|(base, off)| base + off as f32 / 9525.)
            .collect::<Vec<_>>()
        };
        let original = edges(&app);
        let origin = app.interaction.last_pane + Vec2::new(crate::HEAD_W, crate::HEAD_H);
        let rect = Rect::from_min_max(
            origin + Vec2::new(original[0], original[1]),
            origin + Vec2::new(original[2], original[3]),
        );
        for (handle, affected) in [
            (rect.left_top(), [true, true, false, false]),
            (rect.center_top(), [false, true, false, false]),
            (rect.right_top(), [false, true, true, false]),
            (rect.right_center(), [false, false, true, false]),
            (rect.right_bottom(), [false, false, true, true]),
            (rect.center_bottom(), [false, false, false, true]),
            (rect.left_bottom(), [true, false, false, true]),
            (rect.left_center(), [true, false, false, false]),
        ] {
            app.set_canvas_focus(crate::app_state::CanvasFocus::Picture(0));
            frame(&mut app, vec![egui::Event::PointerMoved(handle)]);
            frame(&mut app, pointer(handle, true));
            let end = handle + Vec2::new(13., 11.);
            frame(&mut app, vec![egui::Event::PointerMoved(end)]);
            frame(&mut app, pointer(end, false));
            for (i, (a, b)) in edges(&app).into_iter().zip(&original).enumerate() {
                assert_eq!(
                    (a - b).abs() > 0.25,
                    affected[i],
                    "handle={handle:?}, edge={i}"
                );
            }
            app.do_undo(false);
            assert_eq!(edges(&app), original);
        }
    }


    fn draw_pages(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::CursorIcon {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1900., 1800.))),
            events,
            ..Default::default()
        };
        ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        })
        .platform_output
        .cursor_icon
    }

    #[test]
    fn m4x_1127_fill_handle_cursor_follows_the_painted_corner() {
        let _env = crate::test_env::TestEnv::new("m4x-handle");
        for percent in [50, 100, 150] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.doc.view.view_mode = 1;
            let sh = app.wb.sheet_mut(0);
            sh.page.print_area = Some((0, 0, 10, 4));
            sh.page.scale = percent;
            sh.cols.set(0, 80.);
            sh.rows.set(0, 20.);
            draw_pages(&mut app, &ctx, vec![]);
            let g = &app.caches.page_geometry.as_ref().unwrap().2;
            let p = egui::pos2(
                app.interaction.last_pane.x + crate::HEAD_W + g.to_page_x(0.),
                app.interaction.last_pane.y + crate::HEAD_H + g.to_page_y(0.),
            ) + Vec2::new(80., 20.) * (percent as f32 / 100.);
            draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(p)]);
            let cursor = draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(p)]);
            assert_eq!(cursor, egui::CursorIcon::Crosshair, "{percent} at {p:?}");
        }
    }

    #[test]
    fn m4x_1129_layout_gaps_neither_change_selection_nor_pick_formula_references() {
        let _env = crate::test_env::TestEnv::new("m4x-gaps");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.doc.view.view_mode = 1;
        let sh = app.wb.sheet_mut(0);
        sh.page.print_area = Some((0, 0, 15, 7));
        sh.page.row_breaks = vec![3];
        sh.page.col_breaks = vec![4];
        for c in 0..6 {
            sh.cols.set(c, 80.);
        }
        sh.rows.set(0, 20.);
        sh.set(0, 5, sheetcore::Cell { value: sheetcore::Value::Number(6.), formula: None });
        app.sel_end = (0, 5);
        draw_pages(&mut app, &ctx, vec![]);
        let g = &app.caches.page_geometry.as_ref().unwrap().2;
        let x = app.interaction.last_pane.x + crate::HEAD_W + crate::grid::PAGE_PAD;
        let y = app.interaction.last_pane.y + crate::HEAD_H + crate::grid::PAGE_PAD;
        let gaps = [
            egui::pos2(x + g.paper_w + 12., y + g.mt + 30.),
            egui::pos2(x + g.ml + 110., y + g.paper_h + 12.),
        ];
        let handle = egui::pos2(
            app.interaction.last_pane.x + crate::HEAD_W + g.to_page_x(400.) + 80.,
            app.interaction.last_pane.y + crate::HEAD_H + g.to_page_y(0.) + 20.,
        );
        let before = app.undo.depth();
        draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(handle)]);
        draw_pages(&mut app, &ctx, pointer(handle, true));
        // egui recognizes click-and-drag only once the pointer crosses its drag threshold.
        draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(handle - Vec2::new(15., 5.))]);
        assert!(app.interaction.fill_drag.is_some(), "handle={handle:?}");
        draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(gaps[0])]);
        draw_pages(&mut app, &ctx, pointer(gaps[0], false));
        assert!(app.interaction.fill_drag.is_none());
        assert_eq!(app.sel_end, (0, 5));
        assert_eq!(app.undo.depth(), before);
        assert_eq!(app.wb.sheet(0).value(0, 5), sheetcore::Value::Number(6.));
        let active = app.sel;
        app.workspace.detached_canvas = true;
        for p in gaps {
            assert!(app.grid_cell_at_pos(p).is_none());
            draw_pages(&mut app, &ctx, pointer(p, true));
            draw_pages(&mut app, &ctx, pointer(p, false));
            assert!(app.workspace.detached_pick.is_none());
        }
        app.workspace.detached_canvas = false;
        for formula in [false, true] {
            if formula {
                app.begin_edit(Some("=".into()));
                draw_pages(&mut app, &ctx, vec![]);
            }
            for p in gaps {
                draw_pages(&mut app, &ctx, pointer(p, true));
                draw_pages(&mut app, &ctx, pointer(p, false));
                assert_eq!(app.sel, active);
                if formula {
                    assert_eq!(app.editing.as_ref().unwrap().buf, "=");
                }
            }
        }
    }

    #[test]
    fn m4x_1128_normal_break_drag_replaces_the_original_across_density_and_zoom() {
        let env = crate::test_env::TestEnv::new("m4x-density");
        for density in 0..=2 {
            for zoom in [0.75, 1., 1.25] {
                let ctx = egui::Context::default();
                let mut app = SheetApp::new_with_context(&ctx, None);
                app.app.prefs.grid_density = density;
                app.doc.view.zoom = zoom;
                app.doc.view.show_pages = true;
                let sh = app.wb.sheet_mut(0);
                sh.page.print_area = Some((0, 0, 39, 5));
                sh.page.row_breaks = vec![30];
                draw_pages(&mut app, &ctx, vec![]);
                let (_, rows) = app.view_axes();
                let start = app.interaction.last_pane;
                let pt = |r| egui::pos2(start.x + 155., start.y + crate::HEAD_H + rows.pos(r));
                let new = pt(34) + Vec2::new(0., 3.);
                draw_pages(&mut app, &ctx, pointer(pt(30), true));
                draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(new)]);
                draw_pages(&mut app, &ctx, pointer(new, false));
                assert_eq!(app.wb.sheet(0).page.row_breaks, [34], "density={density}, zoom={zoom}");
                let path = env.path(&format!("density-{density}-{zoom}.xlsx"));
                sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
                assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).page.row_breaks, [34]);
                app.do_undo(false);
                assert_eq!(app.wb.sheet(0).page.row_breaks, [30]);
                for mode in [1, 2] {
                    app.doc.view.view_mode = mode;
                    draw_pages(&mut app, &ctx, vec![]);
                    let geo = &app.caches.page_geometry.as_ref().unwrap().2;
                    let (_, rows) = app.view_axes();
                    assert!((geo.by[0] - rows.pos(30) * geo.scale).abs() < 0.01);
                    assert!(geo.to_page_y(rows.pos(30)) > geo.to_page_y(rows.pos(29)) + rows.size(29) * geo.scale);
                }
            }
        }
    }

    #[test]
    fn m4x_1640_filtered_break_drag_preserves_original_index_and_blocks_coincident_lines() {
        let env = crate::test_env::TestEnv::new("m4x-hidden");
        for collapsed in [false, true] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.doc.view.show_pages = true;
            let sh = app.wb.sheet_mut(0);
            sh.page.print_area = Some((0, 0, 110, 5));
            let original = if collapsed { vec![20, 50] } else { vec![20] };
            sh.page.row_breaks = original.clone();
            sh.hidden_rows.insert_range(1, 96);
            draw_pages(&mut app, &ctx, vec![]);
            let (_, rows) = app.view_axes();
            let start = app.interaction.last_pane;
            let pt = |r| egui::pos2(start.x + 150., start.y + crate::HEAD_H + rows.pos(r));
            let new = pt(101) + Vec2::new(0., 3.);
            draw_pages(&mut app, &ctx, pointer(pt(20), true));
            draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(new)]);
            draw_pages(&mut app, &ctx, pointer(new, false));
            app.wb.sheet_mut(0).hidden_rows.clear();
            if collapsed {
                assert_eq!(app.wb.sheet(0).page.row_breaks, original);
            } else {
                assert_eq!(app.wb.sheet(0).page.row_breaks, [101]);
                let path = env.path("break.xlsx");
                sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
                assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).page.row_breaks, [101]);
                app.do_undo(false);
                assert_eq!(app.wb.sheet(0).page.row_breaks, original);
            }
        }
    }

    #[test]
    fn m4x_1130_drag_across_one_and_a_quarter_columns_reopens_at_same_offset() {
        use sheetcore::charts::{ChartPlacement, EMU_PER_PX as EMU};
        let env = crate::test_env::TestEnv::new("m4x-chart-drag");
        for percent in [50, 100, 150] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.doc.view.view_mode = 1;
            let sh = app.wb.sheet_mut(0);
            for c in 0..=8 {
                sh.cols.set(c, 80.);
            }
            sh.page.print_area = Some((0, 0, 12, 8));
            sh.page.scale = percent;
            let id = app
                .insert_chart_in_memory(Chart {
                    title: "Sales".into(),
                    series: vec![Series {
                        vals: vec![3., 8.],
                        ..Default::default()
                    }],
                    anchor: (1, 1, 6, 3),
                    placement: ChartPlacement::FreeSize {
                        col_off: 0,
                        row_off: 0,
                        width_emu: 120 * EMU,
                        height_emu: 96 * EMU,
                    },
                    ..Default::default()
                })
                .unwrap();
            app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(id));
            draw_pages(&mut app, &ctx, vec![]);
            let chart = app.chart_studio.last_selected_chart_rect.unwrap();
            let scale = percent as f32 / 100.;
            assert!((chart.width() - 120. * scale).abs() < 0.1, "{percent} {chart:?}");
            let p = chart.center();
            let q = p + Vec2::new(100. * scale, 0.);
            draw_pages(&mut app, &ctx, pointer(p, true));
            draw_pages(&mut app, &ctx, vec![egui::Event::PointerMoved(q)]);
            draw_pages(&mut app, &ctx, pointer(q, false));
            app.doc.view.view_mode = 0;
            draw_pages(&mut app, &ctx, vec![]);
            let path = env.path(&format!("chart-{percent}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
            let disk = sheetcore::xlsx::load(&path).unwrap();
            for sh in [app.wb.sheet(0), disk.sheet(0)] {
                let ch = &sh.charts[0];
                assert_eq!(ch.anchor.1, 2, "{percent} {:?}", ch.anchor);
                let ChartPlacement::FreeSize { col_off, width_emu, .. } = ch.placement else {
                    panic!()
                };
                assert!(
                    (col_off - 20 * EMU).abs() < 10 && width_emu == 120 * EMU,
                    "{percent} {col_off} {width_emu}"
                );
            }
        }
    }

    #[test]
    fn page_preview_blue_edge_accepts_a_drag_and_keeps_other_manual_breaks() {
        let _env = crate::test_env::TestEnv::new("page-preview-edge-drag");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.doc.view.view_mode = 2;
        app.doc.view.show_pages = false;
        app.wb.sheets[0].page.print_area = Some((0, 0, 40, 8));
        app.wb.sheets[0].page.row_breaks = vec![10, 30];
        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1300., 1700.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        draw(&mut app, vec![]);
        let g = &app.caches.page_geometry.as_ref().unwrap().2;
        let old = egui::pos2(
            app.interaction.last_pane.x + 150.,
            app.interaction.last_pane.y + crate::HEAD_H + 18. + g.paper_h,
        );
        let target = egui::pos2(
            old.x,
            app.interaction.last_pane.y + crate::HEAD_H + 18. + 6.3 * app.wb.sheets[0].rows.size(0) * g.scale,
        );
        draw(&mut app, pointer(old, true));
        draw(&mut app, vec![egui::Event::PointerMoved(target)]);
        draw(&mut app, pointer(target, false));
        assert_eq!(app.wb.sheets[0].page.row_breaks, [6, 30]);
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].page.row_breaks, [10, 30]);
    }

    #[test]
    fn dragging_single_document_tab_outside_strip_opens_a_shared_window() {
        let _env = crate::test_env::TestEnv::new("tear-out-only-tab");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200., 680.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| app.draw_wps_title_bar(ctx));
        };
        draw(&mut app, vec![]);
        let center = ctx
            .read_response(egui::Id::new(("wps_doctab", app.doc_uid)))
            .unwrap()
            .rect
            .center();
        let dropped = center + Vec2::new(4., 95.);
        draw(&mut app, pointer(center, true));
        draw(&mut app, vec![egui::Event::PointerMoved(dropped)]);
        draw(&mut app, pointer(dropped, false));
        assert_eq!(app.workspace.workbook_windows.len(), 1);
        assert_eq!(app.workspace.workbook_windows[0].doc, app.doc_uid);
    }

    #[test]
    fn scrolling_one_quadrant_leaves_the_other_three_in_place() {
        let _env = crate::test_env::TestEnv::new("split-wheel");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.sel = (4, 3);
        app.sel_end = app.sel;
        app.toggle_split_panes();
        let key = (app.doc_uid, app.wb.sheets[0].identity);
        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(920., 540.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        draw(&mut app, vec![]);
        let initial = app.workspace.split_grids[&key].offsets;
        let pos = Pos2::new(112., 64.);
        draw(&mut app, vec![egui::Event::PointerMoved(pos)]);
        draw(
            &mut app,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0., -70.),
                modifiers: Default::default(),
            }],
        );
        let after = app.workspace.split_grids[&key].offsets;
        assert!(after[0].y > initial[0].y);
        assert_eq!(after[1..], initial[1..]);
        let top_right = Pos2::new(800., 64.);
        draw(&mut app, vec![egui::Event::PointerMoved(top_right)]);
        let before = app.workspace.split_grids[&key].offsets;
        draw(
            &mut app,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(-54., 0.),
                modifiers: Default::default(),
            }],
        );
        let moved = app.workspace.split_grids[&key].offsets;
        assert!(moved[1].x > before[1].x);
        assert_eq!(moved[0], before[0]);
        assert_eq!(moved[2..], before[2..]);
    }
}

#[cfg(test)]
mod detached_draft_regressions {
    use super::*;
    use crate::{DvAlertChoice, test_env::TestEnv};
    use sheetcore::{Cell, Value, dv::{DataValidation, DvKind, DvOp, DvStyle}, xlsx};

    fn number(value: f64) -> Cell {
        Cell { value: Value::Number(value), formula: None }
    }

    fn app(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a
    }

    #[test]
    fn warning_keeps_the_originating_windows_group_scope() {
        let env = TestEnv::new("draft-window-warning");
        env.sc("SC_AUTO_SHARE", "0");
        for (case, detached, grouped, input, choice, expected) in [
            ("valid", true, true, "9", None, [9., 700.]),
            ("cancel", true, true, "99", Some(DvAlertChoice::Cancel), [1., 700.]),
            ("retry", true, true, "99", Some(DvAlertChoice::Secondary), [1., 700.]),
            ("solo", true, false, "99", Some(DvAlertChoice::Primary), [99., 700.]),
            ("main", false, true, "99", Some(DvAlertChoice::Primary), [99., 99.]),
            ("detached", true, true, "99", Some(DvAlertChoice::Primary), [99., 700.]),
        ] {
            let ctx = egui::Context::default();
            let mut a = app(&ctx);
            a.wb.sheets.push(Sheet::new("Second"));
            a.wb.sheet_mut(0).set(0, 0, number(1.));
            a.wb.sheet_mut(1).set(0, 0, number(700.));
            a.wb.sheet_mut(0).dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)], kind: DvKind::Whole, op: DvOp::Between,
                f1: "1".into(), f2: "10".into(), error_style: DvStyle::Warning,
                show_error: true, ..Default::default()
            });
            if grouped {
                a.interaction.selected_sheets.extend([0, 1]);
            }
            let group = a.interaction.selected_sheets.clone();
            let read = |w: &Workbook| [0, 1].map(|s| w.sheet(s).value(0, 0));
            let before = read(&a.wb);
            let dirty = a.wb.dirty;
            if detached {
                let doc = a.doc_uid;
                let sheet = a.wb.sheet(0).identity;
                a.open_workbook_window(doc);
                let draft = DraftSource::capture(&a.wb, a.wb.sheet(0), (0, 0));
                let result = a.commit_window_input(doc, sheet, (0, 0), &draft, input.into());
                assert_eq!(result.is_ok(), choice.is_none(), "{case} {result:?}");
            } else {
                a.begin_edit(Some(input.into()));
                assert!(!a.commit_edit(None));
            }
            if let Some(action) = choice {
                assert_eq!(a.editor.dv_alert.as_ref().unwrap().buf, input, "{case}");
                assert_eq!(read(&a.wb), before, "{case}");
                assert_eq!((a.undo.depth(), a.wb.dirty), ((0, 0), dirty), "{case}");
                a.resolve_dv_alert(action);
                if action == DvAlertChoice::Secondary {
                    assert_eq!(a.editing.as_ref().unwrap().buf, input);
                    a.cancel_edit();
                }
            }
            assert!(a.editor.dv_alert.is_none() && a.editing.is_none(), "{case}");
            assert_eq!(a.interaction.selected_sheets, group, "{case}");
            assert_eq!(read(&a.wb), expected.map(Value::Number), "{case}");
            if expected[0] == 1. {
                assert_eq!((a.undo.depth(), a.wb.dirty), ((0, 0), dirty));
            } else {
                assert_eq!(a.undo.depth(), (1, 0), "{case}");
                let path = env.path(&format!("scope-{case}.xlsx"));
                xlsx::save_atomic(&path, &a.wb).unwrap();
                assert_eq!(read(&xlsx::load(&path).unwrap()), expected.map(Value::Number));
                assert!(a.apply_undo(false));
                assert_eq!(read(&a.wb), before, "{case}");
            }
        }
    }

    #[test]
    fn viewport_warning_returns_to_its_own_draft_and_main_selection() {
        use std::{cell::RefCell, rc::Rc};
        let env = TestEnv::new("detached-window-confirm");
        env.sc("SC_AUTO_SHARE", "0");
        for choice in [DvAlertChoice::Secondary, DvAlertChoice::Primary, DvAlertChoice::Cancel] {
            let ctx = egui::Context::default();
            ctx.set_embed_viewports(false);
            let events = Rc::new(RefCell::new(Vec::new()));
            let queued = events.clone();
            egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
                let mut raw = egui::RawInput {
                    viewport_id: viewport.ids.this,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(940., 660.))),
                    events: std::mem::take(&mut *queued.borrow_mut()),
                    ..Default::default()
                };
                raw.viewports.insert(viewport.ids.this, egui::ViewportInfo {
                    parent: Some(viewport.ids.parent), focused: Some(true), ..Default::default()
                });
                let _ = ctx.run(raw, |ctx| (viewport.viewport_ui_cb)(ctx));
            });
            let mut a = app(&ctx);
            a.wb.sheets.push(Sheet::new("Second"));
            a.wb.sheet_mut(1).set(0, 0, number(700.));
            a.wb.sheet_mut(0).dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)], kind: DvKind::Whole, op: DvOp::Between,
                f1: "1".into(), f2: "10".into(), error_style: DvStyle::Warning,
                show_error: true, ..Default::default()
            });
            a.interaction.selected_sheets.extend([0, 1]);
            let doc = a.doc_uid;
            a.open_workbook_window(doc);
            a.sel = (8, 9);
            a.sel_end = (8, 11);
            a.doc.view.extra_sel.push((12, 5, 13, 6));
            a.doc.view.bump_extra_sel_rev();
            let frame = |a: &mut SheetApp, input| {
                events.replace(input);
                let _ = ctx.run(Default::default(), |ctx| a.show_workbook_windows(ctx));
            };
            let key = |key, modifiers| egui::Event::Key {
                key, modifiers, pressed: true, repeat: false, physical_key: None,
            };
            let enter = || key(egui::Key::Enter, egui::Modifiers::NONE);
            frame(&mut a, vec![key(egui::Key::F2, egui::Modifiers::NONE)]);
            frame(&mut a, vec![]);
            frame(&mut a, vec![egui::Event::Text("99".into())]);
            frame(&mut a, vec![enter()]);
            assert_eq!(a.editor.dv_alert.as_ref().unwrap().buf, "99");
            assert!(a.workbook_draft_window(Some(doc)).is_some());
            a.resolve_dv_alert(choice);
            assert!(a.editor.dv_alert.is_none() && a.editing.is_none());
            let first = match choice {
                DvAlertChoice::Primary => Value::Number(99.),
                DvAlertChoice::Cancel => Value::Empty,
                DvAlertChoice::Secondary => {
                    frame(&mut a, vec![]);
                    frame(&mut a, vec![key(egui::Key::A, egui::Modifiers::COMMAND)]);
                    frame(&mut a, vec![egui::Event::Text("7".into())]);
                    frame(&mut a, vec![enter()]);
                    Value::Number(7.)
                }
            };
            assert!(a.workbook_draft_window(Some(doc)).is_none());
            assert_eq!((a.sel, a.sel_end), ((8, 9), (8, 11)));
            assert_eq!(a.doc.view.extra_sel, [(12, 5, 13, 6)]);
            assert_eq!(a.interaction.selected_sheets, [0, 1].into_iter().collect());
            assert_eq!(a.wb.sheet(0).value(0, 0), first);
            assert_eq!(a.wb.sheet(1).value(0, 0), Value::Number(700.));
            assert_eq!(a.undo.depth(), (usize::from(choice != DvAlertChoice::Cancel), 0));
        }
    }

    #[test]
    fn detached_formula_allows_a_cache_only_change_but_undo_restores_the_formula() {
        let env = TestEnv::new("draft-window-formula-cache");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut a = app(&ctx);
        a.wb.sheet_mut(0).set(0, 0, number(1.));
        a.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Empty, formula: Some("=A1+1".into()) });
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(2.));
        let doc = a.doc_uid;
        let sheet = a.wb.sheet(0).identity;
        a.open_workbook_window(doc);
        let source = DraftSource::capture(&a.wb, a.wb.sheet(0), (0, 1));
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.begin_edit(Some("888".into()));
        assert!(a.commit_edit(None));
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).formula_of(0, 1), Some("=A1+1"));
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(889.));
        a.commit_window_input(doc, sheet, (0, 1), &source, "77".into()).unwrap();
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(77.));
        assert_eq!(a.undo.depth(), (2, 0));
        assert!(a.apply_undo(false));
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(888.));
        assert_eq!(a.wb.sheet(0).formula_of(0, 1), Some("=A1+1"));
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(889.));
    }

    #[test]
    fn detached_blank_cell_never_redirects_to_a_different_merge_anchor() {
        let env = TestEnv::new("draft-window-anchor");
        env.sc("SC_AUTO_SHARE", "0");
        for case in ["plain", "height", "conflict", "merged"] {
            let ctx = egui::Context::default();
            let mut a = app(&ctx);
            a.wb.sheet_mut(0).set(0, 0, number(888.));
            let doc = a.doc_uid;
            let sheet = a.wb.sheet(0).identity;
            a.open_workbook_window(doc);
            let draft = DraftSource::capture(&a.wb, a.wb.sheet(0), (0, 1));
            match case {
                "merged" => {
                    a.sel = (0, 0);
                    a.sel_end = (0, 1);
                    a.ribbon_action("MergeCells", &ctx);
                    assert_eq!(a.merge_anchor_at(0, 1), (0, 0));
                }
                "conflict" => {
                    a.sel = (0, 1);
                    a.sel_end = a.sel;
                    a.begin_edit(Some("12".into()));
                    assert!(a.commit_edit(None));
                }
                "height" => a.wb.sheet_mut(0).rows.set(0, 45.0),
                _ => {}
            }
            let before = (a.undo.depth(), a.wb.dirty, a.sel, a.sel_end);
            let result = a.commit_window_input(doc, sheet, (0, 1), &draft, "77".into());
            let accept = matches!(case, "plain" | "height");
            assert_eq!(result.is_ok(), accept, "{case}: {result:?}");
            if accept {
                assert_eq!(a.undo.depth(), (1, 0));
            } else {
                assert!(!result.unwrap_err().trim().is_empty());
                assert_eq!((a.undo.depth(), a.wb.dirty, a.sel, a.sel_end), before);
            }
            let path = env.path(&format!("anchor-{case}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let saved = xlsx::load(&path).unwrap();
            for wb in [&a.wb, &saved] {
                assert_eq!(wb.sheet(0).value(0, 0), Value::Number(888.), "{case}");
                assert_eq!(wb.sheet(0).value(0, 1), match case {
                    "merged" => Value::Empty,
                    "conflict" => Value::Number(12.),
                    _ => Value::Number(77.),
                }, "{case}");
                assert_eq!(!wb.sheet(0).merges.is_empty(), case == "merged");
            }
        }
    }

    #[test]
    fn o05_template_and_history_copy_keep_the_owner_of_a_detached_draft() {
        use std::{cell::RefCell,rc::Rc};
        let env=TestEnv::new("o05-owner");
        env.sc("SC_AUTO_SHARE","0");
        for route in ["template","history"] {
            for state in ["clean","unchanged","dirty","typed"] {
                let c=egui::Context::default();
                c.set_embed_viewports(false);
                let pending=Rc::new(RefCell::new(Vec::new()));
                let events=pending.clone();
                egui::Context::set_immediate_viewport_renderer(move |ctx,mut viewport| {
                    let mut raw=egui::RawInput {
                        viewport_id:viewport.ids.this,
                        screen_rect:Some(Rect::from_min_size(Pos2::ZERO,Vec2::new(940.,660.))),
                        events:std::mem::take(&mut *events.borrow_mut()),
                        ..Default::default()
                    };
                    raw.viewports.insert(viewport.ids.this,egui::ViewportInfo {
                        parent:Some(viewport.ids.parent),focused:Some(true),..Default::default()
                    });
                    let _=ctx.run(raw,|ctx| (viewport.viewport_ui_cb)(ctx));
                });
                let mut a=app(&c);
                a.app.autosave=false;
                a.app.prefs.backup_enabled=false;
                a.doc.collab.auto_share=false;
                let doc=a.doc_uid;
                let sheet=a.wb.sheet(0).identity;
                let frame=|a:&mut SheetApp,e:Vec<egui::Event>| {
                    assert!(pending.replace(e).is_empty());
                    let _=c.run(Default::default(),|ctx| a.show_workbook_windows(ctx));
                    assert!(pending.borrow().is_empty());
                };
                let key=|key| egui::Event::Key {
                    key,physical_key:None,pressed:true,repeat:false,modifiers:egui::Modifiers::NONE,
                };
                if state!="clean" {
                    if state=="dirty" {
                        a.sel=(1,0);
                        a.sel_end=a.sel;
                        a.begin_edit(Some("7".into()));
                        assert!(a.commit_edit(None));
                        a.sel=(0,0);
                        a.sel_end=a.sel;
                    }
                    a.open_workbook_window(doc);
                    frame(&mut a,vec![key(egui::Key::F2)]);
                    frame(&mut a,vec![]);
                    if state!="unchanged" {
                        frame(&mut a,vec![egui::Event::Text("42".into())]);
                    }
                    assert_eq!(a.workbook_draft_window(Some(doc)).is_some(),state!="unchanged");
                    assert_eq!(a.wb.sheet(0).value(0,0),Value::Empty);
                }
                assert_eq!(a.wb.dirty,state=="dirty");
                let old_depth=a.undo.depth().0;
                if route=="template" {
                    a.create_from_template(1);
                } else {
                    let mut w=sheetcore::Workbook::new_blank();
                    w.sheet_mut(0).set(0,0,number(81.));
                    crate::doc_io::tabs::open_detached_workbook_in_new_tab(&mut *a,w,"历史副本".into(),None);
                }
                assert_ne!(a.doc_uid,doc);
                if matches!(state,"clean"|"unchanged") {
                    assert_eq!(a.workspace.tabs.len(),1);
                    assert!(a.find_tab_by_uid(doc).is_none());
                    continue;
                }
                assert_eq!(a.workspace.tabs.len(),2,"{state}/{route}");
                let old=a.find_tab_by_uid(doc).expect("draft's owner must still be available");
                let new_uid=a.doc_uid;
                let new_value=a.wb.sheet(0).value(0,0);
                let new_depth=a.undo.depth();
                frame(&mut a,vec![key(egui::Key::Enter)]);
                assert!(a.workbook_draft_window(Some(doc)).is_none());
                assert_eq!(a.doc_uid,new_uid);
                assert_eq!(a.wb.sheet(0).value(0,0),new_value);
                assert_eq!(a.undo.depth(),new_depth);
                a.switch_tab(old);
                assert_eq!(a.wb.sheet(0).identity,sheet);
                assert_eq!(a.wb.sheet(0).value(0,0),Value::Number(42.));
                assert_eq!(a.undo.depth().0,old_depth+1);
                a.do_undo(false);
                assert_eq!(a.wb.sheet(0).value(0,0),Value::Empty);
                assert_eq!(a.wb.sheet(0).value(1,0),if state=="dirty" {Value::Number(7.)} else {Value::Empty});
            }
        }
    }
}

#[cfg(test)]
mod goal_ownership {
    use crate::{HEAD_H, HEAD_W, SheetApp, test_env::TestEnv};
    use eframe::egui::{self, Event, Key, Modifiers, Pos2, Rect, Vec2};
    use sheetcore::Value;
    use std::{
        cell::RefCell,
        rc::Rc,
        time::{Duration, Instant},
    };

    fn event(key: Key, pressed: bool) -> Event {
        let modifiers = if key == Key::A {
            Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            }
        } else {
            Modifiers::NONE
        };
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }
    fn pointer(pos: Pos2, pressed: bool) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
        ]
    }
    fn raw(events: Vec<Event>, size: Vec2) -> egui::RawInput {
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            events,
            modifiers,
            ..Default::default()
        }
    }
    fn make(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app
    }
    fn frame(a: &mut SheetApp, c: &egui::Context, events: Vec<Event>) -> egui::FullOutput {
        let mut f = eframe::Frame::_new_kittest();
        c.run(raw(events, egui::vec2(1200., 880.)), |c| {
            eframe::App::update(a, c, &mut f)
        })
    }
    fn rest(a: &mut SheetApp, c: &egui::Context) -> egui::FullOutput {
        for _ in 0..4 {
            let _ = frame(a, c, vec![]);
        }
        frame(a, c, vec![])
    }
    fn click(a: &mut SheetApp, c: &egui::Context, p: Pos2) {
        let _ = frame(a, c, vec![Event::PointerMoved(p)]);
        let _ = frame(a, c, pointer(p, true));
        let _ = frame(a, c, pointer(p, false));
    }
    fn text_pos(out: &egui::FullOutput, label: &str) -> Pos2 {
        fn find(sh: &egui::Shape, label: &str) -> Option<Pos2> {
            match sh {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, label)),
                _ => None,
            }
        }
        out.shapes
            .iter()
            .rev()
            .find_map(|s| find(&s.shape, label).filter(|p| s.clip_rect.contains(*p)))
            .unwrap_or_else(|| panic!("missing visible label {label}"))
    }
    fn click_text(a: &mut SheetApp, c: &egui::Context, label: &str) {
        let p = text_pos(&rest(a, c), label);
        println!("QH click_visible={label} x={:.1} y={:.1}", p.x, p.y);
        click(a, c, p);
    }
    fn initial(a: &mut SheetApp, col: u32, s: &str) {
        a.sel = (0, col);
        a.sel_end = a.sel;
        a.begin_edit(Some(s.into()));
        assert!(a.commit_edit(None));
    }
    fn rect(a: &SheetApp, row: u32, col: u32) -> Rect {
        let (xs, ys) = a.view_axes();
        Rect::from_min_size(
            a.interaction.last_pane + egui::vec2(HEAD_W + xs.pos(col), HEAD_H + ys.pos(row)),
            egui::vec2(xs.size(col), ys.size(row)),
        )
    }
    fn save(a: &mut SheetApp, env: &TestEnv, stem: &str) -> sheetcore::Workbook {
        let path = env.path(&format!("{stem}.xlsx"));
        assert!(!path.exists());
        env.sc("SC_SAVE_AS", path.to_str().unwrap());
        a.save(true);
        let start = Instant::now();
        while a.has_pending_save() {
            a.poll_silent_recalc();
            a.poll_save();
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(path.is_file() && !a.wb.dirty);
        sheetcore::xlsx::load(&path).unwrap()
    }
    fn set_field(a: &mut SheetApp, c: &egui::Context, label: &str, value: &str) {
        let pos = text_pos(&rest(a, c), label) + egui::vec2(95., 0.);
        click(a, c, pos);
        let _ = frame(a, c, vec![event(Key::A, true)]);
        let _ = frame(a, c, vec![event(Key::A, false)]);
        let _ = frame(a, c, vec![Event::Text(value.into())]);
    }
    #[test]
    fn solved_value_is_owned_by_both_data_and_parameters() {
        for mode in ["fresh", "other_window", "parameter", "target_value"] {
            let intervening = mode == "other_window";
            let env = TestEnv::new("qhreach8-goal");
            let _display_guard = env.chinese_controls();

            env.sc("SC_AUTO_SHARE", "0");
            let c = egui::Context::default();
            c.set_embed_viewports(false);
            let queue = Rc::new(RefCell::new(Vec::<Event>::new()));
            let input = queue.clone();
            egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
                let mut secondary = raw(
                    input.borrow_mut().drain(..).collect(),
                    egui::vec2(940., 660.),
                );
                secondary.viewport_id = viewport.ids.this;
                secondary.viewports.insert(
                    viewport.ids.this,
                    egui::ViewportInfo {
                        parent: Some(viewport.ids.parent),
                        focused: Some(true),
                        ..Default::default()
                    },
                );
                let _ = ctx.run(secondary, |ctx| (viewport.viewport_ui_cb)(ctx));
            });
            let mut a = make(&c);
            initial(&mut a, 2, "10");
            initial(&mut a, 0, "1");
            initial(&mut a, 1, "=A1*2");
            let _ = rest(&mut a, &c);
            assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(2.));
            let a1 = rect(&a, 0, 0).center();
            click(&mut a, &c, a1);
            assert_eq!(a.sel, (0, 0));
            a.ribbon_action("WorkbookNewWindow", &c);
            let _ = rest(&mut a, &c);
            assert_eq!(a.workspace.workbook_windows.len(), 1);
            assert_eq!(a.workspace.workbook_windows[0].selected, (0, 0));
            let b1 = rect(&a, 0, 1).center();
            click(&mut a, &c, b1);
            assert_eq!(a.sel, (0, 1));
            a.ribbon_action("GoalSeek", &c);
            assert_eq!(a.dialogs.what_if.goal_target, "B1");
            set_field(&mut a, &c, "目标值:", "6");
            set_field(&mut a, &c, "可变单元格:", "A1");
            assert_eq!(a.dialogs.what_if.goal_goal, "6");
            assert_eq!(a.dialogs.what_if.goal_input, "A1");
            println!(
                "\nQH goal secondary_edit={intervening} target=B1 variable=A1 goal=6 history={:?}",
                a.undo.depth()
            );
            click_text(&mut a, &c, "求解");
            let _ = rest(&mut a, &c);
            let old = a.dialogs.what_if.goal_msg.clone();
            let generation = a.doc_gen;
            assert!(
                a.dialogs.what_if.goal_preview.is_some() && a.doc.calc.bg_goal_seek_rx.is_none()
            );
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.));
            println!(
                "QH preview gen={generation} A1={:?} B1={:?} banner={old}",
                a.wb.sheet(0).value(0, 0),
                a.wb.sheet(0).value(0, 1)
            );
            if intervening {
                let send = |a: &mut SheetApp, ev: Vec<Event>| {
                    assert!(queue.borrow().is_empty());
                    queue.replace(ev);
                    let _ = frame(a, &c, vec![]);
                    assert!(queue.borrow().is_empty());
                };
                send(&mut a, vec![event(Key::F2, true)]);
                send(&mut a, vec![event(Key::F2, false)]);
                let _ = rest(&mut a, &c);
                let draft = |a: &SheetApp| {
                    a.workspace.workbook_windows[0]
                        .draft
                        .as_ref()
                        .map(|(_, d)| d.buf.clone())
                };
                assert_eq!(draft(&a).as_deref(), Some("1"));
                send(&mut a, vec![event(Key::A, true)]);
                send(&mut a, vec![event(Key::A, false)]);
                send(&mut a, vec![Event::Text("99".into())]);
                println!(
                    "QH independent F2 Ctrl+A Text draft={:?} selected={:?} main_dlg={}",
                    draft(&a),
                    a.workspace.workbook_windows[0].selected,
                    a.dialogs.what_if.goal_dlg
                );
                assert_eq!(draft(&a).as_deref(), Some("99"));
                send(&mut a, vec![event(Key::Enter, true)]);
                send(&mut a, vec![event(Key::Enter, false)]);
                let _ = rest(&mut a, &c);
                assert!(draft(&a).is_none());
                assert!(a.doc_gen > generation);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(99.));
                assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(198.));
            }
            if mode == "parameter" {
                set_field(&mut a, &c, "可变单元格:", "C1");
                assert_eq!(a.dialogs.what_if.goal_input, "C1");
            }
            if mode == "parameter" || mode == "target_value" {
                set_field(&mut a, &c, "目标值:", "8");
                assert_eq!(a.dialogs.what_if.goal_goal, "8");
            }
            let _ = rest(&mut a, &c);
            let prior = a.undo.depth();
            let dirty = a.wb.dirty;
            if a.dialogs.what_if.goal_preview.is_some() {
                click_text(&mut a, &c, "接受结果");
                let _ = rest(&mut a, &c);
            }
            let expected = match mode {
                "fresh" => {
                    assert!(!a.dialogs.what_if.goal_dlg);
                    assert_eq!(a.undo.depth(), (prior.0 + 1, 0));
                    3.
                }
                _ => {
                    assert_eq!((a.undo.depth(), a.wb.dirty), (prior, dirty));
                    assert!(a.dialogs.what_if.goal_dlg);
                    assert!(
                        a.dialogs.what_if.goal_preview.is_none(),
                        "re-solve required"
                    );
                    if mode == "parameter" {
                        assert_eq!(a.dialogs.what_if.goal_input, "C1");
                    }
                    if mode != "other_window" {
                        assert_eq!(a.dialogs.what_if.goal_goal, "8");
                    }
                    if intervening { 99. } else { 1. }
                }
            };
            if a.dialogs.what_if.goal_dlg {
                let _ = frame(&mut a, &c, vec![event(Key::Escape, true)]);
                let _ = frame(&mut a, &c, vec![event(Key::Escape, false)]);
                let _ = rest(&mut a, &c);
                assert!(!a.dialogs.what_if.goal_dlg);
            }
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(expected));
            let disk = save(&mut a, &env, "goal");
            let sh = disk.sheet(0);
            assert_eq!(sh.value(0, 0), Value::Number(expected));
            assert_eq!(sh.value(0, 1), Value::Number(expected * 2.));
            assert_eq!(sh.value(0, 2), Value::Number(10.));
            assert_eq!(sh.formula_of(0, 1).unwrap().trim_start_matches('='), "A1*2");
            if mode == "fresh" || intervening {
                a.do_undo(false);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.));
                assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(2.));
                a.do_undo(true);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(expected));
            }
        }
    }
}

#[cfg(test)]
mod saved_fill_tests {
    use crate::{HEAD_H, HEAD_W, SheetApp, test_env::TestEnv};
    use eframe::egui::{self, Event, Key, Modifiers, Pos2, Rect, Vec2};
    use sheetcore::Value;
    use std::time::{Duration, Instant};

    fn event(key: Key, pressed: bool) -> Event {
        let modifiers = if key == Key::A {
            Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            }
        } else {
            Modifiers::NONE
        };
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }
    fn pointer(pos: Pos2, pressed: bool) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
        ]
    }
    fn raw(events: Vec<Event>, size: Vec2) -> egui::RawInput {
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            events,
            modifiers,
            ..Default::default()
        }
    }
    fn make(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app
    }
    fn frame(a: &mut SheetApp, c: &egui::Context, events: Vec<Event>) -> egui::FullOutput {
        let mut f = eframe::Frame::_new_kittest();
        c.run(raw(events, egui::vec2(1200., 880.)), |c| {
            eframe::App::update(a, c, &mut f)
        })
    }
    fn rest(a: &mut SheetApp, c: &egui::Context) -> egui::FullOutput {
        for _ in 0..4 {
            let _ = frame(a, c, vec![]);
        }
        frame(a, c, vec![])
    }
    fn click(a: &mut SheetApp, c: &egui::Context, p: Pos2) {
        let _ = frame(a, c, vec![Event::PointerMoved(p)]);
        let _ = frame(a, c, pointer(p, true));
        let _ = frame(a, c, pointer(p, false));
    }
    fn text_pos(out: &egui::FullOutput, label: &str) -> Pos2 {
        fn find(sh: &egui::Shape, label: &str) -> Option<Pos2> {
            match sh {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, label)),
                _ => None,
            }
        }
        out.shapes
            .iter()
            .rev()
            .find_map(|s| find(&s.shape, label).filter(|p| s.clip_rect.contains(*p)))
            .unwrap_or_else(|| panic!("missing visible label {label}"))
    }
    fn click_text(a: &mut SheetApp, c: &egui::Context, label: &str) {
        let p = text_pos(&rest(a, c), label);

        click(a, c, p);
    }
    fn initial(a: &mut SheetApp, col: u32, s: &str) {
        a.sel = (0, col);
        a.sel_end = a.sel;
        a.begin_edit(Some(s.into()));
        assert!(a.commit_edit(None));
    }
    fn rect(a: &SheetApp, row: u32, col: u32) -> Rect {
        let (xs, ys) = a.view_axes();
        Rect::from_min_size(
            a.interaction.last_pane + egui::vec2(HEAD_W + xs.pos(col), HEAD_H + ys.pos(row)),
            egui::vec2(xs.size(col), ys.size(row)),
        )
    }
    fn save(a: &mut SheetApp, env: &TestEnv, stem: &str) -> sheetcore::Workbook {
        let path = env.path(&format!("{stem}.xlsx"));
        assert!(!path.exists());
        env.sc("SC_SAVE_AS", path.to_str().unwrap());
        a.save(true);
        let start = Instant::now();
        while a.has_pending_save() {
            a.poll_silent_recalc();
            a.poll_save();
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(path.is_file() && !a.wb.dirty);
        sheetcore::xlsx::load(&path).unwrap()
    }
    #[test]
    fn a_fill_badge_cannot_replace_an_intervening_amount() {
        for intervening in [false, true] {
            let env = TestEnv::new("qhreach8-fill");
            env.sc("SC_AUTO_SHARE", "0");
            let c = egui::Context::default();
            let mut a = make(&c);
            initial(&mut a, 0, "1");
            let _ = rest(&mut a, &c);
            assert_eq!(a.sel, (0, 0));
            let from = rect(&a, 0, 0).right_bottom();
            let via = egui::pos2(from.x - 2., rect(&a, 1, 0).center().y);
            let to = egui::pos2(from.x - 2., rect(&a, 2, 0).center().y);

            let _ = frame(&mut a, &c, vec![Event::PointerMoved(from)]);
            let _ = frame(&mut a, &c, pointer(from, true));
            let _ = frame(&mut a, &c, vec![Event::PointerMoved(via)]);
            let _ = frame(&mut a, &c, vec![Event::PointerMoved(to)]);

            assert!(matches!(a.interaction.fill_drag, Some((0, 2, _))));
            let _ = frame(&mut a, &c, pointer(to, false));
            let _ = rest(&mut a, &c);
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(1.));
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(1.));
            assert!(!a.editor.last_fill.as_ref().unwrap().popup_open);

            if intervening {
                let a2 = rect(&a, 1, 0).center();
                click(&mut a, &c, a2);
                assert_eq!(a.sel, (1, 0));
                let _ = frame(&mut a, &c, vec![Event::Text("99".into())]);
                assert_eq!(a.editing.as_ref().map(|e| e.buf.as_str()), Some("99"));
                let _ = frame(&mut a, &c, vec![event(Key::Enter, true)]);
                let _ = frame(&mut a, &c, vec![event(Key::Enter, false)]);
                let _ = rest(&mut a, &c);
                assert!(a.editing.is_none());
                assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(99.));
            }
            let prior = a.undo.depth();

            if a.editor.last_fill.is_some() {
                click_text(&mut a, &c, crate::i18n::pick("填充选项", "Auto Fill"));
                if a.editor.last_fill.as_ref().is_some_and(|f| f.popup_open) {
                    click_text(
                        &mut a,
                        &c,
                        crate::i18n::pick("仅填充格式", "Fill Formatting Only"),
                    );
                }
            }
            let expected = if intervening {
                Value::Number(99.)
            } else {
                Value::Empty
            };
            assert_eq!(a.wb.sheet(0).value(1, 0), expected);
            let tail = a.wb.sheet(0).value(2, 0);
            if intervening && tail == Value::Number(1.) {
                assert_eq!(a.undo.depth(), prior);
            } else {
                assert_eq!(tail, Value::Empty);
                assert_eq!(a.undo.depth(), (prior.0 + 1, 0));
            }
            let disk = save(&mut a, &env, "fill");
            assert_eq!(disk.sheet(0).value(0, 0), Value::Number(1.));
            assert_eq!(disk.sheet(0).value(1, 0), expected);
            assert_eq!(disk.sheet(0).value(2, 0), tail);
            a.do_undo(false);
            let recovered = if intervening && tail == Value::Empty {
                99.
            } else {
                1.
            };
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(recovered));
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(1.));
        }
    }
}
