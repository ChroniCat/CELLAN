//! 单元格、工作表属性、数据验证与条件格式快捷弹窗（零 `SheetApp` 耦合）：
//! - 条件格式 / 数据验证快捷弹窗与工具栏子菜单 (`cf_quick_window`, `dv_quick_window`, `toolbar_cf_items`, `toolbar_dv_items`)
//! - 数据验证对话框与范围/来源解析 (`open_dv_dialog`, `resolve_dv_dialog_target_rects`, `split_dv_sheet_ref`, `is_axis_range_ref`, `is_dv_list_ref`, `normalize_dv_list_source`, `dv_dialog`)
//! - 分级显示设置弹窗 (`outline_settings_window`)
//! - 富文本编辑弹窗 (`rich_dialog`)
//! - 超链接打开、公式解析与编辑弹窗 (`open_hyperlink_dialog`, `formula_hyperlink_target`, `open_hyperlink`, `hyperlink_dialog`)
//! - 插入/删除单元格移动方向选择弹窗 (`shift_cells_dialog`)
//! - 符号插入弹窗 (`symbol_window`)
//! - 工作表自定义视图与取消隐藏 (`view_capture`, `view_apply`, `view_new_dialog`, `views_window`, `unhide_window`)
//! - 工作表移动/复制弹窗与搜索列表弹窗 (`sheet_move_window`, `sheet_list_matches`, `sheet_list_window`)
//! - 缩放、列宽/行高、工作表重命名弹窗 (`zoom_dialog`, `size_dialog`, `rename_dialog`)

use crate::app_state::{
    CellSheetDialogsState, DataDialogsState, FormulaDialogsState, RenderCacheState,
};
use crate::doc_session::{DocAnalysisState, DocCollabState, DocViewState, TabSlot};
use crate::small_dialogs::what_if_formula::parse_rect;
use crate::small_dialogs::{dv_choice, dv_text};
use crate::{
    bold_font, cell_family, data_dialogs_ui, excel_multiselect_addin, net, parse_a1_ref, rich_edit, theme, tokens,
    ui_kit, ui_prefs, validation, DvEditMeta,
};
use eframe::egui::{self, Color32, FontId, Key, Stroke};
use sheetcore::model::{cell_name, Workbook};
use std::path::PathBuf;

/// 短生命周期窄状态视图（保留 `wb` 原始字段名，与 M1 裸写棘轮 1:1 对齐）。
pub(crate) struct CellSheetCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) doc_uid: u64,
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) status: &'a mut String,
    pub(crate) editing_active: bool,
    pub(crate) dv_open: &'a mut Option<(u32, u32)>,
    pub(crate) cell_sheet: &'a mut CellSheetDialogsState,
    pub(crate) data_dlg: &'a mut DataDialogsState,
    pub(crate) formula_dlg: &'a mut FormulaDialogsState,
    pub(crate) view: &'a mut DocViewState,
    pub(crate) analysis: &'a mut DocAnalysisState,
    pub(crate) collab: &'a mut DocCollabState,
    pub(crate) caches: &'a mut RenderCacheState,
    pub(crate) tabs: &'a [TabSlot],
    pub(crate) active_tab: usize,
    pub(crate) net: Option<&'a net::Net>,
}

/// 单元格与工作表弹窗窄接口宿主（所有写后/保护/结构/协同钩子均在释放 `ctx_mut()` 后调用）。
pub(crate) trait CellSheetHost {
    fn ctx_mut(&mut self) -> CellSheetCtx<'_>;
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)>;
    fn edit_blocked(&mut self) -> bool;
    fn prot_denied(&mut self, op: sheetcore::protection::ProtOp, label: &str) -> bool;
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool;
    /// Write the label and set the link anchored at `anchor` as one history step.
    fn commit_labelled_link(
        &mut self,
        at: (usize, u32, u32),
        text: String,
        anchor: (u32, u32),
        link: &sheetcore::hyperlinks::Hyperlink,
    ) -> bool;
    fn commit_meta_tx(
        &mut self,
        label: &str,
        anchor: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        clear_grid_press: bool,
        broadcast_keys: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    );
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]);
    fn room_paste_original(&self, carry: bool) -> Option<Workbook>;
    fn submit_room_paste(&mut self, original: Workbook, values_only: bool, carry: bool) -> bool;
    fn ensure_visible(&mut self);
    fn sel_blocked_on(&self, sheet: usize, r: u32, c: u32) -> bool;
    fn apply_selection_span(&mut self, anchor: (u32, u32), target: (u32, u32)) -> bool;
    fn block_selection(&mut self);
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn auto_outline(&mut self);
    fn clear_outline(&mut self);
    fn insert_symbol(&mut self, ch: char) -> bool;
    fn shift_cells(&mut self, insert: bool, right_or_left: bool);
    fn structural(&mut self, op: sheetcore::structural::Structural);
    fn delete_rows_range(&mut self, r1: u32, r2: u32);
    fn move_sheet_to(&mut self, from: usize, target: usize) -> bool;
    fn copy_sheet_to(&mut self, from: usize, target: usize) -> bool;
    fn transfer_sheet_to_workbook(&mut self, from: usize, target_doc: usize, copy: bool) -> bool;
    fn unhide_sheet(&mut self, idx: usize) -> bool;
    fn activate_sheet_tab(&mut self, idx: usize) -> bool;
    fn set_zoom(&mut self, zoom: f32);
    fn set_cols_hidden_undoable(&mut self, lo: u32, hi: u32, hide: bool);
    fn set_rows_hidden_undoable(&mut self, lo: u32, hi: u32, hide: bool);
    fn only_shared_cell_edits(&self) -> bool;
    fn is_delegated_collab_client(&self) -> bool;
    fn sheet_layout_is_synced(&self, si: usize) -> bool;
    fn mark_sheet_layout_synced(&mut self, si: usize, layout_was_clean_or_synced: bool);
    fn send_ordered_sheet_meta(&mut self, si: usize, kind: sheetcore::sync::SheetMetaKind) -> bool;
    fn add_cf(&mut self, kind: sheetcore::cf::CfKind);
    fn add_cf_with_dxf(&mut self, want: sheetcore::cf::Dxf, kind: sheetcore::cf::CfKind);
    fn open_cf_new_rule_dlg(&mut self);
    fn clear_cf(&mut self);
    fn show_invalid(&mut self, ctx: &egui::Context);
    fn pick_excel_multiselect_copy_path(&mut self) -> Option<PathBuf>;
    fn start_excel_multiselect_copy(&mut self, path: PathBuf);
    fn clear_dv_in_sel(&mut self);
    fn replace_validation_rules(
        &mut self,
        rects: &[(u32, u32, u32, u32)],
        rule: Option<sheetcore::dv::DataValidation>,
        source: Option<&sheetcore::dv::DataValidation>,
    ) -> bool;
    fn set_sheet_name(&mut self, idx: usize, name: &str) -> bool;
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String>;
    fn top_undo_id(&self) -> Option<u64> {
        None
    }
    fn visibility_scope_for_sheet(&self, _sheet: usize) -> sheetcore::tx::RecalcScope {
        sheetcore::tx::RecalcScope::None
    }
    fn sync_wrap_rows_for_cols(&mut self, _cols: &[u32], _attach_to_undo: Option<u64>) {}
    fn open_cascade_dv_wizard(&mut self) {}
}

// ============================================================================
// 1. 条件格式 / 数据验证快捷弹窗与工具栏菜单
// ============================================================================

/// UI-30：把旧菜单里的快捷规则原样放进窗口（规则数/数据条/图标集/色阶都在这里）。
pub(crate) fn cf_quick_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    if !host.ctx_mut().cell_sheet.cf_quick {
        return;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    ui_kit::window(
        egui_ctx,
        tr("条件格式快捷规则", "Conditional Formatting Quick Rules"),
        if en { 480.0_f32 } else { 460.0_f32 },
    )
    .open(&mut open)
    .default_width(if en { 440.0_f32 } else { 420.0_f32 })
    .id_salt("cf_quick_rules")
    .beside_grid()
    .show(egui_ctx, |ui| {
        let pal = theme::palette();
        ui.spacing_mut().item_spacing.y = 8.0;
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            ui_kit::dialog_section_title(ui, tr("快捷规则", "Quick Rules"));
            toolbar_cf_items(host, ui);
        });
        if ui_kit::footer_close(ui, tr("关闭", "Close")) {
            open = false;
        }
    });
    host.ctx_mut().cell_sheet.cf_quick = open;
}

/// UI-30：数据验证快捷菜单（圈释无效、清除验证等）。
pub(crate) fn dv_quick_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    if !host.ctx_mut().data_dlg.dv_quick {
        return;
    }
    let tr = crate::i18n::pick;
    let mut open = true;
    ui_kit::window(egui_ctx, tr("数据验证", "Data Validation"), 400.0)
        .open(&mut open)
        .default_width(360.0)
        .id_salt("dv_quick_actions")
        .beside_grid()
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                ui_kit::dialog_section_title(ui, tr("验证操作", "Validation Actions"));
                toolbar_dv_items(host, ui);
            });
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                open = false;
            }
        });
    host.ctx_mut().data_dlg.dv_quick = open;
}

enum PendingCfCmd {
    CellIs {
        op: sheetcore::cf::CfOp,
        a: String,
        b: String,
    },
    Top {
        top: bool,
        n: u32,
    },
    Avg {
        above: bool,
    },
    Bar([u8; 3]),
    IconSet(&'static str),
    Scale(Vec<(sheetcore::cf::Cfvo, [u8; 3])>),
    NewCustom,
    Manage,
    ClearSel,
}

pub(crate) fn toolbar_cf_items<H: CellSheetHost>(host: &mut H, ui: &mut egui::Ui) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut cmd: Option<PendingCfCmd> = None;
    {
        let pal = theme::palette();
        let ctx = host.ctx_mut();
        let rule_count = ctx.wb.sheet(*ctx.sheet_idx).cf.blocks.len();
        let min_w = if en { 300.0_f32 } else { 260.0_f32 };
        let sub_w = if en { 180.0_f32 } else { 140.0_f32 };
        ui.set_min_width(min_w);
        ui.menu_button(tr("突出显示单元格规则", "Highlight Cells Rules"), |ui| {
            ui.horizontal(|ui| {
                ui.label(tr("大于", "Greater Than"));
                let _ = ui_kit::singleline_input(ui, &mut ctx.cell_sheet.cf_v1, 60.0, "");
                if ui_kit::compact_button(ui, tr("应用", "Apply")).clicked() {
                    cmd = Some(PendingCfCmd::CellIs {
                        op: sheetcore::cf::CfOp::Greater,
                        a: ctx.cell_sheet.cf_v1.clone(),
                        b: String::new(),
                    });
                    ui.close_menu();
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("小于", "Less Than"));
                let _ = ui_kit::singleline_input(ui, &mut ctx.cell_sheet.cf_v1, 60.0, "");
                if ui_kit::compact_button(ui, tr("应用", "Apply")).clicked() {
                    cmd = Some(PendingCfCmd::CellIs {
                        op: sheetcore::cf::CfOp::Less,
                        a: ctx.cell_sheet.cf_v1.clone(),
                        b: String::new(),
                    });
                    ui.close_menu();
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("等于", "Equal To"));
                let _ = ui_kit::singleline_input(ui, &mut ctx.cell_sheet.cf_v1, 60.0, "");
                if ui_kit::compact_button(ui, tr("应用", "Apply")).clicked() {
                    cmd = Some(PendingCfCmd::CellIs {
                        op: sheetcore::cf::CfOp::Equal,
                        a: ctx.cell_sheet.cf_v1.clone(),
                        b: String::new(),
                    });
                    ui.close_menu();
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("介于", "Between"));
                let _ = ui_kit::singleline_input(ui, &mut ctx.cell_sheet.cf_v1, 50.0, "");
                ui.label(tr("与", "and"));
                let _ = ui_kit::singleline_input(ui, &mut ctx.cell_sheet.cf_v2, 50.0, "");
                if ui_kit::compact_button(ui, tr("应用", "Apply")).clicked() {
                    cmd = Some(PendingCfCmd::CellIs {
                        op: sheetcore::cf::CfOp::Between,
                        a: ctx.cell_sheet.cf_v1.clone(),
                        b: ctx.cell_sheet.cf_v2.clone(),
                    });
                    ui.close_menu();
                }
            });
        });
        ui.menu_button(tr("项目选取规则", "Top/Bottom Rules"), |ui| {
            if ui_kit::popup_item(ui, tr("前 10 项", "Top 10 Items"), true, sub_w).clicked() {
                cmd = Some(PendingCfCmd::Top { top: true, n: 10 });
                ui.close_menu();
            }
            if ui_kit::popup_item(ui, tr("后 10 项", "Bottom 10 Items"), true, sub_w).clicked() {
                cmd = Some(PendingCfCmd::Top { top: false, n: 10 });
                ui.close_menu();
            }
            if ui_kit::popup_item(ui, tr("高于平均值", "Above Average"), true, sub_w).clicked() {
                cmd = Some(PendingCfCmd::Avg { above: true });
                ui.close_menu();
            }
            if ui_kit::popup_item(ui, tr("低于平均值", "Below Average"), true, sub_w).clicked() {
                cmd = Some(PendingCfCmd::Avg { above: false });
                ui.close_menu();
            }
        });
        let cf_preview_row = |ui: &mut egui::Ui,
                              label: &str,
                              row_w: f32,
                              paint_thumb: &dyn Fn(&egui::Painter, egui::Rect)|
         -> egui::Response {
            let (rect, resp) =
                ui.allocate_exact_size(egui::vec2(row_w.max(140.0), 26.0), egui::Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                ui.painter().rect_filled(
                    rect,
                    f32::from(crate::tokens::surface::CONTROL_R),
                    pal.hover,
                );
            }
            let thumb = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 8.0, rect.center().y - 7.0),
                egui::vec2(34.0, 14.0),
            );
            paint_thumb(ui.painter(), thumb);
            ui.painter().text(
                egui::pos2(thumb.right() + 8.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                egui::FontId::proportional(ui_kit::T_BODY),
                pal.text,
            );
            ui_kit::focus_ring(ui, &resp, rect, f32::from(crate::tokens::surface::CONTROL_R));
            ui_kit::a11y_role(&resp, label, egui::accesskit::Role::MenuItem, None);
            resp
        };
        ui.menu_button(tr("数据条", "Data Bars"), |ui| {
            for (zh, en_lbl, rgb) in [
                ("蓝色", "Blue", [99u8, 142u8, 198u8]),
                ("绿色", "Green", [99, 190, 123]),
                ("红色", "Red", [248, 105, 107]),
                ("橙色", "Orange", [255, 166, 76]),
            ] {
                if cf_preview_row(ui, tr(zh, en_lbl), 148.0, &|p, r| {
                    p.rect_filled(r, 2.0, pal.grid_bg);
                    let bar = egui::Rect::from_min_max(
                        r.min + egui::vec2(1.5, 1.5),
                        egui::pos2(r.left() + r.width() * 0.72, r.bottom() - 1.5),
                    );
                    p.rect_filled(bar, 1.5, Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
                    p.rect_stroke(r, 2.0, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
                })
                .clicked()
                {
                    cmd = Some(PendingCfCmd::Bar(rgb));
                    ui.close_menu();
                }
            }
        });
        ui.menu_button(tr("图标集", "Icon Sets"), |ui| {
            let icon_sets: &[(&str, &str, &str, [Color32; 3])] = &[
                ("三色交通灯", "3 Traffic Lights", "3TrafficLights1", [Color32::from_rgb(220, 68, 55), Color32::from_rgb(234, 179, 8), Color32::from_rgb(34, 160, 88)]),
                ("三色箭头", "3 Arrows", "3Arrows", [Color32::from_rgb(220, 68, 55), Color32::from_rgb(234, 179, 8), Color32::from_rgb(34, 160, 88)]),
                ("五色箭头", "5 Arrows", "5Arrows", [Color32::from_rgb(220, 68, 55), Color32::from_rgb(234, 179, 8), Color32::from_rgb(34, 160, 88)]),
                ("四色等级", "4 Ratings", "4Rating", [Color32::from_rgb(59, 130, 246), Color32::from_rgb(59, 130, 246), Color32::from_rgb(59, 130, 246)]),
                ("五色等级", "5 Ratings", "5Rating", [Color32::from_rgb(59, 130, 246), Color32::from_rgb(59, 130, 246), Color32::from_rgb(59, 130, 246)]),
                ("三色旗帜", "3 Flags", "3Flags", [Color32::from_rgb(220, 68, 55), Color32::from_rgb(234, 179, 8), Color32::from_rgb(34, 160, 88)]),
                ("三色符号", "3 Symbols", "3Symbols", [Color32::from_rgb(220, 68, 55), Color32::from_rgb(234, 179, 8), Color32::from_rgb(34, 160, 88)]),
                ("四分之一圆", "5 Quarters", "5Quarters", [pal.text_muted, pal.text_weak, pal.text]),
            ];
            for &(zh, en_lbl, set, cols) in icon_sets {
                if cf_preview_row(ui, tr(zh, en_lbl), sub_w + 34.0, &|p, r| {
                    let cy = r.center().y;
                    if set.contains("Rating") {
                        for k in 0..4 {
                            let bh = 3.0 + k as f32 * 2.5;
                            let bx = r.left() + 4.0 + k as f32 * 7.0;
                            p.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(bx, r.bottom() - 2.0 - bh),
                                    egui::pos2(bx + 4.5, r.bottom() - 2.0),
                                ),
                                1.0,
                                cols[0],
                            );
                        }
                    } else if set.contains("Arrow") {
                        let xs = [r.left() + 6.0, r.center().x, r.right() - 6.0];
                        for (i, &cx) in xs.iter().enumerate() {
                            let c = cols[i];
                            let pts = match i {
                                0 => vec![egui::pos2(cx, cy + 4.0), egui::pos2(cx - 3.5, cy - 2.5), egui::pos2(cx + 3.5, cy - 2.5)],
                                1 => vec![egui::pos2(cx + 4.0, cy), egui::pos2(cx - 2.5, cy - 3.5), egui::pos2(cx - 2.5, cy + 3.5)],
                                _ => vec![egui::pos2(cx, cy - 4.0), egui::pos2(cx - 3.5, cy + 2.5), egui::pos2(cx + 3.5, cy + 2.5)],
                            };
                            p.add(egui::Shape::convex_polygon(pts, c, Stroke::NONE));
                        }
                    } else {
                        let xs = [r.left() + 6.0, r.center().x, r.right() - 6.0];
                        for (i, &cx) in xs.iter().enumerate() {
                            p.circle_filled(egui::pos2(cx, cy), 4.0, cols[i]);
                            p.circle_stroke(egui::pos2(cx, cy), 4.0, Stroke::new(0.8_f32, pal.card_border));
                        }
                    }
                })
                .clicked()
                {
                    cmd = Some(PendingCfCmd::IconSet(set));
                    ui.close_menu();
                }
            }
        });
        ui.menu_button(tr("色阶", "Color Scales"), |ui| {
            let scales: &[(&str, &str, [[u8; 3]; 3])] = &[
                ("绿-黄-红", "Green - Yellow - Red", [[99, 190, 123], [255, 235, 132], [248, 105, 107]]),
                ("红-黄-绿", "Red - Yellow - Green", [[248, 105, 107], [255, 235, 132], [99, 190, 123]]),
                ("蓝-白-红", "Blue - White - Red", [[93, 135, 202], [255, 255, 255], [248, 105, 107]]),
            ];
            for &(zh, en_lbl, stops) in scales {
                if cf_preview_row(ui, tr(zh, en_lbl), sub_w + 34.0, &|p, r| {
                    let c0 = Color32::from_rgb(stops[0][0], stops[0][1], stops[0][2]);
                    let c1 = Color32::from_rgb(stops[1][0], stops[1][1], stops[1][2]);
                    let c2 = Color32::from_rgb(stops[2][0], stops[2][1], stops[2][2]);
                    let mid_x = r.center().x;
                    let mut m = egui::Mesh::default();
                    let uv = egui::epaint::WHITE_UV;
                    m.vertices.extend_from_slice(&[
                        egui::epaint::Vertex { pos: r.left_top(), uv, color: c0 },
                        egui::epaint::Vertex { pos: egui::pos2(mid_x, r.top()), uv, color: c1 },
                        egui::epaint::Vertex { pos: r.right_top(), uv, color: c2 },
                        egui::epaint::Vertex { pos: r.left_bottom(), uv, color: c0 },
                        egui::epaint::Vertex { pos: egui::pos2(mid_x, r.bottom()), uv, color: c1 },
                        egui::epaint::Vertex { pos: r.right_bottom(), uv, color: c2 },
                    ]);
                    m.indices.extend_from_slice(&[0, 1, 4, 0, 4, 3, 1, 2, 5, 1, 5, 4]);
                    p.add(egui::Shape::mesh(m));
                    p.rect_stroke(r, 2.0, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
                })
                .clicked()
                {
                    cmd = Some(PendingCfCmd::Scale(vec![
                        (sheetcore::cf::Cfvo::min(), stops[0]),
                        (sheetcore::cf::Cfvo::new(sheetcore::cf::CfvoKind::Percentile, 50.0), stops[1]),
                        (sheetcore::cf::Cfvo::max(), stops[2]),
                    ]));
                    ui.close_menu();
                }
            }
        });
        ui.separator();
        if ui_kit::popup_item(
            ui,
            tr(
                "新建自定义规则（公式 / 日期 / 自定义前N项）…",
                "New Custom Rule (Formula / Date / Top N)…",
            ),
            true,
            min_w,
        )
        .clicked()
        {
            cmd = Some(PendingCfCmd::NewCustom);
            ui.close_menu();
        }
        if ui_kit::popup_item(ui, tr("管理规则…", "Manage Rules…"), true, min_w).clicked() {
            cmd = Some(PendingCfCmd::Manage);
            ui.close_menu();
        }
        if ui_kit::popup_item(
            ui,
            tr(
                "清除所选范围的条件格式",
                "Clear Rules from Selected Cells",
            ),
            true,
            min_w,
        )
        .clicked()
        {
            cmd = Some(PendingCfCmd::ClearSel);
            ui.close_menu();
        }
        ui.separator();
        ui.label(
            egui::RichText::new(if en {
                if rule_count == 1 {
                    "1 rule on current sheet".to_string()
                } else {
                    format!("{rule_count} rules on current sheet")
                }
            } else {
                format!("当前工作表有 {rule_count} 条规则")
            })
            .size(ui_kit::T_SMALL)
            .color(pal.text_weak),
        );
    }
    let Some(cmd) = cmd else { return };
    match cmd {
        PendingCfCmd::CellIs { op, a, b } => {
            let want = sheetcore::cf::Dxf {
                bold: false,
                italic: false,
                color: Some([156, 0, 6]),
                fill: Some([255, 199, 206]),
                font: None,
                num_fmt: None,
                border: None,
            };
            host.add_cf_with_dxf(want, sheetcore::cf::CfKind::CellIs { op, a, b, dxf: 0 });
        }
        PendingCfCmd::Top { top, n } => {
            let want = sheetcore::cf::Dxf {
                bold: false,
                italic: false,
                color: Some([156, 0, 6]),
                fill: Some([255, 199, 206]),
                font: None,
                num_fmt: None,
                border: None,
            };
            host.add_cf_with_dxf(
                want,
                sheetcore::cf::CfKind::Top {
                    top,
                    n,
                    percent: false,
                    dxf: 0,
                },
            );
        }
        PendingCfCmd::Avg { above } => {
            let (color, fill) = if above {
                (Some([0, 97, 0]), Some([198, 239, 206]))
            } else {
                (Some([156, 0, 6]), Some([255, 199, 206]))
            };
            let want = sheetcore::cf::Dxf {
                bold: false,
                italic: false,
                color,
                fill,
                font: None,
                num_fmt: None,
                border: None,
            };
            host.add_cf_with_dxf(want, sheetcore::cf::CfKind::Avg { above, equal: false, std_dev: 0, dxf: 0 });
        }
        PendingCfCmd::Bar(rgb) => {
            host.add_cf(sheetcore::cf::CfKind::bar_default(
                rgb,
                sheetcore::cf::Cfvo::min(),
                sheetcore::cf::Cfvo::max(),
            ));
        }
        PendingCfCmd::IconSet(set) => {
            let levels = set
                .chars()
                .next()
                .and_then(|c| c.to_digit(10))
                .unwrap_or(3) as usize;
            // 图标集分档在 Excel 里是 percent（不是绝对值）
            let mut th = vec![sheetcore::cf::Cfvo::min()];
            for i in 1..levels {
                th.push(sheetcore::cf::Cfvo::new(
                    sheetcore::cf::CfvoKind::Percent,
                    (i as f64) * 100.0 / levels as f64,
                ));
            }
            host.add_cf(sheetcore::cf::CfKind::IconSet {
                set: set.to_string(),
                reverse: false,
                thresholds: th,
                show_value: true,
            });
        }
        PendingCfCmd::Scale(points) => {
            host.add_cf(sheetcore::cf::CfKind::Scale { points });
        }
        PendingCfCmd::NewCustom => host.open_cf_new_rule_dlg(),
        PendingCfCmd::Manage => host.ctx_mut().cell_sheet.cf_mgr = true,
        PendingCfCmd::ClearSel => host.clear_cf(),
    }
}

