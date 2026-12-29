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
        let popup_id = filter_popup_id();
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
            cancel_and_clear_popup_caches(ui.ctx(), popup_id);
        }
        if let Some(label) = &self.manual {
            ui.label(egui::RichText::new(label).size(11.0).color(pal.text))
                .on_hover_text(pick("状态栏统计排除手动隐藏行和筛选隐藏行，仍计入隐藏列。", "Status bar totals exclude manually hidden and filtered-out rows. Hidden columns are included."));
        }
        (ungroup, popup)
    }
}

const FILTER_POPUP_ID: &str = "status_filter_conditions";
const FILTER_IN_FLIGHT_KEY: &str = "labels_in_flight";
const FILTER_OPEN_SECTIONS_KEY: &str = "open_sections";

fn filter_popup_id() -> egui::Id {
    egui::Id::new(FILTER_POPUP_ID)
}

type ChoiceSets = sheetcore::model::CellMetadata<u32, std::collections::HashSet<String>>;
type ChoicesByColumn = std::collections::HashMap<(crate::grid::CellRect, u32), Vec<String>>;
type SectionKey = (crate::grid::CellRect, u32, &'static str);

#[derive(Clone, Default)]
struct OpenFilterSections {
    sheet: u64,
    sections: std::collections::HashSet<SectionKey>,
}

#[derive(Clone)]
struct InFlightFilterScan {
    sheet: u64,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    permit: std::sync::Weak<()>,
}

impl InFlightFilterScan {
    fn is_running(&self) -> bool {
        self.permit.strong_count() != 0
    }

    fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

fn cancel_and_clear_popup_caches(ctx: &egui::Context, popup_id: egui::Id) {
    let slot = popup_id.with(FILTER_IN_FLIGHT_KEY);
    let open_sections_id = popup_id.with(FILTER_OPEN_SECTIONS_KEY);
    let (cached, in_flight) = ctx.data_mut(|data| {
        let cached = data.get_temp::<std::sync::Arc<FilterLabels>>(popup_id);
        let in_flight = data.get_temp::<InFlightFilterScan>(slot);
        data.remove::<std::sync::Arc<FilterLabels>>(popup_id);
        // Cancellation is only noticed between columns. Remember a scan that is still winding
        // down, so reopening the popup waits for it instead of stacking a second one.
        if !in_flight.as_ref().is_some_and(InFlightFilterScan::is_running) {
            data.remove::<InFlightFilterScan>(slot);
        }
        data.remove::<std::sync::Weak<()>>(slot);
        data.remove::<OpenFilterSections>(open_sections_id);
        (cached, in_flight)
    });
    if let Some(c) = cached {
        c.cancel();
    }
    if let Some(f) = in_flight {
        f.cancel();
    }
}

pub(super) fn clear_on_start(ctx: &egui::Context) {
    let popup_id = filter_popup_id();
    if ctx.memory(|m| m.is_popup_open(popup_id)) {
        ctx.memory_mut(|m| m.close_popup());
    }
    cancel_and_clear_popup_caches(ctx, popup_id);
    ctx.data_mut(|data| {
        data.remove::<InFlightFilterScan>(popup_id.with(FILTER_IN_FLIGHT_KEY));
        data.remove_temp::<(FilterCountKey, (usize, usize))>(egui::Id::new(
            "status_filter_counts",
        ));
    });
}

/// Kept only for the open popup. The input maps are copy-on-write, so checking
/// their identities does not walk a large selection on each frame.
struct FilterLabels {
    sheet: u64,
    cells: sheetcore::store::CellVersion,
    styles: u64,
    merges: u64,
    dates: sheetcore::model::DateSystem,
    sets: Vec<(crate::grid::CellRect, ChoiceSets)>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    labels: std::sync::OnceLock<ChoicesByColumn>,
}

impl FilterLabels {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn load(&self, sh: &Sheet, styles: &sheetcore::style::StyleTable) -> bool {
        let mut output = ChoicesByColumn::new();
        for (range, sets) in &self.sets {
            for (&col, allowed) in sets {
                if self.is_cancelled() {
                    return false;
                }
                if allowed.is_empty() {
                    continue;
                }
                // Match the dropdown's key/label conversion (preserving already-formatted keys
                // while still formatting legacy/raw keys against column styles). Include choices
                // currently hidden by a different column, since they are still part of the rule.
                let selected = sheetcore::sort_filter::resolve_filter_allow_display_labels(
                    sh, *range, col, styles, self.dates, allowed,
                );
                if self.is_cancelled() {
                    return false;
                }
                output.insert((*range, col), selected);
            }
        }
        if self.is_cancelled() {
            return false;
        }
        let _ = self.labels.set(output);
        true
    }

    fn for_popup(
        ctx: &egui::Context,
        id: egui::Id,
        rd: &FramePipelineRef<'_>,
    ) -> std::sync::Arc<Self> {
        use std::sync::{
            Arc, Weak,
            atomic::AtomicBool,
        };
        let sh = rd.wb.sheet(rd.sheet_idx);
        let slot = id.with(FILTER_IN_FLIGHT_KEY);
        let (cached, in_flight, external_pending) = ctx.data(|data| {
            let cached = data.get_temp::<Arc<Self>>(id);
            let in_flight = data.get_temp::<InFlightFilterScan>(slot);
            let external_pending = data
                .get_temp::<Weak<()>>(slot)
                .is_some_and(|permit| permit.strong_count() != 0);
            (cached, in_flight, external_pending)
        });
        if let Some(cache) = cached.as_ref()
            && !cache.is_cancelled()
            && (in_flight.as_ref().is_some_and(|scan| {
                scan.is_running() && Arc::ptr_eq(&scan.cancel, &cache.cancel)
            }) || cache.labels.get().is_some())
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
            return cache.clone();
        }
        // Cancel any stale/superseded in-flight scan so switching sheets, changing filters,
        // or opening a different workbook's popup never keeps obsolete work running.
        if let Some(old) = cached {
            old.cancel();
        }
        let same_sheet_running = in_flight
            .as_ref()
            .is_some_and(|scan| scan.sheet == sh.identity && scan.is_running());
        if let Some(old_scan) = in_flight {
            old_scan.cancel();
        }
        let cancel = Arc::new(AtomicBool::new(false));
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
            cancel: cancel.clone(),
            labels: std::sync::OnceLock::new(),
        });
        let rows = cache
            .sets
            .iter()
            .map(|(r, cols)| u64::from(r.2.saturating_sub(r.0)) * cols.len() as u64)
            .sum::<u64>();
        if rows > 2048 {
            if external_pending || same_sheet_running {
                // Never cache an unsubmitted request, and drop any stale cached entry so the
                // popup stays in the loading state until the active same-sheet scan exits.
                ctx.data_mut(|data| {
                    data.remove::<Arc<Self>>(id);
                });
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return cache;
            }
            let permit = Arc::new(());
            ctx.data_mut(|data| {
                data.remove::<Weak<()>>(slot);
                data.insert_temp(
                    slot,
                    InFlightFilterScan {
                        sheet: sh.identity,
                        cancel,
                        permit: Arc::downgrade(&permit),
                    },
                );
                data.insert_temp(id, cache.clone());
            });
            let mut sheet = sh.search_snapshot();
            sheet.merges = sh.merges.clone();
            let styles = rd.wb.styles.clone();
            let worker = cache.clone();
            let wake = ctx.clone();
            crate::bg_gate::spawn_named("cellan-frame-pipeline-status-feedback", move || {
                let _ = worker.load(&sheet, &styles);
                drop(permit);
                wake.request_repaint();
            });
        } else {
            if !same_sheet_running {
                ctx.data_mut(|data| {
                    data.remove::<InFlightFilterScan>(slot);
                });
            }
            let _ = cache.load(sh, &rd.wb.styles);
            ctx.data_mut(|data| data.insert_temp(id, cache.clone()));
        }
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
    let open_sections_id = id.with(FILTER_OPEN_SECTIONS_KEY);
    let existing = ui
        .ctx()
        .data(|d| d.get_temp::<OpenFilterSections>(open_sections_id));
    let sheet_changed = existing.as_ref().is_some_and(|s| s.sheet != sh.identity);
    let mut open_sections = existing
        .filter(|s| s.sheet == sh.identity)
        .unwrap_or_else(|| OpenFilterSections {
            sheet: sh.identity,
            sections: std::collections::HashSet::new(),
        });
    let mut open_sections_dirty = sheet_changed;
    ui.set_width((screen.width() - 48.0).clamp(160.0, 360.0));
    ui.strong(pick("当前筛选条件", "Active filters"));
    egui::ScrollArea::vertical()
        .id_salt("filter_conditions_scroll")
        .auto_shrink([false, true])
        .max_height((screen.height() * 0.5).min(280.0))
        .show(ui, |ui| {
            // First show the range whose counts the status bar reports.
            for (filter_idx, f) in std::iter::once(active)
                .chain(
                    sh.filters()
                        .filter(|f| f.range != active.range && f.has_any_active()),
                )
                .enumerate()
            {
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
                for (col_idx, col) in columns.into_iter().enumerate() {
                    let title = rd.wb.display_cell(rd.sheet_idx, top, col);
                    let address = cell_name(top, col);
                    let title = if title.trim().is_empty() {
                        address
                    } else {
                        format!("{title} ({address})")
                    };
                    let values = labels.labels.get().and_then(|m| m.get(&(f.range, col)));
                    // Keep popup widget/ScrollArea IDs scoped to the active popup indices rather
                    // than `sh.identity` or `f.range`, so closing/opening workbooks never leaks
                    // permanent entries in `egui::Memory::data`.
                    ui.push_id((filter_idx, col_idx), |ui| {
                        show_condition(
                            ui,
                            &title,
                            f,
                            col,
                            values.map(Vec::as_slice),
                            &mut open_sections.sections,
                            &mut open_sections_dirty,
                        )
                    });
                }
            }
        });
    if open_sections_dirty {
        ui.ctx().data_mut(|d| {
            if open_sections.sections.is_empty() {
                d.remove_temp::<OpenFilterSections>(open_sections_id);
            } else {
                d.insert_temp(open_sections_id, open_sections);
            }
        });
    }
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
fn show_all_values(
    ui: &mut egui::Ui,
    section_key: SectionKey,
    label: &str,
    items: impl ExactSizeIterator<Item = String>,
    open_sections: &mut std::collections::HashSet<SectionKey>,
    open_sections_dirty: &mut bool,
) {
    if items.len() <= PREVIEW_COUNT {
        return;
    }
    let pal = crate::theme::palette();
    let mut open = open_sections.contains(&section_key);
    let mut just_opened = false;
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
        if open {
            open_sections.insert(section_key);
            just_opened = true;
        } else {
            open_sections.remove(&section_key);
        }
        *open_sections_dirty = true;
    }
    if open {
        let scroll_salt = section_key.2;
        ui.indent(("filter_all_values_body", scroll_salt), |ui| {
            crate::ui_kit::style_list_scrollbar(ui);
            let height = ui.text_style_height(&egui::TextStyle::Body);
            let mut sa = egui::ScrollArea::vertical()
                .id_salt(scroll_salt)
                .auto_shrink([false, false])
                .max_height(110.0);
            if just_opened {
                sa = sa.vertical_scroll_offset(0.0);
            }
            sa.show_rows(ui, height, items.len(), |ui, rows| {
                for value in items.skip(rows.start).take(rows.len()) {
                    ui.add(egui::Label::new(value.as_str()).truncate())
                        .on_hover_text(value);
                }
            });
        });
    }
}

