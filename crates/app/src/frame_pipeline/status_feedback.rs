//! Persistent, read-only feedback for the active sheet. Only ungrouping changes
//! interaction state. Filter conditions are formatted on demand inside the popup.
use super::{
    EditMode, EditSpot, EditState, FramePipelineRef, formula_expects_ref_at_caret,
    formula_help_at_with_recent,
};
use crate::i18n::{is_en, pick};
use crate::structural_ops::filter_match_counts;
use eframe::egui;
use sheetcore::sort_filter::{ColorFilter, Filter};
use sheetcore::{Sheet, cell_name};

pub(super) struct Feedback {
    pub mode: &'static str,
    pub hint: &'static str,
    details: String,
    group: Option<String>,
    filter: Option<String>,
    manual: Option<String>,
}

// Match the two editors' arrow dispatch. F2 toggles only in the in-cell editor.
// IME and completion consume keys before reference picking.
fn mode_label(ed: Option<&EditState>, recent: &[String], compact: bool) -> (&'static str, &'static str) {
    let Some(ed) = ed else {
        return (pick("就绪", "Ready"), "");
    };
    if ed.ime_composing {
        return (pick("输入法组字", "IME input"), "");
    }
    if !ed.buf.starts_with('=') {
        return (
            if ed.mode == EditMode::Edit {
                pick("编辑", "Edit")
            } else {
                pick("输入", "Enter")
            },
            "",
        );
    }
    if !ed.is_help_dismissed()
        && formula_help_at_with_recent(&ed.buf, ed.caret, recent).is_some_and(|h| !h.suggestions.is_empty())
    {
        return (
            pick("↑↓ 选择函数", "↑↓ Choose function"),
            pick(
                "Tab 接受，Esc 收起候选",
                "Tab to accept, Esc to dismiss suggestions",
            ),
        );
    }
    let point = ed.mode == EditMode::Point
        || (ed.mode == EditMode::Enter && formula_expects_ref_at_caret(&ed.buf, ed.caret));
    if ed.spot == EditSpot::FormulaBar {
        return (
            if point {
                pick("方向键选引用", "Arrows select references")
            } else {
                pick("方向键移光标", "Arrows move caret")
            },
            "",
        );
    }
    if point {
        (
            if compact {
                pick("选引用 · F2", "Pick refs · F2")
            } else {
                pick("方向键选引用 · F2 切换", "Arrows select refs · F2 to switch")
            },
            pick(
                "按 F2 编辑公式文本，再用方向键移动光标",
                "Press F2 to move the caret within the formula.",
            ),
        )
    } else if ed.mode == EditMode::Edit {
        (
            if compact {
                pick("移光标 · F2", "Edit · F2")
            } else {
                pick("方向键移光标 · F2 切换", "Arrows move caret · F2 to switch")
            },
            pick(
                "按 F2 回到输入模式。在运算符、左括号或逗号后可用方向键选引用。",
                "Press F2 to return to entry mode. After an operator, opening parenthesis or comma, arrows select references.",
            ),
        )
    } else {
        (
            if compact {
                pick("输入 · F2", "Enter · F2")
            } else {
                pick(
                    "方向键提交并移动 · F2 切换",
                    "Arrows commit and move · F2 to switch",
                )
            },
            pick("按 F2 编辑公式文本", "Press F2 to edit the formula text."),
        )
    }
}

fn active_filter(sh: &Sheet, (row, col): (u32, u32)) -> Option<(&Filter, usize)> {
    let mut current = None;
    let mut count = 0;
    for f in sh.filters().filter(|f| f.has_any_active()) {
        count += 1;
        let (top, left, bottom, right) = f.range;
        if current.is_none() || ((top..=bottom).contains(&row) && (left..=right).contains(&col)) {
            current = Some(f);
        }
    }
    current.map(|f| (f, count))
}

type FilterCountKey = (
    u64,
    u64,
    u64,
    crate::grid::CellRect,
    Option<crate::grid::CellRect>,
);