pub(crate) fn toolbar_dv_items<H: CellSheetHost>(host: &mut H, ui: &mut egui::Ui) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut act: u8 = 0;
    {
        let pal = theme::palette();
        let ctx = host.ctx_mut();
        let n = ctx.wb.sheet(*ctx.sheet_idx).dv.len();
        let min_w = if en { 280.0_f32 } else { 200.0_f32 };
        ui.set_min_width(min_w);
        if ui_kit::popup_item(ui, tr("圈释无效数据", "Circle Invalid Data"), true, min_w).clicked() {
            act = 1;
            ui.close_menu();
        }
        if ui_kit::popup_item(
            ui,
            tr("清除圈释", "Clear Validation Circles"),
            true,
            min_w,
        )
        .clicked()
        {
            ctx.analysis.circle_invalid = false;
            ctx.caches.invalid_cells.clear();
            ui.close_menu();
        }
        ui.separator();
        if ui_kit::popup_item(ui, tr("设置…", "Settings..."), true, min_w).clicked() {
            act = 2;
            ui.close_menu();
        }
        if ui_kit::popup_item(
            ui,
            tr(
                "导出免加载项 Excel 多选副本…",
                "Export Add-in-Free Excel Multi-Select Copy...",
            ),
            true,
            min_w,
        )
        .clicked()
        {
            act = 3;
            ui.close_menu();
        }
        if ui_kit::popup_item(
            ui,
            tr("清除所选范围的验证", "Clear Validation in Selection"),
            true,
            min_w,
        )
        .clicked()
        {
            act = 4;
            ui.close_menu();
        }
        ui.separator();
        ui.label(
            egui::RichText::new(if en {
                if n == 1 {
                    "1 validation rule on current sheet".to_string()
                } else {
                    format!("{n} validation rules on current sheet")
                }
            } else {
                format!("当前工作表 {n} 条验证")
            })
            .size(ui_kit::T_SMALL)
            .color(pal.text_weak),
        );
    }
    match act {
        1 => host.show_invalid(ui.ctx()),
        2 => open_dv_dialog(host),
        3 => {
            if let Some(path) = host.pick_excel_multiselect_copy_path() {
                host.start_excel_multiselect_copy(path);
            }
        }
        4 => host.clear_dv_in_sel(),
        _ => {}
    }
}

// ============================================================================
// 2. 数据验证对话框与列表来源解析
// ============================================================================

pub(crate) fn split_dv_sheet_ref(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                if in_quote && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = !in_quote;
            }
            b'!' if !in_quote => {
                return Some((&text[..i], &text[i + 1..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn is_axis_range_ref(s: &str) -> bool {
    let Some((left, right)) = s.trim().split_once(':') else {
        return false;
    };
    let l = left.trim().trim_start_matches('$');
    let r = right.trim().trim_start_matches('$');
    if l.is_empty() || r.is_empty() {
        return false;
    }
    let col_pair = l.len() <= 3
        && r.len() <= 3
        && l.bytes().all(|b| b.is_ascii_alphabetic())
        && r.bytes().all(|b| b.is_ascii_alphabetic());
    let row_pair = l.len() <= 7
        && r.len() <= 7
        && l.bytes().all(|b| b.is_ascii_digit())
        && r.bytes().all(|b| b.is_ascii_digit())
        && l.parse::<u32>()
            .is_ok_and(|n| (1..=sheetcore::sync::MAX_ROWS).contains(&n))
        && r.parse::<u32>()
            .is_ok_and(|n| (1..=sheetcore::sync::MAX_ROWS).contains(&n));
    col_pair || row_pair
}

pub(crate) fn is_dv_list_ref(wb: &Workbook, s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if parse_rect(t).is_some() || is_axis_range_ref(t) {
        return true;
    }
    if let Some((sheet_part, ref_part)) = split_dv_sheet_ref(t) {
        let ref_valid = parse_rect(ref_part).is_some() || is_axis_range_ref(ref_part);
        if !ref_valid {
            return false;
        }
        let sp = sheet_part.trim();
        let clean_sheet = sp
            .strip_prefix('\'')
            .and_then(|x| x.strip_suffix('\''))
            .map(|x| x.replace("''", "'"))
            .unwrap_or_else(|| sp.to_string());
        if wb
            .sheets
            .iter()
            .any(|sh| sh.name.eq_ignore_ascii_case(&clean_sheet))
        {
            return true;
        }
        if !clean_sheet.is_empty() && !clean_sheet.contains([',', '，']) {
            return true;
        }
    }
    false
}

pub(crate) fn normalize_dv_list_source(wb: &Workbook, raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.starts_with('=') {
        return t.to_string();
    }
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        // `"12"管,16"管"`：外面的引号是用户加的，选项自己的引号还没有写成两个。
        return match sheetcore::dv::inline_list_literal(t) {
            Some(choices) if sheetcore::formula::parse(t).is_err() => {
                sheetcore::dv::quoted_inline_list(&choices)
            }
            _ => t.to_string(),
        };
    }
    let is_defined_name = wb.names.iter().any(|(n, _, _)| n.eq_ignore_ascii_case(t));
    // OOXML stores formulas without the editor's leading '='. Commas inside
    // a function call are arguments, while top-level commas delimit choices.
    let is_dynamic = t.contains('(')
        && sheetcore::dv::inline_list_literal(t).is_none()
        && matches!(
            sheetcore::formula::parse(t),
            Ok(sheetcore::formula::Node::Func(..) | sheetcore::formula::Node::DynRange(..))
        );
    if is_defined_name || is_dv_list_ref(wb, t) || is_dynamic {
        return t.to_string();
    }
    sheetcore::dv::quoted_inline_list(&t.replace('，', ","))
}

pub(crate) fn resolve_dv_dialog_target_rects(
    wb: &Workbook,
    sheet_idx: usize,
    sel_rects: Vec<(u32, u32, u32, u32)>,
    meta: &DvEditMeta,
    draft_ranges: &[(u32, u32, u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    let base_rects = if !meta.rects.is_empty() {
        meta.rects.clone()
    } else if !draft_ranges.is_empty() {
        draft_ranges.to_vec()
    } else {
        sel_rects
    };
    if meta.apply_to_same {
        if let Some(orig) = &meta.source_rule {
            let sh = wb.sheet(sheet_idx);
            let mut target_rects: Vec<(u32, u32, u32, u32)> = sh
                .dv
                .iter()
                .filter(|d| d.same_rule(orig))
                .flat_map(|d| d.ranges.iter().copied())
                .collect();
            target_rects.extend(base_rects);
            return target_rects;
        }
    }
    base_rects
}

pub(crate) fn open_dv_dialog<H: CellSheetHost>(host: &mut H) {
    let rects = host.sel_rects();
    let (r1, c1, _, _) = host.sel_rect();
    let ctx = host.ctx_mut();
    *ctx.dv_open = None;
    let sh = ctx.wb.sheet(*ctx.sheet_idx);
    let found = sheetcore::dv::find(&sh.dv, ctx.sel.0, ctx.sel.1)
        .or_else(|| sheetcore::dv::find(&sh.dv, r1, c1))
        .or_else(|| {
            sh.dv.iter().find(|rule| {
                rule.ranges.iter().any(|&(ar1, ac1, ar2, ac2)| {
                    rects
                        .iter()
                        .any(|&(br1, bc1, br2, bc2)| ar1 <= br2 && br1 <= ar2 && ac1 <= bc2 && bc1 <= ac2)
                })
            })
        })
        .cloned();
    let mut meta = DvEditMeta {
        rects: rects.clone(),
        preview_at: *ctx.sel,
        target: Some((sh.identity, sh.coordinate_revision())),
        ..Default::default()
    };
    let mut draft = if let Some(orig) = found {
        let same_ranges: Vec<(u32, u32, u32, u32)> = sh
            .dv
            .iter()
            .filter(|r| r.same_rule(&orig))
            .flat_map(|r| r.ranges.iter().copied())
            .collect();
        meta.extend_notice = !validation::ranges_cover_rects(&same_ranges, &rects);
        meta.has_other_same = !validation::ranges_cover_rects(&rects, &same_ranges);
        meta.source_rule = Some(orig.clone());
        orig
    } else {
        sheetcore::dv::DataValidation::default()
    };
    if draft.kind == sheetcore::dv::DvKind::List {
        let stripped = {
            let trimmed = draft.f1.trim();
            trimmed
                .starts_with('"')
                .then(|| sheetcore::dv::inline_list_literal(trimmed))
                .flatten()
                .filter(|inner| normalize_dv_list_source(ctx.wb, inner) == trimmed)
                .map(|inner| inner.into_owned())
        };
        if let Some(inner) = stripped {
            draft.f1 = inner;
        }
    }
    if draft.has_literal_duplicate_check() {
        // Show the same single predicate as Excel. An edited custom formula
        // must not keep an invisible second bound left over from the shortcut.
        draft.f1 = std::mem::take(&mut draft.f2);
    }
    draft.ranges = rects;
    ctx.data_dlg.dv_edit_meta = meta;
    ctx.data_dlg.dv_edit = Some(draft);
}

/// 数据验证窗口记录的应用区域此刻是否仍然有效。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DvTarget {
    /// 未记录来源表，沿用当前表。
    Unpinned,
    /// 区域仍有效，附所在工作表下标。
    Sheet(usize),
    /// 工作表已删除，或增删、移动过行列，原坐标可能指向别的数据。
    Stale,
}

fn dv_dialog_target(wb: &Workbook, meta: &DvEditMeta) -> DvTarget {
    let Some((identity, revision)) = meta.target else {
        return DvTarget::Unpinned;
    };
    wb.sheets
        .iter()
        .position(|s| s.identity == identity && s.coordinate_revision() == revision)
        .map_or(DvTarget::Stale, DvTarget::Sheet)
}

/// 把窗口的应用区域改为当前选区，保留用户已填写的规则内容。
fn retarget_dv_dialog(
    wb: &Workbook,
    sheet_idx: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    meta: &mut DvEditMeta,
    draft: &mut sheetcore::dv::DataValidation,
) {
    let sh = wb.sheet(sheet_idx);
    if meta.target.map(|(identity, _)| identity) != Some(sh.identity) {
        meta.source_rule = None;
    }
    let same_ranges: Vec<_> = meta
        .source_rule
        .iter()
        .flat_map(|orig| sh.dv.iter().filter(|r| r.same_rule(orig)))
        .flat_map(|r| r.ranges.iter().copied())
        .collect();
    meta.has_other_same =
        !same_ranges.is_empty() && !validation::ranges_cover_rects(sel_rects, &same_ranges);
    meta.apply_to_same &= meta.has_other_same;
    meta.extend_notice = false;
    meta.rects = sel_rects.to_vec();
    meta.target = Some((sh.identity, sh.coordinate_revision()));
    draft.ranges = sel_rects.to_vec();
}

/// 窗口顶部的「应用于」一行。窗口不锁表格，用户会点选别处查看数据，因此必须写明规则落在哪里。
fn dv_target_row(
    ui: &mut egui::Ui,
    wb: &Workbook,
    sheet_idx: usize,
    target: DvTarget,
    rects: &[(u32, u32, u32, u32)],
    sel_rects: &[(u32, u32, u32, u32)],
) -> bool {
    let tr = crate::i18n::pick;
    let pal = theme::palette();
    if target == DvTarget::Stale {
        ui_kit::state_banner(
            ui,
            ui_kit::StateKind::Warn,
            tr("原应用区域已失效", "The original range is no longer valid"),
            tr(
                "窗口打开后工作表的行列有变动。请选中要设置的单元格，再点「改用当前选区」。",
                "Rows or columns changed while this window was open. Select the cells, then click Use Selection.",
            ),
        );
    }
    let mut clicked = false;
    ui.horizontal(|ui| {
        if let DvTarget::Sheet(si) = target {
            let range = data_dialogs_ui::format_cf_union_ranges(rects);
            let text = if si == sheet_idx {
                range
            } else {
                format!("{}!{range}", wb.sheet(si).name)
            };
            ui.label(
                egui::RichText::new(tr("应用于", "Applies to"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&text).font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)),
                )
                .truncate(),
            )
            .on_hover_text(&text);
        }
        if target != DvTarget::Sheet(sheet_idx) || rects != sel_rects {
            clicked = ui_kit::compact_button(ui, tr("改用当前选区", "Use Selection")).clicked();
        }
    });
    clicked
}

fn dv_kind_label(k: &sheetcore::dv::DvKind) -> &'static str {
    if !crate::i18n::is_en() {
        return k.label();
    }
    use sheetcore::dv::DvKind;
    match k {
        DvKind::Any => "Any value",
        DvKind::Whole => "Whole number",
        DvKind::Decimal => "Decimal",
        DvKind::List => "List",
        DvKind::Date => "Date",
        DvKind::Time => "Time",
        DvKind::TextLength => "Text length",
        DvKind::Custom => "Custom",
    }
}

fn dv_op_label(op: &sheetcore::dv::DvOp) -> &'static str {
    if !crate::i18n::is_en() {
        return op.label();
    }
    use sheetcore::dv::DvOp;
    match op {
        DvOp::Between => "between",
        DvOp::NotBetween => "not between",
        DvOp::Equal => "equal to",
        DvOp::NotEqual => "not equal to",
        DvOp::Greater => "greater than",
        DvOp::Less => "less than",
        DvOp::GreaterEq => "greater than or equal to",
        DvOp::LessEq => "less than or equal to",
    }
}

fn dv_style_label(s: &sheetcore::dv::DvStyle) -> &'static str {
    if !crate::i18n::is_en() {
        return s.label();
    }
    use sheetcore::dv::DvStyle;
    match s {
        DvStyle::Stop => "Stop",
        DvStyle::Warning => "Warning",
        DvStyle::Information => "Information",
    }
}