fn show_condition(
    ui: &mut egui::Ui,
    title: &str,
    f: &Filter,
    col: u32,
    labels: Option<&[String]>,
    open_sections: &mut std::collections::HashSet<SectionKey>,
    open_sections_dirty: &mut bool,
) {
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
            (Some(m), Some(day)) => {
                use sheetcore::sort_filter::DateClock;
                let date = format!("{}-{m:02}-{day:02}", d.year);
                match d.clock {
                    DateClock::Unspecified => date,
                    DateClock::Hour(h) => format!("{date} {h:02}"),
                    DateClock::Minute(h, m) => format!("{date} {h:02}:{m:02}"),
                    DateClock::Second(h, m, s) => format!("{date} {h:02}:{m:02}:{s:02}"),
                }
            }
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
        show_all_values(
            ui,
            (f.range, col, "values"),
            pick("查看全部值", "Show all values"),
            items,
            open_sections,
            open_sections_dirty,
        );
    }
    if let Some(items) = dates {
        show_all_values(
            ui,
            (f.range, col, "dates"),
            pick("查看全部日期", "Show all dates"),
            items,
            open_sections,
            open_sections_dirty,
        );
    }
    show_all_values(
        ui,
        (f.range, col, "colors"),
        pick("查看全部颜色", "Show all colors"),
        colors,
        open_sections,
        open_sections_dirty,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_pipeline::FramePipelineHost;
    use sheetcore::{Cell, Value};
    use std::collections::HashSet;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn make_filtered_app(
        ctx: &egui::Context,
        rows: u32,
        allowed_count: usize,
    ) -> Box<crate::SheetApp> {
        let mut app = crate::SheetApp::new_with_context(ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        {
            let sh = &mut app.wb.sheets[0];
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("ColA".into()),
                    formula: None,
                },
            );
            let mut allowed = HashSet::new();
            for i in 1..=allowed_count as u32 {
                let v = format!("val_{i:02}");
                sh.set(
                    i,
                    0,
                    Cell {
                        value: Value::Text(v.clone().into()),
                        formula: None,
                    },
                );
                allowed.insert(v);
            }
            let mut f = Filter::new(0, 0, rows, 1);
            f.allows.insert(0, allowed);
            sh.filter = Some(f);
        }
        app
    }

    #[test]
    fn h4_filter_popup_sections_and_scroll_areas_stay_bounded_across_workbooks() {
        let _env = crate::test_env::TestEnv::new("h4-status-feedback-bounded");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let popup_id = filter_popup_id();
        let open_sections_id = popup_id.with(FILTER_OPEN_SECTIONS_KEY);

        let mut mem_after_first = 0usize;
        for idx in 0..20u32 {
            let app = make_filtered_app(&ctx, 12 + idx, 10);
            let range = app.wb.sheets[0].filter.as_ref().unwrap().range;
            let sheet_id = app.wb.sheets[0].identity;
            // Pre-expand the "values" section for this workbook so the inner ScrollArea renders
            ctx.data_mut(|d| {
                let mut set = HashSet::new();
                set.insert((range, 0, "values"));
                d.insert_temp(
                    open_sections_id,
                    OpenFilterSections {
                        sheet: sheet_id,
                        sections: set,
                    },
                );
            });
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let rd = app.ctx();
                    egui::Window::new("filter_popup_harness")
                        .id(popup_id)
                        .show(ctx, |ui| {
                            show_conditions(ui, popup_id, &rd);
                        });
                },
            );
            assert!(
                ctx.data(|d| d.get_temp::<OpenFilterSections>(open_sections_id).is_some()),
                "open section state should be present while popup is open"
            );
            cancel_and_clear_popup_caches(&ctx, popup_id);
            assert!(
                ctx.data(|d| d.get_temp::<OpenFilterSections>(open_sections_id).is_none()),
                "closing popup must remove OpenFilterSections from ctx.data"
            );
            if idx == 0 {
                mem_after_first = ctx.memory(|m| m.data.len());
            }
        }
        let mem_after_all = ctx.memory(|m| m.data.len());
        assert!(
            mem_after_all <= mem_after_first + 2,
            "opening/closing filter popup across 20 distinct workbooks/ranges must not leak egui::Memory entries (first={mem_after_first}, after={mem_after_all})"
        );
    }

    /// Cancellation is only observed between columns, so a closed popup's scan can still be
    /// walking a long column. Reopening must wait for it instead of stacking another snapshot.
    #[test]
    fn reopening_filter_popup_waits_for_cancelled_scan_of_same_sheet() {
        let _env = crate::test_env::TestEnv::new("filter-popup-reopen");
        let ctx = egui::Context::default();
        let popup_id = filter_popup_id();
        let slot = popup_id.with(FILTER_IN_FLIGHT_KEY);
        let app = make_filtered_app(&ctx, 3000, 3);
        let cancel = Arc::new(AtomicBool::new(false));
        let permit = Arc::new(());
        ctx.data_mut(|d| {
            d.insert_temp(
                slot,
                InFlightFilterScan {
                    sheet: app.wb.sheet(0).identity,
                    cancel: cancel.clone(),
                    permit: Arc::downgrade(&permit),
                },
            );
        });

        cancel_and_clear_popup_caches(&ctx, popup_id);
        assert!(cancel.load(Ordering::Acquire));
        let _ = FilterLabels::for_popup(&ctx, popup_id, &app.ctx());
        assert!(
            ctx.data(|d| d.get_temp::<Arc<FilterLabels>>(popup_id).is_none()),
            "reopening must not start a second scan while the cancelled one is still running"
        );

        drop(permit);
        let labels = FilterLabels::for_popup(&ctx, popup_id, &app.ctx());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while labels.labels.get().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(labels.labels.get().is_some(), "the reopened popup must load once it exits");

        // Nothing is left behind once the scan has ended.
        while ctx.data(|d| {
            d.get_temp::<InFlightFilterScan>(slot).is_some_and(|scan| scan.is_running())
        }) && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        cancel_and_clear_popup_caches(&ctx, popup_id);
        assert!(ctx.data(|d| d.get_temp::<InFlightFilterScan>(slot).is_none()));
    }

    #[test]
    fn m5_filter_labels_cancels_on_close_and_start_and_does_not_block_other_workbook() {
        let _env = crate::test_env::TestEnv::new("m5-filter-labels-cancel");
        let ctx = egui::Context::default();
        let popup_id = filter_popup_id();
        let slot = popup_id.with(FILTER_IN_FLIGHT_KEY);

        // 1) Pre-cancelled FilterLabels::load aborts before inserting output
        let app_small = make_filtered_app(&ctx, 10, 4);
        let sh_small = app_small.wb.sheet(0);
        let cancelled = FilterLabels {
            sheet: sh_small.identity,
            cells: sh_small.cell_version().clone(),
            styles: sh_small.display_style_revision(),
            merges: sh_small.merges_revision(),
            dates: app_small.wb.date_system,
            sets: sh_small
                .filters()
                .filter(|f| !f.allows.is_empty())
                .map(|f| (f.range, f.allows.clone()))
                .collect(),
            cancel: Arc::new(AtomicBool::new(true)),
            labels: std::sync::OnceLock::new(),
        };
        assert!(!cancelled.load(sh_small, &app_small.wb.styles));
        assert!(cancelled.labels.get().is_none());

        // 2) Same unchanged active request (>2048 rows) deduplicates in-flight scan
        let mut app_a = make_filtered_app(&ctx, 3000, 3);
        let sh_a_id = app_a.wb.sheet(0).identity;
        let cancel_a = Arc::new(AtomicBool::new(false));
        let held_permit_a = Arc::new(());
        let cached_a = Arc::new(FilterLabels {
            sheet: sh_a_id,
            cells: app_a.wb.sheet(0).cell_version().clone(),
            styles: app_a.wb.sheet(0).display_style_revision(),
            merges: app_a.wb.sheet(0).merges_revision(),
            dates: app_a.wb.date_system,
            sets: app_a
                .wb
                .sheet(0)
                .filters()
                .filter(|f| !f.allows.is_empty())
                .map(|f| (f.range, f.allows.clone()))
                .collect(),
            cancel: cancel_a.clone(),
            labels: std::sync::OnceLock::new(),
        });
        ctx.data_mut(|d| {
            d.insert_temp(popup_id, cached_a.clone());
            d.insert_temp(
                slot,
                InFlightFilterScan {
                    sheet: sh_a_id,
                    cancel: cancel_a.clone(),
                    permit: Arc::downgrade(&held_permit_a),
                },
            );
        });
        let reused = FilterLabels::for_popup(&ctx, popup_id, &app_a.ctx());
        assert!(
            Arc::ptr_eq(&cached_a, &reused),
            "unchanged active request must reuse in-flight FilterLabels instead of spawning duplicates"
        );
        assert!(!cancel_a.load(Ordering::Acquire));

        // 3) Same-sheet edit while in-flight scan is still running cancels the old scan and
        //    defers without stacking a second concurrent scan or caching an unsubmitted request
        app_a.wb.sheets[0].set(
            2,
            0,
            Cell {
                value: Value::Text("edited_val".into()),
                formula: None,
            },
        );
        let deferred_same_sheet = FilterLabels::for_popup(&ctx, popup_id, &app_a.ctx());
        assert!(
            cancel_a.load(Ordering::Acquire),
            "same-sheet edit must cancel the superseded in-flight scan"
        );
        assert!(
            deferred_same_sheet.labels.get().is_none(),
            "deferred same-sheet request must not start a stacked scan while old permit is held"
        );
        assert!(
            ctx.data(|d| d.get_temp::<Arc<FilterLabels>>(popup_id).is_none()),
            "deferred same-sheet request must remove stale cached entry and never cache unsubmitted request"
        );
        assert!(
            ctx.data(|d| {
                d.get_temp::<InFlightFilterScan>(slot)
                    .is_some_and(|s| s.sheet == sh_a_id && s.is_running())
            }),
            "slot must stay intact while the cancelled same-sheet scan is still winding down"
        );

        // 4) Switching to a DIFFERENT workbook while Workbook A's permit is STILL held alive
        //    must not be blocked and must immediately launch + finish Workbook B's scan
        let app_b = make_filtered_app(&ctx, 3000, 3);
        let sh_b_id = app_b.wb.sheet(0).identity;
        assert_ne!(sh_a_id, sh_b_id);
        let labels_b = FilterLabels::for_popup(&ctx, popup_id, &app_b.ctx());
        assert!(!Arc::ptr_eq(&cached_a, &labels_b));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while labels_b.labels.get().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            labels_b.labels.get().is_some(),
            "Workbook B's FilterLabels scan must complete even while Workbook A's cancelled permit is still held"
        );
        drop(held_permit_a);

        // 5) External `Weak<()>` slot compatibility (used by deterministic loading-state tests):
        //    holding a `Weak<()>` at `slot` defers without spawning or caching an unsubmitted request,
        //    and dropping it immediately allows the scan to launch and complete.
        let ext_permit = Arc::new(());
        ctx.data_mut(|d| {
            d.insert_temp(slot, Arc::downgrade(&ext_permit));
        });
        let app_ext = make_filtered_app(&ctx, 3000, 3);
        let deferred_ext = FilterLabels::for_popup(&ctx, popup_id, &app_ext.ctx());
        assert!(deferred_ext.labels.get().is_none());
        assert!(
            ctx.data(|d| d.get_temp::<Arc<FilterLabels>>(popup_id).is_none()),
            "external Weak<()> deferral must not cache an unsubmitted request"
        );
        drop(ext_permit);
        let launched_ext = FilterLabels::for_popup(&ctx, popup_id, &app_ext.ctx());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while launched_ext.labels.get().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            launched_ext.labels.get().is_some(),
            "releasing external Weak<()> must allow FilterLabels scan to launch and complete"
        );

        // 6) clear_on_start closes the popup, cancels any in-flight scan, and releases ctx.data caches
        let cancel_c = Arc::new(AtomicBool::new(false));
        let held_permit_c = Arc::new(());
        let ext_permit_c = Arc::new(());
        ctx.memory_mut(|m| m.open_popup(popup_id));
        ctx.data_mut(|d| {
            d.insert_temp(
                slot,
                InFlightFilterScan {
                    sheet: sh_b_id,
                    cancel: cancel_c.clone(),
                    permit: Arc::downgrade(&held_permit_c),
                },
            );
            d.insert_temp(slot, Arc::downgrade(&ext_permit_c));
            let mut open = OpenFilterSections {
                sheet: sh_b_id,
                sections: HashSet::new(),
            };
            open.sections.insert(((0, 0, 3000, 1), 0, "values"));
            d.insert_temp(popup_id.with(FILTER_OPEN_SECTIONS_KEY), open);
        });
        assert!(ctx.memory(|m| m.is_popup_open(popup_id)));
        clear_on_start(&ctx);
        assert!(
            !ctx.memory(|m| m.is_popup_open(popup_id)),
            "clear_on_start must close the filter conditions popup"
        );
        assert!(
            cancel_c.load(Ordering::Acquire),
            "clear_on_start must cancel any in-flight FilterLabels scan"
        );
        assert!(
            ctx.data(|d| d.get_temp::<Arc<FilterLabels>>(popup_id).is_none()),
            "clear_on_start must remove Arc<FilterLabels> from ctx.data"
        );
        assert!(
            ctx.data(|d| d.get_temp::<InFlightFilterScan>(slot).is_none()),
            "clear_on_start must remove InFlightFilterScan from ctx.data"
        );
        assert!(
            ctx.data(|d| d.get_temp::<std::sync::Weak<()>>(slot).is_none()),
            "clear_on_start must remove Weak<()> permit from ctx.data"
        );
        assert!(
            ctx.data(|d| {
                d.get_temp::<OpenFilterSections>(popup_id.with(FILTER_OPEN_SECTIONS_KEY))
                    .is_none()
            }),
            "clear_on_start must remove OpenFilterSections from ctx.data"
        );
        drop(held_permit_c);
        drop(ext_permit_c);
    }
}