fn filter_label(ctx: &egui::Context, sh: &Sheet, sel: (u32, u32)) -> Option<String> {
    let (f, count) = active_filter(sh, sel)?;
    // A fragmented million-row filter can have hundreds of thousands of runs.
    // Keep only the current range's result, invalidated on any visibility change.
    let id = egui::Id::new("status_filter_counts");
    let key = (
        sh.identity,
        sh.hidden_rows.revision(),
        sh.merges_revision(),
        f.range,
        sh.used_bounds(),
    );
    let old = ctx.data(|data| data.get_temp::<(FilterCountKey, (usize, usize))>(id));
    let (shown, total) = match old {
        Some((cached_key, counts)) if cached_key == key => counts,
        _ => {
            let counts = filter_match_counts(sh, f).unwrap_or((0, 0));
            ctx.data_mut(|data| data.insert_temp(id, (key, counts)));
            counts
        }
    };
    let mut label = if is_en() {
        format!("Filtered {shown}/{total} rows")
    } else {
        format!("已筛选 {shown}/{total} 行")
    };
    if count > 1 {
        label.push_str(&format!(" +{}", count - 1));
    }
    Some(label)
}

impl Feedback {
    pub fn new(ui: &egui::Ui, rd: &FramePipelineRef<'_>, recent: &[String], skipped: usize) -> Self {
        let (mode, hint) = mode_label(rd.editing.as_ref(), recent, false);
        let sh = rd.wb.sheet(rd.sheet_idx);
        let sheets = &rd.interaction.selected_sheets;
        let n = sheets.len();
        let group = (n > 1 && sheets.contains(&rd.sheet_idx)).then(|| {
            if is_en() {
                format!("Editing {n} sheets · Ungroup")
            } else {
                format!("同步编辑 {n} 张表 · 取消分组")
            }
        });
        let manual = (skipped > 0).then(|| {
            if is_en() {
                format!(
                    "Stats skip {skipped} manually hidden {}",
                    if skipped == 1 { "row" } else { "rows" }
                )
            } else {
                format!("统计已跳过 {skipped} 行（手动隐藏）")
            }
        });
        let mut result = Self {
            mode,
            hint,
            details: String::new(),
            group,
            filter: filter_label(ui.ctx(), sh, rd.sel),
            manual,
        };
        // Leave the stats menu and at least one statistic reachable whenever possible.
        let available = (ui.max_rect().width() - 448.0).max(132.0);
        if result.preferred_width(ui) > available {
            result.details = [
                Some(mode),
                result.group.as_deref(),
                result.filter.as_deref(),
                result.manual.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
            if result.group.is_some() {
                result.group = Some(if is_en() {
                    format!("{n} sheets · Ungroup")
                } else {
                    format!("同步 {n} 表 · 取消分组")
                });
            }
            if result.manual.is_some() {
                result.manual = Some(if is_en() {
                    format!("Skip {skipped} manually hidden")
                } else {
                    format!("跳过手动隐藏 {skipped} 行")
                });
            }
            result.mode = mode_label(rd.editing.as_ref(), recent, true).0;
        }
        // Preserve both actions before hiding secondary text. Full counts and
        // keyboard hints remain available on every compact indicator.
        if result.group.is_some() && result.preferred_width(ui) > available {
            result.group = Some(pick("取消分组", "Ungroup").to_owned());
        }
        if result.manual.is_some() && result.preferred_width(ui) > available {
            result.manual = Some(if is_en() {
                format!("{skipped} hidden")
            } else {
                format!("手动隐藏 {skipped} 行")
            });
        }
        if result.filter.is_some() && result.preferred_width(ui) > available {
            result.filter = Some(pick("已筛选", "Filtered").to_owned());
        }
        if result.manual.is_some() && result.preferred_width(ui) > available {
            result.manual = None;
        }
        result
    }

    pub fn tooltip(&self, help: &str) -> String {
        if self.details.is_empty() {
            help.to_owned()
        } else {
            format!("{}\n{help}", self.details)
        }
    }

    pub fn preferred_width(&self, ui: &egui::Ui) -> f32 {
        if self.mode == pick("就绪", "Ready")
            && self.group.is_none()
            && self.filter.is_none()
            && self.manual.is_none()
        {
            return 64.0;
        }
        let measure = |s: &str| {
            ui.painter()
                .layout_no_wrap(
                    s.to_owned(),
                    egui::FontId::proportional(11.0),
                    ui.visuals().text_color(),
                )
                .size()
                .x
        };
        20.0 + measure(self.mode)
            + self.group.as_deref().map_or(0.0, |s| measure(s) + 18.0)
            + self.filter.as_deref().map_or(0.0, |s| measure(s) + 18.0)
            + self.manual.as_deref().map_or(0.0, |s| measure(s) + 6.0)
    }

    pub fn draw(&self, ui: &mut egui::Ui, rd: &FramePipelineRef<'_>) -> (bool, bool) {
        let pal = crate::theme::palette();
        let mut ungroup = false;
        let mut popup = false;
        if let Some(label) = &self.group {
            ungroup = crate::ui_kit::badge_button(
                ui, egui::RichText::new(label).size(11.0).color(pal.warn_fg),
                pal.warn_bg, egui::Stroke::new(1.0_f32, pal.warn_border()),
            )
                .on_hover_text(self.tooltip(pick(
                    "编辑会同时影响多张工作表。点击取消分组，保留当前工作表和选区。",
                    "Edits affect multiple sheets. Click to ungroup and keep the active sheet and selection.",
                )))
                .clicked();
        }
        let popup_id = egui::Id::new("status_filter_conditions");
        if let Some(label) = &self.filter {
            let resp = crate::ui_kit::badge_button(
                ui, egui::RichText::new(label).size(11.0).color(pal.info_fg),
                pal.info_bg, egui::Stroke::new(1.0_f32, pal.info_border()),
            )
                .on_hover_text(self.tooltip(pick(
                    "点击查看所有筛选条件。匹配行包含手动隐藏的行，共用行的其他筛选也会影响计数。+ 表示还有其他筛选区域。",
                    "Click to view all filters. Counts include manually hidden matches and reflect other filters on shared rows. + indicates additional filtered ranges.",
                )));
            if resp.clicked() {
                ui.memory_mut(|m| m.toggle_popup(popup_id));
            }
            popup = egui::popup_above_or_below_widget(
                ui,
                popup_id,
                &resp,
                egui::AboveOrBelow::Above,
                egui::PopupCloseBehavior::CloseOnClickOutside,
                |ui| show_conditions(ui, popup_id, rd),
            )
            .is_some();
        } else if ui.memory(|m| m.is_popup_open(popup_id)) {
            ui.memory_mut(|m| m.close_popup());
        }
        if !popup {
            ui.ctx()
                .data_mut(|data| data.remove::<std::sync::Arc<FilterLabels>>(popup_id));
        }
        if let Some(label) = &self.manual {
            ui.label(egui::RichText::new(label).size(11.0).color(pal.text))
                .on_hover_text(pick("状态栏统计排除手动隐藏行和筛选隐藏行，仍计入隐藏列。", "Status bar totals exclude manually hidden and filtered-out rows. Hidden columns are included."));
        }
        (ungroup, popup)
    }
}

type ChoiceSets = sheetcore::model::CellMetadata<u32, std::collections::HashSet<String>>;
type ChoicesByColumn = std::collections::HashMap<(crate::grid::CellRect, u32), Vec<String>>;

/// Kept only for the open popup. The input maps are copy-on-write, so checking
/// their identities does not walk a large selection on each frame.
struct FilterLabels {
    sheet: u64,
    cells: sheetcore::store::CellVersion,
    styles: u64,
    merges: u64,
    dates: sheetcore::model::DateSystem,
    sets: Vec<(crate::grid::CellRect, ChoiceSets)>,
    labels: std::sync::OnceLock<ChoicesByColumn>,
}

impl FilterLabels {
    fn load(&self, sh: &Sheet, styles: &sheetcore::style::StyleTable) {
        let mut output = ChoicesByColumn::new();
        for (range, sets) in &self.sets {
            for (&col, allowed) in sets {
                if allowed.is_empty() {
                    continue;
                }
                // Match the dropdown's key/label conversion. Include choices currently
                // hidden by a different column, since they are still part of the rule.
                let (choices, _) = sheetcore::sort_filter::cascading_column_choices_with_counts_and_hidden(
                    sh, *range, col, styles, self.dates, None,
                );
                let mut labels: std::collections::HashMap<_, _> = choices
                    .into_iter()
                    .filter(|(key, label, _)| allowed.contains(key) && !label.is_empty() && key != label)
                    .map(|(key, label, _)| (key, label))
                    .collect();
                let mut selected: Vec<_> = allowed
                    .iter()
                    .map(|key| labels.remove(key).unwrap_or_else(|| key.clone()))
                    .collect();
                selected.sort_unstable();
                output.insert((*range, col), selected);
            }
        }
        let _ = self.labels.set(output);
    }