/// 数据验证对话框。
pub(crate) fn dv_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let tab_id = egui::Id::new("data_validation_tab");
    let sel_rects = host.sel_rects();
    let pill_add_id = egui::Id::new("data_validation_pill_add_buf");
    let (mut draft, open, mut apply, cancel, export_copy, reset_all, target, open_cascade_wizard) = {
        let ctx = host.ctx_mut();
        let Some(mut draft) = ctx.data_dlg.dv_edit.take() else {
            return;
        };
        let mut export_copy = false;
        let mut open_cascade_wizard = false;
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        let mut reset_all = false;
        let mut target = dv_dialog_target(ctx.wb, &ctx.data_dlg.dv_edit_meta);
        let mut pill_add_buf = egui_ctx
            .data(|d| d.get_temp::<String>(pill_add_id))
            .unwrap_or_default();
        ui_kit::window(
            egui_ctx,
            tr("数据验证", "Data Validation"),
            if en { 460.0_f32 } else { 440.0_f32 },
        )
        .id_salt("data_validation_editor")
        .beside_grid()
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(egui_ctx, |ui| {
            if target != DvTarget::Unpinned
                && dv_target_row(
                    ui,
                    ctx.wb,
                    *ctx.sheet_idx,
                    target,
                    &ctx.data_dlg.dv_edit_meta.rects,
                    &sel_rects,
                )
            {
                retarget_dv_dialog(
                    ctx.wb,
                    *ctx.sheet_idx,
                    &sel_rects,
                    &mut ctx.data_dlg.dv_edit_meta,
                    &mut draft,
                );
                ctx.data_dlg.dv_edit_meta.preview_at = *ctx.sel;
                target = dv_dialog_target(ctx.wb, &ctx.data_dlg.dv_edit_meta);
            }
            let mut tab = egui_ctx
                .data(|d| d.get_temp::<u8>(tab_id))
                .unwrap_or_default();
            ui_kit::dialog_tabs(
                ui,
                &mut tab,
                &[
                    tr("设置", "Settings"),
                    tr("输入提示", "Input Message"),
                    tr("出错警告", "Error Alert"),
                ],
            );
            egui_ctx.data_mut(|d| d.insert_temp(tab_id, tab));
            let pal = theme::palette();
            ui_kit::dialog_card_frame(pal)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(152.0);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    match tab {
                        0 => {
                            use sheetcore::dv::{DvKind, DvOp};
                            if ctx.data_dlg.dv_edit_meta.extend_notice {
                                egui::Frame::NONE
                                    .fill(pal.accent_tint)
                                    .stroke(egui::Stroke::new(1.0_f32, pal.accent_border()))
                                    .corner_radius(5.0)
                                    .inner_margin(egui::Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(tr(
                                                    "选区包含已有验证规则，点击「确定」将扩展到整个选区",
                                                    "Selection contains existing validation. Click OK to extend it to the entire selection.",
                                                ))
                                                .size(ui_kit::T_SMALL)
                                                .color(if pal.theme.is_dark() {
                                                    pal.text
                                                } else {
                                                    pal.accent
                                                }),
                                            )
                                            .wrap(),
                                        );
                                    });
                            }
                            dv_choice(
                                ui,
                                tr("允许", "Allow"),
                                &mut draft.kind,
                                &[
                                    DvKind::Any,
                                    DvKind::Whole,
                                    DvKind::Decimal,
                                    DvKind::List,
                                    DvKind::Date,
                                    DvKind::Time,
                                    DvKind::TextLength,
                                    DvKind::Custom,
                                ],
                                dv_kind_label,
                            );
                            ui.push_id(("dv_tab_0", draft.kind as u8, draft.op as u8), |ui| {
                                match draft.kind {
                                    DvKind::Whole
                                    | DvKind::Decimal
                                    | DvKind::Date
                                    | DvKind::Time
                                    | DvKind::TextLength => {
                                        dv_choice(
                                            ui,
                                            tr("数据", "Data"),
                                            &mut draft.op,
                                            &[
                                                DvOp::Between,
                                                DvOp::NotBetween,
                                                DvOp::Equal,
                                                DvOp::NotEqual,
                                                DvOp::Greater,
                                                DvOp::Less,
                                                DvOp::GreaterEq,
                                                DvOp::LessEq,
                                            ],
                                            dv_op_label,
                                        );
                                        let paired = draft.op.needs_pair();
                                        ui.push_id("dv_f1", |ui| {
                                            dv_text(
                                                ui,
                                                if paired {
                                                    tr("最小值", "Minimum")
                                                } else {
                                                    tr("值", "Value")
                                                },
                                                &mut draft.f1,
                                                "",
                                            );
                                        });
                                        ui.push_id("dv_f2", |ui| {
                                            ui.add_enabled_ui(paired, |ui| {
                                                dv_text(
                                                    ui,
                                                    tr("最大值", "Maximum"),
                                                    &mut draft.f2,
                                                    if paired {
                                                        ""
                                                    } else {
                                                        tr(
                                                            "仅介于/不介于时使用",
                                                            "Only used for between / not between",
                                                        )
                                                    },
                                                );
                                            });
                                        });
                                    }
                                    DvKind::List => {
                                        ui.push_id("dv_list_src", |ui| {
                                            dv_text(
                                                ui,
                                                tr("来源", "Source"),
                                                &mut draft.f1,
                                                tr(
                                                    "甲,乙,丙 或 $A$1:$A$5",
                                                    "Yes,No,Maybe or $A$1:$A$5",
                                                ),
                                            );
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.checkbox(
                                                &mut draft.show_dropdown,
                                                tr("显示下拉箭头", "In-cell dropdown"),
                                            );
                                            ui.add_space(8.0);
                                            ui.checkbox(
                                                &mut draft.multi_select,
                                                tr("允许多选", "Allow multiple selections"),
                                            );
                                            ui.add_space(8.0);
                                            ui.checkbox(
                                                &mut draft.pill_style,
                                                tr("选项彩色标签", "Colored option pills"),
                                            );
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            if ui_kit::compact_button(
                                                ui,
                                                tr("多级联动向导…", "Cascading Wizard..."),
                                            )
                                            .on_hover_text(tr(
                                                "可视化配置二级或三级联动下拉列表",
                                                "Configure 2-level or 3-level cascading dropdown lists",
                                            ))
                                            .clicked()
                                            {
                                                open_cascade_wizard = true;
                                            }
                                            let f1_upper = draft.f1.to_ascii_uppercase();
                                            if draft.cascade_clear
                                                || f1_upper.contains("INDIRECT(")
                                            {
                                                ui.checkbox(
                                                    &mut draft.cascade_clear,
                                                    tr(
                                                        "上级变更时自动清空失效值",
                                                        "Auto-clear stale value on parent change",
                                                    ),
                                                );
                                            }
                                        });
                                        if draft.pill_style {
                                            let mut probe = draft.clone();
                                            probe.f1 = normalize_dv_list_source(ctx.wb, &probe.f1);
                                            let at = match target {
                                                DvTarget::Stale => None,
                                                DvTarget::Unpinned => Some((*ctx.sheet_idx, *ctx.sel)),
                                                DvTarget::Sheet(si) => Some((si, ctx.data_dlg.dv_edit_meta.preview_at)),
                                            };
                                            let preview_opts = at.and_then(|(si, (r, c))| {
                                                sheetcore::dv::list_items_wb(ctx.wb, si, &probe, r, c)
                                            }).unwrap_or_default();
                                            crate::option_pills::show_dv_pill_color_editor(
                                                ui,
                                                &mut draft,
                                                &preview_opts,
                                                &mut pill_add_buf,
                                            );
                                        }
                                        if draft.multi_select {
                                            ui.horizontal_wrapped(|ui| {
                                                export_copy = ui_kit::compact_button(
                                                    ui,
                                                    tr(
                                                        "确定并导出免加载项 Excel 副本…",
                                                        "OK & Export Add-in-Free Excel Copy...",
                                                    ),
                                                )
                                                .on_hover_text(tr(
                                                    "在副本的下拉框中选择下一步的完整结果，追加或移除一项",
                                                    "Pick the next combined value from the copy's dropdown to add or remove an item",
                                                ))
                                                .clicked();
                                                if ui_kit::compact_button(
                                                    ui,
                                                    tr(
                                                        "导出 Windows Excel 多选加载项…",
                                                        "Export Windows Excel Multi-Select Add-in...",
                                                    ),
                                                )
                                                .on_hover_text(tr(
                                                    "安装后，在桌面 Excel 下拉中再次选取即可追加或移除一项",
                                                    "Once installed, selecting an item again in desktop Excel's dropdown toggles it",
                                                ))
                                                .clicked()
                                                {
                                                    match excel_multiselect_addin::export() {
                                                        Ok(Some(dir)) => {
                                                            *ctx.status = if en {
                                                                format!(
                                                                    "Exported Excel multi-select add-in: {}",
                                                                    dir.display()
                                                                )
                                                            } else {
                                                                format!(
                                                                    "已导出 Excel 多选加载项：{}",
                                                                    dir.display()
                                                                )
                                                            };
                                                        }
                                                        Ok(None) => {}
                                                        Err(e) => *ctx.status = e.to_string(),
                                                    }
                                                }
                                            });
                                        }
                                    }
                                    DvKind::Custom => {
                                        ui.push_id("dv_custom_formula", |ui| {
                                            dv_text(
                                                ui,
                                                tr("公式", "Formula"),
                                                &mut draft.f1,
                                                tr("例如 MOD(A1,2)=0", "e.g. =MOD(A1,2)=0"),
                                            );
                                        });
                                    }
                                    DvKind::Any => {}
                                }
                            });
                            ui.add_enabled(
                                draft.kind != DvKind::Any,
                                egui::Checkbox::new(
                                    &mut draft.allow_blank,
                                    tr("忽略空值", "Ignore blank"),
                                ),
                            );
                            if ctx.data_dlg.dv_edit_meta.has_other_same {
                                ui.checkbox(
                                    &mut ctx.data_dlg.dv_edit_meta.apply_to_same,
                                    tr(
                                        "对有同样设置的其它所有单元格应用这些更改",
                                        "Apply these changes to all other cells with the same settings",
                                    ),
                                );
                            }
                        }
                        1 => {
                            ui.push_id("dv_tab_1", |ui| {
                                ui.checkbox(
                                    &mut draft.show_prompt,
                                    tr("显示输入提示", "Show input message when cell is selected"),
                                );
                                ui.add_enabled_ui(draft.show_prompt, |ui| {
                                    ui.push_id("dv_prompt_title", |ui| {
                                        dv_text(ui, tr("提示标题", "Title"), &mut draft.prompt_title, "");
                                    });
                                    ui.push_id("dv_prompt_msg", |ui| {
                                        dv_text(ui, tr("提示内容", "Message"), &mut draft.prompt_msg, "");
                                    });
                                });
                            });
                        }
                        _ => {
                            use sheetcore::dv::DvStyle;
                            ui.push_id("dv_tab_2", |ui| {
                                ui.checkbox(
                                    &mut draft.show_error,
                                    tr(
                                        "显示错误警告",
                                        "Show error alert after invalid data is entered",
                                    ),
                                );
                                ui.add_enabled_ui(draft.show_error, |ui| {
                                    dv_choice(
                                        ui,
                                        tr("样式", "Style"),
                                        &mut draft.error_style,
                                        &[DvStyle::Stop, DvStyle::Warning, DvStyle::Information],
                                        dv_style_label,
                                    );
                                    ui.push_id("dv_err_title", |ui| {
                                        dv_text(ui, tr("出错标题", "Title"), &mut draft.error_title, "");
                                    });
                                    ui.push_id("dv_err_msg", |ui| {
                                        dv_text(ui, tr("出错说明", "Message"), &mut draft.error_msg, "");
                                    });
                                });
                            });
                        }
                    }
                });
            ui_kit::footer_split(
                ui,
                |ui| {
                    reset_all = ui_kit::secondary_button(ui, tr("全部清除", "Clear All")).clicked();
                },
                |ui| {
                    // right_to_left: 先放「取消」（最右），再放「确定」（位于其左侧）=> [确定] [取消]
                    cancel = ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked();
                    ui.add_enabled_ui(target != DvTarget::Stale, |ui| {
                        apply = ui_kit::primary_button(ui, tr("确定", "OK")).clicked();
                    });
                },
            );
        });
        // 「导出副本」同样会先提交规则，区域失效时一并拦下。
        export_copy &= target != DvTarget::Stale;
        egui_ctx.data_mut(|d| d.insert_temp(pill_add_id, pill_add_buf));
        (draft, open, apply, cancel, export_copy, reset_all, target, open_cascade_wizard)
    };
    if open_cascade_wizard {
        egui_ctx.data_mut(|d| {
            d.remove::<u8>(tab_id);
            d.remove::<String>(pill_add_id);
        });
        host.ctx_mut().data_dlg.dv_edit_meta = DvEditMeta::default();
        host.open_cascade_dv_wizard();
        return;
    }
    if reset_all {
        let ranges = std::mem::take(&mut draft.ranges);
        draft = sheetcore::dv::DataValidation {
            ranges,
            ..Default::default()
        };
        host.ctx_mut().data_dlg.dv_edit_meta.extend_notice = false;
    }
    let export_path = if export_copy {
        host.pick_excel_multiselect_copy_path()
    } else {
        None
    };
    apply |= export_path.is_some();
    // 用户可能已切到别的表查看数据；规则要写回打开窗口时的那张表。
    if apply
        && let DvTarget::Sheet(si) = target
        && si != *host.ctx_mut().sheet_idx
        && !host.switch_sheet_view(si)
    {
        host.ctx_mut().data_dlg.dv_edit = Some(draft);
        return;
    }
    if apply || cancel || !open {
        egui_ctx.data_mut(|d| {
            d.remove::<u8>(tab_id);
            d.remove::<String>(pill_add_id);
        });
    }
    if apply {
        let (target_rects, clearing, rule, source) = {
            let ctx = host.ctx_mut();
            let meta = std::mem::take(&mut ctx.data_dlg.dv_edit_meta);
            if draft.kind == sheetcore::dv::DvKind::List {
                draft.f1 = normalize_dv_list_source(ctx.wb, &draft.f1);
            }
            let target_rects = resolve_dv_dialog_target_rects(
                ctx.wb,
                *ctx.sheet_idx,
                sel_rects,
                &meta,
                &draft.ranges,
            );
            if let Some(original) = &meta.source_rule
                && original.has_literal_duplicate_check()
                && draft.kind == original.kind && draft.f1 == original.f2 && draft.f2.is_empty()
            {
                draft.f2 = std::mem::replace(&mut draft.f1, original.f1.clone());
            }
            let clearing = draft.is_empty_rule();
            if draft.kind == sheetcore::dv::DvKind::Any {
                draft.f1.clear();
                draft.f2.clear();
            }
            let rule = (!clearing).then_some(draft);
            let source = if meta.apply_to_same { None } else { meta.source_rule };
            (target_rects, clearing, rule, source)
        };
        if host.replace_validation_rules(&target_rects, rule, source.as_ref()) {
            {
                let ctx = host.ctx_mut();
                if ctx.net.is_none() {
                    *ctx.status = if clearing {
                        tr("已清除数据验证", "Data validation cleared").into()
                    } else {
                        tr("已设置数据验证", "Data validation applied").into()
                    };
                }
            }
            if let Some(path) = export_path {
                host.start_excel_multiselect_copy(path);
            }
        }
    } else if cancel || !open {
        host.ctx_mut().data_dlg.dv_edit_meta = DvEditMeta::default();
    } else {
        host.ctx_mut().data_dlg.dv_edit = Some(draft);
    }
}

// ============================================================================
// 3. 分级显示设置、富文本、超链接
// ============================================================================

/// 分级显示设置：明细位置（上/下、左/右）+ 是否显示分级符号。
pub(crate) fn outline_settings_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, changed, below, right, symbols, do_auto, do_clear) = {
        let ctx = host.ctx_mut();
        if !ctx.formula_dlg.outline_set_dlg {
            return;
        }
        let mut open = true;
        let mut changed = false;
        let (mut below, mut right, mut symbols) = {
            let sh = ctx.wb.sheet(*ctx.sheet_idx);
            (
                sh.outline_summary_below,
                sh.outline_summary_right,
                sh.outline_symbols,
            )
        };
        let mut do_auto = false;
        let mut do_clear = false;
        ui_kit::window(egui_ctx, tr("设置分级显示", "Outline Settings"), 436.0)
            .open(&mut open)
            .show(egui_ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("明细数据的表示方式", "Direction"));
                    changed |= ui
                        .radio_value(&mut below, true, tr("汇总行在明细下方", "Summary rows below detail"))
                        .changed();
                    changed |= ui
                        .radio_value(&mut below, false, tr("汇总行在明细上方", "Summary rows above detail"))
                        .changed();
                    ui.add_space(4.0);
                    changed |= ui
                        .radio_value(
                            &mut right,
                            true,
                            tr("汇总列在明细右侧", "Summary columns to right of detail"),
                        )
                        .changed();
                    changed |= ui
                        .radio_value(
                            &mut right,
                            false,
                            tr("汇总列在明细左侧", "Summary columns to left of detail"),
                        )
                        .changed();
                    ui.add_space(4.0);
                    changed |= ui
                        .checkbox(
                            &mut symbols,
                            tr("显示分级符号（+ / -）", "Show outline symbols (+ / -)"),
                        )
                        .changed();
                });
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("快捷操作", "Quick Actions"));
                    ui.horizontal_wrapped(|ui| {
                        if ui_kit::secondary_button(ui, tr("自动建立分级显示", "Auto Outline"))
                            .clicked()
                        {
                            do_auto = true;
                        }
                        if ui_kit::secondary_button(ui, tr("清除全部分级显示", "Clear Outline"))
                            .clicked()
                        {
                            do_clear = true;
                        }
                    });
                });
                ui_kit::footer(ui, |ui| {
                    if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                        ctx.formula_dlg.outline_set_dlg = false;
                    }
                });
            });
        (open, changed, below, right, symbols, do_auto, do_clear)
    };
    if do_auto {
        host.auto_outline();
    }
    if do_clear {
        host.clear_outline();
    }
    if changed {
        let (si, before, after) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let Some(before) = ctx.wb.capture_outline_state(si) else {
                return;
            };
            let mut after = before.clone();
            after.summary_below = below;
            after.summary_right = right;
            after.symbols = symbols;
            (si, before, after)
        };
        if host
            .commit_peer_eq_meta(
                si,
                tr("分级显示设置", "Outline Settings"),
                sheetcore::sync::SheetMetaKind::Outline {
                    before: Box::new(before),
                    after: Box::new(after),
                },
            )
            .is_ok()
        {
            *host.ctx_mut().status = if en {
                format!(
                    "Outline: summary {} / {} / symbols {}",
                    if below { "below" } else { "above" },
                    if right { "right" } else { "left" },
                    if symbols { "shown" } else { "hidden" }
                )
            } else {
                format!(
                    "分级显示：明细{}方 / 明细{}侧 / 符号{}",
                    if below { "下" } else { "上" },
                    if right { "右" } else { "左" },
                    if symbols { "显示" } else { "隐藏" }
                )
            };
        }
    }
    if !open {
        host.ctx_mut().formula_dlg.outline_set_dlg = false;
    }
}

/// 富文本：选中文字后加粗/斜体/下划线/删除线/上下标/改色/改字号，带实时预览、保护守卫与撤销。
pub(crate) fn rich_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let Some(mut d) = host.ctx_mut().cell_sheet.rich_dlg.take() else {
        return;
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let cell_st = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        ctx.wb
            .styles
            .get(ctx.wb.sheet(si).style_of(d.r, d.c))
            .clone()
    };
    let mut open = true;
    let mut apply = false;
    ui_kit::window(
        egui_ctx,
        tr("富文本", "Rich Text"),
        if en { 540.0_f32 } else { 500.0_f32 },
    )
    .open(&mut open)
    .show(egui_ctx, |ui| {
        let pal = theme::palette();
        ui.spacing_mut().item_spacing.y = 8.0;
        let text = sheetcore::richtext::runs_text(&d.runs);
        let mut buf = text;
        let rich = std::cell::RefCell::new(Some(std::mem::take(&mut d.runs)));
        let mut editor = rich_edit::RunBuffer::new(&mut buf, &rich);
        let edit_id = egui::Id::new("rich_dlg_text_edit");
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui_kit::dialog_section_title(ui, tr("文本内容", "Text"));
            ui.label(
                egui::RichText::new(tr(
                    "选中部分文字可设置局部格式，未选中时应用到整个单元格",
                    "Select text first, then click a formatting button (no selection applies to the entire cell)",
                ))
                .size(ui_kit::T_SMALL)
                .color(pal.text_weak),
            );
            let w = ui.available_width();
            let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
                let font = egui::TextStyle::Body.resolve(ui.style());
                let mut job = rich_edit::text_job_with_style(
                    &rich,
                    text,
                    None,
                    font,
                    &cell_st,
                    1.0,
                    pal.text,
                    Some(pal.card_bg),
                    pal,
                );
                job.wrap.max_width = wrap_width;
                ui.fonts(|f| f.layout_job(job))
            };
            let resp = ui_kit::multiline_edit_with_id_layouter_output(
                ui,
                edit_id,
                &mut editor,
                &mut layouter,
                |te| te.desired_rows(4).desired_width(w),
            )
            .response;
            ui_kit::autofocus(ui, &resp);
            if (resp.has_focus() || resp.clicked() || resp.dragged() || resp.changed())
                && let Some(range) = egui::TextEdit::load_state(ui.ctx(), edit_id)
                    .and_then(|s| s.cursor.char_range())
            {
                let a = range.primary.index;
                let b = range.secondary.index;
                d.sel = if a <= b { (a, b) } else { (b, a) };
            }
        });
        d.runs = rich.into_inner().unwrap_or_default();
        let total_chars: usize = d.runs.iter().map(|r| r.text.chars().count()).sum();
        let (start, end) = if d.sel.0 == d.sel.1 {
            (0, total_chars)
        } else {
            (d.sel.0.min(total_chars), d.sel.1.min(total_chars))
        };
        let all_in_range = |runs: &[sheetcore::richtext::RichRun],
                            pred: &dyn Fn(&sheetcore::richtext::RichRun) -> bool|
         -> bool {
            let mut pos = 0usize;
            let mut any = false;
            for r in runs {
                let r_end = pos + r.text.chars().count();
                if pos < end && r_end > start {
                    any = true;
                    let rr = sheetcore::richtext::resolved_run(r, &cell_st);
                    if !pred(&rr) {
                        return false;
                    }
                }
                pos = r_end;
            }
            any
        };
        let apply_rich = |runs: &mut Vec<sheetcore::richtext::RichRun>,
                          f: &dyn Fn(&mut sheetcore::richtext::RichRun)| {
            let default_st = sheetcore::style::CellStyle::default_dark();
            if sheetcore::richtext::style_has_inheritable_flags(&cell_st)
                || cell_st.color != default_st.color
                || !cell_st.font.is_empty()
                || (sheetcore::richtext::effective_style_size(&cell_st) - default_st.size).abs()
                    > 0.01
            {
                for r in runs.iter_mut() {
                    if r.is_plain() {
                        let txt = std::mem::take(&mut r.text);
                        *r = sheetcore::richtext::base_run_from_style(txt, &cell_st);
                    }
                }
            }
            sheetcore::richtext::apply_range(runs, start, end, &|r| {
                f(r);
                sheetcore::richtext::ensure_explicit_against_style(r, &cell_st);
            });
        };
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui_kit::dialog_section_title(ui, tr("格式设置", "Formatting"));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                if ui_kit::compact_button(ui, tr("加粗", "Bold")).clicked() {
                    let next = !all_in_range(&d.runs, &|r| r.bold);
                    apply_rich(&mut d.runs, &move |r| r.bold = next);
                }
                if ui_kit::compact_button(ui, tr("斜体", "Italic")).clicked() {
                    let next = !all_in_range(&d.runs, &|r| r.italic);
                    apply_rich(&mut d.runs, &move |r| r.italic = next);
                }
                if ui_kit::compact_button(ui, tr("下划线", "Underline")).clicked() {
                    let next = !all_in_range(&d.runs, &|r| r.underline);
                    apply_rich(&mut d.runs, &move |r| r.underline = next);
                }
                if ui_kit::compact_button(ui, tr("删除线", "Strikethrough")).clicked() {
                    let next = !all_in_range(&d.runs, &|r| r.strikethrough);
                    apply_rich(&mut d.runs, &move |r| r.strikethrough = next);
                }
                if ui_kit::compact_button(ui, tr("上标", "Superscript")).clicked() {
                    let next = if all_in_range(&d.runs, &|r| r.vert_align == 1) { 0 } else { 1 };
                    apply_rich(&mut d.runs, &move |r| r.vert_align = next);
                }
                if ui_kit::compact_button(ui, tr("下标", "Subscript")).clicked() {
                    let next = if all_in_range(&d.runs, &|r| r.vert_align == 2) { 0 } else { 2 };
                    apply_rich(&mut d.runs, &move |r| r.vert_align = next);
                }
                if ui_kit::color_swatch_picker(
                    ui,
                    "rich_text_dlg_color",
                    &mut d.color,
                    tr("选中文字颜色", "Selected text color"),
                ) {
                    let col = d.color;
                    apply_rich(&mut d.runs, &move |r| r.color = Some(col));
                }
                if ui_kit::compact_button(ui, tr("恢复默认", "Reset")).clicked() {
                    apply_rich(&mut d.runs, &|r| {
                        let txt = std::mem::take(&mut r.text);
                        *r = sheetcore::richtext::base_run_from_style(txt, &cell_st);
                    });
                }
            });
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(tr("字体", "Font"))
                        .size(ui_kit::T_BODY)
                        .color(pal.text_weak),
                );
                let cur_font_lbl = if d.font.is_empty() {
                    tr("默认（思源黑体）", "Default (Source Han Sans)").to_string()
                } else {
                    d.font.clone()
                };
                ui.menu_button(cur_font_lbl, |ui| {
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("rich_dlg_font_scroll")
                        .max_height(240.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for name in sheetcore::style::FONT_CHOICES {
                                let label = if name.is_empty() {
                                    tr("默认（思源黑体）", "Default (Source Han Sans)")
                                } else {
                                    *name
                                };
                                if ui_kit::popup_item(ui, label, true, 160.0).clicked() {
                                    d.font = name.to_string();
                                    let target = if name.is_empty() {
                                        if cell_st.font.is_empty() {
                                            None
                                        } else {
                                            Some("思源黑体".to_string())
                                        }
                                    } else {
                                        Some(name.to_string())
                                    };
                                    apply_rich(&mut d.runs, &move |r| r.font = target.clone());
                                    ui.close_menu();
                                }
                            }
                        });
                });
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(tr("字号", "Font size"))
                        .size(ui_kit::T_BODY)
                        .color(pal.text_weak),
                );
                let fallback_sz = sheetcore::richtext::effective_style_size(&cell_st);
                let mut sz = if d.size >= 6.0 { d.size } else { fallback_sz }.clamp(6.0, 409.0) as f64;
                if ui_kit::spin(ui, &mut sz, 6.0, 409.0, 1.0, 54.0) {
                    d.size = sz as f32;
                }
                if ui_kit::compact_button(ui, tr("应用字号", "Apply size")).clicked() {
                    let sz = if d.size >= 6.0 { d.size } else { fallback_sz }.clamp(6.0, 409.0);
                    apply_rich(&mut d.runs, &move |r| r.size = Some(sz));
                }
            });
        });
        // 实时分段样式预览
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui_kit::dialog_section_title(ui, tr("效果预览", "Preview"));
            egui::Frame::NONE
                .fill(pal.card_bg)
                .stroke(Stroke::new(1.0_f32, pal.card_border))
                .corner_radius(5.0)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let mut job = egui::text::LayoutJob::default();
                    let def_col = pal.text;
                    for run in &d.runs {
                        let rr = sheetcore::richtext::resolved_run(run, &cell_st);
                        let base_sz = rr.size.unwrap_or(cell_st.size) * 4.0 / 3.0;
                        let eff_sz = if rr.vert_align != 0 {
                            (base_sz * 0.70).max(7.0)
                        } else {
                            base_sz
                        };
                        let rname = rr.font.as_deref().unwrap_or("");
                        let (fam, fsz, _) = if rr.bold {
                            bold_font(rname, eff_sz)
                        } else {
                            (cell_family(rname), eff_sz, false)
                        };
                        let col = rr
                            .color
                            .map(|c| {
                                let raw = Color32::from_rgb(c[0], c[1], c[2]);
                                if pal.theme.is_dark()
                                    && crate::theme::contrast_ratio(raw, pal.card_bg) < 3.0
                                {
                                    def_col
                                } else {
                                    raw
                                }
                            })
                            .unwrap_or(def_col);
                        job.append(
                            &rr.text,
                            0.0,
                            egui::TextFormat {
                                font_id: FontId::new(fsz, fam),
                                color: col,
                                italics: rr.italic,
                                underline: if rr.underline {
                                    Stroke::new(1.0_f32, col)
                                } else {
                                    Stroke::NONE
                                },
                                strikethrough: if rr.strikethrough {
                                    Stroke::new(1.0_f32, col)
                                } else {
                                    Stroke::NONE
                                },
                                valign: match rr.vert_align {
                                    1 => egui::Align::TOP,
                                    2 => egui::Align::BOTTOM,
                                    _ => egui::Align::Center,
                                },
                                ..Default::default()
                            },
                        );
                    }
                    ui.label(job);
                });
        });
        let (ok_clicked, cancel_clicked) =
            ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
        if ok_clicked {
            apply = true;
        }
        if cancel_clicked {
            open = false;
        }
    });
    if apply {
        let (scope_ok, current) = {
            let ctx = host.ctx_mut();
            let sh = ctx.wb.sheet(*ctx.sheet_idx);
            (
                d.doc_uid == ctx.doc_uid && d.sheet_id == sh.identity,
                d.coordinates == sh.coordinate_revision()
                    && d.source_cell.as_ref() == sh.get(d.r, d.c).as_deref()
                    && d.source_runs.as_ref() == sh.rich.get(&(d.r, d.c)),
            )
        };
        if !scope_ok {
            host.ctx_mut().cell_sheet.rich_dlg = Some(d);
            *host.ctx_mut().status = tr(
                "编辑目标已切换，请在原工作表重新打开富文本编辑",
                "Target changed. Please reopen Rich Text on the original sheet.",
            )
            .into();
            return;
        }
        if !current {
            let ctx = host.ctx_mut();
            ctx.cell_sheet.rich_dlg = Some(d);
            *ctx.status = tr(
                "单元格内容或格式已更新。请复制草稿后重新打开富文本编辑。",
                "The cell or runs changed. Copy your draft and reopen Rich Text.",
            ).into();
            return;
        }
        if d.runs == d.opened_runs {
            return;
        }
        if host.prot_denied(
            sheetcore::protection::ProtOp::FormatCells,
            tr("设置文字格式", "Format text"),
        ) || host.edit_blocked()
            || !host.write_preflight(&[(d.r, d.c)], tr("富文本", "Rich text"))
        {
            return;
        }
        let original = host.room_paste_original(true);
        let (si, key, before_cell, after_cell, before_rich, after_rich) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let key = (d.r, d.c);
            let runs = d.runs.clone();
            let text = sheetcore::richtext::runs_text(&runs);
            let before_cell = ctx
                .wb
                .sheet(si)
                .get(d.r, d.c)
                .map(|c| c.into_owned())
                .unwrap_or_default();
            let before_rich = ctx.wb.sheet(si).rich.get(&key).cloned();
            let after_cell = sheetcore::model::Cell {
                value: sheetcore::model::Value::Text(text.into()),
                formula: None,
            };
            let after_rich = if runs.is_empty()
                || sheetcore::richtext::runs_match_cell_style(&runs, &cell_st)
            {
                None
            } else {
                Some(runs)
            };
            {
                let sheet = ctx.wb.sheet_mut(si);
                sheet.set(d.r, d.c, after_cell.clone());
                match &after_rich {
                    Some(r_vec) => {
                        sheet.rich.insert(key, r_vec.clone());
                    }
                    None => {
                        sheet.rich.remove(&key);
                    }
                }
                sheet.rich_dirty = true;
                sheet.bump_display_style_revision();
            }
            (si, key, before_cell, after_cell, before_rich, after_rich)
        };
        if let Some(original) = original {
            if !host.submit_room_paste(original, false, true) {
                host.ctx_mut().cell_sheet.rich_dlg = Some(d);
            }
            return;
        }
        host.commit_meta_tx(
            tr("富文本", "Rich text"),
            (si, d.r, d.c),
            sheetcore::undo::MetaEdit {
                sheet: si,
                rich: vec![(key, before_cell, after_cell, before_rich, after_rich)],
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        host.recalc_and_broadcast(&[(si, d.r, d.c)]);
        *host.ctx_mut().status = tr(
            "富文本已应用（支持 Ctrl+Z 撤销，保存后 Excel 完整显示）",
            "Rich text applied (Ctrl+Z to undo; saved with full Excel compatibility)",
        )
        .into();
        open = false;
    }
    if open {
        host.ctx_mut().cell_sheet.rich_dlg = Some(d);
    }
}

