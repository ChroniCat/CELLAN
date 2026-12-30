//! 「斜线表头向导」现代弹窗（单斜线原生边框 / 双斜线矢量锚定线 + 实时矢量预览，零 `SheetApp` 耦合）。
//!
//! 本模块仅读取 [`SplitView`] 快照并在弹窗中实时渲染预览与生成 [`DiagonalHeaderPlan`]；
//! 真正的写入、1 步撤销/重做、工作表保护及局域网协作校验由宿主经统一事务提交。

use super::split::SplitView;
use crate::i18n::{is_en, pick};
use crate::{theme, ui_kit};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::diagonal_header::{
    self, DOUBLE_BOTTOM_EDGE_X_FRAC, DOUBLE_RIGHT_EDGE_Y_FRAC, DiagonalHeaderPlan,
    DiagonalHeaderSpec, DiagonalKind, DiagonalLineWeight,
};

/// 预设线条颜色（经典商务报表色板：自动黑 / 墨灰 / 极光钴蓝 / 翡翠绿 / 酒红 / 琥珀）。
const COLOR_PRESETS: &[([u8; 3], &str, &str)] = &[
    ([0, 0, 0], "自动（黑色）", "Automatic (Black)"),
    ([71, 85, 105], "石墨灰", "Slate Gray"),
    ([37, 99, 235], "商务蓝", "Cobalt Blue"),
    ([5, 150, 105], "财务绿", "Emerald Green"),
    ([185, 28, 28], "深红色", "Crimson"),
    ([180, 83, 9], "琥珀棕", "Amber"),
];

/// 向导事件（交由宿主提交或关闭）。
#[derive(Clone, Debug, PartialEq)]
pub(super) enum DiagonalHeaderEvent {
    None,
    Close,
    Commit(DiagonalHeaderPlan),
    Clear(DiagonalHeaderPlan),
}

/// 斜线表头向导状态。
pub(super) struct DiagonalHeaderPanel {
    /// 打开向导时绑定的目标工作表身份与锚点坐标。
    pub(super) sheet_identity: u64,
    pub(super) anchor: (u32, u32),
    pub(super) spec: DiagonalHeaderSpec,
    /// 目标单元格当前是否已经存在斜线表头（用于决定是否展示「清除斜线表头」按钮）。
    pub(super) has_existing: bool,
    original: Option<(crate::workbook_views::DraftSource, Option<DiagonalHeaderSpec>)>,
    focused_once: bool,
    pub(super) error: String,
}