    fn for_popup(ctx: &egui::Context, id: egui::Id, rd: &FramePipelineRef<'_>) -> std::sync::Arc<Self> {
        use std::sync::Arc;
        let sh = rd.wb.sheet(rd.sheet_idx);
        // The worker is the only owner of its permit. Closing the popup discards
        // the result cache, but cannot start a second concurrent million-row scan.
        let slot = id.with("labels_in_flight");
        let pending = ctx.data(|data| {
            data.get_temp::<std::sync::Weak<()>>(slot)
                .is_some_and(|permit| permit.strong_count() != 0)
        });
        if let Some(cache) = ctx.data(|data| data.get_temp::<Arc<Self>>(id))
            && (pending || cache.labels.get().is_some())
            && cache.sheet == sh.identity
            && &cache.cells == sh.cell_version()
            && cache.styles == sh.display_style_revision()
            && cache.merges == sh.merges_revision()
            && cache.dates == rd.wb.date_system
            && cache.sets.len() == sh.filters().filter(|f| !f.allows.is_empty()).count()
            && cache
                .sets
                .iter()
                .zip(sh.filters().filter(|f| !f.allows.is_empty()))
                .all(|((range, sets), f)| *range == f.range && sets.ptr_eq(&f.allows))
        {
            return cache;
        }
        let cache = Arc::new(Self {
            sheet: sh.identity,
            cells: sh.cell_version().clone(),
            styles: sh.display_style_revision(),
            merges: sh.merges_revision(),
            dates: rd.wb.date_system,
            sets: sh
                .filters()
                .filter(|f| !f.allows.is_empty())
                .map(|f| (f.range, f.allows.clone()))
                .collect(),
            labels: std::sync::OnceLock::new(),
        });
        let rows = cache
            .sets
            .iter()
            .map(|(r, cols)| u64::from(r.2.saturating_sub(r.0)) * cols.len() as u64)
            .sum::<u64>();
        if rows > 2048 {
            if pending {
                // Never cache an unsubmitted request. Once the old job finishes,
                // the next frame will launch the newest request from live state.
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return cache;
            }
            let permit = Arc::new(());
            ctx.data_mut(|data| data.insert_temp(slot, Arc::downgrade(&permit)));
            let mut sheet = sh.search_snapshot();
            sheet.merges = sh.merges.clone();
            let styles = rd.wb.styles.clone();
            let worker = cache.clone();
            let wake = ctx.clone();
            crate::bg_gate::spawn_named("cellan-frame-pipeline-status-feedback", move || {
                worker.load(&sheet, &styles);
                drop(permit);
                wake.request_repaint();
            });
        } else {
            cache.load(sh, &rd.wb.styles);
        }
        ctx.data_mut(|data| data.insert_temp(id, cache.clone()));
        cache
    }
}

fn show_conditions(ui: &mut egui::Ui, id: egui::Id, rd: &FramePipelineRef<'_>) {
    let sh = rd.wb.sheet(rd.sheet_idx);
    let Some((active, _)) = active_filter(sh, rd.sel) else {
        return;
    };
    let screen = ui.ctx().screen_rect();
    let labels = FilterLabels::for_popup(ui.ctx(), id, rd);
    ui.set_width((screen.width() - 48.0).clamp(160.0, 360.0));
    ui.strong(pick("当前筛选条件", "Active filters"));
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .max_height((screen.height() * 0.5).min(280.0))
        .show(ui, |ui| {
            // First show the range whose counts the status bar reports.
            for f in std::iter::once(active).chain(
                sh.filters()
                    .filter(|f| f.range != active.range && f.has_any_active()),
            ) {
                let (top, left, bottom, right) = f.range;
                let range = format!("{}:{}", cell_name(top, left), cell_name(bottom, right));
                let table = sh.tables.iter().find(|t| t.filter_range() == Some(f.range));
                let name = table.map_or(pick("工作表", "Sheet"), |t| t.name.as_str());
                ui.separator();
                ui.strong(format!("{name} · {range}"));
                let columns: std::collections::BTreeSet<_> = f
                    .allows
                    .keys()
                    .chain(f.criteria.keys())
                    .chain(f.date_groups.keys())
                    .chain(f.top_filters.keys())
                    .chain(f.dynamic_filters.keys())
                    .chain(f.color_filters.keys())
                    .chain(f.multi_color_filters.keys())
                    .copied()
                    .filter(|&col| f.has_col(col))
                    .collect();
                for col in columns {
                    let title = rd.wb.display_cell(rd.sheet_idx, top, col);
                    let address = cell_name(top, col);
                    let title = if title.trim().is_empty() {
                        address
                    } else {
                        format!("{title} ({address})")
                    };
                    let values = labels.labels.get().and_then(|m| m.get(&(f.range, col)));
                    ui.push_id((sh.identity, f.range, col), |ui| {
                        show_condition(ui, &title, f, col, values.map(Vec::as_slice))
                    });
                }
            }
        });
    ui.separator();
    ui.weak(pick(
        "手动隐藏的匹配行计入筛选结果，选区统计会跳过这些行。",
        "Filter counts include manually hidden matches. Selection totals skip those rows.",
    ));
}

const PREVIEW_COUNT: usize = 6;

fn sample_values(mut items: impl ExactSizeIterator<Item = String>) -> String {
    let count = items.len();
    let mut sample: Vec<_> = items.by_ref().take(PREVIEW_COUNT).collect();
    sample.sort_unstable();
    let mut label = sample.join(pick("、", ", "));
    if count > sample.len() {
        label.push_str(&if is_en() {
            format!(" … ({count} values)")
        } else {
            format!(" … 共 {count} 项")
        });
    }
    label
}

// Read-only details. Don't clone entire value sets or build widgets for off-screen rows.
fn show_all_values(ui: &mut egui::Ui, label: &str, items: impl ExactSizeIterator<Item = String>) {
    if items.len() <= PREVIEW_COUNT {
        return;
    }
    let pal = crate::theme::palette();
    let toggle_id = ui.make_persistent_id(("filter_all_values_open", label));
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(toggle_id).unwrap_or(false));
    let (hdr_rect, hdr_resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(80.0), 22.0),
        egui::Sense::click(),
    );
    if hdr_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(
            hdr_rect,
            f32::from(crate::tokens::surface::CONTROL_R),
            pal.hover,
        );
    }
    let caret_c = egui::pos2(hdr_rect.left() + 8.0, hdr_rect.center().y);
    if open {
        crate::ui_kit::caret(ui, caret_c, pal.text_weak);
    } else {
        crate::ui_kit::caret_right(ui, caret_c, pal.text_weak);
    }
    ui.painter().text(
        egui::pos2(hdr_rect.left() + 18.0, hdr_rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(11.0),
        pal.text_weak,
    );
    crate::ui_kit::focus_ring(ui, &hdr_resp, hdr_rect, f32::from(crate::tokens::surface::CONTROL_R));
    crate::ui_kit::a11y_name(&hdr_resp, label, true, Some(open));
    if hdr_resp.clicked() {
        open = !open;
        ui.ctx().data_mut(|d| d.insert_temp(toggle_id, open));
    }
    if open {
        ui.indent(("filter_all_values_body", label), |ui| {
            crate::ui_kit::style_list_scrollbar(ui);
            let height = ui.text_style_height(&egui::TextStyle::Body);
            egui::ScrollArea::vertical()
                .id_salt(label)
                .auto_shrink([false, false])
                .max_height(110.0)
                .show_rows(ui, height, items.len(), |ui, rows| {
                    for value in items.skip(rows.start).take(rows.len()) {
                        ui.add(egui::Label::new(value.as_str()).truncate())
                            .on_hover_text(value);
                    }
                });
        });
    }
}