/// 判断字符串是否带有合法 URI 协议头（排除 Windows 单字母盘符如 `C:\` 与 `host:port` 如 `localhost:3000`）。
fn uri_scheme(s: &str) -> Option<&str> {
    let colon = s.find(':')?;
    if colon < 2 {
        return None;
    }
    let scheme = &s[..colon];
    let mut chars = scheme.bytes();
    if !chars.next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if !chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return None;
    }
    let after = &s[colon + 1..];
    if after.starts_with("//") {
        return Some(scheme);
    }
    if [
        "mailto",
        "tel",
        "sms",
        "file",
        "onenote",
        "ms-excel",
        "ms-word",
        "ms-powerpoint",
        "ms-settings",
        "javascript",
        "vbscript",
        "data",
        "ms-msdt",
        "search-ms",
        "ms-officecmd",
        "mhtml",
        "mk",
    ]
    .iter()
    .any(|known| scheme.eq_ignore_ascii_case(known))
    {
        return Some(scheme);
    }
    None
}

#[inline]
fn is_blocked_uri_scheme(scheme: &str) -> bool {
    [
        "javascript",
        "vbscript",
        "data",
        "ms-msdt",
        "search-ms",
        "ms-officecmd",
        "mhtml",
        "mk",
    ]
    .iter()
    .any(|blocked| scheme.eq_ignore_ascii_case(blocked))
}

#[inline]
fn is_safe_direct_launch_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("mailto")
}

const DANGEROUS_EXECUTABLE_EXTS: &[&str] = &[
    "exe", "bat", "cmd", "ps1", "vbs", "vbe", "js", "jse", "hta", "lnk", "scr", "msi", "com",
    "pif", "cpl", "reg", "wsf",
];

fn percent_decode_ascii_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn has_dangerous_executable_extension(target: &str) -> Option<&'static str> {
    let trimmed = target.trim();
    let without_scheme = if let Some(scheme) = uri_scheme(trimmed) {
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        &trimmed[scheme.len() + 1..]
    } else {
        trimmed
    };
    let decoded = percent_decode_ascii_lossy(without_scheme);
    let no_frag = decoded
        .split(['#', '?'])
        .next()
        .unwrap_or(decoded.as_str());
    // `#` is a legal file name character, so `report.pdf#.exe` must be judged as a whole too.
    executable_extension_of(no_frag).or_else(|| executable_extension_of(&decoded))
}

fn executable_extension_of(no_frag: &str) -> Option<&'static str> {
    // Strip a leading Windows drive prefix (`C:evil.exe`, `D:payload.bat`, `file:///C:evil.exe`)
    // before stripping NTFS alternate data streams (`evil.exe::$DATA` or `evil.exe:stream`).
    fn strip_drive(s: &str) -> &str {
        let b = s.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            &s[2..]
        } else {
            s
        }
    }
    let no_drive = strip_drive(no_frag);
    let last_seg = strip_drive(no_drive.rsplit(['\\', '/']).next().unwrap_or(no_drive));
    let base_name = last_seg.split(':').next().unwrap_or(last_seg);
    let cleaned = base_name.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    let (_, ext) = cleaned.rsplit_once('.')?;
    DANGEROUS_EXECUTABLE_EXTS
        .iter()
        .copied()
        .find(|blocked| ext.eq_ignore_ascii_case(blocked))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExternalTargetPolicy {
    DirectLaunch,
    ConfirmRequired,
    Blocked(String),
}

/// Classifies an external hyperlink target before launching via OS shell:
/// - `http://`, `https://`, `mailto:` launch directly without friction;
/// - dangerous URI schemes (`javascript:`, `vbscript:`, `data:`, `ms-msdt:`, `search-ms:`,
///   `ms-officecmd:`, `mhtml:`, `mk:`) and dangerous executable extensions (`.exe`, `.bat`,
///   `.cmd`, `.ps1`, `.vbs`, `.vbe`, `.js`, `.jse`, `.hta`, `.lnk`, `.scr`, `.msi`, `.com`,
///   `.pif`, `.cpl`, `.reg`, `.wsf`) are blocked outright;
/// - remaining non-web targets (`file://`, UNC `\\...`, local files, custom schemes) require
///   explicit user confirmation showing the full raw target path/URI.
pub(crate) fn classify_external_launch_target(target: &str) -> ExternalTargetPolicy {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.chars().any(|ch| matches!(ch, '\0' | '\r' | '\n')) {
        return ExternalTargetPolicy::Blocked(
            crate::i18n::pick("无效或包含控制字符的链接目标", "Invalid link target").to_owned(),
        );
    }
    if let Some(scheme) = uri_scheme(trimmed) {
        if is_blocked_uri_scheme(scheme) {
            return ExternalTargetPolicy::Blocked(if crate::i18n::is_en() {
                format!("Blocked dangerous URI scheme: {scheme}:")
            } else {
                format!("已阻止危险协议链接：{scheme}:")
            });
        }
        if is_safe_direct_launch_scheme(scheme) {
            return ExternalTargetPolicy::DirectLaunch;
        }
        if let Some(ext) = has_dangerous_executable_extension(trimmed) {
            return ExternalTargetPolicy::Blocked(if crate::i18n::is_en() {
                format!("Blocked executable target (.{ext})")
            } else {
                format!("已阻止可执行文件目标（.{ext}）")
            });
        }
        return ExternalTargetPolicy::ConfirmRequired;
    }
    if let Some(ext) = has_dangerous_executable_extension(trimmed) {
        return ExternalTargetPolicy::Blocked(if crate::i18n::is_en() {
            format!("Blocked executable target (.{ext})")
        } else {
            format!("已阻止可执行文件目标（.{ext}）")
        });
    }
    ExternalTargetPolicy::ConfirmRequired
}

#[inline]
fn is_web_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("ftp")
        || scheme.eq_ignore_ascii_case("ftps")
}

fn is_valid_domain_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_recognized_web_tld(tld: &str) -> bool {
    // 覆盖常见通用顶级域与不与本地文档/代码后缀冲突的国家/地区顶级域，
    // 避免误把 `invoice.pdf`、`report.xlsx`、`script.py`、`notes.md` 等相对文件判成网页。
    const TLDS: &[&str] = &[
        // gTLD / new gTLD
        "com", "net", "org", "edu", "gov", "mil", "int", "info", "biz", "name", "pro",
        "aero", "coop", "museum", "io", "co", "ai", "app", "dev", "cloud", "tech",
        "online", "site", "store", "shop", "vip", "top", "xyz", "club", "fun", "live",
        "news", "media", "work", "link", "click", "wiki", "blog", "page", "me", "tv",
        "cc", "gg", "im", "to", "ly", "fm", "am", "pm", "la", "ws", "bz", "nu", "tk",
        "ga", "cf", "gq", "wang", "xin", "icu", "ltd", "group", "team", "zone", "world",
        "today", "email", "support", "services", "solutions", "systems", "digital",
        "agency", "studio", "design", "finance", "bank", "money", "pay", "trade",
        "market", "company", "center", "network", "software", "space", "host", "press",
        "pub", "run", "plus", "one", "best", "win", "bid", "bet", "art", "law", "tax",
        "vet", "cat", "tel", "mobi", "asia", "jobs", "travel",
        // ccTLD（剔除与常见扩展名冲突的 py/rs/md/sh/pl/so/ps/as/ms/js/ts/go/rb/cs/vb/db/ml 等）
        "cn", "hk", "tw", "mo", "jp", "kr", "sg", "my", "th", "vn", "id", "ph", "in",
        "pk", "au", "nz", "uk", "de", "fr", "it", "es", "nl", "be", "ch", "at", "se",
        "no", "dk", "fi", "ie", "pt", "gr", "cz", "sk", "hu", "ro", "bg", "hr", "si",
        "lt", "lv", "ee", "ua", "ru", "by", "kz", "tr", "il", "ae", "sa", "eg", "za",
        "ng", "ke", "us", "ca", "mx", "br", "ar", "cl", "pe", "ve", "eu",
    ];
    let lower = tld.to_ascii_lowercase();
    TLDS.contains(&lower.as_str())
}

fn is_valid_ascii_hostname(host: &str, require_recognized_tld: bool) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|l| is_valid_domain_label(l)) {
        return false;
    }
    let tld = labels[labels.len() - 1];
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    !require_recognized_tld || is_recognized_web_tld(tld)
}

fn is_ipv4_host(host: &str) -> bool {
    let mut count = 0usize;
    for part in host.split('.') {
        if part.is_empty()
            || part.len() > 3
            || !part.bytes().all(|b| b.is_ascii_digit())
            || part.parse::<u8>().is_err()
        {
            return false;
        }
        count += 1;
    }
    count == 4
}

fn looks_like_bare_email(s: &str) -> bool {
    if s.is_empty()
        || s.len() > 320
        || s.chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | ':'))
    {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || domain.contains('@')
        || !local.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'-' | b'+' | b'%')
        })
    {
        return false;
    }
    is_valid_ascii_hostname(domain, true)
}

/// 识别省略协议头的网址（如 `Google.com`、`www.baidu.com`、`docs.qq.com/sheet/123`、`localhost:3000`、`192.168.1.10:8080/a`），
/// 返回补齐 `https://` 或 `http://` 后的可打开 URL。
fn normalize_bare_web_url(s: &str) -> Option<String> {
    if s.is_empty()
        || s.len() > 4096
        || s.starts_with('.')
        || s.starts_with('/')
        || s.starts_with('#')
        || s.contains('\\')
        || s.chars().any(|c| c.is_whitespace() || matches!(c, '\0' | '\r' | '\n'))
    {
        return None;
    }
    let auth_end = s.find(['/', '?', '#']).unwrap_or(s.len());
    let authority = &s[..auth_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, has_port) = match authority.rsplit_once(':') {
        Some((h, port)) => {
            if port.is_empty()
                || port.len() > 5
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().ok().is_none_or(|p| p == 0)
            {
                return None;
            }
            (h, true)
        }
        None => (authority, false),
    };
    let candidate = if host.eq_ignore_ascii_case("localhost") || is_ipv4_host(host) {
        format!("http://{s}")
    } else if host
        .as_bytes()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"www."))
        && is_valid_ascii_hostname(host, false)
    {
        format!("https://{s}")
    } else if is_valid_ascii_hostname(host, !has_port) {
        format!("https://{s}")
    } else {
        return None;
    };
    let parsed = url::Url::parse(&candidate).ok()?;
    (matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some()).then_some(candidate)
}

fn percent_decode_utf8(s: &str) -> Option<String> {
    if !s.contains('%') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut changed = false;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            changed = true;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    changed.then(|| String::from_utf8(out).ok()).flatten()
}

fn join_relative_local_path(base_dir: &std::path::Path, rel: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        base_dir.join(rel.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        base_dir.join(rel)
    }
}

/// 若工作簿所在本地目录（跳过 UNC 共享路径以避免阻塞 UI）已存在对应相对文件，返回该文件完整路径。
fn existing_local_relative_path(
    wb_path: Option<&std::path::Path>,
    rel: &str,
) -> Option<std::path::PathBuf> {
    let base_dir = wb_path.and_then(|p| p.parent())?;
    let base_str = base_dir.to_string_lossy();
    if base_str.starts_with("\\\\") || base_str.starts_with("//") {
        return None;
    }
    let direct = join_relative_local_path(base_dir, rel);
    if direct.exists() {
        return Some(direct);
    }
    if let Some(decoded) = percent_decode_utf8(rel) {
        let alt = join_relative_local_path(base_dir, &decoded);
        if alt.exists() {
            return Some(alt);
        }
    }
    None
}

/// 规范化「插入/编辑超链接」对话框输入的地址：
/// - `#...` 保持为工作簿内部跳转；
/// - 已有协议头、绝对路径或当前工作簿目录中实际存在的本地文件保持原样；
/// - 省略协议头的裸域名（如 `Google.com`、`www.baidu.com`）与邮箱（`a@b.com`）自动补齐 `https://` / `mailto:`，
///   确保保存后的 `.xlsx`/`.xls` 在 CELLAN、Excel 与 WPS 中均可直接点击打开。
pub(crate) fn normalize_hyperlink_dialog_target(
    raw: &str,
    wb_path: Option<&std::path::Path>,
) -> String {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('#') {
        return s.to_string();
    }
    if uri_scheme(s).is_some()
        || s.starts_with("\\\\")
        || s.starts_with('/')
        || std::path::Path::new(s).is_absolute()
    {
        return s.to_string();
    }
    if existing_local_relative_path(wb_path, s).is_some() {
        return s.to_string();
    }
    if looks_like_bare_email(s) {
        return format!("mailto:{s}");
    }
    if let Some(web) = normalize_bare_web_url(s) {
        return web;
    }
    s.to_string()
}

/// 若纯文本单元格本身是独立的 `http://` / `https://` / `www.` 网址（无空白、含合法主机名），返回规范化后的地址。
pub(crate) fn standalone_web_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() < 7 || s.len() > 4096 || s.chars().any(char::is_whitespace) {
        return None;
    }
    let has_web_scheme = s
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
        || s.as_bytes()
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"));
    if has_web_scheme {
        if s.len() < 10 {
            return None;
        }
        let parsed = url::Url::parse(s).ok()?;
        return (matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some())
            .then(|| s.to_string());
    }
    if s.as_bytes()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"www."))
    {
        return normalize_bare_web_url(s);
    }
    None
}

/// 格式化超链接用于编辑框预填与网格悬停提示的展示地址（保留外部地址 + `#location` 锚点）。
pub(crate) fn hyperlink_display_address(link: &sheetcore::hyperlinks::Hyperlink) -> String {
    let target = link.target.trim();
    let location = link.location.trim();
    if target.is_empty() {
        if location.is_empty() {
            String::new()
        } else if location.starts_with('#') {
            location.to_string()
        } else {
            format!("#{location}")
        }
    } else if target.starts_with('#') {
        target.to_string()
    } else if !location.is_empty() && !target.contains('#') {
        format!("{target}#{}", location.trim_start_matches('#'))
    } else {
        target.to_string()
    }
}