impl DiagonalHeaderPanel {
    pub(super) fn new(view: &SplitView<'_>, sheet_idx: usize, active: (u32, u32)) -> Self {
        let Some(sh) = view.book.sheets.get(sheet_idx) else {
            return Self {
                sheet_identity: 0,
                anchor: active,
                spec: DiagonalHeaderSpec::default(),
                has_existing: false,
                original: None,
                focused_once: false,
                error: String::new(),
            };
        };
        let rect = diagonal_header::resolve_target_rect(sh, active.0, active.1);
        let anchor = (rect.0, rect.1);
        let existing = diagonal_header::detect_existing_diagonal_header(
            sh,
            &view.book.styles,
            view.book.date_system,
            anchor.0,
            anchor.1,
        );
        let has_existing = existing.is_some();
        let original = Some((crate::workbook_views::DraftSource::capture(view.book, sh, anchor), existing.clone()));
        let spec = existing.unwrap_or_default();
        Self {
            sheet_identity: sh.identity,
            anchor,
            spec,
            has_existing,
            original,
            focused_once: false,
            error: String::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn spec(&self) -> &DiagonalHeaderSpec {
        &self.spec
    }

    fn resolve_live_sheet<'a>(
        &self,
        view: &'a SplitView<'_>,
        sheet_idx: usize,
    ) -> Result<(usize, &'a sheetcore::model::Sheet), String> {
        if self.sheet_identity != 0 {
            return view.sheet(self.sheet_identity).ok_or_else(|| {
                pick("目标工作表已不存在或被隐藏", "Target sheet was deleted or hidden").to_owned()
            });
        }
        view.book
            .sheets
            .get(sheet_idx)
            .filter(|s| !s.is_hidden())
            .map(|s| (sheet_idx, s))
            .ok_or_else(|| {
                pick("目标工作表已不存在或被隐藏", "Target sheet was deleted or hidden").to_owned()
            })
    }

    // Geometry is recomputed from the live sheet, but a replacement
    // cell/merge/header may not inherit a draft addressed to its predecessor.
    fn checked_sheet<'a>(&self, view: &'a SplitView<'_>, sheet_idx: usize) -> Result<&'a sheetcore::model::Sheet, String> {
        let (_, sh) = self.resolve_live_sheet(view, sheet_idx)?;
        if !self.original.as_ref().is_some_and(|(cell, header)| {
            *cell == crate::workbook_views::DraftSource::capture(view.book, sh, self.anchor)
                && *header == diagonal_header::detect_existing_diagonal_header(
                    sh, &view.book.styles, view.book.date_system, self.anchor.0, self.anchor.1,
                )
        }) {
            return Err(pick(
                "目标单元格或斜线表头已变化，请复制草稿后重新选择。",
                "The target cell or diagonal header changed. Copy the draft and reselect the target.",
            ).into());
        }
        Ok(sh)
    }

    fn titles_edited(&self) -> bool {
        let spec = &self.spec;
        match self.original.as_ref().and_then(|(_, h)| h.as_ref()) {
            Some(old) => old.top_right != spec.top_right || old.bottom_left != spec.bottom_left
                || (spec.kind == DiagonalKind::Double && old.middle != spec.middle),
            None => !spec.top_right.trim().is_empty() || !spec.bottom_left.trim().is_empty()
                || (spec.kind == DiagonalKind::Double && !spec.middle.trim().is_empty()),
        }
    }

    /// 按最新工作表状态生成应用方案（绝不使用过时的行高/列宽或图形快照）。
    pub(super) fn build_apply_plan(
        &self,
        view: &SplitView<'_>,
        sheet_idx: usize,
    ) -> Result<DiagonalHeaderPlan, String> {
        let sh = self.checked_sheet(view, sheet_idx)?;
        let edited = self.titles_edited();
        if edited
            && (!diagonal_header::title_fits(&self.spec.top_right)
                || !diagonal_header::title_fits(&self.spec.bottom_left)
                || (self.spec.kind == DiagonalKind::Double
                    && !diagonal_header::title_fits(&self.spec.middle)))
        {
            return Err(format!(
                "{} {} {}",
                pick("每个标题最多", "Each title allows up to"),
                diagonal_header::MAX_TITLE_CHARS,
                pick("个字符，请缩短后重试", "characters. Shorten the title and try again.")
            ));
        }
        let mut plan = diagonal_header::plan_diagonal_header(
            sh,
            &view.book.styles,
            self.anchor.0,
            self.anchor.1,
            &self.spec,
        );
        if !edited {
            plan.cell_text = None;
        }
        Ok(plan)
    }

    /// 按最新工作表状态生成清除方案。
    pub(super) fn build_clear_plan(
        &self,
        view: &SplitView<'_>,
        sheet_idx: usize,
    ) -> Result<DiagonalHeaderPlan, String> {
        let sh = self.checked_sheet(view, sheet_idx)?;
        let mut plan = diagonal_header::plan_clear_diagonal_header(
            sh,
            &view.book.styles,
            self.anchor.0,
            self.anchor.1,
        )
        .ok_or_else(|| pick("当前单元格没有可清除的斜线表头", "No diagonal header to clear on this cell").to_owned())?;
        // Only remove text matching the actual generated layout. Preserve
        // an arbitrary label under a diagonal, including spaces and runs.
        if plan.cell_text.is_some() {
            let (row, col) = self.anchor;
            let size = diagonal_header::rect_size_px(sh, plan.rect);
            let styled = view.book.styles.get(sh.style_of(row, col));
            let generated = self
                .original
                .as_ref()
                .and_then(|(_, h)| h.as_ref())
                .is_some_and(|spec| {
                    let text =
                        diagonal_header::format_diagonal_text(spec, size.0, size.1, styled.size);
                    !text.is_empty()
                        && sh.value(row, col) == sheetcore::model::Value::text(text.as_str())
                });
            if !generated || sh.rich.contains_key(&self.anchor) {
                plan.cell_text = None;
            }
        }
        Ok(plan)
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &SplitView<'_>,
        sheet_idx: usize,
    ) -> DiagonalHeaderEvent {
        let live_info = self.resolve_live_sheet(view, sheet_idx).ok().map(|(idx, sh)| {
            let rect = diagonal_header::resolve_target_rect(sh, self.anchor.0, self.anchor.1);
            let plan = diagonal_header::plan_diagonal_header(
                sh,
                &view.book.styles,
                rect.0,
                rect.1,
                &self.spec,
            );
            let has_existing = diagonal_header::detect_existing_diagonal_header(
                sh,
                &view.book.styles,
                view.book.date_system,
                rect.0,
                rect.1,
            )
            .is_some();
            let sheet_prefix = (idx != sheet_idx).then(|| sh.name.clone());
            (rect, plan.effective_size_px, has_existing, sheet_prefix)
        });
        if let Some((_, _, has_ex, _)) = live_info {
            self.has_existing = has_ex;
        }

        let mut open = true;
        let mut do_commit = false;
        let mut do_clear = false;
        let mut do_cancel = false;
        let en = is_en();
        let pal = theme::palette();

        ui_kit::window(
            ctx,
            pick("斜线表头向导", "Diagonal Header Wizard"),
            if en { 520.0_f32 } else { 492.0_f32 },
        )
        .id_salt("diagonal_header_wizard")
        .open(&mut open)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0_f32;
            let chrome_h = 176.0_f32 + if self.error.is_empty() { 0.0_f32 } else { 72.0_f32 };
            let body_max_h =
                (ui.ctx().screen_rect().height() - chrome_h).clamp(150.0_f32, 540.0_f32);

            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("diagonal_header_body_scroll")
                .max_height(body_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0_f32;

                    // 1. 实时矢量预览卡片
                    let (rect, eff_size, sheet_prefix) = live_info
                        .as_ref()
                        .map(|(r, sz, _, sp)| (*r, *sz, sp.as_deref()))
                        .unwrap_or_else(|| {
                            (
                                (self.anchor.0, self.anchor.1, self.anchor.0, self.anchor.1),
                                self.spec.min_size_px(),
                                None,
                            )
                        });
                    self.paint_preview_card(ui, pal, rect, eff_size, sheet_prefix);

                    // 2. 斜线类型与标题文案卡片
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0_f32;
                        ui_kit::dialog_section_title(ui, pick("类型与标题", "Type & Titles"));

                        ui_kit::field(ui, pick("斜线类型", "Style"), |ui| {
                            if let Some(kind) = ui_kit::dialog_segmented_pills(
                                ui,
                                Some(self.spec.kind),
                                &[
                                    (DiagonalKind::Single, pick("单斜线（两项）", "Single (2 Labels)")),
                                    (DiagonalKind::Double, pick("双斜线（三项）", "Double (3 Labels)")),
                                ],
                            ) {
                                self.spec.kind = kind;
                                self.error.clear();
                            }
                        });

                        ui_kit::field(ui, pick("右上标题", "Top-Right"), |ui| {
                            let resp = ui_kit::text_input(
                                ui,
                                &mut self.spec.top_right,
                                pick("例如：月份 / 列标题", "e.g. Month / Column"),
                            );
                            if !std::mem::replace(&mut self.focused_once, true) {
                                resp.request_focus();
                            }
                            if resp.changed() {
                                self.error.clear();
                            }
                            if ui_kit::text_edit_enter_submitted(ui, &resp) {
                                do_commit = true;
                            }
                        });

                        if self.spec.kind == DiagonalKind::Double {
                            ui_kit::field(ui, pick("中间标题", "Middle"), |ui| {
                                let resp = ui_kit::text_input(
                                    ui,
                                    &mut self.spec.middle,
                                    pick("例如：指标 / 对角标题", "e.g. Metric / Diagonal"),
                                );
                                if resp.changed() {
                                    self.error.clear();
                                }
                                if ui_kit::text_edit_enter_submitted(ui, &resp) {
                                    do_commit = true;
                                }
                            });
                        }

                        ui_kit::field(ui, pick("左下标题", "Bottom-Left"), |ui| {
                            let resp = ui_kit::text_input(
                                ui,
                                &mut self.spec.bottom_left,
                                pick("例如：项目 / 行标题", "e.g. Item / Row"),
                            );
                            if resp.changed() {
                                self.error.clear();
                            }
                            if ui_kit::text_edit_enter_submitted(ui, &resp) {
                                do_commit = true;
                            }
                        });
                    });

                    // 3. 线条样式与尺寸卡片
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0_f32;
                        ui_kit::dialog_section_title(ui, pick("线条与单元格尺寸", "Line & Cell Size"));

                        ui_kit::field(ui, pick("线条粗细", "Weight"), |ui| {
                            if let Some(w) = ui_kit::dialog_segmented_pills(
                                ui,
                                Some(self.spec.line_weight),
                                &[
                                    (DiagonalLineWeight::Thin, pick("细线", "Thin")),
                                    (DiagonalLineWeight::Medium, pick("中等", "Medium")),
                                ],
                            ) {
                                self.spec.line_weight = w;
                                self.error.clear();
                            }
                        });

                        ui_kit::field(ui, pick("线条颜色", "Color"), |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0_f32, 4.0_f32);
                                for &(rgb, zh, en_lbl) in COLOR_PRESETS {
                                    let tip = if en { en_lbl } else { zh };
                                    if color_preset_dot(ui, rgb, self.spec.line_color == rgb, tip)
                                        .clicked()
                                    {
                                        self.spec.line_color = rgb;
                                        self.error.clear();
                                    }
                                }
                                if ui_kit::color_swatch_picker(
                                    ui,
                                    "diag_header_custom_color",
                                    &mut self.spec.line_color,
                                    pick("自定义斜线颜色", "Custom diagonal color"),
                                ) {
                                    self.error.clear();
                                }
                            });
                        });

                        let (min_w, min_h) = self.spec.min_size_px();
                        let resize_lbl = if en {
                            format!(
                                "Auto-expand narrow/short cell (at least {:.0} × {:.0} px)",
                                min_w, min_h
                            )
                        } else {
                            format!(
                                "自动调整单元格宽高（至少 {:.0} × {:.0} px）",
                                min_w, min_h
                            )
                        };
                        ui_kit::field(ui, "", |ui| {
                            if ui_kit::checkbox(ui, &mut self.spec.auto_resize, &resize_lbl)
                                .changed()
                            {
                                self.error.clear();
                            }
                        });

                        let compat_note = match self.spec.kind {
                            DiagonalKind::Single => pick(
                                "单斜线使用标准 OOXML 单元格对角边框，在 Excel、WPS、打印与 PDF 中完全原生一致。",
                                "Single diagonal uses native OOXML cell diagonal border — 100% compatible with Excel, WPS, Print, and PDF.",
                            ),
                            DiagonalKind::Double => pick(
                                "双斜线在目标单元格内精确锚定 2 条矢量斜线，支持普通格与合并单元格，可随时重新编辑或一键清除。",
                                "Double diagonal anchors 2 clean vector lines inside the target or merged cell; safe to re-edit or clear anytime.",
                            ),
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(compat_note)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            )
                            .wrap(),
                        );
                    });
                });

            if !self.error.is_empty() {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    pick("无法应用斜线表头", "Cannot Apply Diagonal Header"),
                    &self.error,
                );
            }

            let apply_label = if self.titles_edited()
                && self.resolve_live_sheet(view, sheet_idx).is_ok_and(|(_, sheet)| {
                    sheet.input_state(self.anchor.0, self.anchor.1).is_authored()
                })
            {
                pick("应用并替换原内容", "Apply and replace contents")
            } else {
                pick("应用", "Apply")
            };
            if self.has_existing {
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        let clear_btn = ui.add_enabled_ui(live_info.is_some(), |ui| {
                            ui_kit::danger_button(
                                ui,
                                pick("清除斜线表头", "Clear Diagonal"),
                                false,
                            )
                        });
                        if clear_btn.inner.clicked() {
                            do_clear = true;
                        }
                    },
                    |ui| {
                        if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                            do_cancel = true;
                        }
                        let ok_btn = ui.add_enabled_ui(live_info.is_some(), |ui| {
                            ui_kit::primary_button(ui, apply_label)
                        });
                        if ok_btn.inner.clicked() {
                            do_commit = true;
                        }
                    },
                );
            } else {
                let (ok, cancel) = ui_kit::footer_ok_cancel(
                    ui,
                    apply_label,
                    live_info.is_some(),
                    pick("取消", "Cancel"),
                );
                do_commit |= ok;
                do_cancel |= cancel;
            }
        });

        if do_cancel || !open {
            return DiagonalHeaderEvent::Close;
        }
        if do_clear {
            match self.build_clear_plan(view, sheet_idx) {
                Ok(plan) => return DiagonalHeaderEvent::Clear(plan),
                Err(err) => self.error = err,
            }
        } else if do_commit {
            match self.build_apply_plan(view, sheet_idx) {
                Ok(plan) => return DiagonalHeaderEvent::Commit(plan),
                Err(err) => self.error = err,
            }
        }
        DiagonalHeaderEvent::None
    }

    fn paint_preview_card(
        &self,
        ui: &mut egui::Ui,
        pal: theme::ThemePalette,
        rect: (u32, u32, u32, u32),
        eff_size: (f32, f32),
        sheet_prefix: Option<&str>,
    ) {
        let en = is_en();
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0_f32;
            ui.horizontal(|ui| {
                ui_kit::dialog_section_title(ui, pick("实时预览", "Live Preview"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let dim_txt = format!("{:.0} × {:.0} px", eff_size.0, eff_size.1);
                    ui.label(
                        egui::RichText::new(dim_txt)
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    let cell_addr = match sheet_prefix {
                        Some(name) => format!("{name}!{}", format_rect_label(rect)),
                        None => format_rect_label(rect),
                    };
                    let addr_txt = if rect.0 != rect.2 || rect.1 != rect.3 {
                        if en {
                            format!("{cell_addr} (Merged)")
                        } else {
                            format!("{cell_addr}（合并格）")
                        }
                    } else {
                        cell_addr
                    };
                    ui_kit::StatusBadge::new(
                        ui,
                        &addr_txt,
                        pal.surface_subtle(),
                        pal.card_border,
                        pal.text,
                        true,
                    )
                    .show(ui);
                });
            });

            let avail_w = ui.available_width().max(200.0_f32);
            let outer_h = 114.0_f32;
            let (outer, _) = ui.allocate_exact_size(Vec2::new(avail_w, outer_h), Sense::hover());
            let p = ui.painter();
            p.rect(
                outer,
                5.0_f32,
                pal.surface_subtle(),
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );

            // 按目标格真实宽高比缩放预览格，同时保证任何比例下都清晰易读。
            let aspect = (eff_size.0 / eff_size.1.max(1.0_f32)).clamp(1.6_f32, 3.2_f32);
            let cell_h = match self.spec.kind {
                DiagonalKind::Single => 76.0_f32,
                DiagonalKind::Double => 86.0_f32,
            };
            let cell_w = (cell_h * aspect).clamp(176.0_f32, (avail_w - 36.0_f32).max(176.0_f32));
            let cell = Rect::from_center_size(outer.center(), Vec2::new(cell_w, cell_h));

            // 模拟工作表底色与四边细框
            p.rect(
                cell,
                2.0_f32,
                pal.grid_bg,
                Stroke::new(1.0_f32, pal.text_muted),
                egui::StrokeKind::Inside,
            );

            let line_col = crate::border_lines::resolve_border_color_for_theme(
                self.spec.line_color,
                pal,
            );
            let stroke = Stroke::new(self.spec.line_weight.preview_stroke_px(), line_col);
            let inner = cell.shrink(0.5_f32);
            let cp = p.with_clip_rect(inner);

            match self.spec.kind {
                DiagonalKind::Single => {
                    cp.line_segment([inner.left_top(), inner.right_bottom()], stroke);
                    paint_preview_label(
                        &cp,
                        Pos2::new(inner.right() - 10.0_f32, inner.top() + inner.height() * 0.28_f32),
                        Align2::RIGHT_CENTER,
                        &self.spec.top_right,
                        pick("右上标题", "Top-Right"),
                        pal,
                    );
                    paint_preview_label(
                        &cp,
                        Pos2::new(
                            inner.left() + 10.0_f32,
                            inner.bottom() - inner.height() * 0.26_f32,
                        ),
                        Align2::LEFT_CENTER,
                        &self.spec.bottom_left,
                        pick("左下标题", "Bottom-Left"),
                        pal,
                    );
                }
                DiagonalKind::Double => {
                    let right_mid = Pos2::new(
                        inner.right(),
                        inner.top() + inner.height() * DOUBLE_RIGHT_EDGE_Y_FRAC,
                    );
                    let bottom_mid = Pos2::new(
                        inner.left() + inner.width() * DOUBLE_BOTTOM_EDGE_X_FRAC,
                        inner.bottom(),
                    );
                    cp.line_segment([inner.left_top(), right_mid], stroke);
                    cp.line_segment([inner.left_top(), bottom_mid], stroke);

                    paint_preview_label(
                        &cp,
                        Pos2::new(inner.right() - 8.0_f32, inner.top() + inner.height() * 0.22_f32),
                        Align2::RIGHT_CENTER,
                        &self.spec.top_right,
                        pick("右上", "Top-Right"),
                        pal,
                    );
                    paint_preview_label(
                        &cp,
                        Pos2::new(
                            inner.left() + inner.width() * 0.68_f32,
                            inner.top() + inner.height() * 0.62_f32,
                        ),
                        Align2::CENTER_CENTER,
                        &self.spec.middle,
                        pick("中间", "Middle"),
                        pal,
                    );
                    paint_preview_label(
                        &cp,
                        Pos2::new(
                            inner.left() + 8.0_f32,
                            inner.bottom() - inner.height() * 0.20_f32,
                        ),
                        Align2::LEFT_CENTER,
                        &self.spec.bottom_left,
                        pick("左下", "Bottom-Left"),
                        pal,
                    );
                }
            }
        });
    }
}