fn show_condition(ui: &mut egui::Ui, title: &str, f: &Filter, col: u32, labels: Option<&[String]>) {
    use crate::app_dialogs::{cmp_op_label, dyn_filter_label};
    let mut parts = Vec::new();
    let mut selected = Vec::new();
    let values = labels.map(|values| {
        values.iter().map(|s| {
            if s.is_empty() {
                pick("(空白)", "(Blanks)").to_owned()
            } else {
                s.clone()
            }
        })
    });
    let dates = f.date_groups.get(&col).filter(|d| !d.is_empty()).map(|dates| {
        dates.iter().map(|d| match (d.month, d.day) {
            (Some(m), Some(day)) => format!("{}-{m:02}-{day:02}", d.year),
            (Some(m), None) => format!("{}-{m:02}", d.year),
            _ => d.year.to_string(),
        })
    });
    if let Some(items) = &values {
        selected.push(sample_values(items.clone()));
    } else if f.allows.get(&col).is_some_and(|v| !v.is_empty()) {
        selected.push(pick("正在读取筛选值…", "Loading filter values…").to_owned());
    }
    if let Some(items) = &dates {
        selected.push(sample_values(items.clone()));
    }
    if !selected.is_empty() {
        parts.push(selected.join(pick(" 或 ", " or ")));
    } else if f.allows.contains_key(&col) {
        parts.push(pick("未选择任何值", "No values selected").to_owned());
    }
    if let Some(c) = f.criteria.get(&col) {
        let mut label = format!("{} {}", cmp_op_label(c.op), c.val);
        if let Some(val2) = &c.val2 {
            label.push_str(&format!(" – {val2}"));
        }
        if let Some((and, op, value)) = &c.second {
            let join = if *and {
                pick("且", "and")
            } else {
                pick("或", "or")
            };
            label.push_str(&format!(" {join} {} {value}", cmp_op_label(*op)));
        }
        parts.push(label);
    }
    if let Some(t) = f.top_filters.get(&col) {
        let which = if t.top {
            pick("前", "Top")
        } else {
            pick("后", "Bottom")
        };
        let unit = if t.percent { "%" } else { pick(" 项", " items") };
        parts.push(format!("{which} {}{unit}", t.count));
    }
    if let Some(d) = f.dynamic_filters.get(&col) {
        parts.push(dyn_filter_label(*d).to_owned());
    }
    let colors = f.col_colors(col);
    let colors = colors.iter().map(|color| match color {
        ColorFilter::Fill(None) => pick("无填充", "No fill").to_owned(),
        ColorFilter::Fill(Some([r, g, b])) => {
            format!("{} #{r:02X}{g:02X}{b:02X}", pick("填充色", "Fill"))
        }
        ColorFilter::Font([r, g, b]) => format!("{} #{r:02X}{g:02X}{b:02X}", pick("字体色", "Font")),
    });
    if colors.len() > 0 {
        parts.push(sample_values(colors.clone()));
    }
    let text = parts.join(pick(" 且 ", " and "));
    ui.add(egui::Label::new(format!("{title}  ·  {text}")).wrap());
    if let Some(items) = values {
        show_all_values(ui, pick("查看全部值", "Show all values"), items);
    }
    if let Some(items) = dates {
        show_all_values(ui, pick("查看全部日期", "Show all dates"), items);
    }
    show_all_values(ui, pick("查看全部颜色", "Show all colors"), colors);
}