#[inline]
pub(crate) fn is_internal_hyperlink(link: &sheetcore::hyperlinks::Hyperlink) -> bool {
    let target = link.target.trim();
    (target.is_empty() && !link.location.trim().is_empty()) || target.starts_with('#')
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedHyperlink {
    Internal(String),
    External(String),
}

/// 解析超链接目标：
/// - 仅当 `target` 为空（且 `location` 非空）或 `target` 以 `#` 开头时作为工作簿内部跳转；
/// - 识别标准与自定义 URI 协议（拒绝 `javascript:` / `vbscript:` / `data:`），外部网页链接若同时携带
///   `location`（如 OOXML/BIFF8 拆分的 `#fragment` / SPA 哈希路由），重新拼回 `target#location`；
/// - 工作簿目录存在同名本地文件时优先打开本地文件；否则将省略协议头的裸域名（如 `Google.com`、`www.baidu.com`）
///   与邮箱（`user@example.com`）补齐为 `https://` / `mailto:`；其余相对路径按当前工作簿目录解析。
pub(crate) fn resolve_hyperlink_target(
    link: &sheetcore::hyperlinks::Hyperlink,
    wb_path: Option<&std::path::Path>,
) -> Option<ResolvedHyperlink> {
    let target = link.target.trim();
    let location = link.location.trim();
    if target.is_empty() {
        return (!location.is_empty()).then(|| ResolvedHyperlink::Internal(location.to_string()));
    }
    if target.starts_with('#') {
        return Some(ResolvedHyperlink::Internal(target.to_string()));
    }
    if target.chars().any(|ch| matches!(ch, '\0' | '\r' | '\n')) {
        return None;
    }
    if let Some(scheme) = uri_scheme(target) {
        if is_blocked_uri_scheme(scheme) {
            return None;
        }
        let full = if is_web_scheme(scheme) && !location.is_empty() && !target.contains('#') {
            format!("{target}#{}", location.trim_start_matches('#'))
        } else {
            target.to_string()
        };
        return Some(ResolvedHyperlink::External(full));
    }
    if target.starts_with("\\\\")
        || target.starts_with('/')
        || std::path::Path::new(target).is_absolute()
    {
        return Some(ResolvedHyperlink::External(target.to_string()));
    }
    if let Some(existing) = existing_local_relative_path(wb_path, target) {
        return Some(ResolvedHyperlink::External(
            existing.to_string_lossy().into_owned(),
        ));
    }
    if looks_like_bare_email(target) {
        return Some(ResolvedHyperlink::External(format!("mailto:{target}")));
    }
    if let Some(web) = normalize_bare_web_url(target) {
        let full = if !location.is_empty() && !web.contains('#') {
            format!("{web}#{}", location.trim_start_matches('#'))
        } else {
            web
        };
        return Some(ResolvedHyperlink::External(full));
    }
    if let Some(base_dir) = wb_path.and_then(|p| p.parent()) {
        let joined = join_relative_local_path(base_dir, target);
        return Some(ResolvedHyperlink::External(
            joined.to_string_lossy().into_owned(),
        ));
    }
    Some(ResolvedHyperlink::External(target.to_string()))
}

#[cfg(test)]
std::thread_local! {
    static TEST_LAUNCHED_HYPERLINKS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn take_test_launched_hyperlinks() -> Vec<String> {
    TEST_LAUNCHED_HYPERLINKS.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
}

#[cfg(windows)]
#[repr(C)]
struct ShellExecuteInfoW {
    cb_size: u32,
    f_mask: u32,
    hwnd: *mut core::ffi::c_void,
    lp_verb: *const u16,
    lp_file: *const u16,
    lp_parameters: *const u16,
    lp_directory: *const u16,
    n_show: i32,
    h_inst_app: *mut core::ffi::c_void,
    lp_id_list: *mut core::ffi::c_void,
    lp_class: *const u16,
    hkey_class: *mut core::ffi::c_void,
    dw_hot_key: u32,
    h_icon_or_monitor: *mut core::ffi::c_void,
    h_process: *mut core::ffi::c_void,
}

#[cfg(all(windows, not(test)))]
fn shell_execute_open(target: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    // SEE_MASK_NOASYNC (0x100): 后台短生命周期线程必须同步完成 COM/DelegateExecute/DDE 移交，
    // 否则线程立即 CoUninitialize 并退出会导致浏览器或关联程序启动被静默丢弃。
    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;
    const SEE_MASK_UNICODE: u32 = 0x0000_4000;
    const SW_SHOWNORMAL: i32 = 1;

    let open_verb: Vec<u16> = OsStr::new("open").encode_wide().chain([0]).collect();
    let file: Vec<u16> = OsStr::new(target).encode_wide().chain([0]).collect();
    let run_once = |verb: *const u16| -> bool {
        let mut info = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOASYNC | SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI,
            hwnd: std::ptr::null_mut(),
            lp_verb: verb,
            lp_file: file.as_ptr(),
            lp_parameters: std::ptr::null(),
            lp_directory: std::ptr::null(),
            n_show: SW_SHOWNORMAL,
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };
        // SAFETY: `info` is properly initialized with `cb_size == sizeof(SHELLEXECUTEINFOW)`
        // and NUL-terminated UTF-16 pointers alive for the entire synchronous `SEE_MASK_NOASYNC` call.
        unsafe { ShellExecuteExW(&mut info) != 0 }
    };

    // SAFETY: Standard Win32 STA COM init + synchronous ShellExecuteExW on a dedicated worker thread.
    unsafe {
        let hr = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let ok = run_once(std::ptr::null()) || run_once(open_verb.as_ptr());
        if hr >= 0 {
            CoUninitialize();
        }
        ok
    }
}

fn launch_external_target(target: String) -> Result<(), String> {
    if let ExternalTargetPolicy::Blocked(reason) = classify_external_launch_target(&target) {
        return Err(reason);
    }
    #[cfg(test)]
    {
        TEST_LAUNCHED_HYPERLINKS.with(|slot| slot.borrow_mut().push(target));
        return Ok(());
    }
    #[cfg(all(windows, not(test)))]
    {
        if uri_scheme(&target).is_none()
            && !target.starts_with("\\\\")
            && !std::path::Path::new(&target).exists()
        {
            return Err(crate::i18n::pick(
                "找不到目标文件或路径",
                "Target file or path not found",
            )
            .to_string());
        }
        std::thread::Builder::new()
            .name("cellan-open-link".into())
            .spawn(move || {
                if !shell_execute_open(&target) {
                    let _ = std::process::Command::new("rundll32")
                        .args(["url.dll,FileProtocolHandler", &target])
                        .spawn();
                }
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        std::process::Command::new(opener)
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[derive(Clone)]
pub(crate) struct HyperlinkDraft {
    pub(crate) fields: (String, String, String),
    doc: u64,
    sheet: u64,
    coordinates: u64,
    at: (u32, u32),
    original_text: String,
    input: sheetcore::Cell,
    origin: sheetcore::InputOrigin,
    dynamic: bool,
    /// Where the link shown is anchored; it may cover `at` from another cell.
    anchor: (u32, u32),
    link: Option<sheetcore::hyperlinks::Hyperlink>,
}

impl HyperlinkDraft {
    fn valid(&self, ctx: &CellSheetCtx<'_>) -> bool {
        let Some(sh) = ctx.wb.sheets.get(*ctx.sheet_idx) else { return false };
        let state = sh.input_state(self.at.0, self.at.1);
        self.doc == ctx.doc_uid && self.sheet == sh.identity
            && self.coordinates == sh.coordinate_revision() && self.at == *ctx.sel
            && state.origin == self.origin && state.declared_dynamic == self.dynamic
            && state.same_authored_input(&self.input)
            && sheetcore::hyperlinks::lookup(&sh.hyperlinks, self.at.0, self.at.1)
                == self.link.as_ref().map(|link| (self.anchor, link))
    }
}

fn editable_link_text(sh: &sheetcore::Sheet, r: u32, c: u32) -> bool {
    use sheetcore::model::{InputOrigin, Value};
    let input = sh.input_state(r, c);
    input.origin == InputOrigin::Empty
        || (input.origin == InputOrigin::Literal
            && input.input.is_some_and(|cell| matches!(cell.value, Value::Text(_))))
}

/// 打开超链接编辑框并预填已有地址、显示文字与悬停提示（ScreenTip）。
pub(crate) fn open_hyperlink_dialog<H: CellSheetHost>(host: &mut H) {
    let ctx = host.ctx_mut();
    let (r, c) = *ctx.sel;
    let si = *ctx.sheet_idx;
    let text = ctx.wb.display_cell(si, r, c);
    let sh = ctx.wb.sheet(si);
    let existing = sheetcore::hyperlinks::lookup(&sh.hyperlinks, r, c);
    let (url, tooltip) = if let Some((_, link)) = existing {
        (hyperlink_display_address(link), link.tooltip.clone())
    } else if let Some(u) = standalone_web_url(&text) {
        (u, String::new())
    } else {
        (String::new(), String::new())
    };
    ctx.formula_dlg.link_err.clear();
    let state = sh.input_state(r, c);
    ctx.cell_sheet.hyper_dlg = Some(HyperlinkDraft {
        fields: (url, text.clone(), tooltip),
        doc: ctx.doc_uid,
        sheet: sh.identity,
        coordinates: sh.coordinate_revision(),
        at: (r, c),
        original_text: text,
        input: state.input.map(|cell| cell.into_owned()).unwrap_or_default(),
        origin: state.origin,
        dynamic: state.declared_dynamic,
        anchor: existing.map_or((r, c), |(anchor, _)| anchor),
        link: existing.map(|(_, link)| link.clone()),
    });
}

/// 提取 `=HYPERLINK(link_location, [friendly_name])` 公式单元格的可跳转目标。
pub(crate) fn formula_hyperlink_target(
    wb: &Workbook,
    sheet_idx: usize,
    r: u32,
    c: u32,
) -> Option<String> {
    let raw = wb.sheet(sheet_idx).formula_of(r, c)?;
    let mut s = raw.trim().strip_prefix('=').unwrap_or(raw.trim()).trim();
    if let Some(after_at) = s.strip_prefix('@') {
        s = after_at.trim_start();
    }
    if s.as_bytes()
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"_xlfn."))
    {
        s = s[6..].trim_start();
    }
    let rest = if s
        .as_bytes()
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"HYPERLINK"))
    {
        s[9..].trim_start()
    } else {
        return None;
    };
    rest.strip_prefix('(')?;
    let (args, end) = crate::formula_edit::split_call_args_from_open(rest, 0);
    end?;
    let arg = args.first().filter(|s| !s.is_empty())?;
    match sheetcore::formula::eval_formula_at(wb, sheet_idx, (r, c), arg) {
        sheetcore::formula::FValue::Text(t) => {
            let trimmed = t.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    }
}

/// 打开超链接：外部地址交给系统默认程序（Windows 走同步 `ShellExecuteExW + SEE_MASK_NOASYNC`），
/// 内部位置支持 `#A1` / `#Sheet2!A1` / `#'Sheet 2'!$B$2:$C$4` / `#Sheet2` / 已定义名称。
/// 返回 `true` 表示发生了工作簿内部跳转，`false` 表示外部链接或无效链接。
pub(crate) fn open_hyperlink<H: CellSheetHost>(
    host: &mut H,
    link: &sheetcore::hyperlinks::Hyperlink,
) -> bool {
    let wb_path = host.ctx_mut().wb.path.clone();
    let Some(resolved) = resolve_hyperlink_target(link, wb_path.as_deref()) else {
        let raw_target = link.target.trim();
        if !raw_target.is_empty()
            && let Some(scheme) = uri_scheme(raw_target)
            && is_blocked_uri_scheme(scheme)
        {
            let en = crate::i18n::is_en();
            *host.ctx_mut().status = if en {
                format!("Security block: refused to open dangerous URI scheme `{scheme}:`")
            } else {
                format!("安全拦截：已阻止打开危险协议链接（{scheme}:）")
            };
        }
        return false;
    };
    match resolved {
        ResolvedHyperlink::Internal(raw_loc) => {
            let en = crate::i18n::is_en();
            let loc = raw_loc.trim().trim_start_matches('#').trim();
            // 若内部地址指向定义名称（不含 `!` 且非 A1 单元格引用），展开其引用公式再解析目标位置。
            let resolved_loc = if !loc.contains('!') {
                let direct_cell = loc.split(':').next().unwrap_or(loc).replace('$', "");
                if parse_a1_ref(&direct_cell).is_some() {
                    loc.to_string()
                } else {
                    let ctx = host.ctx_mut();
                    let cur_si = *ctx.sheet_idx;
                    [Some(cur_si), None].into_iter()
                        .find_map(|wanted| ctx.wb.names.iter()
                            .find(|(n, scope, _)| n.eq_ignore_ascii_case(loc) && *scope == wanted))
                        .map(|(_, _, refers)| refers.trim().trim_start_matches('=').trim().to_string())
                        .unwrap_or_else(|| loc.to_string())
                }
            } else {
                loc.to_string()
            };
            let (sheet_part, cell_part) = match resolved_loc.rsplit_once('!') {
                Some((sh, a1)) => (
                    Some(sh.trim().trim_matches('\'').replace("''", "'")),
                    a1.trim(),
                ),
                None => {
                    let unquoted = resolved_loc.trim().trim_matches('\'').replace("''", "'");
                    let first_try = resolved_loc
                        .split(':')
                        .next()
                        .unwrap_or(&resolved_loc)
                        .replace('$', "");
                    if parse_a1_ref(&first_try).is_some() {
                        (None, resolved_loc.trim())
                    } else if host
                        .ctx_mut()
                        .wb
                        .sheets
                        .iter()
                        .any(|s| s.name.eq_ignore_ascii_case(&unquoted))
                    {
                        (Some(unquoted), "A1")
                    } else {
                        (None, resolved_loc.trim())
                    }
                }
            };
            let target_si = if let Some(sheet_name) = sheet_part {
                let lookup = {
                    let ctx = host.ctx_mut();
                    ctx.wb
                        .sheets
                        .iter()
                        .position(|s| s.name.eq_ignore_ascii_case(&sheet_name))
                        .map(|i| (i, ctx.wb.sheets[i].hidden))
                };
                match lookup {
                    None => {
                        *host.ctx_mut().status = if en {
                            format!("Target sheet not found: {sheet_name}")
                        } else {
                            format!("找不到目标工作表「{sheet_name}」")
                        };
                        return false;
                    }
                    Some((_, true)) => {
                        *host.ctx_mut().status = if en {
                            format!("Target sheet '{sheet_name}' is hidden")
                        } else {
                            format!("目标工作表「{sheet_name}」已隐藏，无法跳转")
                        };
                        return false;
                    }
                    Some((i, false)) => i,
                }
            } else {
                *host.ctx_mut().sheet_idx
            };
            let first_cell = cell_part
                .split(':')
                .next()
                .unwrap_or(cell_part)
                .replace('$', "");
            if let Some((r, c)) = parse_a1_ref(&first_cell) {
                if host.sel_blocked_on(target_si, r, c) {
                    host.block_selection();
                    return false;
                }
                let cur_si = *host.ctx_mut().sheet_idx;
                if target_si != cur_si && !host.switch_sheet_view(target_si) {
                    return false;
                }
                if !host.apply_selection_span((r, c), (r, c)) {
                    return false;
                }
                {
                    let ctx = host.ctx_mut();
                    ctx.view.extra_sel.clear();
                    *ctx.status = if en {
                        format!("Jumped to {}", cell_name(r, c))
                    } else {
                        format!("已跳转到 {}", cell_name(r, c))
                    };
                }
                host.ensure_visible();
                return true;
            }
            false
        }
        ResolvedHyperlink::External(target) => {
            let en = crate::i18n::is_en();
            match classify_external_launch_target(&target) {
                ExternalTargetPolicy::Blocked(reason) => {
                    *host.ctx_mut().status = if en {
                        format!("Security block: {reason}")
                    } else {
                        format!("安全拦截：{reason}")
                    };
                }
                ExternalTargetPolicy::ConfirmRequired => {
                    let ctx = host.ctx_mut();
                    ctx.cell_sheet.hyper_confirm_dlg = Some(target.clone());
                    *ctx.status = if en {
                        format!("Confirm before opening external target: {target}")
                    } else {
                        format!("请先确认是否打开外部目标：{target}")
                    };
                }
                ExternalTargetPolicy::DirectLaunch => match launch_external_target(target.clone()) {
                    Ok(()) => {
                        *host.ctx_mut().status = if en {
                            format!("Opened {target}")
                        } else {
                            format!("已打开 {target}")
                        };
                    }
                    Err(err) => {
                        *host.ctx_mut().status = if en {
                            format!("Failed to open {target}: {err}")
                        } else {
                            format!("无法打开链接 {target}：{err}")
                        };
                    }
                },
            }
            false
        }
    }
}

/// 非网页外部超链接二次确认弹窗：展示完整原始路径/URI，仅在用户显式点击确认后启动外部目标。
fn hyperlink_confirm_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let Some(target) = host.ctx_mut().cell_sheet.hyper_confirm_dlg.take() else {
        return;
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut confirm = false;
    let mut cancel = false;
    ui_kit::window(
        egui_ctx,
        tr("确认打开外部目标", "Confirm External Target"),
        if en { 480.0_f32 } else { 460.0_f32 },
    )
    .id_salt("hyperlink_external_confirm")
    .collapsible(false)
    .resizable(false)
    .open(&mut open)
    .show(egui_ctx, |ui| {
        let pal = theme::palette();
        ui.spacing_mut().item_spacing.y = 8.0;
        ui_kit::state_banner(
            ui,
            ui_kit::StateKind::Warn,
            tr(
                "此链接指向非网页外部目标（本地文件、网络共享或自定义协议）",
                "This hyperlink points to a non-web external target (local file, network share, or custom URI scheme).",
            ),
            tr(
                "打开不受信任的外部路径或共享位置可能带来安全风险，请核对下方完整原始目标后再决定是否继续。",
                "Opening untrusted local files, UNC shares, or custom protocols can be unsafe. Verify the full raw target below before continuing.",
            ),
        );
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            ui_kit::dialog_section_title(ui, tr("完整目标路径 / URI", "Full Target Path / URI"));
            egui::ScrollArea::both()
                .id_salt("hyperlink_confirm_raw_target")
                .max_height(96.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&target)
                                .font(FontId::monospace(12.0))
                                .color(pal.text),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                });
        });
        ui_kit::footer_split(
            ui,
            |_| {},
            |ui| {
                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                    cancel = true;
                }
                if ui_kit::primary_button(ui, tr("确认打开", "Open Anyway")).clicked() {
                    confirm = true;
                }
            },
        );
    });
    if confirm {
        match launch_external_target(target.clone()) {
            Ok(()) => {
                *host.ctx_mut().status = if en {
                    format!("Opened {target}")
                } else {
                    format!("已打开 {target}")
                };
            }
            Err(err) => {
                *host.ctx_mut().status = if en {
                    format!("Failed to open {target}: {err}")
                } else {
                    format!("无法打开链接 {target}：{err}")
                };
            }
        }
        return;
    }
    if cancel || !open {
        *host.ctx_mut().status = tr("已取消打开外部链接", "Cancelled opening external link").into();
        return;
    }
    host.ctx_mut().cell_sheet.hyper_confirm_dlg = Some(target);
}

fn link_inserted<H: CellSheetHost>(host: &mut H, url: &str) {
    let ctx = host.ctx_mut();
    *ctx.status = if crate::i18n::is_en() {
        format!("Inserted hyperlink {url}")
    } else {
        format!("已插入超链接 {url}")
    };
    ctx.cell_sheet.hyper_dlg = None;
    ctx.formula_dlg.link_err.clear();
}

/// 插入/编辑超链接对话框（支持编辑预填、悬停提示 ScreenTip 与移除链接）。
pub(crate) fn hyperlink_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    hyperlink_confirm_dialog(host, egui_ctx);
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let Some(mut draft) = host.ctx_mut().cell_sheet.hyper_dlg.take() else { return };
    let (mut url, text, tooltip, open, apply, remove, close) = {
        let ctx = host.ctx_mut();
        let (mut url, mut text, mut tooltip) = std::mem::take(&mut draft.fields);
        let has_existing = draft.link.is_some();
        let mut open = true;
        let mut apply = false;
        let mut remove = false;
        let mut close = false;
        ui_kit::window(
            egui_ctx,
            if has_existing {
                tr("编辑超链接", "Edit Hyperlink")
            } else {
                tr("插入超链接", "Insert Hyperlink")
            },
            if en { 440.0_f32 } else { 400.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(ui, tr("链接属性", "Link"));
                let label_width = if en { 96.0 } else { 64.0 };
                ui_kit::field_with_label_width(ui, tr("地址", "Address"), label_width, |ui| {
                    let w = ui.available_width();
                    let r = ui_kit::singleline_edit(ui, &mut url, |te| {
                        te.desired_width(w).hint_text(tr(
                            "https://... 或 #Sheet2!A1 或 #A10",
                            "https://... or #Sheet2!A1 or #A10",
                        ))
                    });
                    if ui_kit::text_edit_enter_submitted(ui, &r) {
                        apply = true;
                    }
                    ui_kit::autofocus(ui, &r);
                });
                ui_kit::field_with_label_width(ui, tr("显示文字", "Text to display"), label_width, |ui| {
                    let w = ui.available_width();
                    let editable = editable_link_text(ctx.wb.sheet(*ctx.sheet_idx), ctx.sel.0, ctx.sel.1);
                    let r = ui.add_enabled_ui(editable, |ui| {
                        ui_kit::singleline_edit(ui, &mut text, |te| te.desired_width(w))
                    }).inner;
                    if ui_kit::text_edit_enter_submitted(ui, &r) {
                        apply = true;
                    }
                });
                ui_kit::field_with_label_width(ui, tr("屏幕提示", "ScreenTip"), label_width, |ui| {
                    let w = ui.available_width();
                    let r = ui_kit::singleline_edit(ui, &mut tooltip, |te| {
                        te.desired_width(w).hint_text(tr(
                            "可选：悬停时显示的提示文字",
                            "Optional: text shown on hover",
                        ))
                    });
                    if ui_kit::text_edit_enter_submitted(ui, &r) {
                        apply = true;
                    }
                });
            });
            if !ctx.formula_dlg.link_err.is_empty() {
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, &ctx.formula_dlg.link_err, "");
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    if has_existing
                        && ui_kit::secondary_button(ui, tr("移除链接", "Remove Link")).clicked()
                    {
                        remove = true;
                    }
                },
                |ui| {
                    // right_to_left: 先放「取消」（最右），再放「确定」（位于其左侧）=> [确定] [取消]
                    if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                        close = true;
                    }
                    if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                        apply = true;
                    }
                },
            );
        });
        (url, text, tooltip, open, apply, remove, close)
    };
    if (remove || apply) && !draft.valid(&host.ctx_mut()) {
        *host.ctx_mut().status = tr(
            "单元格或链接已变化，请重新打开超链接窗口",
            "The cell or link changed. Reopen the hyperlink dialog.",
        ).into();
        return;
    }
    if remove {
        let ((r, c), si) = (draft.anchor, *host.ctx_mut().sheet_idx);
        let rm_lbl = tr("移除超链接", "Remove hyperlink");
        if !host.prot_denied(sheetcore::protection::ProtOp::InsertHyperlinks, rm_lbl)
            && host.write_preflight(&[(r, c)], rm_lbl)
        {
            let old_link = {
                let ctx = host.ctx_mut();
                let removed = ctx.wb.sheet_mut(si).hyperlinks.remove(&(r, c));
                if removed.is_some() {
                    ctx.wb.sheet_mut(si).hyperlinks_dirty = true;
                }
                removed
            };
            if let Some(old_link) = old_link {
                host.commit_meta_tx(
                    tr("移除超链接", "Remove hyperlink"),
                    (si, r, c),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        hyperlinks: vec![((r, c), Some(old_link), None)],
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    vec![(
                        si,
                        sheetcore::sync::SheetMetaKind::Hyperlink {
                            row: r,
                            col: c,
                            target: None,
                            tooltip: String::new(),
                        },
                    )],
                );
                *host.ctx_mut().status = if en {
                    format!("Removed hyperlink from {}", cell_name(r, c))
                } else {
                    format!("已移除 {} 的超链接", cell_name(r, c))
                };
            }
        }
        let ctx = host.ctx_mut();
        ctx.cell_sheet.hyper_dlg = None;
        ctx.formula_dlg.link_err.clear();
        return;
    }
    if apply {
        let url_trimmed = url.trim().to_string();
        if url_trimmed.is_empty() {
            host.ctx_mut().formula_dlg.link_err =
                tr("地址不能为空", "Address cannot be empty").into();
        } else if uri_scheme(&url_trimmed).is_some_and(is_blocked_uri_scheme) {
            host.ctx_mut().formula_dlg.link_err = tr(
                "不支持该链接协议（禁止脚本或内联数据协议）",
                "Unsupported hyperlink scheme",
            )
            .into();
        } else {
            let (r, c, si, wb_path) = {
                let ctx = host.ctx_mut();
                (ctx.sel.0, ctx.sel.1, *ctx.sheet_idx, ctx.wb.path.clone())
            };
            let normalized_url =
                normalize_hyperlink_dialog_target(&url_trimmed, wb_path.as_deref());
            let anchor = draft.anchor;
            // Formatted numbers, formula results and spill tails are never link labels to write back.
            let write_label = {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(si);
                editable_link_text(sh, r, c)
                    && ((draft.link.is_none()
                        && sh.input_state(r, c).origin == sheetcore::model::InputOrigin::Empty)
                        || text != draft.original_text)
            };
            let tip = tooltip.trim().to_string();
            let ins_lbl = tr("插入超链接", "Insert hyperlink");
            if host.prot_denied(sheetcore::protection::ProtOp::InsertHyperlinks, ins_lbl)
                || !host.write_preflight(&[anchor], ins_lbl)
            {
                let ctx = host.ctx_mut();
                ctx.cell_sheet.hyper_dlg = None;
                ctx.formula_dlg.link_err.clear();
                return;
            }
            let before_link = draft.link.clone();
            let new_link = sheetcore::hyperlinks::Hyperlink::retarget(
                before_link.as_ref(), &normalized_url, tip.clone(),
            );
            if !write_label && before_link.as_ref() == Some(&new_link) {
                host.ctx_mut().formula_dlg.link_err.clear();
                return;
            }
            if write_label {
                let show = if text.trim().is_empty() { url_trimmed.clone() } else { text };
                if !host.commit_labelled_link((si, r, c), show, anchor, &new_link) {
                    return;
                }
                link_inserted(host, &normalized_url);
                return;
            }
            {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet_mut(si);
                sh.hyperlinks.insert(anchor, new_link.clone());
                sh.hyperlinks_dirty = true;
            }
            host.commit_meta_tx(
                tr("插入超链接", "Insert hyperlink"),
                (si, r, c),
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    hyperlinks: vec![(anchor, before_link, Some(new_link))],
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                vec![(
                    si,
                    sheetcore::sync::SheetMetaKind::Hyperlink {
                        row: anchor.0,
                        col: anchor.1,
                        target: Some(normalized_url.clone()),
                        tooltip: tip,
                    },
                )],
            );
            link_inserted(host, &normalized_url);
            return;
        }
        url = url_trimmed;
    }
    let ctx = host.ctx_mut();
    if close || !open {
        ctx.cell_sheet.hyper_dlg = None;
        ctx.formula_dlg.link_err.clear();
    } else {
        draft.fields = (url, text, tooltip);
        ctx.cell_sheet.hyper_dlg = Some(draft);
    }
}

// ============================================================================
// 4. 插入/删除单元格方向选择 & 符号插入
// ============================================================================

/// 插入 / 删除单元格移动方向选择对话框（Ctrl+Shift+= / Ctrl+- / 右键单元格…）。
pub(crate) fn shift_cells_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let Some(mut dlg) = host.ctx_mut().cell_sheet.shift_cells_dlg.clone() else {
        return;
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut apply = false;
    let title = if dlg.insert {
        tr("插入", "Insert")
    } else {
        tr("删除", "Delete")
    };
    let labels = if dlg.insert {
        [
            tr("活动单元格右移", "Shift cells right"),
            tr("活动单元格下移", "Shift cells down"),
            tr("整行", "Entire row"),
            tr("整列", "Entire column"),
        ]
    } else {
        [
            tr("活动单元格左移", "Shift cells left"),
            tr("活动单元格上移", "Shift cells up"),
            tr("整行", "Entire row"),
            tr("整列", "Entire column"),
        ]
    };
    ui_kit::window(egui_ctx, title, if en { 300.0_f32 } else { 280.0_f32 })
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(
                    ui,
                    if dlg.insert {
                        tr("插入方式", "Insert")
                    } else {
                        tr("删除方式", "Delete")
                    },
                );
                for (idx, lbl) in labels.iter().enumerate() {
                    ui.radio_value(&mut dlg.choice, idx as u8, *lbl);
                }
            });
            if ui.memory(|m| m.focused().is_none()) && ui.input(|i| i.key_pressed(Key::Enter)) {
                apply = true;
            }
            let (ok_clicked, cancel_clicked) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            if ok_clicked {
                apply = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
    if apply && open {
        host.ctx_mut().cell_sheet.shift_cells_dlg = None;
        let (r1, c1, r2, c2) = host.sel_rect();
        match (dlg.insert, dlg.choice) {
            (true, 0) => host.shift_cells(true, true),
            (true, 1) => host.shift_cells(true, false),
            (true, 2) => host.structural(sheetcore::structural::Structural::InsertRows {
                at: r1,
                n: r2 - r1 + 1,
            }),
            (true, _) => host.structural(sheetcore::structural::Structural::InsertCols {
                at: c1,
                n: c2 - c1 + 1,
            }),
            (false, 0) => host.shift_cells(false, true),
            (false, 1) => host.shift_cells(false, false),
            (false, 2) => host.delete_rows_range(r1, r2),
            (false, _) => host.structural(sheetcore::structural::Structural::DeleteCols {
                at: c1,
                n: c2 - c1 + 1,
            }),
        }
    } else if !open {
        host.ctx_mut().cell_sheet.shift_cells_dlg = None;
    } else {
        host.ctx_mut().cell_sheet.shift_cells_dlg = Some(dlg);
    }
}

