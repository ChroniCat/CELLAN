//! 功能区回调：状态（getEnabled/getPressed/getLabel/getText/getImage）与命令。
//!
//! 命令体全部落在既有方法上；这里只保留 MS-CUSTOMUI 回调那一层的转发，
//! 不复制业务逻辑。

use eframe::egui;

use super::CtlState;
use crate::chart_ctx_menu::{ChartCtxAction, cartesian_kind, trendline_capable_kind};
use crate::selection_edit::SelectionEdit;
use crate::{cell_name, col_label, ui_prefs, FormatPainter, SheetApp};

/// 内容可改的图表；扩展图表与未建模图种按只读保留，相应开关置灰。
fn editable_chart(c: &sheetcore::charts::Chart) -> bool {
    !c.is_chartex && !matches!(c.kind, sheetcore::charts::ChartKind::Unknown)
}

/// `ChartTheme:<代码>` 对应的配色主题；代码不认识时返回 `None`，不落到默认主题。
pub(super) fn ribbon_chart_theme(action: &str) -> Option<sheetcore::charts::ChartThemeId> {
    let code = action.strip_prefix("ChartTheme:")?;
    sheetcore::charts::ChartThemeId::all().iter().copied().find(|t| t.code() == code)
}

/// Border entries are ordered left, right, top, bottom. None preserves the original edge.
pub(super) fn preset_edges(action: &str, outside: [bool; 4], pen: u8) -> [Option<u8>; 4] {
    let [left, right, top, bottom] = outside;
    let mut edges = [None; 4];
    match action {
        "BorderNone" => return [Some(0); 4],
        "BordersAll" => return [Some(pen); 4],
        "BorderOuter" | "BorderThickOuter" => {
            let style = if action == "BorderThickOuter" { 3 } else { pen };
            return outside.map(|on| on.then_some(style));
        }
        "BorderLeft" => edges[0] = left.then_some(pen),
        "BorderRight" => edges[1] = right.then_some(pen),
        "BorderTop" => edges[2] = top.then_some(pen),
        "BorderBottom" => edges[3] = bottom.then_some(pen),
        "BorderThickBottom" => edges[3] = bottom.then_some(3),
        "BorderDoubleBottom" => edges[3] = bottom.then_some(4),
        "BorderTopBottom" | "BorderTopThickBottom" | "BorderTopDoubleBottom" => {
            edges[2] = top.then_some(pen);
            edges[3] = bottom.then_some(match action {
                "BorderTopThickBottom" => 3,
                "BorderTopDoubleBottom" => 4,
                _ => pen,
            });
        }
        "BorderInsideH" => { edges[2] = (!top).then_some(pen); edges[3] = (!bottom).then_some(pen); }
        "BorderInsideV" => { edges[0] = (!left).then_some(pen); edges[1] = (!right).then_some(pen); }
        _ => {}
    }
    edges
}

fn fmt_label(code: &str) -> String {
    sheetcore::currency::friendly_format_label(code)
}