fn paint_preview_label(
    painter: &egui::Painter,
    pos: Pos2,
    align: Align2,
    raw: &str,
    placeholder: &str,
    pal: theme::ThemePalette,
) {
    let trimmed = raw.trim();
    let (txt, col) = if trimmed.is_empty() {
        (placeholder, pal.text_muted)
    } else {
        (trimmed, pal.default_cell_text)
    };
    painter.text(pos, align, txt, FontId::proportional(12.0_f32), col);
}

fn color_preset_dot(ui: &mut egui::Ui, rgb: [u8; 3], selected: bool, tip: &str) -> egui::Response {
    let pal = theme::palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.0_f32), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let display_col = if rgb == [0, 0, 0] && pal.theme.is_dark() {
        pal.default_cell_text
    } else {
        Color32::from_rgb(rgb[0], rgb[1], rgb[2])
    };
    let border = if selected {
        Stroke::new(2.0_f32, pal.accent)
    } else if resp.hovered() {
        Stroke::new(1.5_f32, pal.text_muted)
    } else {
        Stroke::new(1.0_f32, pal.card_border)
    };
    ui.painter()
        .rect(rect, 4.0_f32, pal.card_bg, border, egui::StrokeKind::Inside);
    ui.painter()
        .rect_filled(rect.shrink(4.0_f32), 2.0_f32, display_col);
    ui_kit::focus_ring(ui, &resp, rect, 4.0_f32);
    ui_kit::a11y_name(&resp, tip, ui.is_enabled(), Some(selected));
    resp.on_hover_text(tip)
}

fn format_rect_label(rect: (u32, u32, u32, u32)) -> String {
    let a = sheetcore::model::cell_name(rect.0, rect.1);
    if rect.0 == rect.2 && rect.1 == rect.3 {
        a
    } else {
        format!("{a}:{}", sheetcore::model::cell_name(rect.2, rect.3))
    }
}

/// 状态栏完成提示文案。
pub(super) fn done_message(plan: &DiagonalHeaderPlan) -> String {
    let addr = format_rect_label(plan.rect);
    if plan.is_clear {
        if is_en() {
            format!("Cleared diagonal header on {addr}")
        } else {
            format!("已清除 {addr} 的斜线表头")
        }
    } else if plan.anchor_style.diagonal.is_some() {
        if is_en() {
            format!("Applied single diagonal header on {addr}")
        } else {
            format!("已在 {addr} 设置单斜线表头")
        }
    } else if is_en() {
        format!("Applied double diagonal header on {addr}")
    } else {
        format!("已在 {addr} 设置双斜线表头")
    }
}

#[cfg(test)]
#[path = "m5p2c_m_diag.rs"]
mod m5p2c_m;