pub(crate) fn symbol_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    if !host.ctx_mut().cell_sheet.symbol_dlg {
        return;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut insert: Option<char> = None;
    ui_kit::window(egui_ctx, tr("符号", "Symbol"), 430.0)
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let cats: [(&str, &str, &[(&str, &str, &str)]); 7] = [
                (
                    "常用",
                    "Common",
                    &[
                        ("×", "乘号", "Multiplication sign"),
                        ("÷", "除号", "Division sign"),
                        ("±", "正负号", "Plus-minus sign"),
                        ("≈", "约等于", "Approximately equal"),
                        ("≠", "不等于", "Not equal to"),
                        ("≤", "小于等于", "Less than or equal to"),
                        ("≥", "大于等于", "Greater than or equal to"),
                        ("∞", "无穷大", "Infinity"),
                        ("√", "对勾 / 根号", "Square root / check"),
                        ("∑", "求和", "Summation"),
                        ("∏", "连乘", "N-ary product"),
                        ("∫", "积分", "Integral"),
                        ("°", "度", "Degree sign"),
                        ("′", "分", "Prime / minutes"),
                        ("″", "秒", "Double prime / seconds"),
                        ("℃", "摄氏度", "Degree Celsius"),
                        ("¥", "人民币 / 日元", "Yuan / Yen"),
                        ("$", "美元", "Dollar sign"),
                        ("€", "欧元", "Euro sign"),
                        ("£", "英镑", "Pound sign"),
                        ("‰", "千分号", "Per mille sign"),
                        ("§", "章节号", "Section sign"),
                        ("¶", "段落号", "Pilcrow / paragraph sign"),
                        ("※", "参考标记", "Reference mark"),
                    ],
                ),
                (
                    "货币",
                    "Currency",
                    &[
                        ("¥", "人民币 / 日元 (CNY / JPY)", "Yuan / Yen (CNY / JPY)"),
                        ("￥", "全角人民币符号 (CNY)", "Fullwidth Yuan / Yen (CNY)"),
                        ("$", "美元 / 通用元符号 (USD)", "Dollar sign (USD)"),
                        ("€", "欧元 (EUR)", "Euro (EUR)"),
                        ("£", "英镑 (GBP)", "Pound Sterling (GBP)"),
                        ("₩", "韩元 (KRW)", "South Korean Won (KRW)"),
                        ("₹", "印度卢比 (INR)", "Indian Rupee (INR)"),
                        ("₽", "俄罗斯卢布 (RUB)", "Russian Ruble (RUB)"),
                        ("฿", "泰铢 (THB)", "Thai Baht (THB)"),
                        ("₫", "越南盾 (VND)", "Vietnamese Dong (VND)"),
                        ("₱", "菲律宾比索 (PHP)", "Philippine Peso (PHP)"),
                        ("₺", "土耳其里拉 (TRY)", "Turkish Lira (TRY)"),
                        ("₪", "以色列新谢克尔 (ILS)", "Israeli New Shekel (ILS)"),
                        ("₴", "乌克兰格里夫纳 (UAH)", "Ukrainian Hryvnia (UAH)"),
                        ("₦", "尼日利亚奈拉 (NGN)", "Nigerian Naira (NGN)"),
                        ("৳", "孟加拉塔卡 (BDT)", "Bangladeshi Taka (BDT)"),
                        ("₵", "加纳塞地 (GHS)", "Ghanaian Cedi (GHS)"),
                        ("₡", "哥斯达黎加科朗 (CRC)", "Costa Rican Colon (CRC)"),
                        ("₲", "巴拉圭瓜拉尼 (PYG)", "Paraguayan Guarani (PYG)"),
                        ("₸", "哈萨克斯坦坚戈 (KZT)", "Kazakhstani Tenge (KZT)"),
                        ("₼", "阿塞拜疆马纳特 (AZN)", "Azerbaijani Manat (AZN)"),
                        ("₾", "格鲁吉亚拉里 (GEL)", "Georgian Lari (GEL)"),
                        ("₮", "蒙古图格里克 (MNT)", "Mongolian Tugrik (MNT)"),
                        ("₭", "老挝基普 (LAK)", "Lao Kip (LAK)"),
                        ("៛", "柬埔寨瑞尔 (KHR)", "Cambodian Riel (KHR)"),
                        ("֏", "亚美尼亚德拉姆 (AMD)", "Armenian Dram (AMD)"),
                        ("ƒ", "弗罗林 / 盾", "Florin / Guilder"),
                        ("¢", "美分", "Cent sign"),
                        ("¤", "通用货币占位符", "Generic currency sign"),
                        ("₿", "比特币符号", "Bitcoin sign"),
                    ],
                ),
                (
                    "箭头",
                    "Arrows",
                    &[
                        ("←", "向左箭头", "Left Arrow"),
                        ("↑", "向上箭头", "Up Arrow"),
                        ("→", "向右箭头", "Right Arrow"),
                        ("↓", "向下箭头", "Down Arrow"),
                        ("↔", "左右双向箭头", "Left-Right Arrow"),
                        ("↕", "上下双向箭头", "Up-Down Arrow"),
                        ("⇐", "左双线箭头", "Leftwards Double Arrow"),
                        ("⇒", "右双线箭头", "Rightwards Double Arrow"),
                        ("⇔", "双向双线箭头", "Left-Right Double Arrow"),
                        ("▲", "实心上三角", "Black Up Triangle"),
                        ("▼", "实心下三角", "Black Down Triangle"),
                        ("◀", "实心左三角", "Black Left Triangle"),
                        ("▶", "实心右三角", "Black Right Triangle"),
                        ("△", "空心上三角", "White Up Triangle"),
                        ("▽", "空心下三角", "White Down Triangle"),
                    ],
                ),
                (
                    "数学",
                    "Math",
                    &[
                        ("∀", "全称量词（对所有）", "For All"),
                        ("∂", "偏导数符号", "Partial Differential"),
                        ("∃", "存在量词", "There Exists"),
                        ("∅", "空集", "Empty Set"),
                        ("∇", "梯度 / 哈密顿算子", "Nabla"),
                        ("∈", "属于", "Element Of"),
                        ("∉", "不属于", "Not An Element Of"),
                        ("∋", "包含元素", "Contains As Member"),
                        ("∝", "正比于", "Proportional To"),
                        ("∠", "角", "Angle"),
                        ("⊥", "垂直", "Perpendicular"),
                        ("∥", "平行", "Parallel To"),
                        ("∩", "交集", "Intersection"),
                        ("∪", "并集", "Union"),
                        ("⊂", "真子集", "Subset Of"),
                        ("⊃", "真超集", "Superset Of"),
                        ("⊆", "子集", "Subset Of Or Equal To"),
                        ("⊇", "超集", "Superset Of Or Equal To"),
                        ("⊕", "异或 / 直和", "Circled Plus"),
                        ("⊗", "张量积", "Circled Times"),
                    ],
                ),
                (
                    "希腊",
                    "Greek",
                    &[
                        ("α", "阿尔法 (Alpha)", "Alpha"),
                        ("β", "贝塔 (Beta)", "Beta"),
                        ("γ", "伽马 (Gamma)", "Gamma"),
                        ("δ", "德尔塔 (Delta)", "Delta"),
                        ("ε", "艾普西隆 (Epsilon)", "Epsilon"),
                        ("ζ", "泽塔 (Zeta)", "Zeta"),
                        ("η", "埃塔 (Eta)", "Eta"),
                        ("θ", "西塔 (Theta)", "Theta"),
                        ("ι", "约塔 (Iota)", "Iota"),
                        ("κ", "卡帕 (Kappa)", "Kappa"),
                        ("λ", "兰布达 (Lambda)", "Lambda"),
                        ("μ", "缪 (Mu)", "Mu"),
                        ("ν", "纽 (Nu)", "Nu"),
                        ("ξ", "克西 (Xi)", "Xi"),
                        ("π", "派 (Pi)", "Pi"),
                        ("ρ", "柔 (Rho)", "Rho"),
                        ("σ", "西格玛 (Sigma)", "Sigma"),
                        ("τ", "套 (Tau)", "Tau"),
                        ("υ", "宇普西隆 (Upsilon)", "Upsilon"),
                        ("φ", "斐 (Phi)", "Phi"),
                        ("χ", "希 (Chi)", "Chi"),
                        ("ψ", "普西 (Psi)", "Psi"),
                        ("ω", "欧米伽 (Omega)", "Omega"),
                        ("Δ", "大写德尔塔 (变化量)", "Capital Delta"),
                        ("Ω", "大写欧米伽 (欧姆)", "Capital Omega"),
                        ("Σ", "大写西格玛 (求和)", "Capital Sigma"),
                        ("Π", "大写派 (连乘)", "Capital Pi"),
                        ("Λ", "大写兰布达", "Capital Lambda"),
                        ("Θ", "大写西塔", "Capital Theta"),
                        ("Φ", "大写斐", "Capital Phi"),
                    ],
                ),
                (
                    "图形",
                    "Shapes",
                    &[
                        ("●", "实心圆", "Black Circle"),
                        ("○", "空心圆", "White Circle"),
                        ("◆", "实心菱形", "Black Diamond"),
                        ("◇", "空心菱形", "White Diamond"),
                        ("■", "实心方块", "Black Square"),
                        ("□", "空心方块", "White Square"),
                        ("★", "实心五角星", "Black Star"),
                        ("☆", "空心五角星", "White Star"),
                        ("♀", "女性符号", "Female Sign"),
                        ("♂", "男性符号", "Male Sign"),
                        ("♪", "八分音符", "Eighth Note"),
                        ("♫", "双八分音符", "Beamed Eighth Notes"),
                        ("♠", "黑桃", "Black Spade Suit"),
                        ("♣", "梅花", "Black Club Suit"),
                        ("♥", "红心", "Black Heart Suit"),
                        ("♦", "方块", "Black Diamond Suit"),
                        ("✓", "对勾", "Check Mark"),
                        ("✗", "叉号", "Ballot X"),
                    ],
                ),
                (
                    "编号",
                    "Numbered",
                    &[
                        ("①", "圆圈数字 1", "Circled Digit One"),
                        ("②", "圆圈数字 2", "Circled Digit Two"),
                        ("③", "圆圈数字 3", "Circled Digit Three"),
                        ("④", "圆圈数字 4", "Circled Digit Four"),
                        ("⑤", "圆圈数字 5", "Circled Digit Five"),
                        ("⑥", "圆圈数字 6", "Circled Digit Six"),
                        ("⑦", "圆圈数字 7", "Circled Digit Seven"),
                        ("⑧", "圆圈数字 8", "Circled Digit Eight"),
                        ("⑨", "圆圈数字 9", "Circled Digit Nine"),
                        ("⑩", "圆圈数字 10", "Circled Number Ten"),
                        ("Ⅰ", "罗马数字 I", "Roman Numeral One"),
                        ("Ⅱ", "罗马数字 II", "Roman Numeral Two"),
                        ("Ⅲ", "罗马数字 III", "Roman Numeral Three"),
                        ("Ⅳ", "罗马数字 IV", "Roman Numeral Four"),
                        ("Ⅴ", "罗马数字 V", "Roman Numeral Five"),
                        ("½", "二分之一", "Vulgar Fraction One Half"),
                        ("¼", "四分之一", "Vulgar Fraction One Quarter"),
                        ("¾", "四分之三", "Vulgar Fraction Three Quarters"),
                    ],
                ),
            ];
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            let base_widgets = ui.visuals().widgets.clone();
            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("symbol_list_scroll")
                    .max_height(320.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        ui.spacing_mut().item_spacing.y = 8.0;
                        for (zh_name, en_name, list) in cats {
                            ui_kit::dialog_card_frame(pal)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    ui_kit::dialog_section_title(ui, if en { en_name } else { zh_name });
                                    let cols = ((ui.available_width() + 4.0) / 38.0).floor().clamp(4.0, 12.0) as usize;
                                    let cell_w = ((ui.available_width() - 4.0 * (cols.saturating_sub(1) as f32)) / cols as f32).max(30.0);
                                    for chunk in list.chunks(cols) {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                            for &(sy, zh_tip, en_tip) in chunk {
                                                let tip = if en { en_tip } else { zh_tip };
                                                let r = ui_kit::tile_button(
                                                    ui,
                                                    egui::RichText::new(sy).size(13.0).color(pal.text),
                                                    [cell_w, 28.0],
                                                    pal.card_bg,
                                                    Stroke::new(1.0_f32, pal.card_border),
                                                );
                                                ui_kit::a11y_name(&r, tip, true, None);
                                                if r.on_hover_text(tip).clicked() {
                                                    insert = sy.chars().next();
                                                }
                                            }
                                        });
                                    }
                                });
                        }
                    });
            });
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                open = false;
            }
        });
    if let Some(ch) = insert && host.insert_symbol(ch) {
        *host.ctx_mut().status = if en {
            format!("Inserted {ch}")
        } else {
            format!("已插入 {ch}")
        };
    }
    if !open {
        host.ctx_mut().cell_sheet.symbol_dlg = false;
    }
}

// ============================================================================
// 5. 工作表视图、取消隐藏、工作表移动/复制与列表弹窗
// ============================================================================

fn views_key(wb: &Workbook) -> String {
    wb.path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// 把当前缩放/冻结/选区存成一个命名视图。
pub(crate) fn view_capture(
    wb: &Workbook,
    sheet_idx: usize,
    zoom: f32,
    sel: (u32, u32),
    name: &str,
) -> ui_prefs::SavedView {
    let sheet = wb.sheet(sheet_idx);
    let (saved_name, part) = wb.committed_sheet_binding(sheet.identity)
        .map(|(name, part)| (name, Some(part)))
        .unwrap_or((sheet.name(), None));
    ui_prefs::SavedView {
        name: name.to_string(),
        sheet_name: saved_name.to_owned(),
        source_part: part.map(str::to_owned),
        sheet_identity: Some(sheet.identity),
        zoom,
        freeze: wb.sheet(sheet_idx).freeze,
        sel,
    }
}

/// 应用一个视图。
pub(crate) fn view_apply<H: CellSheetHost>(host: &mut H, idx: usize) {
    let (v, target, cur_si) = {
        let ctx = host.ctx_mut();
        let Some(v) = ctx.analysis.views.get(idx).cloned() else {
            return;
        };
        let Some(target) = v.target(ctx.wb) else {
            *ctx.status = crate::i18n::pick(
                "无法确认视图原工作表，请在目标表重新保存视图",
                "Cannot identify the original sheet. Save the view again on the intended sheet.",
            ).into();
            return;
        };
        (v, target, *ctx.sheet_idx)
    };
    if target != cur_si && !host.switch_sheet_view(target) {
        return;
    }
    if *host.ctx_mut().sheet_idx != target {
        return;
    }
    if host.ctx_mut().wb.sheet(target).freeze != v.freeze
        && let Err(err) = host.commit_peer_eq_meta(
            target,
            crate::i18n::pick("切换视图冻结窗格", "Apply view freeze panes"),
            sheetcore::sync::SheetMetaKind::Freeze(v.freeze),
        )
    {
        *host.ctx_mut().status = err;
        return;
    }
    let si = {
        let ctx = host.ctx_mut();
        ctx.view.zoom = v.zoom.clamp(0.1, 4.0);
        let si = *ctx.sheet_idx;
        let pct = (ctx.view.zoom * 100.0).round().clamp(10.0, 400.0) as u16;
        ctx.wb.set_sheet_zoom_local(si, pct);
        ctx.analysis.view_active = Some(idx);
        si
    };
    let sel_applied = if !host.sel_blocked_on(si, v.sel.0, v.sel.1) {
        let ok = host.apply_selection_span(v.sel, v.sel);
        if ok {
            host.ctx_mut().view.extra_sel.clear();
        }
        ok
    } else {
        false
    };
    *host.ctx_mut().status = if crate::i18n::is_en() {
        format!("Switched to sheet view \"{}\"", v.name)
    } else {
        format!("已切换到工作表视图「{}」", v.name)
    };
    if sel_applied {
        host.ensure_visible();
    }
}

pub(crate) fn view_new_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let ctx = host.ctx_mut();
    let Some(mut name) = ctx.cell_sheet.view_new.clone() else {
        return;
    };
    let mut open = true;
    let mut ok = false;
    ui_kit::window(egui_ctx, tr("新建工作表视图", "New Sheet View"), 384.0)
        .open(&mut open)
        .resizable(false)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(ui, tr("视图信息", "View Details"));
                ui_kit::field(ui, tr("名称", "Name"), |ui| {
                    let r = ui_kit::text_input(
                        ui,
                        &mut name,
                        tr("例如：一季度视图", "e.g. Q1 Review"),
                    );
                    ui_kit::autofocus(ui, &r);
                });
                ui.label(
                    egui::RichText::new(tr(
                        "在本机保存当前缩放比例、冻结窗格与选区位置",
                        "Saves current zoom, frozen panes, and selection locally",
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
                );
            });
            let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                ui,
                tr("确定", "OK"),
                !name.trim().is_empty(),
                tr("取消", "Cancel"),
            );
            if ok_clicked {
                ok = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
    if ok && !name.trim().is_empty() {
        let v = view_capture(ctx.wb, *ctx.sheet_idx, ctx.view.zoom, *ctx.sel, name.trim());
        let persistent = ctx.wb.path.is_some() && v.source_part.is_some();
        if let Err(e) = ui_prefs::edit_saved_view(
            ctx.wb, &mut ctx.analysis.views, &mut ctx.analysis.view_active,
            name.trim(), Some(v), persistent,
        ) {
            *ctx.status = format!("{} ({e})", tr("视图未保存，请重试", "View not saved. Try again."));
            ctx.cell_sheet.view_new = Some(name);
            return;
        }
        ctx.analysis.views_edited = true;
        *ctx.status = if !persistent {
            tr("已创建视图，当前文件没有可绑定的工作表部件，仅本次会话可用",
               "View created for this session only. The sheet has no saved package part.").into()
        } else if en {
            format!("Saved sheet view \"{}\"", name.trim())
        } else {
            format!("已保存工作表视图「{}」", name.trim())
        };
        ctx.cell_sheet.view_new = None;
        return;
    }
    ctx.cell_sheet.view_new = if open { Some(name) } else { None };
}

pub(crate) fn views_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, pick, del) = {
        let ctx = host.ctx_mut();
        if !ctx.cell_sheet.views_open {
            return;
        }
        let mut open = true;
        let mut pick: Option<usize> = None;
        let mut del: Option<usize> = None;
        let views = ctx.analysis.views.clone();
        let active = ctx.analysis.view_active;
        ui_kit::window(
            egui_ctx,
            tr("工作表视图", "Sheet Views"),
            if en { 480.0_f32 } else { 440.0_f32 },
        )
        .open(&mut open)
        .resizable(false)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            if views.is_empty() {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(tr(
                            "暂无已保存的工作表视图，可通过「视图 → 新建」创建。",
                            "No saved views yet. Use View → New to save the current zoom, freeze panes, and selection.",
                        ))
                        .color(pal.text_weak),
                    );
                });
            } else {
                ui_kit::dialog_section_title(ui, tr("已保存的视图", "Saved Views"));
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("views_list_scroll")
                        .max_height(240.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for (i, v) in views.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    let is_cur = active == Some(i);
                                    let (dot_r, _) =
                                        ui.allocate_exact_size(egui::vec2(12.0, 18.0), egui::Sense::hover());
                                    if is_cur {
                                        ui.painter().circle_filled(dot_r.center(), 3.5, pal.accent);
                                    }
                                    if ui_kit::selectable_item(ui, is_cur, &v.name).clicked() {
                                        pick = Some(i);
                                    }
                                    let sheet_label = v.target(ctx.wb)
                                        .map(|si| ctx.wb.sheet(si).name.as_str())
                                        .unwrap_or(tr("原表不可用", "Sheet unavailable"));
                                    let detail = if en {
                                        format!(
                                            "{} · {:.0}% · {}",
                                            sheet_label,
                                            v.zoom * 100.0,
                                            v.freeze
                                                .map(|(r, c)| format!("Freeze {r}R {c}C"))
                                                .unwrap_or_else(|| "Unfrozen".into())
                                        )
                                    } else {
                                        format!(
                                            "{} · {:.0}% · {}",
                                            sheet_label,
                                            v.zoom * 100.0,
                                            v.freeze
                                                .map(|(r, c)| format!("冻结 {r} 行 {c} 列"))
                                                .unwrap_or_else(|| "无冻结".into())
                                        )
                                    };
                                    ui.label(
                                        egui::RichText::new(detail)
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.text_weak),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui_kit::compact_danger_button(
                                                ui,
                                                tr("删除", "Delete"),
                                            )
                                            .clicked()
                                            {
                                                del = Some(i);
                                            }
                                        },
                                    );
                                });
                            }
                        });
                });
            }
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                open = false;
            }
        });
        (open, pick, del)
    };
    if let Some(i) = pick {
        view_apply(host, i);
    }
    let ctx = host.ctx_mut();
    if let Some(i) = del {
        let name = ctx.analysis.views[i].name.clone();
        let persistent = ctx.wb.path.is_some() && ctx.wb.biff8_source.is_none();
        if let Err(e) = ui_prefs::edit_saved_view(
            ctx.wb, &mut ctx.analysis.views, &mut ctx.analysis.view_active, &name, None, persistent,
        ) {
            *ctx.status = format!("{} ({e})", tr("视图未删除，请重试", "View not deleted. Try again."));
            return;
        }
        ctx.analysis.views_edited = true;
        *ctx.status = tr("已删除视图", "Sheet view deleted").into();
    }
    ctx.cell_sheet.views_open = open;
}

/// 取消隐藏：列出所有隐藏的表。
pub(crate) fn unhide_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let ctx = host.ctx_mut();
    if !ctx.cell_sheet.unhide_open {
        return;
    }
    let mut open = true;
    let mut show_idx: Option<usize> = None;
    let hidden: Vec<(usize, String)> = ctx
        .wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| s.hidden && !s.very_hidden)
        .map(|(i, s)| (i, s.name.clone()))
        .collect();
    ui_kit::window(
        egui_ctx,
        tr("取消隐藏", "Unhide"),
        if en { 376.0_f32 } else { 356.0_f32 },
    )
    .open(&mut open)
    .resizable(false)
    .show(egui_ctx, |ui| {
        let pal = theme::palette();
        ui.spacing_mut().item_spacing.y = 8.0;
        if hidden.is_empty() {
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(tr(
                        "当前工作簿没有可取消隐藏的工作表。",
                        "There are no hidden sheets to unhide in this workbook.",
                    ))
                    .color(pal.text_weak),
                );
            });
        } else {
            ui_kit::dialog_section_title(ui, tr("隐藏的工作表", "Hidden Sheets"));
            let base_widgets = ui.visuals().widgets.clone();
            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("unhide_list_scroll")
                    .max_height(240.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let row_w = ui.available_width();
                        for (i, name) in &hidden {
                            if ui_kit::dialog_nav_row(ui, row_w, 26.0, false, name).clicked() {
                                show_idx = Some(*i);
                            }
                        }
                    });
            });
        }
        ui.label(
            egui::RichText::new(tr(
                "选中一张表即可恢复显示（深度隐藏表需在保护/属性中解除）",
                "Click a sheet to unhide it (very hidden sheets must be unhidden in Properties)",
            ))
            .size(ui_kit::T_SMALL)
            .color(pal.text_weak),
        );
        if ui_kit::footer_close(ui, tr("关闭", "Close")) {
            open = false;
        }
    });
    if let Some(i) = show_idx {
        ctx.cell_sheet.unhide_open = false;
        let _ = host.unhide_sheet(i);
        return;
    }
    ctx.cell_sheet.unhide_open = open;
}