fn size_text(v: f32) -> String {
    if (v - v.round()).abs() < 0.01 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// Bound whole-row/column captures before allocating the dense source pattern.
fn painter_source_rect(sheet: &sheetcore::Sheet, rect: crate::grid::CellRect) -> Option<crate::grid::CellRect> {
    const MAX_SOURCE_CELLS: u64 = 200_000;
    let (r1, c1, r2, c2) = rect;
    let fits = |r: u32, c: u32| u64::from(r - r1 + 1) * u64::from(c - c1 + 1) <= MAX_SOURCE_CELLS;
    if fits(r2, c2) {
        return Some(rect);
    }

    let mut bottom = sheet.row_styles.spans_in_range(r1, r2).last().map_or(r1, |s| s.end);
    let mut right = sheet.col_styles.spans_in_range(c1, c2).last().map_or(c1, |s| s.end);
    for (t, l, b, r) in sheet.used_bounds().into_iter()
        .chain(sheet.merges.iter().copied())
        .chain(sheet.cf.blocks.iter().flat_map(|block| block.ranges.iter().copied()))
    {
        if t <= r2 && l <= c2 && b >= r1 && r >= c1 {
            bottom = bottom.max(b.min(r2));
            right = right.max(r.min(c2));
        }
    }
    if !fits(bottom, right) {
        return None;
    }
    sheet.styles.visit_rect_style_runs(rect, |col, _, row, _| {
        bottom = bottom.max(row);
        right = right.max(col);
        if fits(bottom, right) {
            std::ops::ControlFlow::Continue(())
        } else {
            std::ops::ControlFlow::Break(())
        }
    });
    fits(bottom, right).then_some((r1, c1, bottom, right))
}

impl SheetApp {
    /// 控件状态：等价于 MS-CUSTOMUI 的 get* 回调（对外入口，借用当前格样式零克隆）。
    pub fn ctl_state(&self, id: &str) -> CtlState {
        self.ctl_state_with_style(id, self.current_style_ref())
    }

    /// 供功能区每帧复用单次读取的 `CellStyle`，避免单帧克隆 40-50 次样式表项。
    pub(crate) fn ctl_state_with_style(
        &self,
        id: &str,
        cur: &sheetcore::style::CellStyle,
    ) -> CtlState {
        let mut st = CtlState::default();
        match id {
            // 按钮的可用性与快捷键共用命令表里的同一个谓词
            // 剪贴板空着时「粘贴」系列灰掉（Excel 行为）；剪切/复制对空单元格也有效，保持可用
            "Paste" | "PasteMenu" | "PasteSpecial" | "PasteSplit" | "PasteDirectItem"
            | "PasteValuesItem" | "PasteValuesVisibleItem" | "PasteValuesVisible"
            | "PasteFormulasItem" | "PasteTransposeItem"
            | "PasteFormatsItem" | "PasteNoBordersItem" | "PasteColWidthsItem"
            | "PasteLinkItem" | "PasteAsPicItem" => {
                st.enabled = match id {
                    "Paste" | "PasteMenu" | "PasteSplit" | "PasteDirectItem" => self.has_pasteable_clip(),
                    _ => self.has_pasteable_cells(),
                };
                if !st.enabled {
                    st.tip = Some("剪贴板里没有可粘贴的内容".into());
                }
            }
            "FormatPainter" => st.checked = self.clipboard.format_painter.is_some(),
            "FmtLockCells" | "ToggleLockCells" => {
                st.checked = cur.locked;
                if self
                    .wb
                    .sheet(self.sheet_idx)
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.sheet)
                {
                    st.enabled = false;
                    st.tip = Some("工作表已受保护，请先撤销保护后再更改单元格锁定状态".into());
                }
            }
            "PivotShowFilterPages" => st.enabled = self.can_show_pivot_filter_pages(),
            "Undo" => st.enabled = self.command_enabled("Undo"),
            "Redo" => st.enabled = self.command_enabled("Redo"),
            "FileSave" | "FileSaveAs" | "FileOpen" | "NewTab" | "FilePrintPreview"
            | "PagePrintPreview" | "ViewPrintPreview" => {
                let action = crate::command::action_for_ctl(id);
                st.enabled = self.command_enabled(action);
                if let Some(hint) = self.disabled_hint(action) {
                    let base = crate::command::by_action(action)
                        .map(|c| c.tip())
                        .unwrap_or_default();
                    st.tip = Some(if base.is_empty() {
                        format!("{hint}。")
                    } else {
                        format!("{base}\n{hint}。")
                    });
                }
            }
            "OpenBackupCenter" => {
                st.checked = self.app.backup_center.open;
            }
            "BackupNow" => {
                st.enabled = !self.app.backup_center.is_busy()
                    && !self.tasks.has_io()
                    && !self.workspace.show_start;
                if !st.enabled {
                    st.tip = Some(
                        crate::i18n::pick(
                            "正在执行备份或文档读写任务，请稍候",
                            "Backup or file task in progress, please wait",
                        )
                        .into(),
                    );
                }
            }
            "Font" => {
                if self.is_inline_rich_editing() {
                    let (ist, mixed) = self.ribbon_font_style_and_mixed();
                    st.text = Some(if mixed.font {
                        String::new()
                    } else if ist.font.is_empty() {
                        "默认".to_string()
                    } else {
                        ist.font
                    });
                } else {
                    st.text = Some(if cur.font.is_empty() {
                        "默认".to_string()
                    } else {
                        cur.font.clone()
                    });
                }
            }
            "FontSize" => {
                if self.is_inline_rich_editing() {
                    let (ist, mixed) = self.ribbon_font_style_and_mixed();
                    st.text = Some(if mixed.size {
                        String::new()
                    } else {
                        size_text(ist.size)
                    });
                } else {
                    st.text = Some(size_text(cur.size));
                }
            }
            "Bold" => {
                st.checked = if self.is_inline_rich_editing() {
                    self.ribbon_font_style_and_mixed().0.bold
                } else {
                    cur.bold
                };
            }
            "Italic" => {
                st.checked = if self.is_inline_rich_editing() {
                    self.ribbon_font_style_and_mixed().0.italic
                } else {
                    cur.italic
                };
            }
            "Underline" => {
                st.checked = if self.is_inline_rich_editing() {
                    self.ribbon_font_style_and_mixed().0.underline
                } else {
                    cur.underline
                };
            }
            "StrikeThrough" => {
                st.checked = if self.is_inline_rich_editing() {
                    self.ribbon_font_style_and_mixed().0.strikethrough
                } else {
                    cur.strikethrough
                };
            }
            "AlignTop" => st.checked = cur.valign == 1,
            "AlignMiddle" => st.checked = cur.valign == 2,
            "AlignBottom" => st.checked = cur.valign == 3,
            "AlignLeft" => st.checked = cur.halign == 1,
            "AlignCenter" => st.checked = cur.halign == 2,
            "AlignRight" => st.checked = cur.halign == 3,
            "WrapText" => st.checked = cur.wrap,
            "MergeCenter" => {
                let (r1, c1, r2, c2) = self.sel_rect();
                let m = self.merge_at_fast(r1, c1);
                st.checked = m == Some((r1, c1, r2, c2)) || (r1 == r2 && c1 == c2 && m.is_some());
                st.enabled = !self.is_edit_blocked();
            }
            "MergeCenterItem" => {
                let (r1, c1, r2, c2) = self.sel_rect();
                let m = self.merge_at_fast(r1, c1);
                st.checked = m == Some((r1, c1, r2, c2)) || (r1 == r2 && c1 == c2 && m.is_some());
                st.enabled = (st.checked || !(r1 == r2 && c1 == c2)) && !self.is_edit_blocked();
                if !st.enabled && r1 == r2 && c1 == c2 {
                    st.tip = Some("请选择两个以上单元格再合并".into());
                }
            }
            "MergeCellsItem" | "MergeCells" => {
                st.enabled = self.can_merge_selection() && !self.is_edit_blocked();
                if !st.enabled {
                    st.tip = Some("请选择两个以上未整块合并的单元格".into());
                }
            }
            "UnmergeCellsItem" | "UnmergeCells" => {
                st.enabled = self.selection_has_merge() && !self.is_edit_blocked();
                if !st.enabled {
                    st.tip = Some("所选区域没有合并单元格".into());
                }
            }
            "InsertComment" | "NewComment" => {
                st.enabled = !self.is_edit_blocked();
            }
            "ClearCommentsItem" | "ClearComments" => {
                st.enabled = self.selection_has_comment() && !self.is_edit_blocked();
                if !st.enabled {
                    st.tip = Some("所选区域没有批注".into());
                }
            }
            "PrevComment" | "NextComment" | "SelectComments" => {
                let sh = self.wb.sheet(self.sheet_idx);
                st.enabled = !sh.notes.is_empty() || !sh.threads.is_empty();
                if !st.enabled {
                    st.tip = Some("当前工作表没有批注".into());
                }
            }
            "ShowShowCommentBtn" | "ShowComment" => {
                let sh = self.wb.sheet(self.sheet_idx);
                st.enabled = !sh.notes.is_empty() || !sh.threads.is_empty();
                if !st.enabled {
                    st.tip = Some("当前工作表没有批注".into());
                } else {
                    let (ar, ac) = self.note_anchor(self.sel.0, self.sel.1);
                    let key = sheetcore::model::CellRef::new(ar, ac);
                    st.checked = (self.app.show_all_comments
                        && !self.doc.comments.hidden_in_show_all.contains(&(sh.identity, key)))
                        || self.doc.comments.pinned_comments.contains(&(sh.identity, key));
                    st.tip = Some(if st.checked {
                        "当前批注已固定显示：再点一次取消固定".into()
                    } else {
                        "固定常显当前单元格批注（若当前格无批注则定位并固定第一条）".into()
                    });
                }
            }
            "FillColor" => {
                let f = self.clipboard.last_fill_color;
                st.swatch = Some(egui::Color32::from_rgb(f[0], f[1], f[2]));
            }
            "FontColor" => {
                let c = self.clipboard.last_font_color;
                st.swatch = Some(egui::Color32::from_rgb(c[0], c[1], c[2]));
            }
            "NumberFormat" => st.text = Some(fmt_label(&cur.format)),
            "PrintGridlines" | "PrintGridlinesToggle" | "PrintPrintGridlines" => {
                st.checked = self.wb.sheet(self.sheet_idx).page.gridlines;
            }
            "PrintHeadings" | "PrintHeadingsToggle" => {
                st.checked = self.wb.sheet(self.sheet_idx).page.headings;
            }
            "ShowGridlines" | "ViewGridlines" => st.checked = self.doc.view.show_gridlines,
            "ShowHeadings" | "ViewHeadings" => st.checked = self.doc.view.show_headings,
            "ShowFormulaBar" => st.checked = self.app.show_formula_bar,
            "TextSpill" => st.checked = self.app.text_spill,
            "ToggleGridWatermark" => st.checked = self.app.prefs.grid_watermark,
            "ShowFormulas" => st.checked = self.doc.view.show_formulas,
            "ShowAllComments" => st.checked = self.app.show_all_comments,
            "CommentsPanel" => {
                st.checked =
                    self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Comments);
            }
            "ExportCommentsSheet" => {
                let has_any = self
                    .wb
                    .sheets
                    .iter()
                    .any(|s| !s.notes.is_empty() || !s.threads.is_empty());
                st.enabled = has_any;
                if !has_any {
                    st.tip = Some("当前工作簿没有批注可导出".into());
                }
            }
            "DataFilter" | "SortFilter" | "SortFilterToggle" => {
                st.checked = matches!(
                    crate::structural_ops::filter_toggle_target(self.wb.sheet(self.sheet_idx), self.sel, self.sel_rect()),
                    crate::structural_ops::FilterToggleTarget::Disable(_)
                );
                if st.checked {
                    st.tip = Some("筛选已启用：再点一次取消".into());
                }
            }
            "FilterClear" | "SortFilterClear" => {
                st.enabled = self.selected_filter().is_some_and(|f| f.has_any_active())
                    || self.has_in_place_advanced_filter_cached();
            }
            "FilterReapply" | "SortFilterReapply" => {
                st.enabled = self.selected_filter().is_some_and(|f| f.has_any_active());
            }
            "FreezeTopRow" => st.checked = self.wb.sheet(self.sheet_idx).freeze == Some((1, 0)),
            "FreezeFirstColumn" => {
                st.checked = self.wb.sheet(self.sheet_idx).freeze == Some((0, 1))
            }
            "CompareSync" => st.checked = self.doc.compare.compare_sync,
            "NormalView" => st.checked = self.doc.view.view_mode == 0,
            "PageLayoutView" => st.checked = self.doc.view.view_mode == 1,
            "PageBreakPreview" => st.checked = self.doc.view.view_mode == 2,
            "ToggleSpotlight" => {
                st.checked = self.app.prefs.spotlight;
                if let Some([r, g, b]) = self.app.prefs.spotlight_color {
                    st.swatch = Some(egui::Color32::from_rgb(r, g, b));
                }
            }
            "SpotlightModeCrosshair" => {
                st.checked = self.app.prefs.spotlight
                    && self.app.prefs.spotlight_mode == crate::spotlight::SpotlightMode::Crosshair as u8;
            }
            "SpotlightModeRows" => {
                st.checked = self.app.prefs.spotlight
                    && self.app.prefs.spotlight_mode == crate::spotlight::SpotlightMode::Rows as u8;
            }
            "SpotlightModeCols" => {
                st.checked = self.app.prefs.spotlight
                    && self.app.prefs.spotlight_mode == crate::spotlight::SpotlightMode::Cols as u8;
            }
            "SplitPanes" | "ViewSplitPanes" => st.checked = self.doc.view.split_panes.is_some(),
            "TableTotals" => {
                if let Some(t) = self.table_at_sel() {
                    st.checked = t.totals_row;
                }
            }
            "ProtectSheet" => {
                let on = self.wb.sheet(self.sheet_idx).protection.is_some();
                st.label = Some(if on { "撤销保护" } else { "保护工作表" }.into());
            }
            "FileShare" | "ReviewShare" | "JoinAddress" | "RoomPassword" | "JoinRoom"
            | "AutoShare" | "AutoAutoShare" => {
                st.visible = self.net.is_none();
                if id == "AutoShare" || id == "AutoAutoShare" {
                    st.checked = self.doc.collab.auto_share;
                }
            }
            "FileOnlinePeers" | "ReviewOnlinePeers" => {
                use crate::members_ui::ShareState;
                let state = self.share_state();
                st.visible = state.is_some();
                st.label = state.map(|s| match s {
                    ShareState::Live => format!("{} {}", crate::i18n::pick("在线", "Online"), self.doc.collab.peers_list.len().max(1)),
                    ShareState::Lost => crate::i18n::pick("已断开", "Offline").into(),
                    ShareState::Connecting => crate::i18n::pick("连接中", "Joining").into(),
                    ShareState::TakingOver => crate::i18n::pick("接任中", "Checking").into(),
                });
                if let Some(s) = state.filter(|s| *s != ShareState::Live) {
                    st.tip = Some(s.message().into());
                }
            }
            "PromoteHost" => st.visible = self.can_take_over_room(),
            "PaperSize" => {
                let page = &self.wb.sheet(self.sheet_idx).page;
                st.label = Some(format!("纸张：{}", page.paper_label()));
                st.tip = Some(format!("当前纸张 {}，点击打开页面设置选择纸张大小", page.paper_label()));
            }
            "PageMargins" => {
                let m = self.wb.sheet(self.sheet_idx).page.margins;
                let approx = |a: f32, b: f32| (a - b).abs() < 0.02;
                let kind = if approx(m[0], 0.7)
                    && approx(m[1], 0.7)
                    && approx(m[2], 0.75)
                    && approx(m[3], 0.75)
                {
                    "常规"
                } else if approx(m[0], 0.25)
                    && approx(m[1], 0.25)
                    && approx(m[2], 0.75)
                    && approx(m[3], 0.75)
                {
                    "窄"
                } else if approx(m[0], 1.0)
                    && approx(m[1], 1.0)
                    && approx(m[2], 1.0)
                    && approx(m[3], 1.0)
                {
                    "宽"
                } else {
                    "自定义"
                };
                st.label = Some(format!("页边距：{kind}"));
                st.tip = Some(format!("当前{kind}页边距，点击打开页面设置调整"));
            }
            "PageOrientation" => {
                let page = &self.wb.sheet(self.sheet_idx).page;
                st.tip = Some(if page.landscape {
                    "当前横向，点击打开页面设置调整方向".into()
                } else {
                    "当前纵向，点击打开页面设置调整方向".into()
                });
            }
            "FitToWidth" => {
                let p = &self.wb.sheet(self.sheet_idx).page;
                st.text = Some(if p.fit_width == 0 {
                    "自动".into()
                } else {
                    format!("{} 页", p.fit_width)
                });
            }
            "FitToHeight" => {
                let p = &self.wb.sheet(self.sheet_idx).page;
                st.text = Some(if p.fit_height == 0 {
                    "自动".into()
                } else {
                    format!("{} 页", p.fit_height)
                });
            }
            "PageScale" => {
                let sh = self.wb.sheet(self.sheet_idx);
                let p = &sh.page;
                let pct = if p.fit_to_page {
                    let key = crate::PageScaleCacheKey {
                        sheet_identity: sh.identity,
                        cell_rev: crate::grid::page_geometry_bounds_fingerprint(sh),
                        rows_rev: sh.rows.revision(),
                        cols_rev: sh.cols.revision(),
                        hidden_rows_rev: sh.hidden_rows.revision(),
                        hidden_rows_user_rev: sh.hidden_rows_user.revision(),
                        hidden_cols_rev: sh.hidden_cols.revision(),
                        landscape: p.landscape,
                        paper: p.paper,
                        fit_width: p.fit_width,
                        fit_height: p.fit_height,
                        margins_bits: [
                            p.margins[0].to_bits(),
                            p.margins[1].to_bits(),
                            p.margins[2].to_bits(),
                            p.margins[3].to_bits(),
                        ],
                        print_area: p.print_area,
                    };
                    let cached = self
                        .caches.page_scale_cache
                        .borrow()
                        .as_ref()
                        .and_then(|(k, v)| (*k == key).then_some(*v));
                    if let Some(v) = cached {
                        v
                    } else {
                        let v = (p.scale_factor(sh) * 100.0).round() as i32;
                        *self.caches.page_scale_cache.borrow_mut() = Some((key, v));
                        v
                    }
                } else {
                    p.scale as i32
                };
                st.text = Some(format!("{pct}%"));
                st.enabled = !p.fit_to_page;
            }
            "ZoomLevel" | "ZoomPercent" => {
                st.text = Some(format!("{:.0}%", self.doc.view.zoom * 100.0))
            }
            "ToggleFileTree" => {
                st.label = Some(
                    if self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Files) {
                        "隐藏文件列表".into()
                    } else {
                        "显示文件列表".into()
                    },
                )
            }
            "InsertWorkbookLinks" | "DataWorkbookLinks" => {
                let n = self.wb.links.len();
                if n > 0 {
                    // 插入页与“超链接”相邻，须写明是外部链接
                    let name = if id == "InsertWorkbookLinks" { "外部链接" } else { "链接" };
                    st.label = Some(format!("{name} {n}"));
                }
            }
            "AreaLabel" => {
                let (r1, c1, r2, c2) = self.sel_rect();
                st.text = Some(format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2)));
            }
            "ChartTitle" => {
                if let Some(ch) = self.chart_at_sel() {
                    st.text = Some(if ch.title.is_empty() {
                        ch.kind.label().to_string()
                    } else {
                        ch.title.clone()
                    });
                } else {
                    st.visible = false;
                }
            }
            "ChartMeta" => {
                if let Some(ch) = self.chart_at_sel() {
                    st.text = Some(format!(
                        "{} · {} · {} 系列",
                        ch.kind.label(),
                        ch.style.theme.label(),
                        ch.series.len()
                    ));
                } else {
                    st.visible = false;
                }
            }
            "ChartStudioToggle" => {
                st.checked = self
                    .is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ChartStudio)
                    && self.chart_at_sel().is_some();
            }
            "ChartFilter" => {
                let ch = self.chart_at_sel();
                let pop_open = self
                    .chart_studio
                    .active_popover
                    .as_ref()
                    .is_some_and(|p| p.kind() == crate::chart_view::ChartSidePopoverKind::Filter);
                st.checked = pop_open || ch.is_some_and(sheetcore::charts::Chart::has_any_filter);
                st.enabled = ch.is_some_and(|c| {
                    !c.is_chartex && !matches!(c.kind, sheetcore::charts::ChartKind::Unknown)
                });
            }
            "ChartToggleLabels" => {
                let ch = self.chart_at_sel();
                st.checked =
                    ch.is_some_and(sheetcore::chart_engine::chart_has_visible_data_labels);
                st.enabled = ch.is_some_and(|c| {
                    if c.is_chartex || matches!(c.kind, sheetcore::charts::ChartKind::Unknown) {
                        return false;
                    }
                    let caps = sheetcore::chart_engine::chart_label_capabilities(c);
                    caps.supports_value
                        || caps.supports_category
                        || caps.supports_series
                        || caps.supports_percent
                });
            }
            "ChartToggleTrendline" => {
                let ch = self.chart_at_sel();
                st.checked =
                    ch.is_some_and(|c| c.series.iter().any(|s| !s.trendlines.is_empty()));
                st.enabled = ch.is_some_and(|c| {
                    editable_chart(c) && trendline_capable_kind(c.kind) && !c.series.is_empty()
                });
            }
            "ChartTypeMenu" | "ChartThemeMenu" => {
                st.enabled = self.chart_at_sel().is_some_and(editable_chart);
            }
            "ChartToggleTitle" => {
                let ch = self.chart_at_sel();
                st.checked = ch.is_some_and(|c| !c.title.is_empty());
                st.enabled = ch.is_some_and(editable_chart);
            }
            "ChartToggleLegend" => {
                let ch = self.chart_at_sel();
                st.checked = ch.is_some_and(|c| c.legend);
                st.enabled = ch.is_some_and(editable_chart);
            }
            "ChartToggleGridlines" => {
                let ch = self.chart_at_sel().filter(|c| cartesian_kind(c.kind));
                st.checked = ch.is_some_and(|c| c.y_axis.show_major_grid);
                st.enabled = ch.is_some_and(editable_chart);
            }
            a if a.starts_with("ChartKind:") => {
                st.checked = self
                    .chart_at_sel()
                    .is_some_and(|c| a.strip_prefix("ChartKind:") == Some(c.kind.ext_code()));
            }
            a if a.starts_with("ChartTheme:") => {
                st.checked = self
                    .chart_at_sel()
                    .is_some_and(|c| ribbon_chart_theme(a) == Some(c.style.theme));
            }
            "ChartToggleFitToCells" => {
                let ch = self.chart_at_sel();
                st.checked = ch.is_some_and(|c| c.placement.is_cell_fit());
                st.enabled = ch.is_some();
            }
            "SparkTypeLine" => {
                if let Some(sp) = self.spark_at_sel() {
                    st.checked = sp.kind == sheetcore::sparkline::SparkKind::Line;
                }
            }
            "SparkTypeColumn" => {
                if let Some(sp) = self.spark_at_sel() {
                    st.checked = sp.kind == sheetcore::sparkline::SparkKind::Column;
                }
            }
            "SparkTypeWinLoss" => {
                if let Some(sp) = self.spark_at_sel() {
                    st.checked = sp.kind == sheetcore::sparkline::SparkKind::WinLoss;
                }
            }
            "SparkMarkers" => st.checked = self.spark_at_sel().map(|s| s.markers).unwrap_or(false),
            "SparkHigh" => st.checked = self.spark_at_sel().map(|s| s.high).unwrap_or(false),
            "SparkLow" => st.checked = self.spark_at_sel().map(|s| s.low).unwrap_or(false),
            "SparkFirst" => st.checked = self.spark_at_sel().map(|s| s.first).unwrap_or(false),
            "SparkLast" => st.checked = self.spark_at_sel().map(|s| s.last).unwrap_or(false),
            "SparkNegative" => {
                st.checked = self.spark_at_sel().map(|s| s.negative).unwrap_or(false)
            }
            "SparkAxis" => st.checked = self.spark_at_sel().map(|s| s.axis).unwrap_or(false),
            // 批量操作按可处理的对象启用，编辑文字只作用于主选形状。
            "EditTextBox" | "DrawEditText" => {
                st.enabled = self.shape_at_sel().is_some_and(|tb| tb.capabilities().supports_text);
            }
            "DrawShapeFillMenu" | "DrawFillNone" => {
                st.enabled = self.tb_selected_supporting(|c| c.supports_fill).is_some();
            }
            "DrawArrowNone" | "DrawArrowTail" | "DrawArrowBoth" | "DrawArrowStealth"
            | "DrawArrowOval" => {
                st.enabled = self.tb_selected_supporting(|c| c.supports_arrows).is_some();
            }
            "DrawRotateMenu" => {
                // 线条的方向由端点翻转决定，仍可水平/垂直翻转。
                st.enabled = self.shape_at_sel().is_some();
                if st.enabled && self.tb_selected_supporting(|c| c.supports_rotation).is_none() {
                    st.label = Some(crate::i18n::pick("翻转", "Flip").into());
                    st.tip = Some(crate::i18n::pick("水平或垂直翻转", "Flip horizontally or vertically").into());
                }
            }
            "DrawRotCw" | "DrawRotCcw" | "DrawRotReset" => {
                st.enabled = self.tb_selected_supporting(|c| c.supports_rotation).is_some();
            }
            "DrawResetAdj" => {
                st.enabled = self.tb_selected_supporting(|c| c.supports_adj1 || c.supports_adj2).is_some();
            }
            "DrawTextColorMenu" | "DrawTxtColBlack" | "DrawTextSizeUp" | "DrawTextSizeDown"
            | "DrawAlignHMenu" | "DrawAlignHL" | "DrawAlignHC" | "DrawAlignHR"
            | "DrawAlignVMenu" | "DrawAlignVT" | "DrawAlignVM" | "DrawAlignVB"
            | "DrawTextBold" | "DrawTextItalic" | "DrawTextUnderline" | "DrawTextWrap" => {
                let tb = self.tb_selected_supporting(|c| c.supports_text);
                st.enabled = tb.is_some();
                st.checked = tb.is_some_and(|tb| match id {
                    "DrawTextBold" => tb.bold,
                    "DrawTextItalic" => tb.italic,
                    "DrawTextUnderline" => tb.underline,
                    "DrawTextWrap" => tb.wrap,
                    _ => false,
                });
            }
            "DeleteTextBox" | "DrawChangeShapeMenu" | "DrawShapeStylesMenu" | "DrawShapeOutlineMenu"
            | "DrawBringFront" | "DrawBringForward" | "DrawSendBackward" | "DrawSendBack"
            | "DrawAlignMenu" | "DrawRotFlipH" | "DrawRotFlipV" | "DrawDuplicate" | "DrawDelete" => {
                st.enabled = self.shape_at_sel().is_some();
            }
            "DrawLockMode" => {
                st.checked = self.interaction.tb_lock_draw_mode;
            }
            "DrawFormatPanel" => {
                st.enabled = self.shape_at_sel().is_some();
                st.checked = self
                    .is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ShapeStudio)
                    && self.shape_at_sel().is_some();
            }
            "DrawShapeShadow" => {
                let tb = self.shape_at_sel();
                st.enabled = tb.is_some();
                st.checked = tb.is_some_and(|t| t.shadow);
            }
            "DrawShapeMeta" => {
                let cnt = self.tb_selected_indices().len();
                if let Some(tb) = self.shape_at_sel() {
                    st.text = Some(if cnt > 1 {
                        format!("已选 {cnt} 个形状")
                    } else {
                        tb.kind.label().to_string()
                    });
                } else {
                    st.visible = false;
                }
            }
            "DrawShapeSize" => {
                if let Some(tb) = self.shape_at_sel() {
                    let sh = self.wb.sheet(self.sheet_idx);
                    let (_, _, w, h) = tb.rect_px(&sh.cols, &sh.rows);
                    st.text = Some(format!("{:.0}×{:.0}px · {:.0}°", w, h, tb.rot_deg));
                } else {
                    st.visible = false;
                }
            }
            "InsertSlicer" => st.enabled = self.active_pivot().is_some() || self.external_pivot_at(self.sel).is_some(),
            "PivotName" => {
                if let Some(p) = self.active_pivot() {
                    st.text = Some(format!("名称：{}", p.name));
                } else if let Some(ep) = self.external_pivot_at(self.sel) {
                    st.text = Some(format!("名称：{}（外部）", ep.name));
                } else {
                    st.visible = false;
                }
            }
            "PivotSourceRange" => {
                if let Some(p) = self.active_pivot() {
                    st.text = Some(format!(
                        "源 {}!{}:{}",
                        p.source_sheet,
                        cell_name(p.spec.source.0, p.spec.source.1),
                        cell_name(p.spec.source.2, p.spec.source.3)
                    ));
                } else if let Some(ep) = self.external_pivot_at(self.sel) {
                    let src = if ep.cache.connection_name.is_empty() {
                        "工作簿数据模型 / 外部数据源"
                    } else {
                        ep.cache.connection_name.as_str()
                    };
                    st.text = Some(format!("源 {src}"));
                } else {
                    st.visible = false;
                }
            }
            "PivotFieldList" => {
                st.checked =
                    self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::PivotFields);
            }
            "PivotToggleGenerateGetPivotData" => {
                st.checked = self.app.prefs.generate_getpivotdata;
            }
            "PivotToggleDrillButtons" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.show_drill);
            }
            "PivotToggleFieldHeaders" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.show_headers);
            }
            "PivotShowRowHeaders" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.show_row_headers);
            }
            "PivotShowColHeaders" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.show_col_headers);
            }
            "PivotToggleAutoRefresh" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.auto_refresh);
            }
            "PivotToggleChartFieldButtons" => {
                st.checked = !self.pivot_ui.hide_chart_field_buttons;
            }
            "PivotToggleDataBars" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.show_data_bars);
            }
            "PivotToggleOutliers" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.highlight_outliers);
            }
            "PivotBlankLines" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.row_ext.iter().any(|f| f.blank_line));
            }
            "PivotRepeatLabels" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.repeat_labels);
            }
            "PivotBandedRows" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.banded_rows);
            }
            "PivotBandedCols" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.banded_cols);
            }
            "PivotLayoutCompact" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.report_layout == sheetcore::pivot_engine::ReportLayout::Compact);
            }
            "PivotLayoutOutline" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.report_layout == sheetcore::pivot_engine::ReportLayout::Outline);
            }
            "PivotLayoutTabular" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.report_layout == sheetcore::pivot_engine::ReportLayout::Tabular);
            }
            "PivotSubtotalsOff" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.subtotal_pos == sheetcore::pivot_engine::SubtotalPos::Off);
            }
            "PivotSubtotalsTop" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.subtotal_pos == sheetcore::pivot_engine::SubtotalPos::Top);
            }
            "PivotSubtotalsBottom" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.subtotal_pos == sheetcore::pivot_engine::SubtotalPos::Bottom);
            }
            "PivotGrandBoth" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.row_grand_totals && p.options.col_grand_totals);
            }
            "PivotGrandRow" => {
                st.checked = self.active_pivot().is_some_and(|p| p.options.row_grand_totals && !p.options.col_grand_totals);
            }
            "PivotGrandCol" => {
                st.checked = self.active_pivot().is_some_and(|p| !p.options.row_grand_totals && p.options.col_grand_totals);
            }
            "PivotGrandOff" => {
                st.checked = self.active_pivot().is_some_and(|p| !p.options.row_grand_totals && !p.options.col_grand_totals);
            }
            "PivotStyleBlue" => {
                let th = sheetcore::pivot_engine::PivotStyleTheme::Blue;
                let bg = th.palette().header_bg;
                st.swatch = Some(egui::Color32::from_rgb(bg[0], bg[1], bg[2]));
                st.checked = self.active_pivot().is_some_and(|p| p.options.style_theme == th);
            }
            "PivotStyleGreen" => {
                let th = sheetcore::pivot_engine::PivotStyleTheme::Green;
                let bg = th.palette().header_bg;
                st.swatch = Some(egui::Color32::from_rgb(bg[0], bg[1], bg[2]));
                st.checked = self.active_pivot().is_some_and(|p| p.options.style_theme == th);
            }
            "PivotStyleSlate" => {
                let th = sheetcore::pivot_engine::PivotStyleTheme::Slate;
                let bg = th.palette().header_bg;
                st.swatch = Some(egui::Color32::from_rgb(bg[0], bg[1], bg[2]));
                st.checked = self.active_pivot().is_some_and(|p| p.options.style_theme == th);
            }
            "PivotStyleAmber" => {
                let th = sheetcore::pivot_engine::PivotStyleTheme::Amber;
                let bg = th.palette().header_bg;
                st.swatch = Some(egui::Color32::from_rgb(bg[0], bg[1], bg[2]));
                st.checked = self.active_pivot().is_some_and(|p| p.options.style_theme == th);
            }
            "PivotStyleDark" => {
                let th = sheetcore::pivot_engine::PivotStyleTheme::Dark;
                let bg = th.palette().header_bg;
                st.swatch = Some(egui::Color32::from_rgb(bg[0], bg[1], bg[2]));
                st.checked = self.active_pivot().is_some_and(|p| p.options.style_theme == th);
            }
            "PivotStyleMinimal" => {
                let th = sheetcore::pivot_engine::PivotStyleTheme::Minimal;
                let bg = th.palette().border;
                st.swatch = Some(egui::Color32::from_rgb(bg[0], bg[1], bg[2]));
                st.checked = self.active_pivot().is_some_and(|p| p.options.style_theme == th);
            }
            "TableName" => {
                if let Some(t) = self.table_at_sel() {
                    st.text = Some(format!("表名：{}", t.display));
                } else {
                    st.visible = false;
                }
            }
            "TableRange" => {
                if let Some(t) = self.table_at_sel() {
                    st.text = Some(format!(
                        "区域 {}:{}",
                        cell_name(t.range.0, t.range.1),
                        cell_name(t.range.2, t.range.3)
                    ));
                } else {
                    st.visible = false;
                }
            }
            "TableStyleChip" => {
                if let Some(t) = self.table_at_sel() {
                    st.text = Some(t.style_name.clone());
                } else {
                    st.visible = false;
                }
            }
            _ => {}
        }
        if (id.starts_with("Pivot") || matches!(id, "RefreshPivot" | "InsertSlicer"))
            && let Some(reason) = self.pivot_chart_command_disabled_reason(
                if id == "RefreshPivot" { "PivotRefresh" } else { id },
            )
        {
            st.enabled = false;
            st.tip = Some(reason.into());
        }
        if crate::debug_flags::ribbon_state_matches(id) {
            eprintln!("[ribbon] 状态 {id} → {st:?}");
        }
        st
    }

    /// 命令分发：XML 的 onAction → 既有实现。
    pub fn ribbon_action(&mut self, action: &str, ctx: &egui::Context) {
        // UI-22.1：功能区点按与命令搜索共用同一份使用频率
        crate::cmdusage::touch(action);
        self.app.unhandled_action = None;
        // 登记过的应用级命令（保存/另存为/打开/新建/打印/撤销/重做）只有一份实现，
        // 快捷键与菜单点击都落到这里。
        if self.command_exec(action, ctx) {
            return;
        }
        // Stop before changing a tool, a dialog or the F4 action. Font commands
        // can target an inline rich-text selection and keep their own routing.
        if (action.starts_with("Border")
            || matches!(action,
                "MoreBorders" | "ClearFormat" | "PasteSpecial" | "FormatPainter"
                | "CurrencyStyle" | "PercentStyle" | "CommaStyle" | "IncreaseDecimal"
                | "DecreaseDecimal" | "FilterAdvanced" | "PrintAreaSet" | "PrintAreaClear"
                | "SparkLine" | "SparkColumn" | "SparkWinLoss" | "SparkEdit"
                | "GoalSeek" | "DataTable" | "ScenarioManager" | "NameManager"
                | "Subtotal" | "ForecastSheet" | "Consolidate" | "TextToColumns"
                | "CascadeDropdownWizard" | "DataValidation" | "Hyperlink"
                | "PageBreakInsert" | "PageBreakRemove" | "PageBreakResetAll"))
            && !self.finish_edit_for_selection_command()
        {
            return;
        }
        // 下拉项按前缀带值
        if let Some(code) = action.strip_prefix("fmt:") {
            let code = code.to_string();
            self.apply_style(move |s| s.format = code.clone());
            return;
        }
        if let Some(name) = action.strip_prefix("InsertFn:") {
            let name = name.to_string();
            if self.editing.is_none() {
                self.begin_edit(Some(format!("={name}(")));
            } else {
                self.insert_formula_at_caret(&format!("{name}("));
            }
            return;
        }
        if let Some(v) = action.strip_prefix("zoom:") {
            if let Ok(z) = v.parse::<f32>() {
                self.set_zoom(z);
            }
            return;
        }
        if let Some(v) = action.strip_prefix("fitw:") {
            let n: u16 = v.parse().unwrap_or(0);
            self.set_page(move |p| {
                p.fit_width = n;
                p.fit_to_page = p.fit_width > 0 || p.fit_height > 0;
                if !p.fit_to_page {
                    p.scale = 100;
                }
            });
            return;
        }
        if let Some(v) = action.strip_prefix("fith:") {
            let n: u16 = v.parse().unwrap_or(0);
            self.set_page(move |p| {
                p.fit_height = n;
                p.fit_to_page = p.fit_width > 0 || p.fit_height > 0;
                if !p.fit_to_page {
                    p.scale = 100;
                }
            });
            return;
        }
        if let Some(v) = action.strip_prefix("scale:") {
            let n: u16 = v.parse().unwrap_or(100);
            self.set_page(move |p| {
                p.scale = n;
                p.fit_to_page = false;
                p.fit_width = 0;
                p.fit_height = 0;
            });
            return;
        }

        match action {
            // ---------------------------------------------------- 文件
            "FileOpen" => self.open(),
            "FileSave" => self.save(false),
            "FileSaveAs" => self.save(true),
            "OpenBackupCenter" => self.open_backup_center(None),
            "BackupNow" => self.trigger_manual_backup_now(String::new()),
            "WorkbookSlimmer" => self.open_wb_slimmer_dialog(),
            "PrintPreview" => {
                self.dialogs.page_setup.preview_page = 0;
                self.dialogs.page_setup.print_preview = true;
            }
            "ExportPdf" => self.export_pdf_dialog(),
            "ExportWorkbookPdf" => self.export_workbook_pdf_dialog(),
            "ExportSheetLongImage" => self.open_image_export_dialog(Some(
                crate::image_export::ImageExportMode::SheetLongImage,
            )),
            "ExportSelectionImage" => self.open_image_export_dialog(Some(
                crate::image_export::ImageExportMode::SelectionImage,
            )),
            "CopySelectionAsImage" => self.copy_selection_as_image_quick(),
            "ExportAllPagesImages" => self.open_image_export_dialog(Some(
                crate::image_export::ImageExportMode::BatchPages,
            )),
            "ExportCsv" => self.dialogs.data.csv_export_dlg = Some(crate::CsvExportDlg::default()),
            "Undo" => self.do_undo(false),
            "Redo" => self.do_undo(true),
            "NewTab" => self.open_in_new_tab(std::path::PathBuf::new()),
            "OpenInNewTab" => {
                if let Some(p) = crate::native_dialog::FileDialog::new()
                    .add_filter("Excel 工作簿", &["xlsx", "xlsm", "csv"])
                    .pick_file()
                {
                    self.open_any(p);
                }
            }
            "CloseTab" => {
                let idx = self.workspace.active_tab;
                self.request_close_tab(idx);
            }
            "Share" | "ShowMembers" => self.dialogs.collab_chart_app.members_open = true,
            "PromoteHost" => {
                if self.can_take_over_room() {
                    self.promote_to_host();
                }
            }
            "JoinRoom" => {
                if self.net.is_some() || self.dialogs.collab_chart_app.join_addr.trim().is_empty() {
                    self.dialogs.collab_chart_app.members_open = true;
                } else {
                    self.request_join_shared();
                }
            }
            "CheckUpdate" => self.check_update(),
            "RegisterAssociation" => self.register_file_association(false),
            "SetDefaultApp" => self.register_file_association(true),

            // ---------------------------------------------------- 开始
            "Paste" => self.paste_clipboard(false, None),
            "PasteValues" => self.paste_mode_exec(crate::wps_menus::PasteMode::Values, ctx),
            "PasteValuesVisible" => {
                self.paste_mode_exec(crate::wps_menus::PasteMode::ValuesVisible, ctx)
            }
            "PasteValuesNumFmt" => self.paste_mode_exec(crate::wps_menus::PasteMode::ValuesNumFmt, ctx),
            "PasteValuesSourceFmt" => self.paste_mode_exec(crate::wps_menus::PasteMode::ValuesSourceFmt, ctx),
            "PasteFormulas" => self.paste_mode_exec(crate::wps_menus::PasteMode::Formulas, ctx),
            "PasteFormulasNumFmt" => self.paste_mode_exec(crate::wps_menus::PasteMode::FormulasNumFmt, ctx),
            "PasteFormats" => self.paste_mode_exec(crate::wps_menus::PasteMode::Formats, ctx),
            "PasteNoBorders" => self.paste_mode_exec(crate::wps_menus::PasteMode::NoBorders, ctx),
            "PasteColWidths" => self.paste_mode_exec(crate::wps_menus::PasteMode::ColWidths, ctx),
            "PasteTranspose" => self.paste_mode_exec(crate::wps_menus::PasteMode::Transpose, ctx),
            "PasteLink" => self.paste_mode_exec(crate::wps_menus::PasteMode::Link, ctx),
            "PasteAsPicture" => self.paste_mode_exec(crate::wps_menus::PasteMode::AsPicture, ctx),
            "PasteSpecial" => self.dialogs.cell_sheet.paste_special = true,
            "Cut" => self.clip_copy(true, ctx),
            "Copy" => self.clip_copy(false, ctx),
            "CopyValuesText" => self.copy_values_text_only(ctx),
            "CopyAsPicture" => self.copy_selection_as_picture(ctx),
            "FormatPainter" => {
                let continuous = std::mem::take(&mut self.clipboard.painter_double);
                if let Some(painter) = &mut self.clipboard.format_painter {
                    if continuous {
                        painter.continuous = true;
                        self.status = "格式刷（连续）：点选或拖选目标区域，Esc 结束".into();
                    } else {
                        self.clipboard.format_painter = None;
                        self.status = "格式刷已取消".into();
                    }
                    return;
                }
                let source = self.expand_single_merge_rect(self.sel_rect());
                let Some((r1, c1, r2, c2)) = painter_source_rect(self.wb.sheet(self.sheet_idx), source) else {
                    self.status = "源区域太大（超过 20 万格），请缩小选区后再用格式刷".into();
                    return;
                };
                let mut styles = Vec::with_capacity((r2 - r1 + 1) as usize);
                let mut merges = Vec::new();
                let mut cf_blocks = Vec::new();
                let mut cf_dxfs = Vec::new();
                {
                    let sheet = self.wb.sheet(self.sheet_idx);
                    for r in r1..=r2 {
                        let mut row = Vec::with_capacity((c2 - c1 + 1) as usize);
                        for c in c1..=c2 {
                            row.push(sheet.style_of(r, c));
                        }
                        styles.push(row);
                    }
                    for &(mr1, mc1, mr2, mc2) in sheet.merges.iter() {
                        if mr1 >= r1 && mc1 >= c1 && mr2 <= r2 && mc2 <= c2 {
                            merges.push((mr1 - r1, mc1 - c1, mr2 - r1, mc2 - c1));
                        }
                    }
                    for blk in &sheet.cf.blocks {
                        let mut rel_ranges = Vec::new();
                        let mut first_abs: Option<(u32, u32)> = None;
                        for &(cr1, cc1, cr2, cc2) in &blk.ranges {
                            let ir1 = cr1.max(r1);
                            let ic1 = cc1.max(c1);
                            let ir2 = cr2.min(r2);
                            let ic2 = cc2.min(c2);
                            if ir1 <= ir2 && ic1 <= ic2 {
                                if first_abs.is_none() {
                                    first_abs = Some((ir1, ic1));
                                }
                                rel_ranges.push((ir1 - r1, ic1 - c1, ir2 - r1, ic2 - c1));
                            }
                        }
                        if !rel_ranges.is_empty() {
                            let mut rules = blk.rules.clone();
                            // 将规则内的相对引用归一化到裁剪后首个命中格 (first_abs)，
                            // 以便格式刷贴到任意目标位置时按目标锚点精确平移。
                            if let (Some((orig_ar, orig_ac)), Some((cur_ar, cur_ac))) =
                                (blk.ranges.first().map(|&(a, b, _, _)| (a, b)), first_abs)
                            {
                                let dr = i64::from(cur_ar) - i64::from(orig_ar);
                                let dc = i64::from(cur_ac) - i64::from(orig_ac);
                                if dr != 0 || dc != 0 {
                                    SheetApp::translate_cf_rules(&mut rules, dr, dc, &sheet.name);
                                }
                            }
                            cf_blocks.push(sheetcore::cf::CfBlock {
                                ranges: rel_ranges,
                                rules,
                                pivot: false,
                            });
                        }
                    }
                    if !cf_blocks.is_empty() {
                        cf_dxfs = sheet.cf.dxfs.clone();
                    }
                }
                self.clipboard.border_brush = None;
                self.clipboard.border_brush_start = None;
                self.clear_grid_press();
                self.interaction.cell_move_armed = None;
                self.clipboard.format_painter = Some(FormatPainter {
                    rect: (r1, c1, r2, c2),
                    styles,
                    merges,
                    cf_blocks,
                    cf_dxfs,
                    continuous,
                    wb_epoch: self.workspace.wb_epoch,
                    sheet: self.sheet_idx,
                });
                self.status = if continuous {
                    "格式刷（连续）：选择目标区域，Esc 结束".into()
                } else {
                    "格式刷：点选目标起点，或拖选要套用的区域，Esc 取消".into()
                };
            }
            "GrowFont" | "FontGrow" | "ShrinkFont" | "FontShrink" => {
                let delta = if matches!(action, "GrowFont" | "FontGrow") { 1.0 } else { -1.0 };
                if self.apply_inline_grow_shrink_font(delta) {
                    return;
                }
                let before_id = self.undo.top_undo_id();
                if crate::cell_edit_ops::apply_style_uniform(self, |s| {
                    s.size = crate::cell_edit_ops::stepped_font_size(s.size, delta);
                }) {
                    let after_id = self.undo.top_undo_id();
                    if after_id != before_id {
                        self.sync_sel_rows_for_wrap(true, true, Some(ctx), after_id);
                    }
                }
            }
            "Bold" => {
                if self.apply_inline_toggle_flag(crate::rich_edit::InlineFlag::Bold) {
                    return;
                }
                let v = !self.current_style().bold;
                let before_id = self.undo.top_undo_id();
                if crate::cell_edit_ops::apply_style_uniform(self, move |s| s.bold = v) {
                    let after_id = self.undo.top_undo_id();
                    if after_id != before_id {
                        self.sync_sel_rows_for_wrap(true, true, Some(ctx), after_id);
                    }
                }
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("Bold".into()));
            }
            "Italic" => {
                if self.apply_inline_toggle_flag(crate::rich_edit::InlineFlag::Italic) {
                    return;
                }
                let v = !self.current_style().italic;
                self.apply_style(move |s| s.italic = v);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("Italic".into()));
            }
            "Underline" => {
                if self.apply_inline_toggle_flag(crate::rich_edit::InlineFlag::Underline) {
                    return;
                }
                let v = !self.current_style().underline;
                self.apply_style(move |s| { s.underline = v; s.double_underline = false; s.accounting_underline = false; });
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("Underline".into()));
            }
            "StrikeThrough" => {
                if self.apply_inline_toggle_flag(crate::rich_edit::InlineFlag::StrikeThrough) {
                    return;
                }
                let v = !self.current_style().strikethrough;
                self.apply_style(move |s| s.strikethrough = v);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("StrikeThrough".into()));
            }
            "BordersDefault" => {
                let act = self.clipboard.last_border_action.clone();
                self.ribbon_action(&act, ctx);
            }
            "BordersAll" | "BorderBottom" | "BorderTop" | "BorderLeft" | "BorderRight" | "BorderOuter" | "BorderThickOuter" | "BorderDoubleBottom" | "BorderThickBottom" | "BorderTopBottom" | "BorderTopThickBottom" | "BorderTopDoubleBottom" | "BorderInsideH" | "BorderInsideV" | "BorderNone" => {
                self.clipboard.last_border_action = action.into();
                self.clipboard.border_brush = None;
                self.clipboard.border_brush_start = None;
                let color = self.clipboard.last_border_color;
                let pen = self.clipboard.border_brush_style;
                self.apply_style_rect_edges(|s, edge_flags| {
                    let edges = preset_edges(action, edge_flags, pen);
                    for (edge, style) in s.border.iter_mut().zip(edges) {
                        if let Some(style) = style {
                            *edge = if style == 0 { Default::default() } else { sheetcore::style::Border { style, color } };
                        }
                    }
                    if action == "BorderNone" { s.diagonal = None; }
                });
                self.set_repeat_action(crate::RepeatAction::RibbonCmd(action.into()));
            }
            "BorderDraw" => self.set_border_brush(crate::BorderBrush::Outline),
            "BorderDrawGrid" => self.set_border_brush(crate::BorderBrush::Grid),
            "BorderErase" => self.set_border_brush(crate::BorderBrush::Erase),
            "MoreBorders" => { self.open_format_dialog(); self.dialogs.format.fmt_tab = 3; }
            "FillColor" => self.apply_fill_color(Some(self.clipboard.last_fill_color)),
            "FontColor" => self.apply_font_color(self.clipboard.last_font_color),
            "ClearFormat" => {
                self.clear_formats();
                self.set_repeat_action(crate::RepeatAction::Clear(crate::ClearPart::Formats));
            }
            "AlignTop" => {
                self.apply_style(|s| s.valign = 1);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("AlignTop".into()));
            }
            "AlignMiddle" => {
                self.apply_style(|s| s.valign = 2);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("AlignMiddle".into()));
            }
            "AlignBottom" => {
                self.apply_style(|s| s.valign = 3);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("AlignBottom".into()));
            }
            "AlignLeft" => {
                self.apply_style(|s| s.halign = 1);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("AlignLeft".into()));
            }
            "AlignCenter" => {
                self.apply_style(|s| s.halign = 2);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("AlignCenter".into()));
            }
            "AlignRight" => {
                self.apply_style(|s| s.halign = 3);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("AlignRight".into()));
            }
            "DecreaseIndent" => {
                let before_id = self.undo.top_undo_id();
                if crate::cell_edit_ops::apply_style_uniform(self, |s| {
                    s.indent = s.indent.saturating_sub(1);
                }) {
                    let after_id = self.undo.top_undo_id();
                    if after_id != before_id {
                        self.sync_sel_rows_for_wrap(true, true, Some(ctx), after_id);
                    }
                }
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("DecreaseIndent".into()));
            }
            "IncreaseIndent" => {
                let before_id = self.undo.top_undo_id();
                if crate::cell_edit_ops::apply_style_uniform(self, |s| {
                    s.indent = (s.indent + 1).min(15);
                }) {
                    let after_id = self.undo.top_undo_id();
                    if after_id != before_id {
                        self.sync_sel_rows_for_wrap(true, true, Some(ctx), after_id);
                    }
                }
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("IncreaseIndent".into()));
            }
            "WrapText" => {
                let v = !self.current_style().wrap;
                let before_id = self.undo.top_undo_id();
                if crate::cell_edit_ops::apply_style_uniform(self, move |s| {
                    s.wrap = v;
                    if v {
                        s.shrink_to_fit = false;
                    }
                }) {
                    let after_id = self.undo.top_undo_id();
                    if after_id != before_id {
                        self.sync_sel_rows_for_wrap(v, !v, Some(ctx), after_id);
                    }
                    self.set_repeat_action(crate::RepeatAction::ToggleWrap);
                }
            }
            "MergeCenter" => {
                let on = !self.ctl_state("MergeCenter").checked;
                let command = if on {
                    crate::cell_edit_ops::MergeRequest::Center
                } else {
                    crate::cell_edit_ops::MergeRequest::Unmerge
                };
                crate::cell_edit_ops::toggle_merge(self, command);
            }
            "MergeAcross" => self.merge_across(),
            "MergeCells" => self.toggle_merge(true),
            "MergeContents" => self.merge_contents(),
            "UnmergeCells" => self.toggle_merge(false),
            "UnmergeFill" => self.unmerge_and_fill(),
            "CenterAcross" => {
                self.apply_style(|s| s.halign = 4);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("CenterAcross".into()));
            }
            "NumberFormatApply" => {}
            "NumberFormat:General" => {
                if self.apply_repeatable_number_format(String::new()) {
                    self.status = "已应用常规数字格式".into();
                }
            }
            "CurrencyStyle" => {
                self.apply_style(|s| s.format = "¥#,##0.00".into());
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("CurrencyStyle".into()));
            }
            "PercentStyle" => {
                self.apply_style(|s| s.format = "0%".into());
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("PercentStyle".into()));
            }
            "CommaStyle" => {
                self.apply_style(|s| s.format = "#,##0.00".into());
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("CommaStyle".into()));
            }
            "IncreaseDecimal" => {
                self.decimals(1);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("IncreaseDecimal".into()));
            }
            "DecreaseDecimal" => {
                self.decimals(-1);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("DecreaseDecimal".into()));
            }
            "ConditionalFormatting" => self.dialogs.cell_sheet.cf_mgr = true,
            "FormatAsTable" => self.make_table(),
            "CellStyles" => self.open_format_dialog(),
            "FormatDialogLauncher" | "FormatNumberDialog" => self.open_format_dialog_on_tab(0),
            "FormatAlignDialog" => self.open_format_dialog_on_tab(1),
            "FormatFontDialog" => {
                if self.is_inline_rich_editing() {
                    self.open_inline_format_font_dialog();
                } else {
                    self.open_format_dialog_on_tab(2);
                }
            }
            "FormatFillDialog" => self.open_format_dialog_on_tab(4),
            "FormatCellsDialog" => self.open_format_dialog(),
            "InsertSelectedAxis" | "DeleteSelectedAxis" | "InsertRow" | "InsertColumn" | "DeleteRow" | "DeleteColumn" => {
                // 主按钮和下拉项都要先确认草稿归属。跨表取引用时提交会切回原格，
                // 此时不能把引用表的选区带回编辑表，也不能丢弃尚未上屏的输入。
                if self.editing.as_ref().is_some_and(|ed| {
                    !self.is_on_edit_origin()
                        || self.editor.edit_sel.is_some_and(|pos| pos != self.sel)
                        || ed.ime_composing
                        || Self::incoming_cell_text(ctx)
                }) {
                    self.restore_editor_focus_after_popup();
                    self.status = crate::i18n::pick(
                        "请先完成当前单元格的输入，再插入或删除",
                        "Finish editing the current cell before inserting or deleting.",
                    ).into();
                    return;
                }
                if !self.finish_pending_edit() {
                    return;
                }
                match action {
                    "InsertRow" => self.ctx_menu_run(crate::CtxAct::InsertRows, 0, ctx),
                    "InsertColumn" => self.ctx_menu_run(crate::CtxAct::InsertCols, 0, ctx),
                    "DeleteRow" => self.ctx_menu_run(crate::CtxAct::DeleteRows, 0, ctx),
                    "DeleteColumn" => self.ctx_menu_run(crate::CtxAct::DeleteCols, 0, ctx),
                    _ => crate::ctx_menu_ops::run_selected_axis(self, action == "InsertSelectedAxis", ctx),
                }
            }
            "InsertCellsDown" => {
                self.shift_cells(true, false);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("InsertCellsDown".into()));
            }
            "InsertCellsRight" => {
                self.shift_cells(true, true);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("InsertCellsRight".into()));
            }
            "DeleteCellsUp" => {
                self.shift_cells(false, false);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("DeleteCellsUp".into()));
            }
            "DeleteCellsLeft" => {
                self.shift_cells(false, true);
                self.set_repeat_action(crate::RepeatAction::RibbonCmd("DeleteCellsLeft".into()));
            }
            "RowHeight" => {
                self.dialogs.cell_sheet.size_dlg = Some((
                    false,
                    self.wb.sheet(self.sheet_idx).rows.size(self.sel.0),
                ))
            }
            "ColumnWidth" => {
                self.dialogs.cell_sheet.size_dlg = Some((
                    true,
                    self.wb.sheet(self.sheet_idx).cols.size(self.sel.1),
                ))
            }
            "AutoSum" => self.auto_sum(),
            "AutofitRowHeight" => self.autofit_sel_rows(ctx),
            "AutofitColWidth" => self.autofit_sel_cols(ctx),
            "FillDown" => self.fill_cmd(true),
            "FillUp" => self.fill_up(),
            "FillLeft" => self.fill_left(),
            "FillSeriesDialog" => self.open_fill_series_dlg(),
            "FillSeqLinear" => self.fill_quick_series(crate::wps_menus::SeriesPreset::Linear),
            "FillSeqWeekday" => self.fill_quick_series(crate::wps_menus::SeriesPreset::Weekday),
            "FillSeqMonth" => self.fill_quick_series(crate::wps_menus::SeriesPreset::Month),
            "FillSeqYear" => self.fill_quick_series(crate::wps_menus::SeriesPreset::Year),
            "InsertToday" => self.insert_current_datetime(false),
            "InsertNow" => self.insert_current_datetime(true),
            "ClearContent" => self.clear_all(),
            "ClearComments" => self.clear_comments_in_sel(),
            "ClearHyperlinks" => self.clear_hyperlinks_in_sel(),
            "ClearCfAndDv" => self.clear_selected_rules(),
            "SortFilter" => self.start_filter(),
            "FilterByCell" => self.filter_by_cell_value(),
            "FindReplace" => self.find_open_new_session(),
            "FindOpen" => { self.find.tab = 0; self.find_open_new_session(); }
            "ReplaceOpen" => { self.find.tab = 1; self.find_open_new_session(); }
            "GotoOpen" => self.open_goto_dlg(0),
            "GotoSpecialOpen" => self.open_goto_dlg(1),
            "SelectFormulas" => self.select_special(crate::wps_menus::SpecialTarget::Formulas),
            "SelectConstants" => self.select_special(crate::wps_menus::SpecialTarget::Constants),
            "SelectBlanks" => self.select_special(crate::wps_menus::SpecialTarget::Blanks),
            "SelectVisibleCells" => self.select_special(crate::wps_menus::SpecialTarget::VisibleCells),
            "SelectMergedCells" => self.select_special(crate::wps_menus::SpecialTarget::MergedCells),
            "SelectErrors" => self.select_special(crate::wps_menus::SpecialTarget::Errors),
            "SelectComments" => self.select_special(crate::wps_menus::SpecialTarget::Comments),
            "SelectCondFormats" => self.select_special(crate::wps_menus::SpecialTarget::CondFormats),
            "SelectDataValidation" => self.select_special(crate::wps_menus::SpecialTarget::DataValidation),

            // ---------------------------------------------------- 插入
            "Hyperlink" => self.open_hyperlink_dialog(),
            "ChartWizard" | "ColumnChart" => self.insert_chart_from_selection(),
            "ColumnClusteredChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Column),
            "ColumnStackedChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::ColumnStacked),
            "ColumnStacked100Chart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::ColumnStacked100),
            "LineChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Line),
            "LineStackedChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::LineStacked),
            "PieChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Pie),
            "BarChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Bar),
            "BarStackedChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::BarStacked),
            "BarStacked100Chart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::BarStacked100),
            "AreaChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Area),
            "AreaStackedChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::AreaStacked),
            "AreaStacked100Chart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::AreaStacked100),
            "DoughnutChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Doughnut),
            "ScatterChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Scatter),
            "BubbleChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Bubble),
            "RadarChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Radar),
            "ComboChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Combo),
            "WaterfallChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Waterfall),
            "FunnelChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Funnel),
            "TreemapChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Treemap),
            "HistogramChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::Histogram),
            "BoxWhiskerChart" => self.insert_chart_of_kind(sheetcore::charts::ChartKind::BoxWhisker),
            "ChartManager" => {
                self.dialogs.collab_chart_app.chart_mgr = true;
            }
            "InsertPivot" => self.open_pivot_create_wizard(None),
            "InsertPicture" => {
                if let Some(paths) = crate::native_dialog::FileDialog::new()
                    .add_filter("图片", crate::canvas_objects::SUPPORTED_IMAGE_EXTS)
                    .pick_files()
                {
                    if !paths.is_empty() {
                        self.insert_picture_files_at(&paths, self.sel);
                    }
                }
            }
            "InsertTable" => self.make_table(),
            "InsertComment" | "NewComment" => {
                self.open_note_editor(Some(ctx));
            }
            "InsertSymbol" => self.dialogs.cell_sheet.symbol_dlg = true,
            "RefreshPivot" => self.refresh_pivots_modern(false),
            "PivotOptions" => {
                if self.active_pivot().is_some() {
                    self.run_pivot_command("PivotOptionsDialog");
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
            }
            "WorkbookLinks" => self.dialogs.formula.xlink_dlg = true,
            "InsertSlicer" => {
                self.run_pivot_command("PivotInsertSlicer");
            }

            // ---------------------------------------------------- 页面布局
            // UI-26：页面设置入口（功能区/命令搜索/探针共用）
            "PageSetup" | "PageOrientation" | "PaperSize" => {
                ctx.data_mut(|d| d.insert_temp(egui::Id::new("page_setup_active_tab"), 0u8));
                self.open_page_setup();
            }
            "PageMargins" => {
                ctx.data_mut(|d| d.insert_temp(egui::Id::new("page_setup_active_tab"), 1u8));
                self.open_page_setup();
            }
            "TogglePrintGridlines" => {
                let v = !self.wb.sheet(self.sheet_idx).page.gridlines;
                self.set_page(move |p| p.gridlines = v);
            }
            "TogglePrintHeadings" => {
                let v = !self.wb.sheet(self.sheet_idx).page.headings;
                self.set_page(move |p| p.headings = v);
            }

            // ---------------------------------------------------- 公式
            "InsertFunction" => {
                // UI-11.4：打开函数向导（搜索 + 参数填空），确定后插到光标处
                self.open_fn_wizard();
            }
            "TracePrecedents" => self.trace_precedents(),
            "TraceDependents" => self.trace_dependents(),
            "RemoveArrows" => {
                self.doc.analysis.trace_arrows.clear();
                self.doc.analysis.cross_sheet_traces.clear();
                self.doc.analysis.cross_trace_popup = None;
                self.status = "已移去追踪箭头".into();
            }
            "ShowFormulas" => self.doc.view.show_formulas = !self.doc.view.show_formulas,
            "ErrorChecking" => self.open_error_check(),
            "EvaluateFormula" => self.open_evaluate_formula(),
            "CalculateNow" => self.recalc_all_async(),
            "CalculateSheet" => self.recalc_sheet_async(self.sheet_idx),
            "CalcAuto" => {
                let before = self.wb.capture_calc_settings();
                let mut after = before.clone();
                after.calc_manual = false;
                if self
                    .commit_peer_eq_meta(
                        0,
                        "切换自动重算",
                        sheetcore::sync::SheetMetaKind::CalcSettings {
                            before: Box::new(before),
                            after: Box::new(after),
                        },
                    )
                    .is_ok()
                {
                    self.doc.calc.manual_calc = false;
                    self.wb.calc_pending = false;
                    self.wb.calc_pending_sheets.clear();
                    self.status = "计算选项：自动".into();
                }
            }
            "CalcManual" => {
                self.cancel_silent_recalc();
                if self.tasks.recalc_pending() {
                    self.wb.calc_pending = true;
                    self.wb.calc_pending_sheets.extend(0..self.wb.sheets.len());
                }
                let before = self.wb.capture_calc_settings();
                let mut after = before.clone();
                after.calc_manual = true;
                if self
                    .commit_peer_eq_meta(
                        0,
                        "切换手动重算",
                        sheetcore::sync::SheetMetaKind::CalcSettings {
                            before: Box::new(before),
                            after: Box::new(after),
                        },
                    )
                    .is_ok()
                {
                    self.doc.calc.manual_calc = true;
                    self.status = "计算选项：手动（按 F9 或“开始计算”重算）".into();
                }
            }
            "OpenOptions" => {
                self.dialogs.collab_chart_app.options_dlg_tab = 0;
                self.dialogs.collab_chart_app.options_dlg_open = true;
            }
            "CalcIterationSettings" => {
                self.dialogs.collab_chart_app.options_dlg_tab = 2;
                self.dialogs.collab_chart_app.options_dlg_open = true;
            }
            "WatchWindow" => self.dialogs.formula.watch_open = true,
            // UI-30：旧「数据验证」菜单里的圈释/清除等，从功能区打开同一套窗口
            "DvQuick" => self.dialogs.data.dv_quick = true,
            "CfQuick" => self.dialogs.cell_sheet.cf_quick = true,
            "DataValidation" => self.open_dv_dialog(),
            "CascadeDropdownWizard" => self.open_cascade_dv_wizard(),
            "FilterClear" => {
                self.clear_filter_criteria();
            }
            "FilterReapply" => {
                self.reapply_filter();
            }
            "FilterAdvanced" => {
                self.open_adv_filter_dialog();
            }
            "HeaderFooter" => self.dialogs.page_setup.hf_dlg = true,
            // ---------------------------------------------------- 文本框与 WPS 绘图工具
            "InsertTextBox" => {
                // 放在当前选区左上角，默认 180×64，插完直接进入原地编辑
                let (r, c) = self.sel;
                let (cols, rows) = self.view_axes();
                let x = cols.pos(c) + 4.0;
                let y = rows.pos(r) + 2.0;
                self.tb_create(x, y, 180.0, 64.0);
                if let Some(i) = self.interaction.selected_shape() {
                    self.tb_begin_inline_edit(i);
                }
            }
            a if a.starts_with("DrawShape:") => {
                let tag = &a["DrawShape:".len()..];
                let kind = sheetcore::textbox::ShapeKind::from_tag(tag)
                    .unwrap_or(sheetcore::textbox::ShapeKind::Rect);
                self.tb_start_draw_mode(kind);
            }
            a if a.starts_with("InsertShape:") => {
                let tag = &a["InsertShape:".len()..];
                let kind = sheetcore::textbox::ShapeKind::from_tag(tag)
                    .unwrap_or(sheetcore::textbox::ShapeKind::TextBox);
                let (r, c) = self.sel;
                let (cols, rows) = self.view_axes();
                let x = cols.pos(c) + 4.0;
                let y = rows.pos(r) + 2.0;
                let (dw, dh) = kind.default_size_px();
                self.tb_create_kind(x, y, dw, dh, kind);
            }
            a if a.starts_with("ChangeShape:") => {
                let tag = &a["ChangeShape:".len()..];
                if let Some(kind) = sheetcore::textbox::ShapeKind::from_tag(tag) {
                    self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ChangeKind(kind));
                }
            }
            a if a.starts_with("ShapePreset:") => {
                if let Ok(idx) = a["ShapePreset:".len()..].parse::<usize>() {
                    self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ApplyPreset(idx));
                }
            }
            a if a.starts_with("ShapeFill:") => {
                let v = &a["ShapeFill:".len()..];
                let fill = if v.eq_ignore_ascii_case("None") {
                    None
                } else {
                    parse_rgb_hex6(v)
                };
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SetFill(fill));
            }
            a if a.starts_with("ShapeOutline:") => {
                let v = &a["ShapeOutline:".len()..];
                let line = if v.eq_ignore_ascii_case("None") {
                    None
                } else {
                    parse_rgb_hex6(v)
                };
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SetLine(line));
            }
            a if a.starts_with("ShapeLineWidth:") => {
                if let Ok(pt) = a["ShapeLineWidth:".len()..].parse::<f32>() {
                    self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SetLineWidth(pt));
                }
            }
            a if a.starts_with("ShapeLineDash:") => {
                let d = sheetcore::textbox::ShapeLineDash::from_ooxml(&a["ShapeLineDash:".len()..]);
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SetLineDash(d));
            }
            a if a.starts_with("ShapeArrows:") => {
                if let Some((h, t)) = a["ShapeArrows:".len()..].split_once(':') {
                    let head = sheetcore::textbox::ShapeArrowEnd::from_ooxml(h);
                    let tail = sheetcore::textbox::ShapeArrowEnd::from_ooxml(t);
                    self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SetArrows(
                        head, tail,
                    ));
                }
            }
            a if a.starts_with("ShapeTextColor:") => {
                if let Some(rgb) = parse_rgb_hex6(&a["ShapeTextColor:".len()..]) {
                    self.tb_mutate_selected_text("设置形状文字颜色", |tb| tb.color = rgb);
                }
            }
            a if a.starts_with("DrawTextAlign:") => {
                if let Ok(al) = a["DrawTextAlign:".len()..].parse::<u8>() {
                    self.tb_mutate_selected_text("设置文字水平对齐", |tb| tb.align = al.min(2));
                }
            }
            a if a.starts_with("DrawTextVAlign:") => {
                if let Ok(val) = a["DrawTextVAlign:".len()..].parse::<u8>() {
                    self.tb_mutate_selected_text("设置文字垂直对齐", |tb| tb.v_align = val.min(2));
                }
            }
            a if a.starts_with("DrawAlign:") => {
                self.tb_align_selected(&a["DrawAlign:".len()..]);
            }
            "DrawEditText" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::EditText);
            }
            "DrawLockMode" => {
                self.interaction.tb_lock_draw_mode = !self.interaction.tb_lock_draw_mode;
                self.status = if self.interaction.tb_lock_draw_mode {
                    "已开启锁定绘图模式：选择形状后可连续绘制，按 Esc 退出".into()
                } else {
                    "已关闭锁定绘图模式".into()
                };
            }
            "DrawShapeShadow" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ToggleShadow);
            }
            "DrawTextBold" => {
                self.tb_mutate_selected_text("切换形状文字粗体", |tb| tb.bold = !tb.bold);
            }
            "DrawTextItalic" => {
                self.tb_mutate_selected_text("切换形状文字斜体", |tb| tb.italic = !tb.italic);
            }
            "DrawTextUnderline" => {
                self.tb_mutate_selected_text("切换形状文字下划线", |tb| tb.underline = !tb.underline);
            }
            "DrawTextSizeUp" => {
                self.tb_mutate_selected_text("增大形状字号", |tb| tb.size = (tb.size + 1.0).min(409.0).max(tb.size));
            }
            "DrawTextSizeDown" => {
                self.tb_mutate_selected_text("减小形状字号", |tb| tb.size = (tb.size - 1.0).max(6.0));
            }
            "DrawTextWrap" => {
                self.tb_mutate_selected_text("切换形状自动换行", |tb| tb.wrap = !tb.wrap);
            }
            "DrawBringFront" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::BringToFront);
            }
            "DrawBringForward" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::BringForward);
            }
            "DrawSendBackward" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SendBackward);
            }
            "DrawSendBack" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SendToBack);
            }
            "DrawSnapGrid" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::SnapToGrid);
            }
            "DrawRotateCw" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::Rotate90Cw);
            }
            "DrawRotateCcw" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::Rotate90Ccw);
            }
            "DrawFlipH" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::FlipH);
            }
            "DrawFlipV" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::FlipV);
            }
            "DrawResetRot" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ResetRotation);
            }
            "DrawFormatPanel" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ToggleStudio);
            }
            "DrawDuplicate" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::Duplicate);
            }
            "DrawResetAdj" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ResetAdj);
            }
            "DrawDelete" => {
                self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::Delete);
            }
            "DrawTextBox" => {
                self.tb_start_draw_mode(sheetcore::textbox::ShapeKind::TextBox);
            }
            "EditTextBox" => match self.interaction.selected_shape() {
                Some(i) => self.tb_open_edit(i),
                None => self.status = "先选中一个文本框".into(),
            },
            "DeleteTextBox" => match self.interaction.selected_shape() {
                Some(_) => { self.tb_delete_selected(); }
                None => self.status = "先选中一个文本框".into(),
            },
            // ---------------------------------------------------- 迷你图
            "SparkLine" => self.spark_open_create(sheetcore::sparkline::SparkKind::Line),
            "SparkColumn" => self.spark_open_create(sheetcore::sparkline::SparkKind::Column),
            "SparkWinLoss" => self.spark_open_create(sheetcore::sparkline::SparkKind::WinLoss),
            "SparkEdit" => self.spark_open_edit(),
            "SparkClear" => self.spark_delete_in_sel(),
            "SparkTypeLine" => {
                self.spark_apply_sel(|s| s.kind = sheetcore::sparkline::SparkKind::Line)
            }
            "SparkTypeColumn" => {
                self.spark_apply_sel(|s| s.kind = sheetcore::sparkline::SparkKind::Column)
            }
            "SparkTypeWinLoss" => {
                self.spark_apply_sel(|s| s.kind = sheetcore::sparkline::SparkKind::WinLoss)
            }
            "SparkMarkers" => self.spark_apply_sel(|s| s.markers = !s.markers),
            "SparkHigh" => self.spark_apply_sel(|s| s.high = !s.high),
            "SparkLow" => self.spark_apply_sel(|s| s.low = !s.low),
            "SparkFirst" => self.spark_apply_sel(|s| s.first = !s.first),
            "SparkLast" => self.spark_apply_sel(|s| s.last = !s.last),
            "SparkNegative" => self.spark_apply_sel(|s| s.negative = !s.negative),
            "SparkAxis" => self.spark_apply_sel(|s| s.axis = !s.axis),
            "NameManager" => self.dialogs.formula.name_mgr = true,

            // ---------------------------------------------------- 数据
            "Solver" => {
                if self.finish_pending_edit() {
                    let fallback = cell_name(self.sel.0, self.sel.1);
                    self.dialogs.what_if.solver =
                        Some(crate::solver::Dialog::for_sheet(&self.wb, self.sheet_idx, fallback));
                }
            }
            "GoalSeek" => {
                let (r, c) = self.sel;
                self.dialogs.what_if.goal_target = cell_name(r, c);
                self.dialogs.what_if.goal_goal = self
                    .cell_num(r, c)
                    .map(|v| format!("{v}"))
                    .unwrap_or_default();
                self.dialogs.what_if.goal_input.clear();
                self.dialogs.what_if.goal_msg.clear();
                self.dialogs.what_if.goal_dlg = true;
            }
            "DataTable" => {
                self.dialogs.what_if.dtable_row.clear();
                self.dialogs.what_if.dtable_col.clear();
                self.dialogs.what_if.dtable_msg.clear();
                self.dialogs.what_if.dtable_dlg = true;
            }
            "ScenarioManager" => {
                let (r1, c1, r2, c2) = self.sel_rect();
                self.dialogs.what_if.scen_range = if r1 == r2 && c1 == c2 {
                    cell_name(r1, c1)
                } else {
                    format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
                };
                self.dialogs.what_if.scen_name.clear();
                self.dialogs.what_if.scen_comment.clear();
                let sheet = self.wb.sheet(self.sheet_idx);
                self.dialogs.what_if.scen_result = sheet.scenario_settings.sqref.clone().unwrap_or_default();
                self.dialogs.what_if.scen_msg.clear();
                self.dialogs.what_if.scen_sel = sheet.scenario_settings.current.filter(|&i| i < sheet.scenarios.len());
                self.dialogs.what_if.scen_dlg = true;
            }
            "GroupSelection" => self.group_selection(),
            "UngroupSelection" => self.ungroup_selection(),
            "OutlineSettings" => self.dialogs.formula.outline_set_dlg = true,
            "OutlineAuto" => self.auto_outline(),
            "OutlineClear" => self.clear_outline(),
            "HideDetail" => self.toggle_detail(true),
            "ShowDetail" => self.toggle_detail(false),
            "ImportCsv" => self.import_csv(),
            "ImportWorkbook" => self.import_workbook(),
            "LinkSheet" => {
                if self.dialogs.formula.link_dlg.is_none()
                    && !self.edit_blocked() && self.finish_edit_for_selection_command()
                {
                    let target = crate::sheet_edit_target::SheetEditTarget::current(self, self.sel);
                    self.dialogs.formula.link_dlg = Some((target, Default::default()));
                }
            }
            "TextToColumns" => self.open_data_dlg(1),
            "RefreshImport" => self.refresh_import(),
            "SortAscending" => {
                let c = self.sel.1;
                self.request_sort(c, true);
            }
            "SortDescending" => {
                let c = self.sel.1;
                self.request_sort(c, false);
            }
            "Filter" => self.start_filter(),
            "MultiSort" => self.request_multi_sort(),
            "RemoveDuplicates" => self.open_dedup_dialog(),
            // ---------------------------------------------------- 数据分析四件套
            "ForecastSheet" => {
                let (r1, c1, mut r2, mut c2) = self.sel_rect();
                if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
                    if let Some((_, _, ur2, uc2)) = self.wb.sheet(self.sheet_idx).used_bounds() {
                        r2 = r2.min(ur2.max(r1));
                        c2 = c2.min(uc2.max(c1));
                    }
                }
                let range = if r1 == r2 && c1 == c2 {
                    // 单格：取当前区域
                    let (a, b) = (self.sel.0, self.sel.1);
                    let reg = sheetcore::sort_filter::current_region(
                        self.wb.sheet(self.sheet_idx),
                        a,
                        b,
                    );
                    format!("{}:{}", cell_name(reg.0, reg.1), cell_name(reg.2, reg.3))
                } else {
                    format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
                };
                self.dialogs.data.fc_dlg = Some(crate::ForecastDlg {
                    range,
                    periods: 6,
                    season_len: 0,
                    confidence: 95,
                    msg: String::new(),
                });
            }
            "Subtotal" => {
                let (r1, c1, mut r2, mut c2) = self.sel_rect();
                if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
                    if let Some((_, _, ur2, uc2)) = self.wb.sheet(self.sheet_idx).used_bounds() {
                        r2 = r2.min(ur2.max(r1));
                        c2 = c2.min(uc2.max(c1));
                    }
                }
                let range = format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2));
                self.dialogs.data.st_dlg = Some(crate::SubtotalDlg {
                    range,
                    key_col: col_label(c1),
                    funcs: sheetcore::subtotal::SubFn::Sum,
                    value_cols: if c2 > c1 {
                        col_label(c1 + 1)
                    } else {
                        String::new()
                    },
                    replace_existing: true,
                    page_break_between_groups: false,
                    msg: String::new(),
                });
            }
            "FlashFill" => {
                self.flash_fill_instant_or_dialog();
            }
            "Consolidate" => {
                self.dialogs.data.cs_dlg = Some(crate::ConsDlg {
                    funcs: sheetcore::consolidate::ConsFn::Sum,
                    sources: String::new(),
                    row_labels: true,
                    col_labels: true,
                    msg: String::new(),
                    ext_load: None,
                });
            }
            "CFManager" => self.dialogs.cell_sheet.cf_mgr = true,

            // ---------------------------------------------------- 审阅
            "Spelling" => self.open_proof(),
            "ConvertTraditional" | "ToGeneric" => {
                self.zh_convert(true, sheetcore::zhconv::Variant::Generic)
            }
            "ToTaiwan" => self.zh_convert(true, sheetcore::zhconv::Variant::Taiwan),
            "ToHongKong" => self.zh_convert(true, sheetcore::zhconv::Variant::HongKong),
            "ZhPreview" => {
                self.dialogs.review.zh_preview_variant = sheetcore::zhconv::Variant::Generic;
                self.zh_preview_scan();
                self.dialogs.review.zh_preview_dlg = true;
            }
            "ConvertSimplified" => {
                self.zh_convert(false, sheetcore::zhconv::Variant::Generic)
            }
            "RichText" => {
                if self.editing.is_some() && !self.finish_pending_edit() {
                    return;
                }
                let (r, c) = self.sel;
                let cell_st = self
                    .wb
                    .styles
                    .for_display(self.wb.sheet(self.sheet_idx).style_of(r, c))
                    .clone();
                let sh = self.wb.sheet(self.sheet_idx);
                let input = sh.input_state(r, c);
                let text = match input.input.as_deref().map(|cell| &cell.value) {
                    Some(sheetcore::model::Value::Text(t)) if input.is_literal() => t.as_ref(),
                    None if input.is_empty() => "",
                    _ => {
                        self.status = crate::i18n::pick(
                            "富文本只能编辑文字或空白单元格。请选择其他单元格。",
                            "Rich Text is available only for text or blank cells.",
                        )
                        .into();
                        return;
                    }
                };
                let source_runs = sh.rich.get(&(r, c)).cloned();
                let runs = source_runs.clone().unwrap_or_else(|| {
                    vec![sheetcore::richtext::base_run_from_style(text.to_owned(), &cell_st)]
                });
                self.dialogs.cell_sheet.rich_dlg = Some(crate::RichDlg {
                    doc_uid: self.doc_uid,
                    sheet_id: sh.identity,
                    coordinates: sh.coordinate_revision(),
                    source_cell: sh.get(r, c).map(|cell| cell.into_owned()),
                    source_runs,
                    opened_runs: runs.clone(),
                    r,
                    c,
                    runs,
                    sel: (0, 0),
                    color: cell_st.color,
                    size: sheetcore::richtext::effective_style_size(&cell_st),
                    font: cell_st.font,
                });
            }
            "ProtectSheet" => self.open_protect_sheet_dialog(),
            "TrackChanges" => {
                self.open_audit_panel();
            }
            // 审阅：显示更改（统一打开编辑审计记录）、批注导航、辅助功能检查器
            "ShowChanges" => {
                self.open_audit_panel();
                self.status = "编辑审计记录已打开".into();
            }
            // UI-30：宏的三个入口从旧「审阅」菜单搬进 Ribbon（查看只读、运行走临时副本）
            "MacroView" => {
                if self.wb.has_vba {
                    self.open_macro_view();
                } else {
                    self.status = "当前工作簿没有 VBA 宏，先打开一个 .xlsm 文件".into();
                }
            }
            "MacroRun" => {
                if self.wb.has_vba {
                    self.dialogs.collab_chart_app.macro_run_dlg = Some(String::new());
                } else {
                    self.status = "当前工作簿没有 VBA 宏，没有可运行的宏".into();
                }
            }
            "MacroExport" => {
                if self.wb.has_vba {
                    self.export_macro_part();
                } else {
                    self.status = "当前工作簿没有 VBA 宏部件可导出".into();
                }
            }
            "PrevComment" => self.note_step(false),
            "NextComment" => self.note_step(true),
            "ShowComment" => self.note_show(),
            "ShowAllComments" => {
                self.app.show_all_comments = !self.app.show_all_comments;
                self.doc.comments.hidden_in_show_all.clear();
                if self.app.show_all_comments {
                    self.interaction.dismissed_selected_comment = None;
                    self.interaction.dismissed_hover_comment = None;
                }
                self.status = if self.app.show_all_comments {
                    "已显示当前工作表的全部批注".into()
                } else {
                    "已隐藏全部批注（悬停或选中单元格时自动展开）".into()
                };
            }
            "CommentsPanel" => self.toggle_comments_panel(ctx),
            "ExportCommentsSheet" => {
                self.export_comments_summary_sheet(true);
            }
            "A11yChecker" => {
                self.a11y_scan();
                self.dialogs.review.a11y_open = true;
            }
            "AutoShare" => self.doc.collab.auto_share = !self.doc.collab.auto_share,

            // ---------------------------------------------------- 视图
            "ShowGridlines" => {
                let si = self.sheet_idx;
                let next_grid = !self.doc.view.show_gridlines;
                let head = self.wb.sheet(si).show_headings;
                let _ = self.commit_peer_eq_meta(
                    si,
                    "切换网格线",
                    sheetcore::sync::SheetMetaKind::SheetView {
                        show_gridlines: next_grid,
                        show_headings: head,
                    },
                );
            }
            "ShowHeadings" => {
                let si = self.sheet_idx;
                let grid = self.wb.sheet(si).show_gridlines;
                let next_head = !self.doc.view.show_headings;
                let _ = self.commit_peer_eq_meta(
                    si,
                    "切换行列标题",
                    sheetcore::sync::SheetMetaKind::SheetView {
                        show_gridlines: grid,
                        show_headings: next_head,
                    },
                );
            }
            "ShowFormulaBar" => self.app.show_formula_bar = !self.app.show_formula_bar,
            "TextSpill" => self.app.text_spill = !self.app.text_spill,
            "ToggleGridWatermark" => self.toggle_grid_watermark(),
            "FileSharing" => self.open_file_sharing_dialog(),
            "Zoom100" => self.set_zoom(1.0),
            "ToggleFileTree" => {
                use crate::app_state::{CloseReason, RightSidebarSlot};
                if self.is_non_ai_sidebar_open(RightSidebarSlot::Files) {
                    if crate::ui_kit::workspace_panels::visible(ctx, self.doc_uid, false) {
                        self.close_non_ai_sidebar(RightSidebarSlot::Files, CloseReason::UserDismiss);
                    } else {
                        crate::ui_kit::workspace_panels::reveal(ctx, self.doc_uid, false);
                    }
                } else {
                    self.open_non_ai_sidebar(RightSidebarSlot::Files);
                }
            }
            "ZoomIn" => self.set_zoom(self.doc.view.zoom + 0.1),
            "ZoomOut" => self.set_zoom(self.doc.view.zoom - 0.1),
            "FreezeTopRow" => {
                let si = self.sheet_idx;
                let on = self.wb.sheet(si).freeze == Some((1, 0));
                let target = if on { None } else { Some((1, 0)) };
                if self
                    .commit_peer_eq_meta(si, "冻结首行", sheetcore::sync::SheetMetaKind::Freeze(target))
                    .is_ok()
                {
                    self.doc.view.split_panes = None;
                    self.doc.view.split_scroll = egui::Vec2::ZERO;
                }
            }
            "FreezeFirstColumn" => {
                let si = self.sheet_idx;
                let on = self.wb.sheet(si).freeze == Some((0, 1));
                let target = if on { None } else { Some((0, 1)) };
                if self
                    .commit_peer_eq_meta(si, "冻结首列", sheetcore::sync::SheetMetaKind::Freeze(target))
                    .is_ok()
                {
                    self.doc.view.split_panes = None;
                    self.doc.view.split_scroll = egui::Vec2::ZERO;
                }
            }
            "ViewNew" => {
                self.dialogs.cell_sheet.view_new = Some(format!("视图 {}", self.doc.analysis.views.len() + 1));
            }
            "ViewKeep" => match self.doc.analysis.view_active {
                Some(i) => {
                    let name = self.doc.analysis.views[i].name.clone();
                    let v = self.view_capture(&name);
                    let persistent = self.wb.path.is_some() && v.source_part.is_some();
                    if let Err(e) = ui_prefs::edit_saved_view(
                        &self.wb, &mut self.doc.analysis.views, &mut self.doc.analysis.view_active,
                        &name, Some(v), persistent,
                    ) {
                        self.status = format!("{} ({e})", crate::i18n::pick("视图未保存，请重试", "View not saved. Try again."));
                    } else if persistent {
                        self.doc.analysis.views_edited = true;
                        self.status = format!("已保留「{name}」的当前状态");
                    } else {
                        self.doc.analysis.views_edited = true;
                        self.status = crate::i18n::pick(
                            "已保留当前视图状态，仅本次会话可用",
                            "View updated for this session only.",
                        ).into();
                    }
                }
                None => self.status = "先切换到一个视图，再点「保留」".into(),
            },
            "ViewExit" => {
                self.doc.analysis.view_active = None;
                self.status = "已退出工作表视图（不改变当前缩放/冻结）".into();
            }
            "ViewSwitch" => self.dialogs.cell_sheet.views_open = true,
            "HideSheet" => self.hide_current_sheet(),
            "UnhideSheet" => self.dialogs.cell_sheet.unhide_open = true,
            "FreezePanes" => {
                // 冻结当前单元格上方的行与左侧的列（和 Excel 的「冻结窗格」一致，与拆分互斥）
                let si = self.sheet_idx;
                let (r, c) = self.sel;
                if r > crate::structural_ops::MAX_FREEZE_ROWS
                    || c > crate::structural_ops::MAX_FREEZE_COLS
                {
                    self.status = format!(
                        "最多支持冻结上方 {} 行、左侧 {} 列",
                        crate::structural_ops::MAX_FREEZE_ROWS,
                        crate::structural_ops::MAX_FREEZE_COLS
                    );
                } else {
                    let target = if r == 0 && c == 0 { None } else { Some((r, c)) };
                    if self
                        .commit_peer_eq_meta(si, "冻结窗格", sheetcore::sync::SheetMetaKind::Freeze(target))
                        .is_ok()
                    {
                        self.doc.view.split_panes = None;
                        self.doc.view.split_scroll = egui::Vec2::ZERO;
                        self.status = if r == 0 && c == 0 {
                            "已取消冻结".into()
                        } else {
                            format!("冻结在 {}：上方 {} 行、左侧 {} 列", cell_name(r, c), r, c)
                        };
                    }
                }
            }
            // UI-30：旧「页面布局」菜单里的并排比较，搬到视图页签的窗口组
            "CompareBooks" => self.open_compare(),
            "CompareSync" => {
                self.doc.compare.compare_sync = !self.doc.compare.compare_sync;
                self.status = if self.doc.compare.compare_sync {
                    "并排比较：同步滚动已打开".into()
                } else {
                    "并排比较：同步滚动已关闭".into()
                };
            }
            "Unfreeze" => {
                let si = self.sheet_idx;
                let _ = self.commit_peer_eq_meta(
                    si,
                    "取消冻结窗格",
                    sheetcore::sync::SheetMetaKind::Freeze(None),
                );
            }
            "PrintAreaSet" => {
                let (r1, c1, mut r2, mut c2) = self.sel_rect();
                if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 500_000 {
                    if let Some((_, _, ur2, uc2)) = self.wb.sheet(self.sheet_idx).used_bounds() {
                        r2 = r2.min(ur2.max(r1));
                        c2 = c2.min(uc2.max(c1));
                    } else {
                        r2 = r1;
                        c2 = c1;
                    }
                }
                let si = self.sheet_idx;
                if let Some(before) = self.wb.capture_page_setup(si) {
                    let mut after = before.clone();
                    after.replace_print_area(Some((r1, c1, r2, c2)));
                    if self
                        .commit_peer_eq_meta(
                            si,
                            "设置打印区域",
                            sheetcore::sync::SheetMetaKind::PageSetup {
                                before: Box::new(before),
                                after: Box::new(after),
                            },
                        )
                        .is_ok()
                    {
                        self.status = format!(
                            "打印区域设为 {}-{}",
                            cell_name(r1, c1),
                            cell_name(r2, c2)
                        );
                    }
                }
            }
            "PrintAreaClear" => {
                let si = self.sheet_idx;
                if let Some(before) = self.wb.capture_page_setup(si) {
                    let mut after = before.clone();
                    after.replace_print_area(None);
                    if self
                        .commit_peer_eq_meta(
                            si,
                            "取消打印区域",
                            sheetcore::sync::SheetMetaKind::PageSetup {
                                before: Box::new(before),
                                after: Box::new(after),
                            },
                        )
                        .is_ok()
                    {
                        self.status = "已取消打印区域".into();
                    }
                }
            }
            "PageBreakInsert" => {
                if self.edit_blocked() {
                    return;
                }
                // Excel：在活动格左上方同时插入水平+垂直分页符
                let (r, c) = self.sel;
                let si = self.sheet_idx;
                if let Some(before) = self.wb.capture_page_setup(si) {
                    let mut after = before.clone();
                    if r > 0 && !after.row_breaks.contains(&r) {
                        after.row_breaks.push(r);
                        after.row_breaks.sort_unstable();
                        after.row_breaks.dedup();
                    }
                    if c > 0 && !after.col_breaks.contains(&c) {
                        after.col_breaks.push(c);
                        after.col_breaks.sort_unstable();
                        after.col_breaks.dedup();
                    }
                    match self.commit_peer_eq_meta(
                        si,
                        "插入分页符",
                        sheetcore::sync::SheetMetaKind::PageSetup {
                            before: Box::new(before),
                            after: Box::new(after),
                        },
                    ) {
                        Ok(true) => self.status = crate::i18n::pick("已插入手动分页符", "Inserted manual page breaks").into(),
                        Ok(false) => self.status = crate::i18n::pick("分页符没有变化", "No page breaks changed").into(),
                        Err(_) => {}
                    }
                }
            }
            "PageBreakRemove" => {
                if self.edit_blocked() {
                    return;
                }
                let (r, c) = self.sel;
                let si = self.sheet_idx;
                if let Some(before) = self.wb.capture_page_setup(si) {
                    let mut after = before.clone();
                    after.row_breaks.retain(|x| *x != r);
                    after.col_breaks.retain(|x| *x != c);
                    match self.commit_peer_eq_meta(
                        si,
                        "删除分页符",
                        sheetcore::sync::SheetMetaKind::PageSetup {
                            before: Box::new(before),
                            after: Box::new(after),
                        },
                    ) {
                        Ok(true) => self.status = crate::i18n::pick("已删除手动分页符", "Removed manual page breaks").into(),
                        Ok(false) => self.status = crate::i18n::pick("分页符没有变化", "No page breaks changed").into(),
                        Err(_) => {}
                    }
                }
            }
            "PageBreakResetAll" => {
                if self.edit_blocked() {
                    return;
                }
                let si = self.sheet_idx;
                if let Some(before) = self.wb.capture_page_setup(si) {
                    let mut after = before.clone();
                    after.row_breaks.clear();
                    after.col_breaks.clear();
                    match self.commit_peer_eq_meta(
                        si,
                        "重置所有分页符",
                        sheetcore::sync::SheetMetaKind::PageSetup {
                            before: Box::new(before),
                            after: Box::new(after),
                        },
                    ) {
                        Ok(true) => self.status = crate::i18n::pick("已重置当前工作表的所有手动分页符", "Reset all manual page breaks on this sheet").into(),
                        Ok(false) => self.status = crate::i18n::pick("分页符没有变化", "No page breaks changed").into(),
                        Err(_) => {}
                    }
                }
            }
            "ZoomToSelection" => {
                let (r1, c1, r2, c2) = self.sel_rect();
                let (cur_cols, cur_rows) = self.view_axes();
                let cur_z = self.doc.view.zoom.clamp(0.1, 4.0);
                // 还原为 100% 真实可见尺寸（已自动跳过隐藏行列）
                let w = ((cur_cols.pos(c2.saturating_add(1)) - cur_cols.pos(c1)) / cur_z).max(0.0);
                let h = ((cur_rows.pos(r2.saturating_add(1)) - cur_rows.pos(r1)) / cur_z).max(0.0);
                let x0_unscaled = (cur_cols.pos(c1) / cur_z).max(0.0);
                let y0_unscaled = (cur_rows.pos(r1) / cur_z).max(0.0);
                let view = self.interaction.last_view;
                if w > 1.0 && h > 1.0 && view.x > 60.0 && view.y > 40.0 {
                    let z = (((view.x - 52.0) / w).min((view.y - 32.0) / h)).clamp(0.1, 4.0);
                    self.set_zoom(z);
                    let (fy, fx) = self.wb.sheet(self.sheet_idx).freeze.unwrap_or((0, 0));
                    let (new_cols, new_rows) = self.view_axes();
                    let fw = new_cols.pos(fx.min(16_383));
                    let fh = new_rows.pos(fy.min(1_048_575));
                    self.doc.view.scroll = egui::Vec2::new(
                        (x0_unscaled * z - fw).max(0.0),
                        (y0_unscaled * z - fh).max(0.0),
                    );
                    self.status = format!("缩放到选定区域：{:.0}%", z * 100.0);
                }
            }
            "ZoomDialog" => self.dialogs.cell_sheet.zoom_dlg = Some(self.doc.view.zoom),
            "NormalView" | "PageLayoutView" | "PageBreakPreview" => {
                let mode = match action {
                    "NormalView" => 0,
                    "PageLayoutView" => 1,
                    _ => 2,
                };
                if self.doc.view.select_view_mode(mode, &self.wb.sheet(self.sheet_idx).page) {
                    self.ensure_visible();
                }
            }

            // ---------------------------------------------------- 帮助
            "Help" => self.dialogs.collab_chart_app.help_open = true,
            "About" => self.dialogs.collab_chart_app.about_open = true,

            // ---------------------------------------------------- 表设计
            "TablePivot" => {
                if let Some(t) = self.table_at_sel() {
                    self.open_pivot_create_wizard(Some(t.range));
                }
            }
            // ---------------------------------------------------- 数据透视表分析 & 设计
            "PivotShowFilterPages" | "PivotMove" | "PivotClearFields" | "PivotClearFilters" | "PivotSelectReport" | "PivotSelectLabelsAndData" | "PivotSelectLabels" | "PivotSelectValues" | "PivotRefresh" | "PivotRefreshAll" | "PivotChangeSource" | "PivotToggleAutoRefresh" | "PivotToggleGenerateGetPivotData" | "PivotToggleDrillButtons" | "PivotToggleFieldHeaders" | "PivotToggleChartFieldButtons" | "PivotActiveFieldSettings" | "PivotReportConnections" | "PivotGroupSelection" | "PivotGroupField" | "PivotUngroup" | "PivotInsertSlicer" | "PivotTimeline" | "PivotChart" | "PivotDrillDown" | "PivotExpandAll" | "PivotCollapseAll" | "PivotCalcField" | "PivotCalcItem" | "PivotSolveOrder" | "PivotListFormulas" | "PivotOptionsDialog" | "PivotDelete" | "PivotFieldList" => { self.run_pivot_command(action); }
            "PivotLayoutCompact" | "PivotLayoutOutline" | "PivotLayoutTabular" | "PivotSubtotalsBottom" | "PivotSubtotalsTop" | "PivotSubtotalsOff" | "PivotGrandBoth" | "PivotGrandRow" | "PivotGrandCol" | "PivotGrandOff" | "PivotRepeatLabels" | "PivotBlankLines" => { self.run_pivot_command(action); }
            "PivotShowRowHeaders" | "PivotShowColHeaders" | "PivotBandedRows" | "PivotBandedCols" | "PivotToggleDataBars" | "PivotToggleOutliers" | "PivotStyleBlue" | "PivotStyleGreen" | "PivotStyleSlate" | "PivotStyleAmber" | "PivotStyleDark" | "PivotStyleMinimal" | "PivotClearStyle" => { self.run_pivot_command(action); }
            a if a.starts_with("PivotApplyStyle:") => { self.run_pivot_command(a); }
            "TableSelect" => {
                if let Some(t) = self.table_at_sel() {
                    let rect = (t.range.0, t.range.1, t.range.2, t.range.3);
                    if !self.rect_sel_blocked((rect.0, rect.1), (rect.2, rect.3)) {
                        self.sel = (rect.0, rect.1);
                        self.sel_end = (rect.2, rect.3);
                        self.doc.view.extra_sel.clear();
                        self.doc.view.bump_extra_sel_rev();
                        self.interaction.nav_rect = None;
                        self.status = format!("已选中表格 {}", t.display);
                    } else {
                        let (filtered, partial) = self.filter_selectable_rects(vec![rect]);
                        if let Some((&first, rest)) = filtered.split_first() {
                            self.sel = (first.0, first.1);
                            self.sel_end = (first.2, first.3);
                            self.doc.view.extra_sel = rest.to_vec();
                            self.doc.view.bump_extra_sel_rev();
                            self.interaction.nav_rect = None;
                            self.status = if partial {
                                crate::structural_ops::PARTIAL_SELECTION_MSG.into()
                            } else {
                                format!("已选中表格 {} 中允许选择的区域", t.display)
                            };
                        } else {
                            self.block_selection();
                        }
                    }
                }
            }
            "TableToRange" => {
                if let Some(t) = self.table_at_sel() {
                    let si = self.sheet_idx;
                    if let Ok(true) = self.execute_table_intent(
                        sheetcore::table_sync::TableIntent::ConvertToRange {
                            sheet: si,
                            table_name: t.name,
                        },
                    ) {
                        self.chrome.ribbon_tab = 1;
                        self.status = "已转换为普通区域".into();
                    }
                } else {
                    self.status = "没有可转换的表格".into();
                }
            }
            "TableFillCalculated" => self.fill_table_calculated_column(),
            "ToggleTotals" => {
                if let Some(t) = self.table_at_sel() {
                    self.toggle_totals_row(&t.name);
                }
            }
            a if a.starts_with("TableTotalsFn:") => {
                if let Some(fn_name) = a.strip_prefix("TableTotalsFn:") {
                    self.set_table_totals_fn(fn_name);
                }
            }

            // ---------------------------------------------------- 图表工具
            "ChartEdit" => self.open_chart_studio_for_selected(),
            "ChartStudioToggle" => {
                use crate::app_state::{CloseReason, RightSidebarSlot};
                if self.is_non_ai_sidebar_open(RightSidebarSlot::ChartStudio) {
                    self.close_non_ai_sidebar(
                        RightSidebarSlot::ChartStudio,
                        CloseReason::UserDismiss,
                    );
                } else {
                    self.open_chart_studio_for_selected();
                }
            }
            "ChartSwitchRowCol" => self.switch_selected_chart_row_col(),
            "ChartToggleFitToCells" => {
                self.toggle_selected_chart_fit_to_cells();
            }
            "ChartFilter" => self.open_chart_filter_for_selected(ctx),
            "ChartToggleTitle" => self.selected_chart_action(ChartCtxAction::ToggleTitle),
            "ChartToggleLegend" => self.selected_chart_action(ChartCtxAction::ToggleLegend),
            "ChartToggleGridlines" => self.selected_chart_action(ChartCtxAction::ToggleMajorGrid),
            "ChartCopyPicture" => self.selected_chart_action(ChartCtxAction::CopyAsPicture),
            a if a.starts_with("ChartKind:") => {
                if let Some(kind) =
                    a.strip_prefix("ChartKind:").and_then(sheetcore::charts::ChartKind::from_ext_code)
                {
                    self.selected_chart_action(ChartCtxAction::ChangeKind(kind));
                }
            }
            a if a.starts_with("ChartTheme:") => {
                if let Some(theme) = ribbon_chart_theme(a) {
                    self.selected_chart_action(ChartCtxAction::SetTheme(theme));
                }
            }
            "ChartToggleLabels" => self.toggle_selected_chart_labels(),
            "ChartToggleTrendline" => self.toggle_selected_chart_trendline(),
            "ChartExportSvg" => {
                if let Some(ci) = self.interaction.selected_chart() {
                    self.export_chart_svg_dialog(ci);
                }
            }
            "ChartDuplicate" => {
                if let Some(ci) = self.interaction.selected_chart() {
                    self.duplicate_chart_at(ci);
                }
            }
            "ChartDelete" => self.delete_selected_chart(),

            "Noop" => {}
            "DoubleUnderline" => {
                if self.apply_inline_toggle_flag(crate::rich_edit::InlineFlag::Underline) {
                    return;
                }
                let on = !self.current_style().double_underline;
                self.apply_style(move |s| {
                    s.accounting_underline = false;
                    s.double_underline = on;
                    s.underline = on;
                });
            }
            "TextVertical" => {
                let on = !self.current_style().vertical_text;
                self.apply_style(move |s| {
                    s.vertical_text = on;
                    if on {
                        s.rotation = 0;
                    }
                });
            }
            "HighlightDuplicates" => self.highlight_duplicates(),
            "RejectDuplicates" => self.reject_duplicates(),
            "MergeSameCells" => self.merge_same_cells(),
            "ToggleSpotlight" => self.toggle_spotlight(),
            "SpotlightSettings" => {
                crate::frame_pipeline::close_status_appearance_popover(ctx);
                crate::frame_pipeline::close_status_zoom_popover(ctx);
                let screen = ctx.screen_rect();
                let anchor = egui::Rect::from_center_size(
                    egui::pos2(screen.center().x, screen.top() + crate::ui_kit::TITLE_H + crate::ui_kit::RIBBON_H),
                    egui::Vec2::splat(1.0),
                );
                crate::spotlight::open_popover(
                    ctx,
                    anchor,
                    crate::spotlight::PopoverPlacement::CenterTop,
                    crate::spotlight::PopoverSource::Command,
                );
            }
            "SpotlightModeCrosshair" => {
                self.set_spotlight_mode(crate::spotlight::SpotlightMode::Crosshair);
            }
            "SpotlightModeRows" => {
                self.set_spotlight_mode(crate::spotlight::SpotlightMode::Rows);
            }
            "SpotlightModeCols" => {
                self.set_spotlight_mode(crate::spotlight::SpotlightMode::Cols);
            }
            "InsertCellImage" => self.choose_cell_image(),
            "BatchInsertCellImages" => self.open_batch_image_tools(
                crate::cell_images::batch_ui::BatchImageTab::MatchInsert,
            ),
            "ConvertSheetImages" => self.open_batch_image_tools(
                crate::cell_images::batch_ui::BatchImageTab::Convert,
            ),
            "ExportSheetImages" => self.open_batch_image_tools(
                crate::cell_images::batch_ui::BatchImageTab::Export,
            ),
            "LoadImageLinks" => self.enable_image_links(),
            "MergeTables" | "SplitTable" | "LookupFill" | "ReconcileTables" | "TextBatch" => self.open_data_tool(action),
            "Payslip" | "RowColClean" | "TableReshape" => self.open_data_tool(action),
            "PdfImport" | "ImageToTable" | "TranslateCells" | "BatchConvert" | "DiagonalHeader" => self.open_data_tool(action),
            "SheetDirectory" | "ManageWorksheets" => self.open_data_tool(action),
            "IdBirthday" | "IdSex" | "IdCheck" => self.open_data_tool(action),
            "RmbText" | "MaskPhone" | "MaskCard" => self.open_data_tool(action),
            "TrimSpaces" => self.trim_selected_cells(),
            "SelectionUppercase" => self.start_selection_edit(ctx, SelectionEdit::Uppercase),
            "SelectionLowercase" => self.start_selection_edit(ctx, SelectionEdit::Lowercase),
            "SelectionMultiply" => self.start_selection_edit(ctx, SelectionEdit::Multiply(1.0)),
            "SelectionDivide" => self.start_selection_edit(ctx, SelectionEdit::Divide(1.0)),
            "SelectionNumberFormat" => self.start_selection_edit(
                ctx, SelectionEdit::NumberFormat { decimals: 2, thousands: false },
            ),
            "WorkbookNewWindow" => self.open_workbook_window(self.doc_uid),
            "SplitPanes" => self.toggle_split_panes(),
            "TextRotateUp" => self.apply_style(|s| {
                s.vertical_text = false;
                s.rotation = 45;
            }),
            "TextRotateDown" => self.apply_style(|s| {
                s.vertical_text = false;
                s.rotation = -45;
            }),
            "AccountingStyle" => {
                let fmt = sheetcore::currency::quick_accounting_format_by_code("CNY");
                self.apply_repeatable_number_format(fmt);
            }
            "MoreAccountingFormats" => self.open_format_dialog_on_cat(3),
            "MoreCurrencyFormats" => self.open_format_dialog_on_cat(2),
            "AutoAverage" => self.auto_func("AVERAGE"),
            "AutoCount" => self.auto_func("COUNT"),
            "AutoMax" => self.auto_func("MAX"),
            "AutoMin" => self.auto_func("MIN"),
            "FillRight" => self.fill_cmd(false),
            "ClearValues" => self.clear_values(),
            "StyleNormal" => self.apply_wps_cell_style("StyleNormal"),
            "StyleTitle" => self.apply_wps_cell_style("StyleTitle"),
            "StyleHeading" => self.apply_wps_cell_style("StyleHeading"),
            "StyleGood" => self.apply_wps_cell_style("StyleGood"),
            "StyleBad" => self.apply_wps_cell_style("StyleBad"),
            "StyleNeutral" => self.apply_wps_cell_style("StyleNeutral"),
            "StyleInput" => self.apply_wps_cell_style("StyleInput"),
            "StyleOutput" => self.apply_wps_cell_style("StyleOutput"),
            "StyleCalc" => self.apply_wps_cell_style("StyleCalc"),
            "StyleWarning" => self.apply_wps_cell_style("StyleWarning"),
            "StyleNote" => self.apply_wps_cell_style("StyleNote"),
            "StyleH1" => self.apply_wps_cell_style("StyleH1"),
            "StyleH2" => self.apply_wps_cell_style("StyleH2"),
            "StyleH3" => self.apply_wps_cell_style("StyleH3"),
            "StyleTotal" => self.apply_wps_cell_style("StyleTotal"),
            "StyleAccentBlue20" => self.apply_wps_cell_style("StyleAccentBlue20"),
            "StyleAccentGreen20" => self.apply_wps_cell_style("StyleAccentGreen20"),
            "StyleAccentOrange20" => self.apply_wps_cell_style("StyleAccentOrange20"),
            "StyleComma0" => self.apply_wps_cell_style("StyleComma0"),
            "StyleCurrency0" => self.apply_wps_cell_style("StyleCurrency0"),
            "TableThemeBlue" => self.apply_table_theme("TableThemeBlue"),
            "TableThemeGreen" => self.apply_table_theme("TableThemeGreen"),
            "TableThemeForest" => self.apply_table_theme("TableThemeForest"),
            "TableThemeOrange" => self.apply_table_theme("TableThemeOrange"),
            "TableThemeNavy" => self.apply_table_theme("TableThemeNavy"),
            "TableThemeGray" => self.apply_table_theme("TableThemeGray"),
            "CfGreater" => self.open_cf_rule_dlg(crate::wps_menus::CfRuleOp::Greater),
            "CfLess" => self.open_cf_rule_dlg(crate::wps_menus::CfRuleOp::Less),
            "CfBetween" => self.open_cf_rule_dlg(crate::wps_menus::CfRuleOp::Between),
            "CfEqual" => self.open_cf_rule_dlg(crate::wps_menus::CfRuleOp::Equal),
            "CfTextContains" => self.open_cf_rule_dlg(crate::wps_menus::CfRuleOp::TextContains),
            "CfDuplicate" | "CfUnique" | "CfTop10" | "CfTop10Pct" | "CfBottom10" | "CfBottom10Pct" | "CfAboveAvg" | "CfBelowAvg" | "CfBarBlue" | "CfBarGreen" | "CfBarRed" | "CfBarOrange" | "CfBarPurple" | "CfBarTeal" | "CfScaleGYR" | "CfScaleRYG" | "CfScaleBWR" | "CfScaleRWB" | "CfScaleGW" | "CfScaleWG" | "CfIconTraffic" | "CfIcon3Arrows" | "CfIcon5Arrows" | "CfIcon3Flags" | "CfIcon3Symbols" | "CfIcon4Rating" | "CfIcon5Quarters" | "CfClearSel" | "CfClearSheet" => self.apply_cf_preset(action),
            "InsertSheet" => { let idx = self.sheet_idx; self.insert_sheet_after(idx); }
            "DeleteCurrentSheet" => { let idx = self.sheet_idx; self.delete_sheet(idx); }
            "HideRows" => self.ctx_menu_run(crate::CtxAct::HideRows, 0, ctx),
            "UnhideRows" => self.ctx_menu_run(crate::CtxAct::UnhideRows, 0, ctx),
            "HideCols" => self.ctx_menu_run(crate::CtxAct::HideCols, 0, ctx),
            "UnhideCols" => self.ctx_menu_run(crate::CtxAct::UnhideCols, 0, ctx),
            "RenameCurrentSheet" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::RenameSheet, idx, ctx); }
            "MoveCurrentSheet" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::MoveSheet, idx, ctx); }
            "DuplicateCurrentSheet" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::CopySheet, idx, ctx); }
            "TabColorNone" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(None), idx, ctx); }
            "TabColorRed" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([192, 0, 0])), idx, ctx); }
            "TabColorOrange" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([237, 125, 49])), idx, ctx); }
            "TabColorYellow" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([255, 192, 0])), idx, ctx); }
            "TabColorGreen" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([112, 173, 71])), idx, ctx); }
            "TabColorTeal" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([0, 176, 176])), idx, ctx); }
            "TabColorBlue" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([68, 114, 196])), idx, ctx); }
            "TabColorPurple" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([112, 48, 160])), idx, ctx); }
            "TabColorGray" => { let idx = self.sheet_idx; self.ctx_menu_run(crate::CtxAct::TabColor(Some([128, 128, 128])), idx, ctx); }
            "ToggleLockCells" => {
                let any_protected = self
                    .wb
                    .sheet(self.sheet_idx)
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.sheet)
                    || (self.interaction.selected_sheets.len() > 1
                        && self.interaction.selected_sheets.contains(&self.sheet_idx)
                        && self.interaction.selected_sheets.iter().any(|&osi| {
                            osi != self.sheet_idx
                                && osi < self.wb.sheets.len()
                                && !self.wb.sheet(osi).is_hidden()
                                && self.wb.sheet(osi).protection.as_ref().is_some_and(|p| p.sheet)
                        }));
                if any_protected {
                    self.status =
                        "工作表已受保护，不能更改单元格锁定状态（请先撤销保护工作表）".into();
                } else {
                    let v = !self.current_style().locked;
                    self.apply_style(move |s| s.locked = v);
                }
            }
            "SymRmb" => self.insert_quick_symbol('¥'),
            "SymUsd" => self.insert_quick_symbol('$'),
            "SymEur" => self.insert_quick_symbol('€'),
            "SymGbp" => self.insert_quick_symbol('£'),
            "SymKrw" => self.insert_quick_symbol('₩'),
            "SymInr" => self.insert_quick_symbol('₹'),
            "SymRub" => self.insert_quick_symbol('₽'),
            "SymThb" => self.insert_quick_symbol('฿'),
            "SymCheck" => self.insert_quick_symbol('√'),
            "SymCross" => self.insert_quick_symbol('×'),
            "SymPlusMinus" => self.insert_quick_symbol('±'),
            "SymPermille" => self.insert_quick_symbol('‰'),
            "SymDegreeC" => self.insert_quick_symbol('℃'),
            "SymStar" => self.insert_quick_symbol('★'),
            "SymCircle1" => self.insert_quick_symbol('①'),
            "DvCircleInvalid" => self.show_invalid(ctx),
            "DvClearCircles" => { self.doc.analysis.circle_invalid = false; self.caches.invalid_cells.clear(); self.status = "已清除无效数据圈释".into(); }
            "DvClearValidation" => self.clear_dv_in_sel(),

            // 快捷会计币种（AccountingCur:CNY / HKD / USD / NONE ...）
            _ if action.starts_with("AccountingCur:") => {
                let code = &action["AccountingCur:".len()..];
                let fmt = sheetcore::currency::quick_accounting_format_by_code(code);
                if self.apply_repeatable_number_format(fmt)
                    && let Some(idx) = sheetcore::currency::find_by_code(code)
                {
                    let spec = sheetcore::currency::get(idx);
                    self.status = if spec.is_none() {
                        "已应用无符号会计格式".into()
                    } else {
                        format!("已应用会计格式：{} ({})", spec.zh_name, spec.code)
                    };
                }
            }
            // 快捷货币币种（CurrencyCur:CNY / USD / EUR / HKD ...）
            _ if action.starts_with("CurrencyCur:") => {
                let code = &action["CurrencyCur:".len()..];
                let fmt = sheetcore::currency::quick_currency_format_by_code(code);
                if self.apply_repeatable_number_format(fmt)
                    && let Some(idx) = sheetcore::currency::find_by_code(code)
                {
                    let spec = sheetcore::currency::get(idx);
                    self.status = format!("已应用货币格式：{} ({})", spec.zh_name, spec.code);
                }
            }
            // UI-11.4：函数库「最近使用的函数」菜单项（InsertFn:NAME）
            _ if action.starts_with("InsertFn:") => {
                let name = action["InsertFn:".len()..].to_string();
                self.insert_formula_at_caret(&format!("={name}()"));
                crate::fnrecent::record(&name);
                self.status = format!("已插入函数 {name}，接着点选参数区域");
            }
            // 其余（字体/字号/下拉里带值的项）已在上面处理
            _ => {
                // UI-30：未命中的命令必须留痕并让用户看见，不能只写环境变量日志。
                self.app.unhandled_action = Some(action.to_string());
                self.status = crate::i18n::pick(
                    "该功能暂未支持",
                    "This feature is not yet supported",
                )
                .into();
                if crate::debug_flags::ribbon_log() {
                    eprintln!("[ribbon] 未实现的命令：{action}");
                }
            }
        }
    }
}

fn parse_rgb_hex6(hex: &str) -> Option<[u8; 3]> {
    let s = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r, g, b])
}