/// UI-16：移动或复制工作表的对话框（支持当前工作簿、其他已打开工作簿及新工作簿）。
pub(crate) fn sheet_move_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (mut d, open, apply) = {
        let ctx = host.ctx_mut();
        let Some(mut d) = ctx.cell_sheet.sheet_move_dlg else {
            return;
        };
        let len = ctx.wb.sheets.len();
        let src_name = ctx
            .wb
            .sheets
            .get(d.src)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let names: Vec<String> = ctx.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let cur_wb_entry = if en {
            format!("Current workbook ({})", ctx.wb.title())
        } else {
            format!("当前工作簿 ({})", ctx.wb.title())
        };
        let mut doc_choices: Vec<(Option<usize>, String)> = vec![(None, cur_wb_entry)];
        for (ti, slot) in ctx.tabs.iter().enumerate() {
            if ti != ctx.active_tab {
                if let TabSlot::Parked(p) = slot {
                    doc_choices.push((Some(ti), p.title.clone()));
                }
            }
        }
        doc_choices.push((Some(usize::MAX), tr("(新工作簿)", "(new book)").to_string()));
        let mut open = true;
        let mut apply = false;
        let opt_w = if en { 220.0_f32 } else { 180.0_f32 };
        ui_kit::window(
            egui_ctx,
            tr("移动或复制工作表", "Move or Copy"),
            if en { 460.0_f32 } else { 440.0_f32 },
        )
        .open(&mut open)
        .resizable(false)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(
                    ui,
                    &if en {
                        format!("Selected sheet: {}", src_name)
                    } else {
                        format!("源工作表：{}", src_name)
                    },
                );
                ui.checkbox(&mut d.copy, tr("建立副本", "Create a copy"));
                ui_kit::field(ui, tr("工作簿", "To book"), |ui| {
                    let cur_doc_label = doc_choices
                        .iter()
                        .find(|(k, _)| *k == d.target_doc)
                        .map(|(_, l)| l.clone())
                        .unwrap_or_else(|| tr("当前工作簿", "Current workbook").into());
                    let w = ui.available_width();
                    ui_kit::combo_box_custom(
                        ui,
                        "sheet_move_target_doc",
                        &cur_doc_label,
                        w,
                        |ui, close| {
                            for (k, label) in &doc_choices {
                                if ui_kit::combo_option_row(ui, label, d.target_doc == *k, opt_w)
                                    .clicked()
                                {
                                    d.target_doc = *k;
                                    *close = true;
                                }
                            }
                        },
                    );
                });
                if d.target_doc.is_none() {
                    ui_kit::field(ui, tr("位置", "Position"), |ui| {
                        let selected = if d.target >= len {
                            tr("移到末尾", "(move to end)").to_string()
                        } else if en {
                            format!(
                                "Before \"{}\"",
                                names.get(d.target).cloned().unwrap_or_default()
                            )
                        } else {
                            format!(
                                "移到「{}」之前",
                                names.get(d.target).cloned().unwrap_or_default()
                            )
                        };
                        let w = ui.available_width();
                        ui_kit::combo_box_custom(
                            ui,
                            "sheet_move_target",
                            &selected,
                            w,
                            |ui, close| {
                                for i in 0..=len {
                                    let label = if i == len {
                                        tr("移到末尾", "(move to end)").to_string()
                                    } else if en {
                                        format!(
                                            "Before \"{}\"",
                                            names.get(i).cloned().unwrap_or_default()
                                        )
                                    } else {
                                        format!(
                                            "移到「{}」之前",
                                            names.get(i).cloned().unwrap_or_default()
                                        )
                                    };
                                    if ui_kit::combo_option_row(ui, &label, d.target == i, opt_w)
                                        .clicked()
                                    {
                                        d.target = i;
                                        *close = true;
                                    }
                                }
                            },
                        );
                    });
                }
            });
            let (ok_clicked, cancel_clicked) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            if ok_clicked {
                apply = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
        (d, open, apply)
    };
    if apply {
        let ok = if let Some(tdoc) = d.target_doc {
            host.transfer_sheet_to_workbook(d.src, tdoc, d.copy)
        } else if d.copy {
            host.copy_sheet_to(d.src, d.target)
        } else {
            host.move_sheet_to(d.src, d.target)
        };
        host.ctx_mut().cell_sheet.sheet_move_dlg = if open && !ok { Some(d) } else { None };
        return;
    }
    let _ = &mut d;
    host.ctx_mut().cell_sheet.sheet_move_dlg = if open { Some(d) } else { None };
}

/// UI-16：工作表列表的搜索过滤（隐藏表不参与，复用 `structural_ops::sheet_list_matches` 单一真源）。
pub(crate) use crate::structural_ops::sheet_list_matches;

/// UI-16：工作表列表，带搜索定位；大量工作表时不用横向找标签。
pub(crate) fn sheet_list_window<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (mut open, pick) = {
        let ctx = host.ctx_mut();
        if !ctx.cell_sheet.sheet_list_open {
            return;
        }
        let mut open = true;
        let mut query = ctx.cell_sheet.sheet_list_query.clone();
        let mut pick: Option<usize> = None;
        ui_kit::window(egui_ctx, tr("工作表列表", "Sheet List"), 380.0)
            .open(&mut open)
            .resizable(false)
            .show(egui_ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(tr("搜索", "Search"))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let w = ui.available_width();
                            let search = ui_kit::singleline_edit(ui, &mut query, |te| {
                                te.desired_width(w)
                                    .hint_text(tr("输入表名", "Filter by sheet name"))
                            });
                            ui_kit::autofocus(ui, &search);
                        });
                    });
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("sheet_list_scroll")
                        .max_height(360.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            let matches = sheet_list_matches(ctx.wb, &query);
                            if matches.is_empty() {
                                ui.label(
                                    egui::RichText::new(tr("没有匹配的工作表", "No matching sheets"))
                                        .color(pal.text_weak),
                                );
                                return;
                            }
                            ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                ui.spacing_mut().interact_size.y = tokens::size::BTN_H;
                                let (fill, ink) = ui_kit::active_dialog_tab_colors(pal);
                                ui.visuals_mut().selection.bg_fill = fill;
                                ui.visuals_mut().selection.stroke.color = ink;
                                for i in matches {
                                    let name = &ctx.wb.sheets[i].name;
                                    let active = i == *ctx.sheet_idx;
                                    let mut label = egui::RichText::new(name);
                                    if active {
                                        label = label.font(ui_kit::medium_in(egui_ctx, 12.0)).color(ink);
                                    }
                                    let row = ui_kit::selectable_item(ui, active, label).on_hover_text(name);
                                    if row.clicked() {
                                        pick = Some(i);
                                    }
                                }
                            });
                        });
                });
                if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                    open = false;
                }
            });
        ctx.cell_sheet.sheet_list_query = query;
        (open, pick)
    };
    if let Some(i) = pick {
        if host.activate_sheet_tab(i) {
            let ctx = host.ctx_mut();
            if !ctx.editing_active {
                *ctx.status = if en {
                    format!("Active sheet: {}", ctx.wb.sheet(i).name)
                } else {
                    format!("当前工作表：{}", ctx.wb.sheet(i).name)
                };
            }
            open = false;
        }
    }
    host.ctx_mut().cell_sheet.sheet_list_open = open;
}

// ============================================================================
// 6. 缩放、列宽/行高与工作表重命名对话框
// ============================================================================

/// 缩放对话框。
pub(crate) fn zoom_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let Some(mut z) = host.ctx_mut().cell_sheet.zoom_dlg else {
        return;
    };
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut ok = false;
    ui_kit::window(egui_ctx, tr("缩放", "Zoom"), 280.0)
        .open(&mut open)
        .resizable(false)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(
                    egui::RichText::new(tr("快捷比例", "Presets"))
                        .size(11.0)
                        .color(pal.text_weak),
                );
                let cur_pct = (z * 100.0).round().clamp(10.0, 400.0) as u16;
                for row in crate::frame_pipeline::STATUS_ZOOM_PRESETS.chunks(3) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let cell_w = ((ui.available_width() - 12.0) / 3.0).max(60.0);
                        for &pct in row {
                            let lbl = format!("{pct}%");
                            let resp = ui
                                .allocate_ui_with_layout(
                                    egui::Vec2::new(cell_w, 26.0),
                                    egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                                    |ui| ui_kit::compact_toggle_button(ui, &lbl, cur_pct == pct),
                                )
                                .inner;
                            if resp.clicked() {
                                z = f32::from(pct) / 100.0;
                            }
                        }
                    });
                }
                ui.separator();
                ui_kit::field(ui, tr("自定义 (%)", "Custom (%)"), |ui| {
                    let mut v = (z * 100.0).round() as f64;
                    if ui_kit::spin(ui, &mut v, 10.0, 400.0, 5.0, 88.0) {
                        z = v as f32 / 100.0;
                    }
                });
            });
            let (ok_clicked, cancel_clicked) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            if ok_clicked {
                ok = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
    if ok {
        host.set_zoom(z);
        host.ctx_mut().cell_sheet.zoom_dlg = None;
    } else if open {
        host.ctx_mut().cell_sheet.zoom_dlg = Some(z);
    } else {
        host.ctx_mut().cell_sheet.zoom_dlg = None;
    }
}

/// 列宽/行高对话框（表头右键 → 列宽…/行高…）。
pub(crate) fn size_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let Some((is_col, mut value)) = host.ctx_mut().cell_sheet.size_dlg else {
        return;
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut apply = false;
    let title = if is_col {
        tr("列宽", "Column Width")
    } else {
        tr("行高", "Row Height")
    };
    ui_kit::window(egui_ctx, title, 284.0)
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::field(ui, tr("像素", "Pixels"), |ui| {
                    let (lo, hi) = if is_col { (0.0, 1500.0) } else { (0.0, 409.0) };
                    let mut vv = value as f64;
                    if ui_kit::spin(ui, &mut vv, lo, hi, 1.0, 72.0) {
                        value = vv as f32;
                    }
                });
            });
            let (ok_clicked, cancel_clicked) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            if ok_clicked {
                apply = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
    if apply {
        let targets = sheetcore::layout::HiddenIndices::from_intervals(
            host.sel_rects()
                .into_iter()
                .map(|(r1, c1, r2, c2)| if is_col { (c1, c2) } else { (r1, r2) }),
        );
        if value <= 0.0 {
            for &(lo, hi) in targets.intervals() {
                if is_col {
                    host.set_cols_hidden_undoable(lo, hi, true);
                } else {
                    host.set_rows_hidden_undoable(lo, hi, true);
                }
            }
            host.ctx_mut().cell_sheet.size_dlg = None;
            return;
        }
        let (prot_op, prot_label) = if is_col {
            (
                sheetcore::protection::ProtOp::FormatColumns,
                tr("调整列宽", "Resize columns"),
            )
        } else {
            (
                sheetcore::protection::ProtOp::FormatRows,
                tr("调整行高", "Resize rows"),
            )
        };
        if host.prot_denied(prot_op, prot_label) {
            host.ctx_mut().cell_sheet.size_dlg = None;
            return;
        }
        let total_len = targets.len();
        let si = *host.ctx_mut().sheet_idx;
        let was_shared_only = host.only_shared_cell_edits();
        let layout_ok_before = !host.ctx_mut().wb.sheet(si).layout_dirty
            || host.sheet_layout_is_synced(si);

        let (sel, meta_opt) = if is_col {
            let ctx = host.ctx_mut();
            let mut diffs = Vec::new();
            let mut unhide_cols = Vec::new();
            if total_len <= 16_384 {
                let sh = ctx.wb.sheet(si);
                for &(c1, c2) in targets.intervals() {
                    for c in c1..=c2 {
                        let old = sh.cols.size(c);
                        if (old - value).abs() > 0.01 {
                            diffs.push((c, Some(old), Some(value)));
                        }
                        if sh.hidden_cols.contains(&c) {
                            unhide_cols.push((c, true, false));
                        }
                    }
                }
            }
            if diffs.is_empty() && unhide_cols.is_empty() {
                ctx.cell_sheet.size_dlg = None;
                return;
            }
            let sh = ctx.wb.sheet_mut(si);
            sh.cols.set_many(
                targets
                    .intervals()
                    .iter()
                    .flat_map(|&(c1, c2)| (c1..=c2).map(|c| (c, value))),
            );
            if !unhide_cols.is_empty() {
                for &(c1, c2) in targets.intervals() {
                    sh.hidden_cols.remove_range(c1, c2);
                }
            }
            sh.layout_dirty = true;
            let meta_opt = if !diffs.is_empty() || !unhide_cols.is_empty() {
                Some(sheetcore::undo::MetaEdit {
                    sheet: si,
                    col_widths: diffs,
                    hidden_cols: unhide_cols,
                    ..Default::default()
                })
            } else {
                ctx.wb.dirty = true;
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
                None
            };
            *ctx.status = if en {
                format!("Column width {:.0} px", value)
            } else {
                format!("列宽 {:.0} 像素", value)
            };
            (*ctx.sel, meta_opt)
        } else {
            const MAX_COLLAB_ROW_META: usize = 100_000;
            let outcome = {
                let ctx = host.ctx_mut();
                let mut diffs = Vec::new();
                let mut unhide_rows = Vec::new();
                let mut aborted = false;
                if ctx.net.is_some() {
                    let sh = ctx.wb.sheet(si);
                    'outer: for &(r1, r2) in targets.intervals() {
                        for r in r1..=r2 {
                            let old = sh.rows.size(r);
                            // Explicit sizing also clears automatic mode at the same height.
                            if (old - value).abs() > 0.01 || sh.auto_row_heights.contains(&r) {
                                if diffs.len() >= MAX_COLLAB_ROW_META {
                                    *ctx.status = tr(
                                        "协作模式下单次最多调整 100,000 行行高，请缩小选区后分批操作",
                                        "In collaboration mode, up to 100,000 rows can be resized at once. Please narrow your selection.",
                                    )
                                    .into();
                                    ctx.cell_sheet.size_dlg = None;
                                    aborted = true;
                                    break 'outer;
                                }
                                diffs.push((r, Some(old), Some(value)));
                            }
                            if sh.hidden_rows_user.contains(&r) {
                                if unhide_rows.len() >= MAX_COLLAB_ROW_META {
                                    *ctx.status = tr(
                                        "协作模式下单次最多取消隐藏 100,000 行，请缩小选区后分批操作",
                                        "In collaboration mode, up to 100,000 rows can be unhidden at once. Please narrow your selection.",
                                    )
                                    .into();
                                    ctx.cell_sheet.size_dlg = None;
                                    aborted = true;
                                    break 'outer;
                                }
                                unhide_rows.push((r, true, false));
                            }
                        }
                    }
                } else if total_len <= 200_000 {
                    let sh = ctx.wb.sheet(si);
                    for &(r1, r2) in targets.intervals() {
                        for r in r1..=r2 {
                            let old = sh.rows.size(r);
                            if (old - value).abs() > 0.01 {
                                diffs.push((r, Some(old), Some(value)));
                            }
                            if sh.hidden_rows_user.contains(&r) {
                                unhide_rows.push((r, true, false));
                            }
                        }
                    }
                }
                if aborted {
                    None
                } else {
                    if diffs.is_empty() && unhide_rows.is_empty() {
                        let sh = ctx.wb.sheet(si);
                        // 大型本地选区原入口不保留逐行差量。此处仍须查明实际变化，
                        // 不以空历史向量代表没有调整行高。
                        let needs_change = targets.intervals().iter().any(|&(lo, hi)| {
                            sh.auto_row_heights.intersects_range(lo, hi)
                                || sh.hidden_rows_user.intersects_range(lo, hi)
                                || (total_len > 200_000
                                    && ctx.net.is_none()
                                    && (lo..=hi).any(|r| (sh.rows.size(r) - value).abs() > 0.01))
                        });
                        if !needs_change {
                            ctx.cell_sheet.size_dlg = None;
                            return;
                        }
                    }
                    // Admit the complete set before changing a single row or recording
                    // an undo entry. A row switching from automatic to manual counts once.
                    let shared = ctx.net.is_some();
                    if shared && !diffs.is_empty() {
                        let items = diffs.iter().map(|&(r, _, _)| (r, value, false)).collect();
                        if !host.send_ordered_sheet_meta(si, sheetcore::sync::SheetMetaKind::RowHeightsAuto(items)) {
                            let ctx = host.ctx_mut();
                            *ctx.status = tr("未能同步行高，已保留原设置", "Row heights could not be synced. Settings unchanged.").into();
                            ctx.cell_sheet.size_dlg = None;
                            return;
                        }
                    }
                    let ctx = host.ctx_mut();
                    let before = (total_len > 200_000 && ctx.net.is_none())
                        .then(|| sheetcore::row_ranges::RowLayoutBefore::of(ctx.wb.sheet(si)));
                    let sh = ctx.wb.sheet_mut(si);
                    sh.rows.set_many(
                        targets
                            .intervals()
                            .iter()
                            .flat_map(|&(r1, r2)| (r1..=r2).map(|r| (r, value))),
                    );
                    if !unhide_rows.is_empty() || total_len > 200_000 {
                        for &(r1, r2) in targets.intervals() {
                            sh.hidden_rows_user.remove_range(r1, r2);
                        }
                    }
                    sh.layout_dirty = true;
                    let auto_diffs = ctx.wb.clear_auto_row_heights_in_ranges(
                        si,
                        targets.intervals(),
                        200_000,
                    );
                    let row_ranges = before.map(|b| b.finish(ctx.wb.sheet(si)));
                    let meta_opt = if let Some(row_ranges) = row_ranges {
                        Some(sheetcore::undo::MetaEdit { sheet: si, row_ranges, ..Default::default() })
                    } else if !diffs.is_empty()
                        || !unhide_rows.is_empty()
                        || !auto_diffs.is_empty()
                    {
                        Some(sheetcore::undo::MetaEdit {
                            sheet: si,
                            row_heights: diffs,
                            row_height_auto: auto_diffs,
                            hidden_rows_user: unhide_rows,
                            ..Default::default()
                        })
                    } else {
                        ctx.wb.dirty = true;
                        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
                        None
                    };
                    *ctx.status = if en {
                        format!("Row height {:.0} px", value)
                    } else {
                        format!("行高 {:.0} 像素", value)
                    };
                    Some((*ctx.sel, meta_opt))
                }
            };
            let Some(result) = outcome else { return; };
            result
        };
        let mut resized_cols: Vec<u32> = Vec::new();
        let mut col_undo_id: Option<u64> = None;
        if let Some(edit) = meta_opt {
            if is_col {
                resized_cols = edit.col_widths.iter().map(|&(c, _, _)| c).collect();
            }
            let mut updates = Vec::new();
            if host.ctx_mut().net.is_some() {
                use sheetcore::sync::SheetMetaKind;
                let (unhide, sizes) = if is_col {
                    (&edit.hidden_cols, &edit.col_widths)
                } else {
                    (&edit.hidden_rows_user, &edit.row_heights)
                };
                if !unhide.is_empty() {
                    let items = unhide.iter().map(|&(i, _, after)| (i, after)).collect();
                    updates.push(if is_col { SheetMetaKind::HiddenCols(items) } else { SheetMetaKind::HiddenRows(items) });
                }
                if is_col {
                    if !sizes.is_empty() {
                        let items = sizes.iter().map(|&(i, _, _)| (i, value)).collect();
                        updates.push(SheetMetaKind::ColWidths(items));
                    }
                }
            }
            let before_id = host.top_undo_id();
            let recalc = if !is_col
                && (!edit.hidden_rows_user.is_empty()
                    || edit.row_ranges.as_ref().is_some_and(|r| r.changes_visibility()))
            {
                host.visibility_scope_for_sheet(si)
            } else {
                sheetcore::tx::RecalcScope::None
            };
            host.commit_meta_tx(
                prot_label,
                (si, sel.0, sel.1),
                edit,
                recalc,
                false,
                Vec::new(),
            );
            let after_id = host.top_undo_id();
            if after_id != before_id {
                col_undo_id = after_id;
            }
            if !updates.is_empty() || (!is_col && host.ctx_mut().net.is_some()) {
                let mut synced = layout_ok_before;
                for kind in updates {
                    synced &= host.send_ordered_sheet_meta(si, kind);
                }
                host.mark_sheet_layout_synced(si, synced);
            }
        }
        if was_shared_only && host.is_delegated_collab_client() {
            let ctx = host.ctx_mut();
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        if is_col && !resized_cols.is_empty() {
            host.sync_wrap_rows_for_cols(&resized_cols, col_undo_id);
        }
        open = false;
    }
    let ctx = host.ctx_mut();
    if !open {
        ctx.cell_sheet.size_dlg = None;
    } else {
        ctx.cell_sheet.size_dlg = Some((is_col, value));
    }
}

/// 工作表重命名弹窗。
pub(crate) fn rename_dialog<H: CellSheetHost>(host: &mut H, egui_ctx: &egui::Context) {
    let Some((id, mut name)) = host.ctx_mut().cell_sheet.rename_sheet.take() else {
        return;
    };
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut ok = false;
    ui_kit::window(egui_ctx, tr("重命名工作表", "Rename Sheet"), 420.0)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::field(ui, tr("名称", "Name"), |ui| {
                    let r = ui_kit::text_input(ui, &mut name, tr("输入工作表名称", "Enter sheet name"));
                    ok = ui_kit::text_edit_enter_submitted(ui, &r);
                    ui_kit::autofocus(ui, &r);
                });
            });
            let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                ui,
                tr("确定", "OK"),
                !name.trim().is_empty(),
                tr("取消", "Cancel"),
            );
            if ok_clicked {
                ok = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
    if open && ok && !name.trim().is_empty() {
        let ctx = host.ctx_mut();
        let Some(idx) = ctx.wb.sheets.iter().position(|sh| sh.identity == id) else {
            *ctx.status = tr("原工作表已不存在，未重命名", "The original sheet no longer exists. Nothing was renamed.").into();
            return;
        };
        if host.set_sheet_name(idx, name.trim()) {
            return;
        }
    }
    if open {
        host.ctx_mut().cell_sheet.rename_sheet = Some((id, name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_sheet_enter_waits_for_ime_and_commits_one_undo_step() {
        let _env = crate::test_env::TestEnv::new("rename-sheet-enter");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.new_document();
        let original = app.wb.sheet(0).name.clone();
        let before = app.undo.depth();
        app.dialogs.cell_sheet.rename_sheet = Some((app.wb.sheet(0).identity, String::new()));
        let draw = |app: &mut crate::SheetApp, events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO, egui::vec2(850.0, 600.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| rename_dialog(app, ctx),
            );
        };
        let enter = [true, false].map(|pressed| egui::Event::Key {
            key: Key::Enter, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
        });
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        assert!(ctx.wants_keyboard_input());
        for event in [
            egui::ImeEvent::Preedit("yusuan".into()),
            egui::ImeEvent::Commit("预算".into()),
        ] {
            let mut events = vec![egui::Event::Ime(event)];
            events.extend(enter.clone());
            draw(&mut app, events);
            assert_eq!(app.wb.sheet(0).name, original);
            assert_eq!(app.undo.depth(), before);
            assert!(app.dialogs.cell_sheet.rename_sheet.is_some());
        }
        draw(&mut app, enter.to_vec());
        assert!(app.dialogs.cell_sheet.rename_sheet.is_none());
        assert_eq!(app.wb.sheet(0).name, "预算");
        assert_eq!(app.undo.depth(), (before.0 + 1, 0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).name, original);
    }

    #[test]
    fn dv_list_ref_and_normalize_handle_inline_ranges_and_sheets() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "数据表".into();
        wb.names.push(("地区列表".into(), None, "数据表!$A$1:$A$5".into()));

        assert!(is_axis_range_ref("$A:$C"));
        assert!(is_axis_range_ref("1:10"));
        assert!(!is_axis_range_ref("A1:B2"));
        assert_eq!(split_dv_sheet_ref("'My Sheet'!A1:A5"), Some(("'My Sheet'", "A1:A5")));

        assert!(is_dv_list_ref(&wb, "$A$1:$A$5"));
        assert!(is_dv_list_ref(&wb, "数据表!A1:A5"));
        assert_eq!(normalize_dv_list_source(&wb, "甲，乙，丙"), "\"甲,乙,丙\"");
        assert_eq!(normalize_dv_list_source(&wb, "$A$1:$A$5"), "$A$1:$A$5");
        assert_eq!(normalize_dv_list_source(&wb, "地区列表"), "地区列表");
        // Quotes inside a choice are doubled once, however the list was typed.
        let stored = r#""12""管,16""管""#;
        for typed in [r#"12"管,16"管"#, r#""12"管,16"管""#, stored] {
            assert_eq!(normalize_dv_list_source(&wb, typed), stored, "{typed}");
        }
        assert_eq!(normalize_dv_list_source(&wb, "\"甲\"&\"乙\""), "\"甲\"&\"乙\"");
    }

    #[test]
    fn list_dialog_shows_and_stores_choices_with_quotes_unchanged() {
        let ctx = egui::Context::default();
        let _env = crate::test_env::TestEnv::new("dv-quotes-dialog");
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let stored = r#""12""管,16""管,乙""#;
        app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 3, 0)],
            kind: sheetcore::dv::DvKind::List,
            f1: stored.into(),
            ..Default::default()
        });
        app.sel = (0, 0);
        open_dv_dialog(&mut *app);
        let shown = app.dialogs.data.dv_edit.as_ref().unwrap().f1.clone();
        assert_eq!(shown, r#"12"管,16"管,乙"#);
        assert_eq!(normalize_dv_list_source(&app.wb, &shown), stored);
    }

    #[test]
    fn sheet_list_matches_filters_hidden_and_query_case_insensitively() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Revenue2026".into();
        let mut s2 = sheetcore::model::Sheet::new("Budget");
        s2.hidden = true;
        wb.sheets.push(s2);
        wb.sheets.push(sheetcore::model::Sheet::new("Summary"));

        assert_eq!(sheet_list_matches(&wb, ""), vec![0, 2]);
        assert_eq!(sheet_list_matches(&wb, "rev"), vec![0]);
        assert_eq!(sheet_list_matches(&wb, "budget"), Vec::<usize>::new());
    }

    #[test]
    fn formula_hyperlink_target_extracts_first_argument() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("官网".into()),
                formula: Some("=HYPERLINK(\"https://example.com\", \"官网\")".into()),
            },
        );
        assert_eq!(
            formula_hyperlink_target(&wb, 0, 0, 0).as_deref(),
            Some("https://example.com")
        );
    }

    #[test]
    fn resolve_hyperlink_target_preserves_external_fragment_and_relative_paths() {
        let external_with_frag = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "https://designer-manage.hollantex.net/".into(),
            location: "/alerts?tab=1".into(),
            ..Default::default()
        };
        assert!(!is_internal_hyperlink(&external_with_frag));
        assert_eq!(
            resolve_hyperlink_target(&external_with_frag, None),
            Some(ResolvedHyperlink::External(
                "https://designer-manage.hollantex.net/#/alerts?tab=1".into()
            ))
        );
        assert_eq!(
            hyperlink_display_address(&external_with_frag),
            "https://designer-manage.hollantex.net/#/alerts?tab=1"
        );

        let www_link = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "www.chinamoney.com.cn/chinese/".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&www_link, None),
            Some(ResolvedHyperlink::External(
                "https://www.chinamoney.com.cn/chinese/".into()
            ))
        );

        let internal_link = sheetcore::hyperlinks::Hyperlink {
            external: false,
            location: "Sheet2!C5".into(),
            ..Default::default()
        };
        assert!(is_internal_hyperlink(&internal_link));
        assert_eq!(
            resolve_hyperlink_target(&internal_link, None),
            Some(ResolvedHyperlink::Internal("Sheet2!C5".into()))
        );

        let rel_file = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "invoice.pdf".into(),
            ..Default::default()
        };
        let wb_path = std::path::PathBuf::from(r"D:\finance\2026\ledger.xlsx");
        assert_eq!(
            resolve_hyperlink_target(&rel_file, Some(&wb_path)),
            Some(ResolvedHyperlink::External(
                wb_path.parent().unwrap().join("invoice.pdf").to_string_lossy().into_owned()
            ))
        );

        assert_eq!(
            standalone_web_url("  https://docs.qq.com/sheet/DT2FubU5JRWNuVmNp?tab=t8okpu  ").as_deref(),
            Some("https://docs.qq.com/sheet/DT2FubU5JRWNuVmNp?tab=t8okpu")
        );
        assert_eq!(standalone_web_url("https://"), None);
        assert_eq!(standalone_web_url("https://example.com some note"), None);
        assert_eq!(standalone_web_url("sy10"), None);
        // Multi-byte UTF-8 CJK text must never panic on ASCII prefix checks
        assert_eq!(standalone_web_url("汇总右键菜单测试字符串"), None);
        let cjk_rel = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "财务报表汇总.xlsx".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&cjk_rel, None),
            Some(ResolvedHyperlink::External("财务报表汇总.xlsx".into()))
        );
    }

    #[test]
    fn resolve_hyperlink_target_normalizes_bare_domains_emails_custom_schemes_and_existing_files() {
        let env = crate::test_env::TestEnv::new("hyperlink-bare-domain-resolve");
        let wb_path = env.path("stress.xls");

        // 1. Bare domains with a saved workbook path must resolve to https://, NOT `<dir>\Google.com`
        let bare_google = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "Google.com".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&bare_google, Some(&wb_path)),
            Some(ResolvedHyperlink::External("https://Google.com".into()))
        );
        assert_eq!(
            normalize_hyperlink_dialog_target("Google.com", Some(&wb_path)),
            "https://Google.com"
        );

        let bare_with_frag = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "pcnfjf3zymdu.feishu.cn/wiki/abc".into(),
            location: "/section1".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&bare_with_frag, Some(&wb_path)),
            Some(ResolvedHyperlink::External(
                "https://pcnfjf3zymdu.feishu.cn/wiki/abc#/section1".into()
            ))
        );

        // 2. Localhost and IPv4 hosts resolve to http://
        let local_srv = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "localhost:3000/dashboard".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&local_srv, Some(&wb_path)),
            Some(ResolvedHyperlink::External("http://localhost:3000/dashboard".into()))
        );
        let lan_ip = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "192.168.1.10:8080/portal".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&lan_ip, Some(&wb_path)),
            Some(ResolvedHyperlink::External("http://192.168.1.10:8080/portal".into()))
        );

        // 3. Bare emails resolve to mailto:
        let bare_mail = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "finance@company.com".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&bare_mail, Some(&wb_path)),
            Some(ResolvedHyperlink::External("mailto:finance@company.com".into()))
        );
        assert_eq!(
            normalize_hyperlink_dialog_target("finance@company.com", Some(&wb_path)),
            "mailto:finance@company.com"
        );

        // 4. Custom desktop URI schemes are preserved (never joined with wb_path); dangerous schemes blocked
        let custom_scheme = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "feishu://open/doc/123".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&custom_scheme, Some(&wb_path)),
            Some(ResolvedHyperlink::External("feishu://open/doc/123".into()))
        );
        let tel_link = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "tel:+8613800138000".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&tel_link, Some(&wb_path)),
            Some(ResolvedHyperlink::External("tel:+8613800138000".into()))
        );
        for bad in ["javascript:alert(1)", "vbscript:msgbox(1)", "data:text/html,hi"] {
            let link = sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: bad.into(),
                ..Default::default()
            };
            assert_eq!(resolve_hyperlink_target(&link, Some(&wb_path)), None);
        }

        // 5. Existing local files (including OOXML %20 percent-encoded names) take precedence
        let sub_dir = wb_path.parent().unwrap().join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let real_pdf = sub_dir.join("report 1.pdf");
        std::fs::write(&real_pdf, b"pdf").unwrap();
        let encoded_rel = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "sub/report%201.pdf".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&encoded_rel, Some(&wb_path)),
            Some(ResolvedHyperlink::External(real_pdf.to_string_lossy().into_owned()))
        );
        let local_dot_com = wb_path.parent().unwrap().join("local.com");
        std::fs::write(&local_dot_com, b"bin").unwrap();
        let existing_com = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "local.com".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink_target(&existing_com, Some(&wb_path)),
            Some(ResolvedHyperlink::External(
                local_dot_com.to_string_lossy().into_owned()
            ))
        );

        // 6. Plain-text standalone www. URL detection and prefixed =@/_xlfn.HYPERLINK formulas
        assert_eq!(
            standalone_web_url("www.google.com").as_deref(),
            Some("https://www.google.com")
        );
        assert_eq!(standalone_web_url("www."), None);
        assert_eq!(standalone_web_url("invoice.pdf"), None);

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("Google".into()),
                formula: Some("=@HYPERLINK(\"Google.com\", \"Google\")".into()),
            },
        );
        wb.sheet_mut(0).set(
            1,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("Ex".into()),
                formula: Some("=_xlfn.HYPERLINK(\"https://example.com\", \"Ex\")".into()),
            },
        );
        assert_eq!(formula_hyperlink_target(&wb, 0, 0, 0).as_deref(), Some("Google.com"));
        assert_eq!(
            formula_hyperlink_target(&wb, 0, 1, 0).as_deref(),
            Some("https://example.com")
        );

        // 7. Win64 SHELLEXECUTEINFOW ABI size verification
        #[cfg(all(windows, target_pointer_width = "64"))]
        assert_eq!(std::mem::size_of::<ShellExecuteInfoW>(), 112);
    }

    #[test]
    fn external_hyperlink_security_blocks_dangerous_schemes_and_executables_and_confirms_non_web() {
        let env = crate::test_env::TestEnv::new("hyperlink-security-guard");
        let _ = take_test_launched_hyperlinks();
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.path = Some(env.path("ledger.xlsx"));

        // 1. Safe web & mailto links launch directly without confirmation dialog.
        for safe in [
            "https://example.com/report",
            "http://localhost:8080/status",
            "mailto:finance@example.com",
        ] {
            assert_eq!(
                classify_external_launch_target(safe),
                ExternalTargetPolicy::DirectLaunch
            );
            let link = sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: safe.into(),
                ..Default::default()
            };
            assert!(!open_hyperlink(&mut *app, &link));
            assert!(app.dialogs.cell_sheet.hyper_confirm_dlg.is_none());
        }
        assert_eq!(take_test_launched_hyperlinks().len(), 3);

        // 2. Dangerous URI schemes are blocked outright (never resolved, never confirmed, never launched).
        for dangerous_scheme in [
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,<script>alert(1)</script>",
            "ms-msdt:/id PCWDiagnostic /skip force",
            "search-ms:query=passwords&crumb=location:\\\\evil\\share",
            "ms-officecmd:%7B%22cmd%22:1%7D",
            "mhtml:http://evil.example/doc.mht!x.html",
            "mk:@MSITStore:C:\\evil.chm::/a.htm",
        ] {
            let link = sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: dangerous_scheme.into(),
                ..Default::default()
            };
            assert_eq!(
                resolve_hyperlink_target(&link, app.wb.path.as_deref()),
                None,
                "dangerous scheme must be blocked: {dangerous_scheme}"
            );
            assert!(matches!(
                classify_external_launch_target(dangerous_scheme),
                ExternalTargetPolicy::Blocked(_)
            ));
            assert!(!open_hyperlink(&mut *app, &link));
            assert!(app.dialogs.cell_sheet.hyper_confirm_dlg.is_none());
            assert!(
                !app.status.is_empty(),
                "blocking {dangerous_scheme} must report status warning"
            );
        }
        assert!(take_test_launched_hyperlinks().is_empty());

        // 3. Dangerous executable extensions (local, UNC, file://, percent-encoded, NTFS ADS) blocked outright.
        for ext in [
            "exe", "bat", "cmd", "ps1", "vbs", "vbe", "js", "jse", "hta", "lnk", "scr", "msi",
            "com", "pif", "cpl", "reg", "wsf",
        ] {
            let local_target = format!(r"C:\Temp\payload.{ext}");
            assert!(
                matches!(
                    classify_external_launch_target(&local_target),
                    ExternalTargetPolicy::Blocked(_)
                ),
                "extension .{ext} must be blocked"
            );
        }
        for tricky in [
            r"\\evil\share\run.lnk",
            r"C:\Temp\report.pdf#.exe",
            "file:///C:/Temp/evil.ps1",
            "file:///C:/Temp/evil%2eexe",
            r"C:\Temp\evil.bat::$DATA",
            r"C:\Temp\evil.cmd. ",
            "C:evil.exe",
            "D:payload.bat",
            "C:evil.ps1::$DATA",
            "file:C:evil.exe",
            "file:///C:evil.vbs",
            "file:///C%3Aevil.exe",
        ] {
            assert!(
                matches!(
                    classify_external_launch_target(tricky),
                    ExternalTargetPolicy::Blocked(_)
                ),
                "executable `{tricky}` must be classified as Blocked"
            );
            let link = sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: tricky.into(),
                ..Default::default()
            };
            assert!(!open_hyperlink(&mut *app, &link));
            assert!(
                app.dialogs.cell_sheet.hyper_confirm_dlg.is_none(),
                "blocked executable `{tricky}` must not open confirm dialog"
            );
            assert!(launch_external_target(tricky.to_owned()).is_err());
        }
        assert!(take_test_launched_hyperlinks().is_empty());

        // 4. Non-web benign targets (file://, UNC, local PDF, drive-relative PDF, custom scheme) require confirmation!
        for confirm_target in [
            "file:///C:/docs/report.pdf",
            r"\\fileserver\finance\q1.xlsx",
            r"C:\docs\invoice.pdf",
            "C:report.pdf",
            "feishu://open/doc/123",
        ] {
            assert_eq!(
                classify_external_launch_target(confirm_target),
                ExternalTargetPolicy::ConfirmRequired,
                "expected ConfirmRequired for {confirm_target}"
            );
            let link = sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: confirm_target.into(),
                ..Default::default()
            };
            assert!(!open_hyperlink(&mut *app, &link));
            assert_eq!(
                app.dialogs.cell_sheet.hyper_confirm_dlg.as_deref(),
                Some(confirm_target)
            );
            app.dialogs.cell_sheet.hyper_confirm_dlg = None;
        }
        assert!(
            take_test_launched_hyperlinks().is_empty(),
            "non-web external targets must NOT launch before user confirmation"
        );

        // 5. Render the confirmation dialog (2 frames so egui Window completes initial layout),
        //    verify modal gating & overlay fingerprint update, and confirm full raw target is shown.
        assert!(!app.has_any_non_grid_overlay());
        let fp_closed = app.overlay_state_fingerprint();
        let unc_doc = r"\\fileserver\finance\q1_summary.xlsx";
        let link = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: unc_doc.into(),
            ..Default::default()
        };
        open_hyperlink(&mut *app, &link);
        assert_eq!(
            app.dialogs.cell_sheet.hyper_confirm_dlg.as_deref(),
            Some(unc_doc)
        );
        assert!(
            app.has_any_non_grid_overlay(),
            "hyper_confirm_dlg must register in SheetApp::has_any_non_grid_overlay()"
        );
        assert_ne!(
            app.overlay_state_fingerprint(),
            fp_closed,
            "hyper_confirm_dlg must change overlay_state_fingerprint for immediate redraw"
        );
        let run_dlg_frame = |app: &mut crate::SheetApp| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ctx| hyperlink_dialog(app, ctx),
            )
        };
        let _ = run_dlg_frame(&mut app);
        let out = run_dlg_frame(&mut app);
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_texts(std::slice::from_ref(&clipped.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(
            joined.contains(unc_doc),
            "confirmation dialog must display full raw target `{unc_doc}`, got:\n{joined}"
        );
        assert!(take_test_launched_hyperlinks().is_empty());
    }

    fn click_link_button(ctx: &egui::Context, app: &mut crate::SheetApp, label: &str) {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5));
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let run = |app: &mut crate::SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 768.0),
                )),
                events,
                ..Default::default()
            };
            let out = ctx.run(raw, |c| hyperlink_dialog(app, c));
            let mut seen = Vec::new();
            out.shapes.iter().for_each(|s| walk(&s.shape, &mut seen));
            seen
        };
        let _ = run(app, vec![]);
        let seen = run(app, vec![]);
        let pos = seen
            .iter()
            .rfind(|(t, _)| t == label)
            .unwrap_or_else(|| panic!("button `{label}` not found in {seen:?}"))
            .1;
        let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }

    #[test]
    fn hyperlink_dialog_preserves_formula_and_number_across_history_and_xlsx() {
        use sheetcore::{Cell, Value};
        let env = crate::test_env::TestEnv::new("link-authored-cell");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(6.0), formula: Some("=A1*2".into()) });
        app.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Empty, formula: Some("=SUM(A1:B1)".into()) });
        for col in 0..=1 {
            app.sel = (0, col);
            app.sel_end = app.sel;
            let before = app.wb.sheet(0).authored_input(0, col).unwrap().into_owned();
            let depth = app.undo.depth().0;
            open_hyperlink_dialog(&mut *app);
            app.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields.0 = "https://example.com".into();
            click_link_button(&ctx, &mut app, crate::i18n::pick("确定", "OK"));
            assert_eq!(app.wb.sheet(0).authored_input(0, col).as_deref(), Some(&before));
            assert_eq!(app.undo.depth().0, depth + 1);
            app.do_undo(false);
            assert!(!app.wb.sheet(0).hyperlinks.contains_key(&(0, col)));
            app.do_undo(true);
            assert!(app.wb.sheet(0).hyperlinks.contains_key(&(0, col)));
        }
        let path = env.path("links.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        sheetcore::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 2), Value::Number(9.0));
        assert!(wb.sheet(0).get(0, 1).unwrap().formula.is_some());
        assert_eq!(wb.sheet(0).hyperlinks.len(), 2);

        open_hyperlink_dialog(&mut *app);
        app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("changed".into()), formula: None });
        let depth = app.undo.depth();
        click_link_button(&ctx, &mut app, crate::i18n::pick("确定", "OK"));
        assert_eq!(app.wb.display_cell(0, 0, 1), "changed");
        assert_eq!(app.undo.depth(), depth);
    }

    #[test]
    fn sheet_view_tracks_original_sheet_and_refuses_reused_ordinal_or_name() {
        let _env = crate::test_env::TestEnv::new("sheet-view-identity");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(sheetcore::Sheet::new("Budget"));
        app.wb.sheets[1].freeze = Some((1, 2));
        let view = view_capture(&app.wb, 1, 1.25, (2, 3), "saved");
        app.doc.analysis.views.push(view);
        app.wb.sheets.swap(0, 1);
        app.wb.sheets[0].name = "Renamed".into();
        app.wb.sheets[0].freeze = None;
        view_apply(&mut *app, 0);
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheets[0].freeze, Some((1, 2)));
        app.wb.sheets[0] = sheetcore::Sheet::new("Budget");
        let depth = app.undo.depth();
        view_apply(&mut *app, 0);
        assert_eq!(app.undo.depth(), depth);
        assert!(app.wb.sheets.iter().all(|s| s.freeze.is_none()));
    }

    #[test]
    fn h11_hyperlink_perm_and_m3_internal_jump_guards() {
        let _env = crate::test_env::TestEnv::new("h11-hyperlink-and-m3");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set_style(0, 0, unlocked_sid); // A1 unlocked
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.perms.insert_links = false;
            prot.perms.select_locked = false;
            sh.protection = Some(prot);
        }
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.wb.dirty = false;

        let click_btn = |app: &mut crate::SheetApp, label: &str| click_link_button(&ctx, app, label);
        let ok_lbl = crate::i18n::pick("确定", "OK");
        let rm_lbl = crate::i18n::pick("移除链接", "Remove Link");

        // 1) Insert hyperlink blocked when InsertHyperlinks == false even on unlocked cell!
        open_hyperlink_dialog(&mut *app);
        app.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields =
            ("https://example.com".into(), "Example".into(), String::new());
        click_btn(&mut app, ok_lbl);
        assert!(app.wb.sheet(0).hyperlinks.is_empty());
        assert!(!app.wb.dirty);

        // 2) Pre-existing hyperlink on unlocked A1: both dialog remove & clear_hyperlinks_in_sel blocked!
        app.wb.sheet_mut(0).hyperlinks.insert(
            (0, 0),
            sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: "https://example.com".into(),
                ..Default::default()
            },
        );
        open_hyperlink_dialog(&mut *app);
        app.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields =
            ("https://example.com".into(), "Example".into(), String::new());
        click_btn(&mut app, rm_lbl);
        assert!(app.wb.sheet(0).hyperlinks.contains_key(&(0, 0)));

        app.clear_hyperlinks_in_sel();
        assert!(app.wb.sheet(0).hyperlinks.contains_key(&(0, 0)));

        // 3) Enabling InsertHyperlinks allows insert and clear_hyperlinks_in_sel!
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.insert_links = true;
        app.clear_hyperlinks_in_sel();
        assert!(app.wb.sheet(0).hyperlinks.is_empty());

        open_hyperlink_dialog(&mut *app);
        app.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields =
            ("https://example.com".into(), "Example".into(), String::new());
        click_btn(&mut app, ok_lbl);
        assert!(app.wb.sheet(0).hyperlinks.contains_key(&(0, 0)));

        // 4) M3: open_hyperlink & view_apply must not jump into locked cell A2 when select_locked == false.
        let internal_link = sheetcore::hyperlinks::Hyperlink {
            external: false,
            location: "A2".into(),
            ..Default::default()
        };
        assert!(!open_hyperlink(&mut *app, &internal_link));
        assert_eq!(app.sel, (0, 0));

        app.doc.analysis.views.push(crate::ui_prefs::SavedView {
            name: "LockedTarget".into(),
            sheet_name: "Sheet1".into(),
            source_part: None,
            sheet_identity: Some(app.wb.sheet(0).identity),
            zoom: 1.0,
            freeze: None,
            sel: (1, 0), // locked A2
        });
        view_apply(&mut *app, 0);
        assert_eq!(app.sel, (0, 0), "view_apply must not land selection on locked A2");
    }
}

#[cfg(test)]
#[path = "m4x_11_heights.rs"]
mod m4x_11;
