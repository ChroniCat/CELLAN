//! 按内容测量行高与列宽，供编辑、选区命令和表头双击使用。

use crate::grid::CellTextInsets;
use crate::{SheetApp, bold_font, cell_family};
use eframe::egui;
use sheetcore::{Value, cell_name};
use std::collections::{BTreeMap, HashMap};

const WRAP_ROW_PAD_Y: f32 = 6.0;

/// More rows than this are measured in slices over several frames.
const ROWS_IN_ONE_GO: u64 = 1_000;

/// Sparse row bitmap. A dense column needs one entry per 64 rows, not one node per row.
#[derive(Default)]
struct WrapRows(BTreeMap<u32, u64>);

impl WrapRows {
    fn insert(&mut self, row: u32) {
        *self.0.entry(row / 64).or_default() |= 1_u64 << (row % 64);
    }

    fn sorted(self) -> Vec<u32> {
        let mut rows = Vec::new();
        for (chunk, mut bits) in self.0 {
            while bits != 0 {
                rows.push(chunk * 64 + bits.trailing_zeros());
                bits &= bits - 1;
            }
        }
        rows
    }
}

const ROW_SLICE: u32 = 128;
/// How long one frame may spend measuring.
const ROW_SLICE_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);
/// After this many edits to the sheet under way, the rest is measured in one go so that a
/// busy shared sheet cannot put it off for ever.
const ROW_RESTARTS: u8 = 3;

/// 自动行高上限。文件可声明高于 409 的默认行高，此时以默认行高为准，避免 `clamp` 上下界颠倒而 panic。
#[inline]
fn auto_row_h_cap(def_h: f32) -> f32 {
    def_h.max(409.0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WrapUndoMode {
    Attach(u64),
    StandaloneMeta,
    NoUndoSyncOnly,
}

enum WrapScope {
    /// Format changes may affect the whole row.
    Row,
    /// Growing a row only considers the edited cells, including columns past 128.
    Cells(Vec<(u32, u32)>),
    /// A paste need not retain the entire coordinate list.
    Rect(u32, u32),
}

enum RowHeightWork {
    /// The command to fit the selected rows.
    Fit { updates: Vec<(u32, f32)> },
    /// Rows following a change of format, joined to that change's undo step.
    Wrap {
        scope: WrapScope,
        plan: Vec<(u32, f32, bool)>,
        allow_grow: bool,
        allow_shrink: bool,
        undo: WrapUndoMode,
    },
}

/// Whatever the height of a row depends on, apart from the fonts.
#[derive(PartialEq)]
struct RowInputs {
    revisions: [u64; 8],
    show_formulas: bool,
}

/// Rows still being measured. Fonts belong to the window, so this runs in slices of successive
/// frames. Nothing is changed before the last row is known, then all rows in one step.
pub(crate) struct RowHeightJob {
    work: RowHeightWork,
    ranges: Vec<(u32, u32)>,
    /// (index in `ranges`, next row)
    next: (usize, u32),
    gate: crate::bg_gate::CoordGate,
    inputs: RowInputs,
    styles: sheetcore::style::StyleTable,
    restarts: u8,
    fonts: Option<egui::Context>,
    pub(crate) ctl: crate::long_edit::PlanControl,
}

impl RowHeightJob {
    pub(crate) fn label(&self) -> &'static str {
        crate::i18n::pick("调整行高", "Fitting row heights")
    }

    pub(crate) fn follows_a_step(&self) -> bool {
        matches!(self.work, RowHeightWork::Wrap { .. })
    }

    pub(crate) fn total(&self) -> usize {
        rows_in(&self.ranges) as usize
    }

    fn restart(&mut self) {
        self.next = (0, self.ranges.first().map_or(0, |r| r.0));
        self.ctl = Default::default();
        match &mut self.work {
            RowHeightWork::Fit { updates } => updates.clear(),
            RowHeightWork::Wrap { plan, .. } => plan.clear(),
        }
    }

    /// The next few rows to measure.
    fn take_slice(&mut self) -> Option<(u32, u32)> {
        let (i, from) = self.next;
        let &(_, last) = self.ranges.get(i)?;
        let to = last.min(from.saturating_add(ROW_SLICE - 1));
        self.next = if to < last { (i, to + 1) } else { (i + 1, self.ranges.get(i + 1).map_or(0, |r| r.0)) };
        Some((from, to))
    }
}

fn rows_in(ranges: &[(u32, u32)]) -> u64 {
    ranges.iter().map(|&(a, b)| u64::from(b.saturating_sub(a)) + 1).sum()
}

fn autofit_rich_job(
    st: &sheetcore::style::CellStyle,
    runs: &[sheetcore::richtext::RichRun],
    wrap_max_w: f32,
) -> (egui::text::LayoutJob, f32) {
    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
    let base_px = (font_size * 4.0 / 3.0).max(5.0);
    let eff_px = if st.vert_align != 0 {
        (base_px * 0.70).max(5.0)
    } else {
        base_px
    };
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = if st.wrap { wrap_max_w } else { f32::INFINITY };
    let mut max_run_px = eff_px;
    let base_fname = if st.font.trim().is_empty() {
        ""
    } else {
        st.font.as_str()
    };
    for run in runs {
        let plain = run.is_plain();
        let eff_va = if plain { st.vert_align } else { run.vert_align };
        let base_rsz = (run.size.unwrap_or(font_size) * 4.0 / 3.0).max(5.0);
        let rsz = if eff_va != 0 {
            (base_rsz * 0.70).max(5.0)
        } else {
            base_rsz
        };
        max_run_px = max_run_px.max(rsz);
        let run_name = run
            .font
            .as_deref()
            .filter(|f| !f.is_empty())
            .unwrap_or(base_fname);
        let rb = if plain { st.bold } else { run.bold };
        let ri = if plain { st.italic } else { run.italic };
        let (rfam, rfsz, _) = if rb {
            bold_font(run_name, rsz)
        } else {
            (cell_family(run_name), rsz, false)
        };
        job.append(
            &run.text,
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::new(rfsz, rfam),
                color: egui::Color32::BLACK,
                italics: ri,
                valign: match eff_va {
                    1 => egui::Align::TOP,
                    2 => egui::Align::BOTTOM,
                    _ => egui::Align::Center,
                },
                ..Default::default()
            },
        );
    }
    sheetcore::display::normalize_cell_line_breaks(&mut job.text, st.wrap);
    (job, max_run_px)
}

#[inline]
fn ready_fonts_ctx<'a>(
    explicit: Option<&'a egui::Context>,
    cached: Option<&'a egui::Context>,
) -> Option<&'a egui::Context> {
    explicit
        .or(cached)
        .filter(|ctx| ctx.cumulative_pass_nr() > 0 || ctx.input(|i| i.raw.screen_rect.is_some()))
}

#[inline]
fn has_filter_button_at_cell(
    sh: &sheetcore::Sheet,
    merge: Option<(u32, u32, u32, u32)>,
    r: u32,
    c: u32,
) -> bool {
    if sh.filter.is_none() && sh.tables.is_empty() {
        return false;
    }
    let merge_bottom = merge.map_or(r, |(_, _, mr2, _)| mr2);
    sh.filters().any(|f| {
        (f.range.0 == r || (r < f.range.0 && f.range.0 <= merge_bottom))
            && c >= f.range.1
            && c <= f.range.3
    })
}

/// 在首帧字体表尚未初始化时的精确折行估算（按 96 DPI 像素字号 `pt * 4 / 3`、粗体增益及词/CJK 断行规则，
/// 消除旧实现按 pt 当 px 造成约 25% 宽度低估与误判单行的问题）。
fn fallback_char_px(ch: char, eff_px: f32, bold_scale: f32) -> f32 {
    let unit = match ch {
        ' ' | '\t' => 0.28,
        'i' | 'l' | 'I' | '1' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '`' | '(' | ')'
        | '[' | ']' | 't' | 'f' | 'r' | 'j' => 0.38,
        'W' | 'M' | 'm' | 'w' | '@' | '%' | '&' => 0.80,
        'A'..='Z' => 0.64,
        c if c.is_ascii() => 0.55,
        c if (c as u32) >= 0x2E80 => 1.00,
        _ => 0.62,
    };
    unit * eff_px * bold_scale
}

fn estimate_wrapped_lines_fallback(txt: &str, wrap_max_w: f32, eff_px: f32, bold: bool) -> usize {
    let max_w = wrap_max_w.max(8.0);
    let bold_scale = if bold { 1.07 } else { 1.0 };
    let mut total_lines = 0usize;
    for para in txt.split('\n') {
        if para.is_empty() {
            total_lines += 1;
            continue;
        }
        let mut lines = 1usize;
        let mut cur_w = 0.0f32;
        let mut chars = para.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch == ' ' || ch == '\t' {
                chars.next();
                let sp = fallback_char_px(ch, eff_px, bold_scale);
                if cur_w > 0.0 && cur_w + sp > max_w {
                    lines += 1;
                    cur_w = 0.0;
                } else {
                    cur_w += sp;
                }
                continue;
            }
            if (ch as u32) >= 0x2E80 {
                chars.next();
                let cw = fallback_char_px(ch, eff_px, bold_scale);
                if cur_w > 0.0 && cur_w + cw > max_w {
                    lines += 1;
                    cur_w = cw;
                } else {
                    cur_w += cw;
                }
                continue;
            }
            // 连续非空格非 CJK 词段：尽量整词折行，单超长词再按字符折断（与 epaint 行为一致）
            let mut word_w = 0.0f32;
            let mut word_chars: Vec<f32> = Vec::new();
            while let Some(&wc) = chars.peek() {
                if wc == ' ' || wc == '\t' || (wc as u32) >= 0x2E80 {
                    break;
                }
                chars.next();
                let cw = fallback_char_px(wc, eff_px, bold_scale);
                word_w += cw;
                word_chars.push(cw);
            }
            if cur_w > 0.0 && cur_w + word_w > max_w {
                lines += 1;
                cur_w = 0.0;
            }
            if cur_w + word_w <= max_w {
                cur_w += word_w;
            } else {
                for cw in word_chars {
                    if cur_w > 0.0 && cur_w + cw > max_w {
                        lines += 1;
                        cur_w = cw;
                    } else {
                        cur_w += cw;
                    }
                }
            }
        }
        total_lines += lines;
    }
    total_lines.max(1)
}

impl SheetApp {
    /// 测量单个已占格的展示所需行高：
    /// - `only_wrapped == true` 时仅测算开启自动换行且实际折成多行（或超默认行高大字号）的单元格，供 `wrap_needed_row_height` 复用；
    /// - `only_wrapped == false` 时同时覆盖同行非换行的竖排/旋转/大字号单元格，供自动收缩行高时避免压扁同行高内容。
    fn measure_cell_row_height(
        &self,
        r: u32,
        c: u32,
        cell: &sheetcore::store::CellView<'_>,
        only_wrapped: bool,
        recalc_deferred: bool,
        fonts_ctx: Option<&egui::Context>,
    ) -> Option<f32> {
        if cell.is_blank() {
            return None;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let sid = sh.style_of(r, c);
        let st = self.wb.styles.for_display(sid);
        if only_wrapped && (!st.wrap || st.vertical_text || st.rotation != 0) {
            return None;
        }
        let merge = (!sh.merges.is_empty()).then(|| sh.merge_at(r, c)).flatten();
        // 与 compute_autofit_rows 一致：跳过跨多行纵向合并与非左上角被覆盖格，避免把多行高度压到首行。
        if let Some((mr1, mc1, mr2, _)) = merge
            && (mr2 > mr1 || (r, c) != (mr1, mc1))
        {
            return None;
        }
        let raw_w = match merge {
            Some((_, mc1, _, mc2)) if mc2 > mc1 => (mc1..=mc2)
                .filter(|mc| !sh.hidden_cols.contains(mc))
                .map(|mc| sh.cols.size(mc).max(0.0))
                .sum::<f32>(),
            _ => {
                if sh.hidden_cols.contains(&c) {
                    0.0
                } else {
                    sh.cols.size(c).max(0.0)
                }
            }
        };
        if raw_w <= 0.0 {
            return None;
        }
        let val = cell.value();
        // 公式尚未完成重算（手动计算或延迟后台重算）时，value 仍暂存公式源码文本；
        // 不得拿公式源码字符串当显示结果撑高行高。
        if recalc_deferred
            && cell
                .formula()
                .is_some_and(|f| matches!(val.as_ref(), Value::Text(t) if t.as_ref() == f))
        {
            return None;
        }
        let def_h = sh.rows.default_size();
        let font_size = if st.size > 0.0 { st.size } else { 11.0 };
        let base_px = (font_size * 4.0 / 3.0).max(5.0);
        let eff_px = if st.vert_align != 0 {
            (base_px * 0.70).max(5.0)
        } else {
            base_px
        };
        let has_filter = has_filter_button_at_cell(sh, merge, r, c);
        let insets = CellTextInsets::new(st, has_filter, false);
        let wrap_max_w = (raw_w - insets.horizontal()).max(8.0);
        let formula_hidden = sh.protection.is_some() && st.hidden;
        let showing_formula =
            self.doc.view.show_formulas && !formula_hidden && cell.formula().is_some();

        // 富文本：逐 run 按真实字体与字号排版
        if !showing_formula
            && !st.vertical_text
            && st.rotation == 0
            && !sh.rich.is_empty()
            && let Some(runs) = sh.rich.get(&(r, c))
        {
            let mut max_run_px = eff_px;
            let mut any_bold = st.bold;
            let mut plain_concat = String::new();
            let base_fname = if st.font.trim().is_empty() {
                ""
            } else {
                st.font.as_str()
            };
            if let Some(ctx) = fonts_ctx {
                let mut job = egui::text::LayoutJob::default();
                job.wrap.max_width = if st.wrap { wrap_max_w } else { f32::INFINITY };
                for run in runs {
                    let plain = run.is_plain();
                    let eff_va = if plain { st.vert_align } else { run.vert_align };
                    let base_rsz = (run.size.unwrap_or(font_size) * 4.0 / 3.0).max(5.0);
                    let rsz = if eff_va != 0 {
                        (base_rsz * 0.70).max(5.0)
                    } else {
                        base_rsz
                    };
                    max_run_px = max_run_px.max(rsz);
                    let run_name = run
                        .font
                        .as_deref()
                        .filter(|f| !f.is_empty())
                        .unwrap_or(base_fname);
                    let rb = if plain { st.bold } else { run.bold };
                    let ri = if plain { st.italic } else { run.italic };
                    let (rfam, rfsz, _) = if rb {
                        bold_font(run_name, rsz)
                    } else {
                        (cell_family(run_name), rsz, false)
                    };
                    job.append(
                        &run.text,
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::new(rfsz, rfam),
                            color: egui::Color32::BLACK,
                            italics: ri,
                            valign: match eff_va {
                                1 => egui::Align::TOP,
                                2 => egui::Align::BOTTOM,
                                _ => egui::Align::Center,
                            },
                            ..Default::default()
                        },
                    );
                }
                sheetcore::display::normalize_cell_line_breaks(&mut job.text, st.wrap);
                if job.text.is_empty() {
                    return None;
                }
                let galley = ctx.fonts(|f| f.layout_job(job));
                let lines = galley.rows.len();
                let gh = galley.size().y.max(max_run_px);
                if lines <= 1 && max_run_px <= 16.5 {
                    return (!only_wrapped).then_some(def_h);
                }
                return Some((gh + WRAP_ROW_PAD_Y).ceil().clamp(def_h, auto_row_h_cap(def_h)));
            } else {
                for run in runs {
                    let plain = run.is_plain();
                    let eff_va = if plain { st.vert_align } else { run.vert_align };
                    let base_rsz = (run.size.unwrap_or(font_size) * 4.0 / 3.0).max(5.0);
                    let rsz = if eff_va != 0 {
                        (base_rsz * 0.70).max(5.0)
                    } else {
                        base_rsz
                    };
                    max_run_px = max_run_px.max(rsz);
                    any_bold |= if plain { st.bold } else { run.bold };
                    plain_concat.push_str(&run.text);
                }
                sheetcore::display::normalize_cell_line_breaks(&mut plain_concat, st.wrap);
                if plain_concat.is_empty() {
                    return None;
                }
                let lines = if st.wrap {
                    estimate_wrapped_lines_fallback(&plain_concat, wrap_max_w, max_run_px, any_bold)
                } else {
                    1
                };
                if lines <= 1 && max_run_px <= 16.5 {
                    return (!only_wrapped).then_some(def_h);
                }
                let line_h = (max_run_px * 1.24).max(16.0);
                return Some((lines as f32 * line_h + WRAP_ROW_PAD_Y).ceil().clamp(def_h, auto_row_h_cap(def_h)));
            }
        }

        let mut txt = if showing_formula {
            match cell.formula() {
                Some(f) if f.starts_with('=') => f.to_string(),
                Some(f) => format!("={f}"),
                None => sheetcore::style::format_value_in(
                    self.wb.date_system,
                    val.as_ref(),
                    &st.format,
                ),
            }
        } else {
            sheetcore::style::format_value_in(self.wb.date_system, val.as_ref(), &st.format)
        };
        sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
        if txt.is_empty() {
            return None;
        }
        let is_num_display = matches!(val.as_ref(), Value::Number(_)) && !showing_formula;
        if only_wrapped && is_num_display && !txt.contains('\n') {
            return None;
        }
        if st.vertical_text {
            let h = (eff_px * 1.35 * (txt.chars().count() as f32) + WRAP_ROW_PAD_Y)
                .ceil()
                .clamp(def_h, auto_row_h_cap(def_h));
            return Some(h);
        }
        let fname = if st.font.trim().is_empty() {
            ""
        } else {
            st.font.as_str()
        };
        if st.rotation != 0 {
            let rad = (st.rotation as f32).to_radians().abs();
            let content_h = if let Some(ctx) = fonts_ctx {
                let font = crate::grid::cell_display_font(
                    ctx,
                    fname,
                    eff_px,
                    st.bold,
                    self.app.prefs.tabular_nums,
                    showing_formula,
                    &txt,
                );
                let sz = ctx.fonts(|f| f.layout_no_wrap(txt, font, egui::Color32::BLACK).size());
                sz.x * rad.sin() + sz.y * rad.cos()
            } else {
                let bold_scale = if st.bold { 1.07 } else { 1.0 };
                let est_w: f32 = txt
                    .chars()
                    .map(|ch| fallback_char_px(ch, eff_px, bold_scale))
                    .sum();
                est_w * rad.sin() + eff_px * 1.24 * rad.cos()
            };
            return Some((content_h + WRAP_ROW_PAD_Y).ceil().clamp(def_h, auto_row_h_cap(def_h)));
        }
        let multiline = st.wrap && (!is_num_display || txt.contains('\n'));
        if !multiline {
            if only_wrapped {
                return None;
            }
            if eff_px <= 16.5 {
                return Some(def_h);
            }
            let gh = if let Some(ctx) = fonts_ctx {
                let font = crate::grid::cell_display_font(
                    ctx,
                    fname,
                    eff_px,
                    st.bold,
                    self.app.prefs.tabular_nums,
                    showing_formula,
                    &txt,
                );
                ctx.fonts(|f| f.layout_no_wrap(txt, font, egui::Color32::BLACK).size().y)
                    .max(eff_px)
            } else {
                (eff_px * 1.24).max(16.0)
            };
            return Some((gh + WRAP_ROW_PAD_Y).ceil().clamp(def_h, auto_row_h_cap(def_h)));
        }

        // 多行自动换行测量：字体表就绪时使用与 retained.rs 同源的 LayoutJob 真实字形折行
        if let Some(ctx) = fonts_ctx {
            let font = crate::grid::cell_display_font(
                ctx,
                fname,
                eff_px,
                st.bold,
                self.app.prefs.tabular_nums,
                showing_formula,
                &txt,
            );
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = wrap_max_w;
            job.append(
                &txt,
                0.0,
                egui::TextFormat {
                    font_id: font,
                    color: egui::Color32::BLACK,
                    italics: st.italic,
                    valign: match st.vert_align {
                        1 => egui::Align::TOP,
                        2 => egui::Align::BOTTOM,
                        _ => egui::Align::Center,
                    },
                    ..Default::default()
                },
            );
            let galley = ctx.fonts(|f| f.layout_job(job));
            let lines = galley.rows.len();
            let gh = galley.size().y.max(eff_px);
            // 单行 <= 12pt 未实际发生折行时不抬高默认行高（避免默认 18px 行被 1*16+6=22px 误撑高）。
            if lines <= 1 && eff_px <= 16.5 {
                return (!only_wrapped).then_some(def_h);
            }
            Some((gh + WRAP_ROW_PAD_Y).ceil().clamp(def_h, auto_row_h_cap(def_h)))
        } else {
            let lines = estimate_wrapped_lines_fallback(&txt, wrap_max_w, eff_px, st.bold);
            if lines <= 1 && eff_px <= 16.5 {
                return (!only_wrapped).then_some(def_h);
            }
            let line_h = (eff_px * 1.24).max(16.0);
            Some((lines as f32 * line_h + WRAP_ROW_PAD_Y).ceil().clamp(def_h, auto_row_h_cap(def_h)))
        }
    }

    /// 计算自动换行所需的最小行高（仅在文本实际折成多行或超大字号且超过当前行高时返回 `Some(needed)`）：
    /// - `only_col = Some(c)` 时仅测算单个单元格，`None` 时测算整行；
    /// - 跳过隐藏行、数值（格式不含换行符时与渲染一致不折行）、纵向跨行合并、隐藏列以及尚未重算的公式源码占位值；
    /// - 横向合并按合并总宽折行，且单行 <=12pt 未实际折行时不抬高行高（避免把 18px 默认行高误撑高到 22px）。
    pub(super) fn wrap_needed_row_height(&self, r: u32, only_col: Option<u32>) -> Option<f32> {
        self.wrap_needed_row_height_with_ctx(r, only_col, None)
    }

    fn wrap_needed_row_height_with_ctx(
        &self,
        r: u32,
        only_col: Option<u32>,
        explicit_ctx: Option<&egui::Context>,
    ) -> Option<f32> {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r) {
            return None;
        }
        let cur_h = sh.rows.size(r);
        let mut needed = cur_h;
        let recalc_deferred = self.doc.calc.manual_calc
            || self.wb.calc_pending
            || self.tasks.needs_full
            || !self.tasks.dirty_recalc_seeds.is_empty()
            || self.doc.calc.bg_recalc_rx.is_some();
        let fonts_ctx = ready_fonts_ctx(explicit_ctx, self.caches.ui_ctx.as_ref());
        let (c1, c2) = match only_col {
            Some(c) => (c, c),
            None => (0, 16_383),
        };
        for (cr, cell) in sh.iter_rect_views((r, c1, r, c2)) {
            if let Some(h) = self.measure_cell_row_height(
                cr.row,
                cr.col,
                &cell,
                true,
                recalc_deferred,
                fonts_ctx,
            ) && h > needed
            {
                needed = h;
            }
        }
        (needed > cur_h + 1.0).then_some(needed)
    }

    /// 计算自动行高行的理想目标行高（可向上撑高也可在内容变短/取消换行/列变宽后安全回缩至工作表默认行高，
    /// 同时尊重同行所有已占格的折行、旋转、竖排和大字号需求）。
    fn ideal_auto_row_height_with_ctx(&self, r: u32, explicit_ctx: Option<&egui::Context>) -> f32 {
        let sh = self.wb.sheet(self.sheet_idx);
        let def_h = sh.rows.default_size();
        let mut ideal = def_h;
        let recalc_deferred = self.doc.calc.manual_calc
            || self.wb.calc_pending
            || self.tasks.needs_full
            || !self.tasks.dirty_recalc_seeds.is_empty()
            || self.doc.calc.bg_recalc_rx.is_some();
        let fonts_ctx = ready_fonts_ctx(explicit_ctx, self.caches.ui_ctx.as_ref());
        for (cr, cell) in sh.iter_rect_views((r, 0, r, 16_383)) {
            if let Some(h) = self.measure_cell_row_height(
                cr.row,
                cr.col,
                &cell,
                false,
                recalc_deferred,
                fonts_ctx,
            ) && h > ideal
            {
                ideal = h;
            }
        }
        ideal.clamp(def_h.min(15.0), 409.0)
    }

    fn apply_wrap_row_height_plan(
        &mut self,
        plan: &[(u32, f32, bool)],
        undo_mode: WrapUndoMode,
    ) -> bool {
        if plan.is_empty() {
            return false;
        }
        let si = self.sheet_idx;
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return false;
        }
        let sheet_id = self.wb.sheet(si).identity;
        let def_h = self.wb.sheet(si).rows.default_size();
        let layout_ok_before = {
            let sh = self.wb.sheet(si);
            !sh.layout_dirty || self.sheet_layout_is_synced(sh)
        };
        let was_shared_or_outbox = self.only_shared_or_pending_outbox_edits();
        let changes = self.wb.apply_row_height_changes(si, plan);
        if changes.is_empty() {
            return false;
        }
        let wire_heights: Vec<(u32, f32, bool)> = changes
            .iter()
            .map(|ch| (ch.row, ch.after.unwrap_or(def_h), ch.after_auto))
            .collect();
        match undo_mode {
            WrapUndoMode::StandaloneMeta => {
                let mut edit = sheetcore::undo::MetaEdit {
                    sheet: si,
                    ..Default::default()
                };
                for ch in &changes {
                    edit.row_heights.push((ch.row, ch.before, ch.after));
                    if ch.before_auto != ch.after_auto {
                        edit.row_height_auto
                            .push((ch.row, ch.before_auto, ch.after_auto));
                    }
                }
                let sync_kinds = if wire_heights.is_empty() {
                    Vec::new()
                } else {
                    vec![(si, sheetcore::sync::SheetMetaKind::RowHeightsAuto(wire_heights))]
                };
                self.commit_meta_tx(
                    "自动换行调整行高",
                    (si, self.sel.0, self.sel.1),
                    edit,
                    sheetcore::tx::RecalcScope::None,
                    false,
                    sync_kinds,
                );
            }
            WrapUndoMode::Attach(entry_id) => {
                let _ = self.undo.attach_row_heights(entry_id, si, sheet_id, changes);
                if self.net.is_some() && !self.doc.collab.room_lost {
                    let seq = self.enqueue_collab_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::RowHeightsAuto(wire_heights),
                    );
                    if seq > 0 && layout_ok_before {
                        self.mark_sheet_layout_synced(si, true);
                        if was_shared_or_outbox && self.is_delegated_or_live_remote_guest() {
                            let _ = self.certify_delegated_edit(false);
                        }
                    }
                }
            }
            WrapUndoMode::NoUndoSyncOnly => {
                if self.net.is_some() && !self.doc.collab.room_lost {
                    let seq = self.enqueue_collab_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::RowHeightsAuto(wire_heights),
                    );
                    if seq > 0 && layout_ok_before {
                        self.mark_sheet_layout_synced(si, true);
                        if was_shared_or_outbox && self.is_delegated_or_live_remote_guest() {
                            let _ = self.certify_delegated_edit(false);
                        }
                    }
                }
            }
        }
        true
    }

    fn sync_wrap_rows_inner(
        &mut self,
        rows: &[u32],
        allow_grow: bool,
        allow_shrink: bool,
        explicit_ctx: Option<&egui::Context>,
        undo_mode: WrapUndoMode,
    ) -> bool {
        if rows.is_empty() || (!allow_grow && !allow_shrink) {
            return false;
        }
        let si = self.sheet_idx;
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return false;
        }
        let plan: Vec<(u32, f32, bool)> = rows
            .iter()
            .filter_map(|&r| self.plan_wrap_row(r, allow_grow, allow_shrink, explicit_ctx))
            .collect();
        self.apply_wrap_row_height_plan(&plan, undo_mode)
    }

    fn plan_wrap_row(
        &self,
        r: u32,
        allow_grow: bool,
        allow_shrink: bool,
        explicit_ctx: Option<&egui::Context>,
    ) -> Option<(u32, f32, bool)> {
        let sh = self.wb.sheet(self.sheet_idx);
        // 与 Excel/WPS 一致：隐藏行与用户显式手动设定行高（customHeight="1"）的行绝不自动改高或回缩。
        if sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r) || !sh.is_row_auto_height(r) {
            return None;
        }
        let cur_h = sh.rows.size(r);
        let ideal = if allow_shrink {
            self.ideal_auto_row_height_with_ctx(r, explicit_ctx)
        } else {
            self.wrap_needed_row_height_with_ctx(r, None, explicit_ctx)?
        };
        ((allow_grow && ideal > cur_h + 1.0) || (allow_shrink && ideal + 1.0 < cur_h)).then_some((r, ideal, true))
    }

    fn row_inputs(&self, si: usize) -> RowInputs {
        let sh = self.wb.sheet(si);
        RowInputs {
            revisions: [
                sh.cell_revision(),
                sh.display_style_revision(),
                sh.rows.revision(),
                sh.cols.revision(),
                sh.hidden_rows.revision(),
                sh.hidden_rows_user.revision(),
                sh.hidden_cols.revision(),
                sh.merges_revision(),
            ],
            show_formulas: self.doc.view.show_formulas,
        }
    }

    /// Measure `ranges`, which are in order and do not touch. A job of few rows, or one that
    /// fits into a frame, is done when this returns.
    fn start_row_height_job(&mut self, work: RowHeightWork, ranges: Vec<(u32, u32)>, fonts: Option<&egui::Context>) {
        let si = self.sheet_idx;
        let Some(gate) = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, si) else { return };
        let mut job = RowHeightJob {
            work,
            ranges,
            next: (0, 0),
            gate,
            inputs: self.row_inputs(si),
            styles: self.wb.styles.clone(),
            restarts: 0,
            fonts: fonts.cloned(),
            ctl: Default::default(),
        };
        job.restart();
        let budget = (rows_in(&job.ranges) > ROWS_IN_ONE_GO).then_some(ROW_SLICE_BUDGET);
        self.run_row_height_job(job, budget);
    }

    /// Finish measuring now, for a change that must not overtake it.
    fn finish_row_height_job(&mut self) {
        if let Some(edit) = self.tasks.long_edit.take_if(|e| matches!(**e, crate::long_edit::LongEdit::Rows(_)))
            && let crate::long_edit::LongEdit::Rows(job) = *edit
        {
            self.run_row_height_job(job, None);
        }
    }

    pub(crate) fn advance_row_height_job(&mut self) {
        if let Some(edit) = self.tasks.long_edit.take_if(|e| matches!(**e, crate::long_edit::LongEdit::Rows(_)))
            && let crate::long_edit::LongEdit::Rows(job) = *edit
        {
            self.run_row_height_job(job, Some(ROW_SLICE_BUDGET));
        }
    }

    fn run_row_height_job(&mut self, mut job: RowHeightJob, budget: Option<std::time::Duration>) {
        if job.ctl.is_cancelled() {
            self.status = crate::i18n::pick("已取消，没有调整行高", "Cancelled. Row heights were not changed").into();
            return;
        }
        let Some(si) = job.gate.matches_sheet(self.doc_uid, &self.wb) else {
            if matches!(job.work, RowHeightWork::Fit { .. }) {
                self.status = crate::i18n::pick(
                    "表格结构已变更，没有调整行高，请重新操作",
                    "The sheet layout changed. Row heights were not adjusted, please try again",
                ).into();
            }
            return;
        };
        if let RowHeightWork::Wrap { undo: WrapUndoMode::Attach(id), .. } = job.work
            && !self.undo.ids_since(id).contains(&id)
        {
            // The change these heights belong to was undone.
            return;
        }
        if matches!(job.work, RowHeightWork::Wrap { .. })
            && self
                .wb
                .sheet(si)
                .protection
                .as_ref()
                .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return;
        }
        let inputs = self.row_inputs(si);
        if inputs != job.inputs || !job.styles.is_unchanged_in(&self.wb.styles) {
            job.inputs = inputs;
            job.styles = self.wb.styles.clone();
            job.restarts = job.restarts.saturating_add(1);
            job.restart();
        }
        let budget = budget.filter(|_| job.restarts <= ROW_RESTARTS);
        // The user may be looking at another sheet by now.
        let shown = std::mem::replace(&mut self.sheet_idx, si);
        let started = std::time::Instant::now();
        let fonts = job.fonts.clone();
        while let Some((r1, r2)) = job.take_slice() {
            match &mut job.work {
                RowHeightWork::Fit { updates } => {
                    if let Some(ctx) = &fonts {
                        let part = self.compute_autofit_rows(ctx, r1, r2);
                        let sh = self.wb.sheet(si);
                        updates.extend(part.into_iter().filter(|(r, _)| {
                            !sh.hidden_rows.contains(r) && !sh.hidden_rows_user.contains(r)
                        }));
                    }
                }
                RowHeightWork::Wrap { plan, scope, allow_grow, allow_shrink, .. } => {
                    plan.extend((r1..=r2).filter_map(|r| {
                        self.plan_scoped_wrap(scope, r, *allow_grow, *allow_shrink, fonts.as_ref())
                    }));
                }
            }
            job.ctl.advance((r2 - r1 + 1) as usize);
            if budget.is_some_and(|b| started.elapsed() >= b) && job.next.0 < job.ranges.len() {
                self.sheet_idx = shown;
                self.tasks.long_edit = Some(Box::new(crate::long_edit::LongEdit::Rows(job)));
                return;
            }
        }
        match job.work {
            RowHeightWork::Fit { updates } if !updates.is_empty() => {
                let msg = match job.ranges.as_slice() {
                    [(r1, r2)] => format!("第 {}–{} 行行高已自适应", r1 + 1, r2 + 1),
                    _ => format!("已自适应 {} 行行高", updates.len()),
                };
                self.apply_row_heights_undoable_auto(updates, msg);
            }
            RowHeightWork::Fit { .. } => {}
            RowHeightWork::Wrap { plan, undo, .. } => {
                // Only the latest step can take the heights in. Behind a newer one they are
                // a step of their own, so that every height can still be undone.
                let undo = match undo {
                    WrapUndoMode::Attach(id) if self.undo.top_undo_id() != Some(id) => WrapUndoMode::StandaloneMeta,
                    other => other,
                };
                self.apply_wrap_row_height_plan(&plan, undo);
            }
        }
        self.sheet_idx = shown;
    }

    /// 针对当前选区同步自动换行行高：
    /// - 整列/整表选区自动按 `used_bounds()` 稀疏裁剪，不再被前 2048 空行截断；
    /// - `allow_grow`：撑高折行或超大字号行；
    /// - `allow_shrink`：将曾自动撑高（`auto_row_heights`）的行安全回缩，永不改动用户手动设定行高；
    /// - `attach_to_undo = Some(id)` 时与触发它的样式/清除编辑合并为单步 Undo。
    pub(super) fn sync_sel_rows_for_wrap(
        &mut self,
        allow_grow: bool,
        allow_shrink: bool,
        explicit_ctx: Option<&egui::Context>,
        attach_to_undo: Option<u64>,
    ) -> bool {
        let undo_mode = match attach_to_undo {
            Some(id) => WrapUndoMode::Attach(id),
            None => WrapUndoMode::NoUndoSyncOnly,
        };
        self.sync_sel_rows_for_wrap_mode(allow_grow, allow_shrink, explicit_ctx, undo_mode)
    }

    fn sync_sel_rows_for_wrap_mode(
        &mut self,
        allow_grow: bool,
        allow_shrink: bool,
        explicit_ctx: Option<&egui::Context>,
        undo_mode: WrapUndoMode,
    ) -> bool {
        if !allow_grow && !allow_shrink {
            return false;
        }
        let si = self.sheet_idx;
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return false;
        }
        let wrap_styles: Vec<bool> = (0..self.wb.styles.len())
            .map(|id| self.wb.styles.get(id as u16).wrap)
            .collect();
        let any_wrap = wrap_styles.iter().any(|&w| w);
        let has_auto = !self.wb.sheet(si).auto_row_heights.is_empty();
        if !any_wrap && !(allow_shrink && has_auto) {
            return false;
        }
        let rects = self.sel_rects();
        let rows: Vec<u32> = {
            let sh = self.wb.sheet(si);
            let used = sh.used_bounds();
            let mut seen = WrapRows::default();
            for (r1, c1, r2, c2) in rects {
                let (lo_r, hi_r) = (r1.min(r2), r1.max(r2));
                let (lo_c, hi_c) = (c1.min(c2), c1.max(c2));
                if allow_shrink && !sh.auto_row_heights.is_empty() {
                    for &(a, b) in sh.auto_row_heights.intervals() {
                        if b < lo_r {
                            continue;
                        }
                        if a > hi_r {
                            break;
                        }
                        for r in a.max(lo_r)..=b.min(hi_r) {
                            if !sh.hidden_rows.contains(&r) && !sh.hidden_rows_user.contains(&r) {
                                seen.insert(r);
                            }
                        }
                    }
                }
                if any_wrap && let Some((ur1, uc1, ur2, uc2)) = used {
                    let cr1 = lo_r.max(ur1);
                    let cr2 = hi_r.min(ur2);
                    let cc1 = lo_c.max(uc1);
                    let cc2 = hi_c.min(uc2);
                    if cr1 <= cr2 && cc1 <= cc2 {
                        for (cr, cell) in sh.iter_rect_views((cr1, cc1, cr2, cc2)) {
                            if cell.is_blank()
                                || sh.hidden_rows.contains(&cr.row)
                                || sh.hidden_rows_user.contains(&cr.row)
                            {
                                continue;
                            }
                            let sid = sh.style_of(cr.row, cr.col) as usize;
                            if wrap_styles.get(sid).copied().unwrap_or(false)
                                || (allow_shrink && sh.auto_row_heights.contains(&cr.row))
                            {
                                seen.insert(cr.row);
                            }
                        }
                    }
                }
            }
            seen.sorted()
        };
        self.measure_wrap_rows(
            rows,
            WrapScope::Row,
            allow_grow,
            allow_shrink,
            explicit_ctx,
            undo_mode,
        )
    }

    fn plan_scoped_wrap(
        &self,
        scope: &WrapScope,
        r: u32,
        grow: bool,
        shrink: bool,
        ctx: Option<&egui::Context>,
    ) -> Option<(u32, f32, bool)> {
        let sheet = self.wb.sheet(self.sheet_idx);
        if sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r) || !sheet.is_row_auto_height(r)
        {
            return None;
        }
        let cur_h = sheet.rows.size(r);
        let mut target = cur_h;
        let mut visit = |col| {
            if let Some(h) = self.wrap_needed_row_height_with_ctx(r, Some(col), ctx) {
                target = target.max(h);
            }
        };
        match scope {
            WrapScope::Row => return self.plan_wrap_row(r, grow, shrink, ctx),
            WrapScope::Cells(keys) => {
                let first = keys.partition_point(|&(row, _)| row < r);
                for &(_, col) in keys[first..].iter().take_while(|(row, _)| *row == r) {
                    visit(col);
                }
            }
            WrapScope::Rect(left, right) => {
                for (at, cell) in sheet.iter_rect_views((r, *left, r, *right)) {
                    if !cell.is_blank() && self.wb.styles.get(sheet.style_of(r, at.col)).wrap {
                        visit(at.col);
                    }
                }
            }
        }
        if grow && target > cur_h + 1. {
            return Some((r, target, true));
        }
        if shrink && sheet.auto_row_heights.contains(&r) {
            let ideal = self.ideal_auto_row_height_with_ctx(r, ctx);
            if ideal + 1. < cur_h {
                return Some((r, ideal, true));
            }
        }
        None
    }

    fn measure_wrap_rows(
        &mut self,
        rows: Vec<u32>,
        scope: WrapScope,
        allow_grow: bool,
        allow_shrink: bool,
        explicit_ctx: Option<&egui::Context>,
        undo_mode: WrapUndoMode,
    ) -> bool {
        if rows.is_empty() {
            return false;
        }
        // An earlier change of format is still being followed up. Its heights come first.
        self.finish_row_height_job();
        if rows.len() as u64 > ROWS_IN_ONE_GO && self.tasks.long_edit.is_none() {
            let mut ranges: Vec<(u32, u32)> = Vec::new();
            for r in rows {
                match ranges.last_mut() {
                    Some(last) if last.1 + 1 == r => last.1 = r,
                    _ => ranges.push((r, r)),
                }
            }
            let work = RowHeightWork::Wrap {
                scope,
                plan: Vec::new(),
                allow_grow,
                allow_shrink,
                undo: undo_mode,
            };
            self.start_row_height_job(work, ranges, explicit_ctx);
            return true;
        }
        let plan: Vec<_> = rows
            .into_iter()
            .filter_map(|r| self.plan_scoped_wrap(&scope, r, allow_grow, allow_shrink, explicit_ctx))
            .collect();
        self.apply_wrap_row_height_plan(&plan, undo_mode)
    }

    /// 单元格编辑 / Ctrl+Enter 填充 / 粘贴后的自动换行行高同步：
    /// - 仅按本次实际编辑到的单元格触发撑高，避免未编辑的同行旧长文本误撑高当前行；
    /// - 若目标行原本属于自动行高（`auto_row_heights`），内容变短或清空后自动回缩至同行实际所需高度；
    /// - 自动挂接到本次编辑的 Undo 条目，保持一步撤销、正确落盘 `layout_dirty` 与协同同步。
    pub(super) fn sync_edited_cells_for_wrap(
        &mut self,
        cells: &[(u32, u32)],
        explicit_ctx: Option<&egui::Context>,
        attach_to_undo: Option<u64>,
    ) -> bool {
        if cells.is_empty() {
            return false;
        }
        let si = self.sheet_idx;
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return false;
        }
        let wrap_styles: Vec<bool> = (0..self.wb.styles.len())
            .map(|id| self.wb.styles.get(id as u16).wrap)
            .collect();
        let any_wrap = wrap_styles.iter().any(|&w| w);
        let has_auto = !self.wb.sheet(si).auto_row_heights.is_empty();
        if !any_wrap && !has_auto {
            return false;
        }
        let mut coords = Vec::new();
        {
            let sh = self.wb.sheet(si);
            for &(r, c) in cells {
                if sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r) {
                    continue;
                }
                let sid = sh.style_of(r, c) as usize;
                let row_auto = has_auto && sh.auto_row_heights.contains(&r);
                if !wrap_styles.get(sid).copied().unwrap_or(false) && !row_auto {
                    continue;
                }
                coords.push((r,c));
            }
        }
        if coords.is_empty() { return false; }
        coords.sort_unstable();
        coords.dedup();
        let mut rows: Vec<_> = coords.iter().map(|t| t.0).collect();
        rows.dedup();
        let undo_mode = match attach_to_undo {
            Some(id) => WrapUndoMode::Attach(id),
            None => WrapUndoMode::NoUndoSyncOnly,
        };
        self.measure_wrap_rows(
            rows,
            WrapScope::Cells(coords),
            true,
            true,
            explicit_ctx,
            undo_mode,
        )
    }

    /// 矩形区域（如粘贴目标区）写入后的自动换行行高同步：
    /// - 用受影响的行段分帧重排大块粘贴，保留全部符合条件的行。
    /// - 仅扫描目标矩形内已占且开启换行（或所在行属 `auto_row_heights`）的单元格，自动挂接本次撤销条目。
    pub(super) fn sync_rect_for_wrap(
        &mut self,
        rect: (u32, u32, u32, u32),
        attach_to_undo: Option<u64>,
    ) -> bool {
        let (r1, c1, r2, c2) = (
            rect.0.min(rect.2),
            rect.1.min(rect.3),
            rect.0.max(rect.2),
            rect.1.max(rect.3),
        );

        let si = self.sheet_idx;
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return false;
        }
        let wrap_styles: Vec<bool> = (0..self.wb.styles.len())
            .map(|id| self.wb.styles.get(id as u16).wrap)
            .collect();
        let any_wrap = wrap_styles.iter().any(|&w| w);
        let has_auto = !self.wb.sheet(si).auto_row_heights.is_empty();
        if !any_wrap && !has_auto {
            return false;
        }
        let mut rows = WrapRows::default();
        {
            let sh = self.wb.sheet(si);
            if has_auto {
                for &(a, b) in sh.auto_row_heights.intervals() {
                    if b < r1 {
                        continue;
                    }
                    if a > r2 {
                        break;
                    }
                    for r in a.max(r1)..=b.min(r2) {
                        if !sh.hidden_rows.contains(&r) && !sh.hidden_rows_user.contains(&r) {
                            rows.insert(r);
                        }
                    }
                }
            }
            if any_wrap {
                for (cr, cell) in sh.iter_rect_views((r1, c1, r2, c2)) {
                    if cell.is_blank()
                        || sh.hidden_rows.contains(&cr.row)
                        || sh.hidden_rows_user.contains(&cr.row)
                    {
                        continue;
                    }
                    let sid = sh.style_of(cr.row, cr.col) as usize;
                    if wrap_styles.get(sid).copied().unwrap_or(false) {
                        rows.insert(cr.row);
                    }
                }
            }
        }
        let undo_mode = match attach_to_undo {
            Some(id) => WrapUndoMode::Attach(id),
            None => WrapUndoMode::NoUndoSyncOnly,
        };
        self.measure_wrap_rows(
            rows.sorted(),
            WrapScope::Rect(c1, c2),
            true,
            true,
            None,
            undo_mode,
        )
    }

    /// 列宽变化（拖列宽、双击自适应列宽、列宽弹窗）后重排受影响列上处于自动行高状态的换行行：
    /// - 无任何换行样式且无自动行高记录时 O(styles) 快速退出；
    /// - 仅调整 `is_row_auto_height(r)` 的可见行，绝不改动用户手动设定的固定行高；
    /// - 支持横向跨列合并格，分帧测量受影响的自动行。
    pub(super) fn sync_wrap_rows_for_cols(
        &mut self,
        cols: &[u32],
        explicit_ctx: Option<&egui::Context>,
        attach_to_undo: Option<u64>,
    ) -> bool {
        if cols.is_empty() {
            return false;
        }
        let si = self.sheet_idx;
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatRows))
        {
            return false;
        }
        let wrap_styles: Vec<bool> = (0..self.wb.styles.len())
            .map(|id| self.wb.styles.get(id as u16).wrap)
            .collect();
        let any_wrap = wrap_styles.iter().any(|&w| w);
        let has_auto = !self.wb.sheet(si).auto_row_heights.is_empty();
        if !any_wrap && !has_auto {
            return false;
        }
        let mut sorted_cols = cols.to_vec();
        sorted_cols.sort_unstable();
        sorted_cols.dedup();
        let mut col_ranges: Vec<(u32, u32)> = Vec::new();
        for c in sorted_cols {
            if let Some(last) = col_ranges.last_mut()
                && c <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(c);
            } else {
                col_ranges.push((c, c));
            }
        }
        let rows: Vec<u32> = {
            let sh = self.wb.sheet(si);
            let Some((ur1, uc1, ur2, uc2)) = sh.used_bounds() else {
                return false;
            };
            let mut seen = WrapRows::default();
            // 先覆盖跨列横向合并格（合并起始列未必在 cols 中，只要跨过被调宽列即受影响）
            if !sh.merges.is_empty() {
                for &(mr1, mc1, mr2, mc2) in sh.merges.iter() {
                    if mr1 != mr2 || mc2 <= mc1 {
                        continue;
                    }
                    if col_ranges.iter().any(|&(c1, c2)| mc1 <= c2 && mc2 >= c1)
                        && sh.is_row_auto_height(mr1)
                        && !sh.hidden_rows.contains(&mr1)
                        && !sh.hidden_rows_user.contains(&mr1)
                    {
                        let sid = sh.style_of(mr1, mc1) as usize;
                        if wrap_styles.get(sid).copied().unwrap_or(false)
                            || sh.auto_row_heights.contains(&mr1)
                        {
                            seen.insert(mr1);
                        }
                    }
                }
            }
            {
                for &(c1, c2) in &col_ranges {
                    let cc1 = c1.max(uc1);
                    let cc2 = c2.min(uc2);
                    if cc1 > cc2 {
                        continue;
                    }
                    for (cr, cell) in sh.iter_rect_views((ur1, cc1, ur2, cc2)) {
                        if cell.is_blank()
                            || sh.hidden_rows.contains(&cr.row)
                            || sh.hidden_rows_user.contains(&cr.row)
                            || !sh.is_row_auto_height(cr.row)
                        {
                            continue;
                        }
                        let sid = sh.style_of(cr.row, cr.col) as usize;
                        if wrap_styles.get(sid).copied().unwrap_or(false)
                            || sh.auto_row_heights.contains(&cr.row)
                        {
                            seen.insert(cr.row);
                        }
                    }
                }
            }
            seen.sorted()
        };
        let undo_mode = match attach_to_undo {
            Some(id) => WrapUndoMode::Attach(id),
            None => WrapUndoMode::NoUndoSyncOnly,
        };
        self.measure_wrap_rows(rows, WrapScope::Row, true, true, explicit_ctx, undo_mode)
    }

    /// 自动换行行高自适应：仅撑高不足的自动行高行，不修改用户手动设定的固定行高。
    pub(super) fn autofit_row_for_wrap(&mut self, r: u32) {
        let _ = self.sync_wrap_rows_inner(
            &[r],
            true,
            false,
            None,
            WrapUndoMode::NoUndoSyncOnly,
        );
    }

    /// 独立入口：为当前选区调整自动换行行高并记录独立 `MetaEdit` 撤销项（供独立调用与既有回归复用）。
    pub(super) fn autofit_sel_rows_for_wrap(&mut self) {
        let _ = self.sync_sel_rows_for_wrap_mode(true, false, None, WrapUndoMode::StandaloneMeta);
    }

    /// 选中行自动调整行高（批量：支持 Ctrl 非连续多选合并 + 单遍稀疏区域扫描 + 字号单行缓存 + 单次 `rows.set_many` 重建 + Undo）
    pub(super) fn autofit_sel_rows(&mut self, ctx: &egui::Context) {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatRows, "调整行高") || self.long_edit_in_the_way() {
            return;
        }
        let used_r2 = self
            .wb
            .sheet(self.sheet_idx)
            .used_bounds()
            .map(|(_, _, ur2, _)| ur2);
        let mut ranges: Vec<(u32, u32)> = self
            .sel_rects()
            .into_iter()
            .map(|(r1, _, r2, _)| {
                let lo = r1.min(r2);
                let mut hi = r1.max(r2);
                if hi - lo > 2_000 {
                    if let Some(ur2) = used_r2 {
                        if ur2 >= lo {
                            hi = hi.min(ur2);
                        } else {
                            hi = lo;
                        }
                    } else {
                        hi = lo;
                    }
                }
                (lo, hi.min(1_048_575))
            })
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (r1, r2) in ranges {
            if let Some(last) = merged.last_mut()
                && r1 <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(r2);
            } else {
                merged.push((r1, r2));
            }
        }
        let total_rows = rows_in(&merged);
        if total_rows > 50_000 {
            self.status = "选中非空行数过多，请缩小范围后再自适应行高".into();
            return;
        }
        if merged.len() == 1 && merged[0].0 == merged[0].1 {
            let r = merged[0].0;
            let sh = self.wb.sheet(self.sheet_idx);
            if !sh.hidden_rows.contains(&r) && !sh.hidden_rows_user.contains(&r) {
                self.autofit_row(ctx, r);
            }
            return;
        }
        self.start_row_height_job(RowHeightWork::Fit { updates: Vec::new() }, merged, Some(ctx));
    }

    /// 选中列自动调整列宽（批量：共享二分 `MergeIndex` + O(1) 数值格式宽度上界粗筛 + 真实字形宽度校准 + 并行扫描 + Undo）
    pub(super) fn autofit_sel_cols(&mut self, ctx: &egui::Context) {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatColumns, "调整列宽") {
            return;
        }
        let used_c2 = self.wb.sheet(self.sheet_idx).used_bounds().map(|(_, _, _, uc2)| uc2);
        let mut ranges: Vec<(u32, u32)> = self
            .sel_rects()
            .into_iter()
            .map(|(_, c1, _, mut c2)| {
                if c2 - c1 > 500 {
                    if let Some(uc2) = used_c2 {
                        if uc2 >= c1 {
                            c2 = c2.min(uc2);
                        } else {
                            c2 = c1;
                        }
                    } else {
                        c2 = c1;
                    }
                }
                (c1, c2.min(16_383))
            })
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (c1, c2) in ranges {
            if let Some(last) = merged.last_mut()
                && c1 <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(c2);
            } else {
                merged.push((c1, c2));
            }
        }
        let total_cols: u64 = merged
            .iter()
            .map(|&(c1, c2)| u64::from(c2.saturating_sub(c1)) + 1)
            .sum();
        if total_cols > 2_049 {
            self.status = "选中非空列数过多，请缩小范围后再自适应列宽".into();
            return;
        }
        if merged.len() == 1 && merged[0].0 == merged[0].1 {
            let col = merged[0].0;
            if !self.wb.sheet(self.sheet_idx).hidden_cols.contains(&col) {
                self.autofit_col(ctx, col);
            }
            return;
        }
        let mut updates = self.compute_autofit_col_ranges(ctx, &merged);
        {
            let sh = self.wb.sheet(self.sheet_idx);
            if !sh.hidden_cols.is_empty() {
                updates.retain(|&(col, _)| !sh.hidden_cols.contains(&col));
            }
        }
        if updates.is_empty() {
            return;
        }
        let first_c = merged.first().map_or(0, |r| r.0);
        let last_c = merged.last().map_or(0, |r| r.1);
        let msg = if merged.len() == 1 {
            format!(
                "{}–{} 列宽已自适应",
                cell_name(0, first_c).trim_end_matches('1'),
                cell_name(0, last_c).trim_end_matches('1')
            )
        } else {
            format!("已自适应 {} 列宽", updates.len())
        };
        let changed_cols: Vec<u32> = {
            let sh = self.wb.sheet(self.sheet_idx);
            updates
                .iter()
                .filter(|&&(c, w)| (sh.cols.size(c) - w).abs() > 0.01)
                .map(|&(c, _)| c)
                .collect()
        };
        let before_id = self.undo.top_undo_id();
        self.apply_col_widths_undoable(updates, msg);
        if !changed_cols.is_empty() {
            let after_id = self.undo.top_undo_id();
            let attach = (after_id != before_id).then_some(after_id).flatten();
            self.sync_wrap_rows_for_cols(&changed_cols, Some(ctx), attach);
        }
    }

    /// 批量计算单段连续列区间的自适应宽度。
    fn compute_autofit_cols(&mut self, ctx: &egui::Context, c1: u32, c2: u32) -> Vec<(u32, f32)> {
        let c2 = c2.min(16_383);
        if c1 > c2 {
            return Vec::new();
        }
        self.compute_autofit_col_ranges(ctx, &[(c1, c2)])
    }

    /// 批量计算一组有序不相交列区间的自适应宽度（合并单次并行行带扫描 + 预过滤跨列合并与筛选表头行 +
    /// 跨线程共享样式上界 + 无换行文本 `(sid, pure_cjk, units)` 精确宽度缓存 + 格式化数值字形校准）。
    fn compute_autofit_col_ranges(
        &mut self,
        ctx: &egui::Context,
        ranges: &[(u32, u32)],
    ) -> Vec<(u32, f32)> {
        let mut norm_ranges: Vec<(u32, u32, usize)> = Vec::with_capacity(ranges.len());
        let mut count = 0usize;
        for &(c1, c2) in ranges {
            let c2 = c2.min(16_383);
            if c1 > c2 {
                continue;
            }
            norm_ranges.push((c1, c2, count));
            count += (c2 - c1 + 1) as usize;
        }
        if count == 0 {
            return Vec::new();
        }
        self.caches.cf_inputs
            .merges
            .ensure(self.wb.sheet(self.sheet_idx), self.doc_gen, self.workspace.wb_epoch);
        let sh = &self.wb.sheets[self.sheet_idx];
        let styles = &self.wb.styles;
        let date_system = self.wb.date_system;
        let merges = &self.caches.cf_inputs.merges;
        let Some((_, _, r2, _)) = sh.used_bounds() else {
            let mut out = Vec::with_capacity(count);
            for &(c1, c2, _) in &norm_ranges {
                for col in c1..=c2 {
                    out.push((col, 72.0));
                }
            }
            return out;
        };
        let sc_log = std::env::var_os("SC_AUTOFIT").is_some();

        // 仅保留确实跨多列且与目标列区间重叠的合并格，跳过大量单列纵向合并的无谓二分查找。
        let multi_col_merges: Vec<(u32, u32, u32, u32)> = sh
            .merges
            .iter()
            .copied()
            .filter(|&(_, mc1, _, mc2)| {
                mc2 > mc1 && norm_ranges.iter().any(|&(rc1, rc2, _)| mc1 <= rc2 && mc2 >= rc1)
            })
            .collect();
        let (mc_min_r, mc_max_r) = multi_col_merges
            .iter()
            .fold((u32::MAX, 0u32), |(lo, hi), &(mr1, _, mr2, _)| {
                (lo.min(mr1), hi.max(mr2))
            });
        // 筛选按钮仅可能出现在行号 <= 最高筛选表头行（含纵向合并跨越表头行的锚点行），
        // 绝大多数数据行可直接凭单次整数比较跳过 `has_filter_button_at` 与内部合并查找。
        let max_filter_header_row: Option<u32> = sh
            .filters()
            .filter(|f| {
                norm_ranges
                    .iter()
                    .any(|&(rc1, rc2, _)| f.range.1 <= rc2 && f.range.3 >= rc1)
            })
            .map(|f| f.range.0)
            .max();
        let style_table_len = styles.len();
        let shared_style_bounds: Vec<std::sync::OnceLock<Box<AutofitStyleBound>>> =
            (0..style_table_len)
                .map(|_| std::sync::OnceLock::new())
                .collect();
        let shared_style_bounds = &shared_style_bounds;
        let multi_col_merges = &multi_col_merges;
        let has_hidden_rows = !sh.hidden_rows.is_empty() || !sh.hidden_rows_user.is_empty();

        let fonts_ready = ctx.cumulative_pass_nr() > 0 || ctx.input(|i| i.raw.screen_rect.is_some());
        let show_formulas = self.doc.view.show_formulas;
        let has_runs = !sh.rich.is_empty();
        type ExactWidths = Vec<(u32, u32, usize, f32)>;
        let scan_ranges = |band_r1: u32,
                           band_r2: u32,
                           col_ranges: &[(u32, u32, usize)],
                           n_cols: usize|
         -> (Vec<f32>, Vec<bool>, Vec<NumericSamples>, ExactWidths) {
            let mut widths = vec![17.0f32; n_cols];
            let mut exact = ExactWidths::new();
            let mut saw_text = vec![false; n_cols];
            let mut num_cands: Vec<_> = (0..n_cols).map(|_| NumericSamples::default()).collect();
            let mut overflow_style_bounds: HashMap<u16, Box<AutofitStyleBound>> = HashMap::new();
            let mut unwrap_unit_px_cache: HashMap<(u16, bool, usize), f32> = HashMap::new();
            let mut wrap_text_px_cache: HashMap<(usize, u16), f32> = HashMap::new();
            for &(band_c1, band_c2, base_idx) in col_ranges {
                for (key, cell) in sh.iter_rect_views((band_r1, band_c1, band_r2, band_c2)) {
                    if cell.is_blank() && !(show_formulas && cell.formula().is_some()) {
                        continue;
                    }
                    let (r, col) = (key.row, key.col);
                    if has_hidden_rows
                        && (sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r))
                    {
                        continue;
                    }
                    // Excel 的 AutoFit 跳过跨多列合并格；仅跨行的单列纵向合并（mc1 == mc2）仍由本列承担宽度。
                    if !multi_col_merges.is_empty() && r >= mc_min_r && r <= mc_max_r {
                        let is_multi_col = if multi_col_merges.len() <= 8 {
                            multi_col_merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
                                r >= mr1 && r <= mr2 && col >= mc1 && col <= mc2
                            })
                        } else {
                            merges.at(r, col).is_some_and(|(_, mc1, _, mc2)| mc2 > mc1)
                        };
                        if is_multi_col {
                            continue;
                        }
                    }
                    let idx = base_idx + (col - band_c1) as usize;
                    let sid = sh.style_of(r, col);
                    let sid_idx = sid as usize;
                    let val = cell.value();
                    let has_filter = max_filter_header_row.is_some_and(|max_r| r <= max_r)
                        && crate::grid::has_filter_button_at(sh, merges, r, col);
                    let filter_extra = CellTextInsets::filter_extra(has_filter);
                    if fonts_ready
                        && ((show_formulas
                            && cell.formula().is_some()
                            && !(sh.protection.is_some() && styles.for_display(sid).hidden))
                            || (has_runs && sh.rich.contains_key(&(r, col))))
                    {
                        let st = styles.for_display(sid);
                        if st.rotation == 0 && !st.vertical_text {
                            exact.push((r, col, idx, filter_extra));
                            saw_text[idx] = true;
                            continue;
                        }
                    }
                    let mut numeric_group = None;
                    if !sc_log {
                        let meta: &AutofitStyleBound =
                            if let Some(slot) = shared_style_bounds.get(sid_idx) {
                                slot.get_or_init(|| {
                                    Box::new(build_one_autofit_style_bound(styles.for_display(sid)))
                                })
                                .as_ref()
                            } else {
                                overflow_style_bounds.entry(sid).or_insert_with(|| {
                                    Box::new(build_one_autofit_style_bound(styles.for_display(sid)))
                                });
                                overflow_style_bounds[&sid].as_ref()
                            };
                        match val.as_ref() {
                            Value::Text(s) if meta.text_passthrough => {
                                if s.is_empty() {
                                    continue;
                                }
                                saw_text[idx] = true;
                                if !meta.wrap {
                                    if s.is_ascii() && s.len() < AUTOFIT_ASCII_LEN_CAP {
                                        let exact_px = meta.ascii_px[s.len()] + filter_extra;
                                        widths[idx] = widths[idx].max(exact_px);
                                        continue;
                                    }
                                    // `excel_autofit_chars_at_size_font` 仅依赖 `(units, pure_cjk)` 与样式，
                                    // 按 `(sid, pure_cjk, units)` 缓存可对数万唯一中文字符串零误差 99.9%+ 命中。
                                    let (units, pure_cjk) = autofit_text_units(s);
                                    if !pure_cjk && units > 0 && units < AUTOFIT_ASCII_LEN_CAP {
                                        let exact_px = meta.ascii_px[units] + filter_extra;
                                        widths[idx] = widths[idx].max(exact_px);
                                        continue;
                                    }
                                    let cache_key = (sid, pure_cjk, units);
                                    let px = if let Some(&cached_px) =
                                        unwrap_unit_px_cache.get(&cache_key)
                                    {
                                        cached_px
                                    } else {
                                        let st = styles.for_display(sid);
                                        let font = if st.font.trim().is_empty() {
                                            "等线"
                                        } else {
                                            st.font.as_str()
                                        };
                                        let chars =
                                            sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
                                                s,
                                                meta.bold,
                                                meta.indent,
                                                false,
                                                meta.font_size,
                                                font,
                                            );
                                        let computed = chars * 8.0 + 5.0;
                                        if unwrap_unit_px_cache.len() < 4096 {
                                            unwrap_unit_px_cache.insert(cache_key, computed);
                                        }
                                        computed
                                    };
                                    widths[idx] = widths[idx].max(px + filter_extra);
                                    continue;
                                }
                                let ptr_key = (std::sync::Arc::as_ptr(s) as *const () as usize, sid);
                                if let Some(&cached_px) = wrap_text_px_cache.get(&ptr_key) {
                                    widths[idx] = widths[idx].max(cached_px + filter_extra);
                                    continue;
                                }
                                let ub = sheetcore::display::autofit_chars_upper_bound(
                                    s.len(),
                                    meta.bold,
                                    meta.indent,
                                    meta.font_size,
                                ) * 8.0
                                    + 5.0
                                    + filter_extra;
                                if ub <= widths[idx] {
                                    continue;
                                }
                                let st = styles.for_display(sid);
                                let font = if st.font.trim().is_empty() {
                                    "等线"
                                } else {
                                    st.font.as_str()
                                };
                                let chars =
                                    sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
                                        s, meta.bold, meta.indent, meta.wrap, meta.font_size, font,
                                    );
                                let px = chars * 8.0 + 5.0;
                                if wrap_text_px_cache.len() < 4096 {
                                    wrap_text_px_cache.insert(ptr_key, px);
                                }
                                widths[idx] = widths[idx].max(px + filter_extra);
                                continue;
                            }
                            Value::Number(n) if n.is_finite() => {
                                if let Some(max_chars) = meta.fmt.max_ascii_chars(*n)
                                    && max_chars < AUTOFIT_ASCII_LEN_CAP
                                    && let Some(sign) = n.partial_cmp(&0.0)
                                {
                                    // 有可靠上界的格式不含条件表达式，正数、负数和零可能使用不同段。
                                    let group = NumericGroup {
                                        sid,
                                        has_filter,
                                        section: NumericSection::BySign(sign),
                                    };
                                    if num_cands[idx].covers(group, meta.ascii_px[max_chars]) {
                                        continue;
                                    }
                                    numeric_group = Some(group);
                                }
                            }
                            Value::Bool(b) if meta.empty_format => {
                                saw_text[idx] = true;
                                let len = if *b { 4 } else { 5 };
                                widths[idx] = widths[idx].max(meta.ascii_px[len] + filter_extra);
                                continue;
                            }
                            _ => {}
                        }
                    }
                    let st = styles.for_display(sid);
                    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
                    let font = if st.font.trim().is_empty() {
                        "等线"
                    } else {
                        st.font.as_str()
                    };
                    let txt =
                        sheetcore::style::format_value_in(date_system, val.as_ref(), &st.format);
                    if txt.is_empty() {
                        continue;
                    }
                    saw_text[idx] = true;
                    let chars = sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
                        &txt, st.bold, st.indent, st.wrap, font_size, font,
                    );
                    let excel_px = chars * 8.0 + 5.0;
                    if let Value::Number(n) = val.as_ref()
                        && n.is_finite()
                    {
                        let group = numeric_group.unwrap_or_else(|| {
                            let section = if crate::system_fonts::is_tabular_numeric_display(&txt) {
                                NumericSection::NumericDisplay
                            } else {
                                NumericSection::TextDisplay
                            };
                            NumericGroup { sid, has_filter, section }
                        });
                        num_cands[idx].record(group, NumericSample { value: *n, excel_px });
                    }
                    if sc_log {
                        let size = font_size * 4.0 / 3.0;
                        eprintln!(
                            "[autofit]   r{r} txt={:?} len={} chars={:.2} size={:.1} bold={} indent={}",
                            txt.chars().take(12).collect::<String>(),
                            txt.chars().count(),
                            chars,
                            size,
                            st.bold,
                            st.indent
                        );
                    }
                    widths[idx] = widths[idx].max(excel_px + filter_extra);
                }
            }
            (widths, saw_text, num_cands, exact)
        };


        let finish = |col_ranges: &[(u32, u32, usize)],
                      mut widths: Vec<f32>,
                      saw_text: Vec<bool>,
                      num_cands: Vec<NumericSamples>,
                      exact: ExactWidths|
         -> Vec<(u32, f32)> {
            if fonts_ready {
                let zoom = self.doc.view.zoom.clamp(0.1, 4.0);
                let painter = ctx.layer_painter(egui::LayerId::background());
                for (r, col, i, extra) in exact {
                    if widths[i] >= 1500.0 {
                        continue;
                    }
                    let st = styles.for_display(sh.style_of(r, col));
                    let pt = if st.size > 0. { st.size } else { 11. };
                    let px = (pt * 4. / 3.).max(5.);
                    let job = if show_formulas
                        && !(sh.protection.is_some() && st.hidden)
                        && let Some(f) = sh.formula_of(r, col)
                    {
                        let text = if f.starts_with('=') {
                            f.to_owned()
                        } else {
                            format!("={f}")
                        };
                        let (fam, size, _) = if st.bold {
                            bold_font(&st.font, px)
                        } else {
                            (cell_family(&st.font), px, false)
                        };
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = f32::INFINITY;
                        job.append(
                            &text,
                            0.,
                            egui::TextFormat {
                                font_id: egui::FontId::new(size, fam),
                                color: egui::Color32::BLACK,
                                italics: st.italic,
                                ..Default::default()
                            },
                        );
                        job
                    } else if let Some(runs) = sh.rich.get(&(r, col)) {
                        autofit_rich_job(st, runs, f32::INFINITY).0
                    } else {
                        continue;
                    };
                    let w = ctx.fonts(|font| font.layout_job(job).size().x);
                    widths[i] = widths[i].max((w + 12. + extra + st.indent as f32 * px * 2.).ceil());
                }
                for (i, samples) in num_cands.into_iter().enumerate() {
                    for (group, sample) in samples.0 {
                        if let Some(required) = numeric_column_width(
                            &painter,
                            styles.for_display(group.sid),
                            date_system,
                            sample.value,
                            group.has_filter,
                            self.app.prefs.tabular_nums,
                            zoom,
                        ) {
                            widths[i] = widths[i].max(required);
                        }
                    }
                }
            }
            let mut out = Vec::with_capacity(widths.len());
            for &(rc1, rc2, base_idx) in col_ranges {
                for (off, col) in (rc1..=rc2).enumerate() {
                    let i = base_idx + off;
                    let w = if saw_text[i] {
                        widths[i].clamp(17.0, 1500.0)
                    } else {
                        72.0
                    };
                    out.push((col, w));
                }
            }
            out
        };

        let max_workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        let page_rows = sheetcore::store::PAGE_ROWS;
        let total_pages = (r2 / page_rows) + 1;
        if !sc_log && sh.len() >= 32_768 && total_pages >= 2 {
            // 按 PAGE_ROWS 对齐切分行带多核并行扫描再归约最大值：所有工作线程仅遍历互不相交的行页，
            // 同时在单次线程池派发内扫描全部非连续选中列区间，消除重复行页遍历与重复线程创建。
            let workers = max_workers.min(total_pages as usize);
            let pages_per = (total_pages as usize).div_ceil(workers) as u32;
            let mut widths = vec![17.0f32; count];
            let mut saw_text = vec![false; count];
            let mut num_cands: Vec<_> = (0..count).map(|_| NumericSamples::default()).collect();
            let mut exact = ExactWidths::new();
            let norm_ref = norm_ranges.as_slice();
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                let mut p = 0u32;
                while p < total_pages {
                    let lo = p * page_rows;
                    let hi = ((p + pages_per) * page_rows).saturating_sub(1).min(r2);
                    handles.push(s.spawn(move || scan_ranges(lo, hi, norm_ref, count)));
                    p += pages_per;
                }
                for h in handles {
                    if let Ok((pw, psaw, pcands, found)) = h.join() {
                        exact.extend(found);
                        for (i, samples) in pcands.into_iter().enumerate() {
                            widths[i] = widths[i].max(pw[i]);
                            saw_text[i] |= psaw[i];
                            for (group, sample) in samples.0 {
                                num_cands[i].record(group, sample);
                            }
                        }
                    }
                }
            });
            finish(&norm_ranges, widths, saw_text, num_cands, exact)
        } else if !sc_log && sh.len() >= 32_768 && count >= max_workers && norm_ranges.len() == 1 {
            // 单页宽表回退按列并行切分。
            let (c1, c2, _) = norm_ranges[0];
            let workers = max_workers.min(count);
            let chunk = count.div_ceil(workers) as u32;
            let mut raw_parts: Vec<(u32, u32, Vec<f32>, Vec<bool>, Vec<NumericSamples>, ExactWidths)> =
                Vec::with_capacity(workers);
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                let mut cur = c1;
                while cur <= c2 {
                    let end = (cur + chunk - 1).min(c2);
                    let part_n = (end - cur + 1) as usize;
                    handles.push(s.spawn(move || {
                        let part_ranges = [(cur, end, 0usize)];
                        let (w, saw, cands, exact) = scan_ranges(0, r2, &part_ranges, part_n);
                        (cur, end, w, saw, cands, exact)
                    }));
                    cur = end + 1;
                }
                for h in handles {
                    if let Ok(part) = h.join() {
                        raw_parts.push(part);
                    }
                }
            });
            raw_parts
                .into_iter()
                .flat_map(|(cur, end, w, saw, cands, exact)| finish(&[(cur, end, 0)], w, saw, cands, exact))
                .collect()
        } else {
            let (w, saw, cands, exact) = scan_ranges(0, r2, &norm_ranges, count);
            finish(&norm_ranges, w, saw, cands, exact)
        }
    }

    /// 按内容自适应列宽
    pub(super) fn autofit_col(&mut self, ctx: &egui::Context, col: u32) {
        let width = self
            .compute_autofit_cols(ctx, col, col)
            .first()
            .map(|&(_, w)| w)
            .unwrap_or(72.0);
        let msg = format!(
            "{} 列宽已自适应：{:.0}px",
            cell_name(0, col).trim_end_matches('1'),
            width
        );
        let col_changed = (self.wb.sheet(self.sheet_idx).cols.size(col) - width).abs() > 0.01;
        let before_id = self.undo.top_undo_id();
        self.apply_col_widths_undoable(vec![(col, width)], msg);
        if col_changed {
            let after_id = self.undo.top_undo_id();
            let attach = (after_id != before_id).then_some(after_id).flatten();
            self.sync_wrap_rows_for_cols(&[col], Some(ctx), attach);
        }
    }

    /// 批量计算行区间自适应高度（单遍稀疏扫描 + 合并格/隐藏列/内边距/富文本/旋转对齐渲染语义 + `(sid, has_non_ascii)` 单行缓存）。
    pub(crate) fn compute_autofit_rows(
        &mut self,
        ctx: &egui::Context,
        r1: u32,
        r2: u32,
    ) -> Vec<(u32, f32)> {
        const ROW_AUTOFIT_PAD_Y: f32 = 6.0;
        let r2 = r2.min(1_048_575);
        if r1 > r2 {
            return Vec::new();
        }
        self.caches
            .cf_inputs
            .merges
            .ensure(self.wb.sheet(self.sheet_idx), self.doc_gen, self.workspace.wb_epoch);
        let sh = &self.wb.sheets[self.sheet_idx];
        let styles = &self.wb.styles;
        let merges = &self.caches.cf_inputs.merges;
        let date_system = self.wb.date_system;
        let show_formulas = self.doc.view.show_formulas;
        let empty_row_h = sh
            .rows
            .default_size()
            .max(sheetcore::layout::DEFAULT_ROW_H)
            .clamp(sheetcore::layout::DEFAULT_ROW_H, 409.0);
        let count = (r2 - r1 + 1) as usize;
        let mut best = vec![0.0f32; count];
        let mut saw_content = vec![false; count];
        if let Some((ur1, uc1, ur2, uc2)) = sh.used_bounds() {
            let scan_r1 = r1.max(ur1);
            let scan_r2 = r2.min(ur2);
            if scan_r1 <= scan_r2 {
                let sc_log = std::env::var_os("SC_AUTOFIT").is_some();
                let has_merges = !sh.merges.is_empty();
                let max_filter_header_row: Option<u32> = sh.filters().map(|f| f.range.0).max();
                let has_rich_any = !sh.rich.is_empty();
                let mut single_line_h: HashMap<(u16, bool), f32> = HashMap::new();
                let mut ptr_wrap_cache: HashMap<(u16, u32, usize), f32> = HashMap::new();
                let mut wrap_cache: HashMap<(u16, u32, u64), (Box<str>, f32)> = HashMap::new();
                let hash_text = |s: &str| -> u64 {
                    let mut h = 0xcbf29ce484222325u64;
                    for &b in s.as_bytes() {
                        h ^= b as u64;
                        h = h.wrapping_mul(0x100000001b3);
                    }
                    h
                };
                for (key, cell) in sh.iter_rect_views((scan_r1, uc1, scan_r2, uc2)) {
                    if cell.is_blank() {
                        continue;
                    }
                    let (row, c) = (key.row, key.col);
                    let idx = (row - r1) as usize;
                    let merge = has_merges.then(|| merges.at(row, c)).flatten();
                    // 与列宽自适应跳过跨列合并（mc2 > mc1）对称：跳过跨多行纵向合并，避免把多行高度压到首行。
                    if let Some((mr1, _, mr2, _)) = merge
                        && mr2 > mr1
                    {
                        continue;
                    }
                    let cell_w = match merge {
                        Some((_, mc1, _, mc2)) if mc2 > mc1 => (mc1..=mc2)
                            .filter(|mc| !sh.hidden_cols.contains(mc))
                            .map(|mc| sh.cols.size(mc).max(0.0))
                            .sum::<f32>(),
                        _ => {
                            if sh.hidden_cols.contains(&c) {
                                0.0
                            } else {
                                sh.cols.size(c).max(0.0)
                            }
                        }
                    };
                    if cell_w <= 0.0 {
                        continue;
                    }
                    let sid = sh.style_of(row, c);
                    let st = styles.for_display(sid);
                    let val = cell.value();
                    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
                    let base_px = (font_size * 4.0 / 3.0).max(5.0);
                    let eff_px = if st.vert_align != 0 {
                        (base_px * 0.70).max(5.0)
                    } else {
                        base_px
                    };
                    let has_rich = has_rich_any && sh.rich.contains_key(&(row, c));
                    let formula_hidden = sh.protection.is_some() && st.hidden;
                    let showing_formula =
                        show_formulas && !formula_hidden && cell.formula().is_some();
                    let right_pad = if max_filter_header_row.is_some_and(|max_r| row <= max_r)
                        && crate::grid::has_filter_button_at(sh, merges, row, c)
                    {
                        20.0
                    } else {
                        6.0
                    };
                    let indent_px = st.indent as f32 * font_size * (4.0 / 3.0) * 2.0;
                    let wrap_max_w = (cell_w - 6.0 - right_pad - indent_px).max(8.0);
                    let single_line_candidate = if !has_rich
                        && !showing_formula
                        && st.rotation == 0
                        && !st.vertical_text
                        && st.vert_align == 0
                        && !st.format.as_bytes().contains(&b'\n')
                        && !sc_log
                    {
                        if !st.wrap {
                            match val.as_ref() {
                                Value::Number(n) => {
                                    n.is_finite().then_some(!st.format.is_ascii())
                                }
                                Value::Bool(_) | Value::Error(_) => Some(!st.format.is_ascii()),
                                Value::Text(s) => (!s.is_empty())
                                    .then_some(!s.is_ascii() || !st.format.is_ascii()),
                                _ => None,
                            }
                        } else if matches!(val.as_ref(), Value::Number(n) if n.is_finite()) {
                            // 与 retained.rs 渲染一致：数值开启自动换行但格式不含换行符时不折行。
                            Some(!st.format.is_ascii())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(has_non_ascii) = single_line_candidate {
                        let line_h = *single_line_h
                            .entry((sid, has_non_ascii))
                            .or_insert_with(|| {
                                let fname = if st.font.trim().is_empty() {
                                    ""
                                } else {
                                    st.font.as_str()
                                };
                                let font = if st.bold {
                                    let (fam, sz, _) = bold_font(fname, eff_px);
                                    egui::FontId::new(sz, fam)
                                } else {
                                    egui::FontId::new(eff_px, cell_family(fname))
                                };
                                let sample = if has_non_ascii { "国0g" } else { "0g" };
                                let gh = ctx.fonts(|f| {
                                    f.layout_no_wrap(
                                        sample.into(),
                                        font,
                                        egui::Color32::BLACK,
                                    )
                                    .size()
                                    .y
                                });
                                (gh.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil()
                            });
                        saw_content[idx] = true;
                        best[idx] = best[idx].max(line_h);
                        continue;
                    }
                    if has_rich
                        && !st.vertical_text
                        && st.rotation == 0
                        && !showing_formula
                        && let Some(runs) = sh.rich.get(&(row, c))
                    {
                        let (job, max_run_px) = autofit_rich_job(st, runs, wrap_max_w);
                        if !job.text.is_empty() {
                            let gh = ctx.fonts(|f| f.layout_job(job).size().y);
                            saw_content[idx] = true;
                            best[idx] = best[idx].max((gh.max(max_run_px) + ROW_AUTOFIT_PAD_Y).ceil());
                        }
                        continue;
                    }
                    // Zero-allocation pointer short-circuit for repeated shared `Arc<str>` plain text
                    // before formatting & line-break normalization.
                    if st.wrap
                        && !sc_log
                        && !showing_formula
                        && !st.vertical_text
                        && st.rotation == 0
                        && (st.format.is_empty() || st.format == "@")
                        && let Value::Text(s) = val.as_ref()
                        && let Some(&cached_h) = ptr_wrap_cache.get(&(
                            sid,
                            wrap_max_w.to_bits(),
                            std::sync::Arc::as_ptr(s) as *const () as usize,
                        ))
                    {
                        saw_content[idx] = true;
                        best[idx] = best[idx].max((cached_h.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil());
                        continue;
                    }
                    let mut txt = if showing_formula {
                        match cell.formula() {
                            Some(f) if f.starts_with('=') => f.to_string(),
                            Some(f) => format!("={f}"),
                            None => sheetcore::style::format_value_in(
                                date_system,
                                val.as_ref(),
                                &st.format,
                            ),
                        }
                    } else {
                        sheetcore::style::format_value_in(date_system, val.as_ref(), &st.format)
                    };
                    sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
                    if txt.is_empty() {
                        continue;
                    }
                    let is_num_display =
                        matches!(val.as_ref(), Value::Number(_)) && !showing_formula;
                    let multiline = st.wrap && (!is_num_display || txt.contains('\n'));
                    let content_cache_key = if multiline
                        && !sc_log
                        && !st.vertical_text
                        && st.rotation == 0
                    {
                        Some((sid, wrap_max_w.to_bits(), hash_text(&txt)))
                    } else {
                        None
                    };
                    if let Some(ck) = content_cache_key
                        && let Some((cached_txt, cached_h)) = wrap_cache.get(&ck)
                        && cached_txt.as_ref() == txt.as_str()
                    {
                        if !showing_formula
                            && (st.format.is_empty() || st.format == "@")
                            && ptr_wrap_cache.len() < 16_384
                            && let Value::Text(s) = val.as_ref()
                        {
                            ptr_wrap_cache.insert(
                                (
                                    sid,
                                    wrap_max_w.to_bits(),
                                    std::sync::Arc::as_ptr(s) as *const () as usize,
                                ),
                                *cached_h,
                            );
                        }
                        saw_content[idx] = true;
                        best[idx] = best[idx].max((cached_h.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil());
                        continue;
                    }
                    let fname = if st.font.trim().is_empty() {
                        ""
                    } else {
                        st.font.as_str()
                    };
                    let font = if st.bold {
                        let (fam, sz, _) = bold_font(fname, eff_px);
                        egui::FontId::new(sz, fam)
                    } else {
                        egui::FontId::new(eff_px, cell_family(fname))
                    };
                    let txt_for_cache = if content_cache_key.is_some() && wrap_cache.len() < 32_768
                    {
                        Some(txt.clone())
                    } else {
                        None
                    };
                    let content_h = if st.vertical_text {
                        eff_px * 1.35 * (txt.chars().count() as f32)
                    } else if st.rotation != 0 {
                        let sz = ctx.fonts(|f| {
                            f.layout_no_wrap(txt, font, egui::Color32::BLACK).size()
                        });
                        let rad = (st.rotation as f32).to_radians().abs();
                        sz.x * rad.sin() + sz.y * rad.cos()
                    } else if st.italic || st.vert_align != 0 {
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = if multiline { wrap_max_w } else { f32::INFINITY };
                        job.append(
                            &txt,
                            0.0,
                            egui::TextFormat {
                                font_id: font,
                                color: egui::Color32::BLACK,
                                italics: st.italic,
                                valign: match st.vert_align {
                                    1 => egui::Align::TOP,
                                    2 => egui::Align::BOTTOM,
                                    _ => egui::Align::Center,
                                },
                                ..Default::default()
                            },
                        );
                        ctx.fonts(|f| f.layout_job(job).size().y)
                    } else if multiline {
                        ctx.fonts(|f| {
                            f.layout(txt, font, egui::Color32::BLACK, wrap_max_w)
                                .size()
                                .y
                        })
                    } else {
                        ctx.fonts(|f| {
                            f.layout_no_wrap(txt, font, egui::Color32::BLACK).size().y
                        })
                    };
                    if let (Some(ck), Some(cached_txt)) = (content_cache_key, txt_for_cache) {
                        wrap_cache
                            .entry(ck)
                            .or_insert_with(|| (cached_txt.into_boxed_str(), content_h));
                    }
                    if multiline
                        && !sc_log
                        && !showing_formula
                        && !st.vertical_text
                        && st.rotation == 0
                        && (st.format.is_empty() || st.format == "@")
                        && ptr_wrap_cache.len() < 16_384
                        && let Value::Text(s) = val.as_ref()
                    {
                        ptr_wrap_cache.insert(
                            (
                                sid,
                                wrap_max_w.to_bits(),
                                std::sync::Arc::as_ptr(s) as *const () as usize,
                            ),
                            content_h,
                        );
                    }
                    if sc_log {
                        eprintln!(
                            "[autofit] 行{row} c{c} content_h={content_h:.1} wrap={} multiline={multiline}",
                            st.wrap
                        );
                    }
                    saw_content[idx] = true;
                    best[idx] = best[idx].max((content_h.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil());
                }
            }
        }
        (r1..=r2)
            .enumerate()
            .map(|(i, row)| {
                let h = if saw_content[i] {
                    best[i].clamp(15.0, 409.0)
                } else {
                    empty_row_h
                };
                (row, h)
            })
            .collect()
    }

    /// 按内容自适应行高（自动换行时按折行数算，用真实字形量）
    pub(super) fn autofit_row(&mut self, ctx: &egui::Context, row: u32) {
        let h = self
            .compute_autofit_rows(ctx, row, row)
            .first()
            .map(|&(_, h)| h)
            .unwrap_or(sheetcore::layout::DEFAULT_ROW_H);
        let msg = format!("第 {} 行行高已自适应：{:.0}px", row + 1, h);
        self.apply_row_heights_undoable_auto(vec![(row, h)], msg);
    }
}

/// 单遍 UTF-8 字节扫描统计 `(units, pure_cjk)`，与 `sheetcore::display::excel_autofit_chars` 的
/// `(c as u32) >= 0x2e80` 判定严格等价（零字符解码分配）：
/// - 1/2 字节 UTF-8（U+0000..=U+07FF）：恒 `< 0x2E80`，贡献 1 unit；
/// - 3 字节 UTF-8（U+0800..=U+FFFF）：`U+2E80` 对应 `[0xE2, 0xBA, 0x80]`，故 `b0 > 0xE2 || (b0 == 0xE2 && b1 >= 0xBA)` 为 CJK（2 units），其余 1 unit；
/// - 4 字节 UTF-8（U+10000..=U+10FFFF）：恒 `>= 0x2E80`，贡献 2 units。
#[inline]
fn autofit_text_units(s: &str) -> (usize, bool) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut ascii = 0usize;
    let mut cjk = 0usize;
    while i < len {
        let b0 = bytes[i];
        if b0 < 0x80 {
            ascii += 1;
            i += 1;
        } else if b0 < 0xE0 {
            ascii += 1;
            i += 2;
        } else if b0 < 0xF0 {
            if b0 > 0xE2 || (b0 == 0xE2 && bytes[i + 1] >= 0xBA) {
                cjk += 1;
            } else {
                ascii += 1;
            }
            i += 3;
        } else {
            cjk += 1;
            i += 4;
        }
    }
    (ascii + (cjk << 1), ascii == 0 && cjk > 0)
}

const AUTOFIT_ASCII_LEN_CAP: usize = 40;

/// 同列按样式和筛选按钮分组。多段格式可在数字、带单位文本之间切换，分别保留代表值。
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct NumericGroup {
    sid: u16,
    has_filter: bool,
    section: NumericSection,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum NumericSection {
    BySign(std::cmp::Ordering),
    NumericDisplay,
    TextDisplay,
}

#[derive(Clone, Copy)]
struct NumericSample {
    value: f64,
    // 仅记录真实格式化文本的 Excel 宽度。估算上界只能用于跳过已覆盖的值。
    excel_px: f32,
}

#[derive(Default)]
struct NumericSamples(HashMap<NumericGroup, NumericSample>);

impl NumericSamples {
    fn record(&mut self, group: NumericGroup, sample: NumericSample) {
        let current = self.0.entry(group).or_insert(sample);
        if sample.excel_px > current.excel_px {
            *current = sample;
        }
    }

    fn covers(&self, group: NumericGroup, upper_px: f32) -> bool {
        self.0.get(&group).is_some_and(|sample| sample.excel_px >= upper_px)
    }
}

/// 在 UI 线程按网格的实际排版校准列宽。打印比例不改变工作表列宽。
fn numeric_column_width(
    painter: &egui::Painter,
    st: &sheetcore::style::CellStyle,
    date_system: sheetcore::model::DateSystem,
    n: f64,
    has_filter: bool,
    tabular_nums: bool,
    zoom: f32,
) -> Option<f32> {
    if st.vertical_text || st.rotation != 0 {
        return None;
    }
    let val = Value::Number(n);
    let txt = sheetcore::style::format_value_in(date_system, &val, &st.format);
    if txt.is_empty() || txt == "###" {
        return None;
    }
    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
    let font = crate::grid::cell_display_font(
        painter.ctx(), &st.font, font_size * 4.0 / 3.0, st.bold, tabular_nums, false, &txt,
    );
    let insets = CellTextInsets::new(st, has_filter, false);
    let accounting = sheetcore::style::format_accounting_split(date_system, &val, &st.format);
    // 字形会按像素取整，边距不随缩放变化。兼顾当前视图和恢复 100% 后的可读性。
    let width_at = |scale: f32| {
        let measure = |text: &str| {
            if text.is_empty() {
                return 0.0;
            }
            let mut scaled = font.clone();
            scaled.size = (font.size * scale).max(5.0);
            crate::grid_render_cache::layout_cell_galley_direct(
                painter, text.to_owned(), scaled, egui::Color32::BLACK,
                st.italic, st.vert_align, None, egui::Align::Min,
            )
            .size()
            .x
        };
        let glyphs = if let Some((left, _, right)) = &accounting {
            measure(left) + measure(right)
        } else {
            measure(&txt)
        };
        (glyphs + insets.horizontal()) / scale
    };
    let mut required = width_at(1.0);
    if zoom != 1.0 {
        required = required.max(width_at(zoom));
    }
    Some(required.ceil())
}

#[derive(Clone, Copy)]
enum AutofitNumericFmt {
    None,
    General,
    DateFixed { max_chars: u8 },
    Numeric {
        decimals: u8,
        min_int_zeros: u8,
        comma: bool,
        percent: bool,
        max_literals: u8,
        has_neg_section: bool,
    },
}

impl AutofitNumericFmt {
    #[inline]
    fn u64_digits(mut v: u64) -> usize {
        if v < 10 {
            return 1;
        }
        let mut d = 0usize;
        while v > 0 {
            v /= 10;
            d += 1;
        }
        d
    }

    #[inline]
    fn max_ascii_chars(self, n: f64) -> Option<usize> {
        if !n.is_finite() {
            return None;
        }
        match self {
            Self::None => None,
            Self::General => {
                let a = n.abs();
                if n.fract() == 0.0 && a < 1e11 {
                    let digits = Self::u64_digits(a as u64);
                    Some(digits + usize::from(n < 0.0))
                } else if (1e-3..1e10).contains(&a) && ((a * 100.0).round() / 100.0) == a {
                    let digits = Self::u64_digits(a.floor() as u64);
                    Some(digits + 3 + usize::from(n < 0.0))
                } else if (1e-3..1e7).contains(&a) && ((a * 10_000.0).round() / 10_000.0) == a {
                    let digits = Self::u64_digits(a.floor() as u64);
                    Some(digits + 5 + usize::from(n < 0.0))
                } else {
                    Some(12)
                }
            }
            Self::DateFixed { max_chars } => {
                (0.0..2_958_466.0).contains(&n).then_some(max_chars as usize)
            }
            Self::Numeric {
                decimals,
                min_int_zeros,
                comma,
                percent,
                max_literals,
                has_neg_section,
            } => {
                let scaled = if percent { n.abs() * 100.0 } else { n.abs() };
                if scaled >= 1e15 {
                    return None;
                }
                let int_val = (scaled + 0.5000001).floor() as u64;
                let raw_digits = Self::u64_digits(int_val)
                    .max(min_int_zeros as usize)
                    .max(1);
                let commas = if comma && raw_digits > 3 {
                    (raw_digits - 1) / 3
                } else {
                    0
                };
                let dec_chars = if decimals > 0 {
                    1 + decimals as usize
                } else {
                    0
                };
                let sign_extra = usize::from(n < 0.0 && !has_neg_section);
                Some(raw_digits + commas + dec_chars + max_literals as usize + sign_extra)
            }
        }
    }
}

struct AutofitStyleBound {
    fmt: AutofitNumericFmt,
    ascii_px: [f32; AUTOFIT_ASCII_LEN_CAP],
    text_passthrough: bool,
    empty_format: bool,
    wrap: bool,
    bold: bool,
    indent: u8,
    font_size: f32,
}

fn classify_autofit_numeric_fmt(fmt: &str) -> AutofitNumericFmt {
    if fmt.is_empty() || sheetcore::style::is_general_format_code(fmt.trim()) {
        return AutofitNumericFmt::General;
    }
    if fmt.contains('\n')
        || fmt
            .bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'e' | b'E' | b'@'))
    {
        return AutofitNumericFmt::None;
    }
    // Strip harmless color/locale/currency brackets (`[Red]`, `[$-804]`, `[$¥-804]`) into a normalized string,
    // while bailing out on conditional or elapsed-time brackets (`[>100]`, `[h]`, `[m]`, `[s]`).
    let mut cleaned = String::with_capacity(fmt.len());
    let mut bracket_literal_w = 0usize;
    let fchars: Vec<char> = fmt.chars().collect();
    let mut ci = 0usize;
    let mut in_quote = false;
    while ci < fchars.len() {
        let ch = fchars[ci];
        if ch == '"' {
            in_quote = !in_quote;
            cleaned.push(ch);
            ci += 1;
            continue;
        }
        if !in_quote && ch == '[' {
            let start = ci + 1;
            let mut end = start;
            while end < fchars.len() && fchars[end] != ']' {
                end += 1;
            }
            if end >= fchars.len() {
                return AutofitNumericFmt::None;
            }
            let inner: String = fchars[start..end].iter().collect();
            if let Some(rest) = inner.strip_prefix('$') {
                let sym = rest.split('-').next().unwrap_or("");
                for sc in sym.chars() {
                    bracket_literal_w += if (sc as u32) >= 0x2e80 || !sc.is_ascii() {
                        2
                    } else {
                        1
                    };
                }
            } else if inner.eq_ignore_ascii_case("Red")
                || inner.eq_ignore_ascii_case("Black")
                || inner.eq_ignore_ascii_case("Blue")
                || inner.eq_ignore_ascii_case("Green")
                || inner.eq_ignore_ascii_case("Yellow")
                || inner.eq_ignore_ascii_case("Magenta")
                || inner.eq_ignore_ascii_case("Cyan")
                || inner.eq_ignore_ascii_case("White")
                || inner
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("Color"))
            {
                // Color tag renders 0 characters.
            } else {
                return AutofitNumericFmt::None;
            }
            ci = end + 1;
            continue;
        }
        cleaned.push(ch);
        ci += 1;
    }
    let fmt = cleaned.as_str();
    let has_date_tok = fmt
        .bytes()
        .any(|b| matches!(b, b'y' | b'Y' | b'm' | b'M' | b'd' | b'D' | b'h' | b'H' | b's' | b'S'));
    let has_num_tok = fmt.bytes().any(|b| matches!(b, b'0' | b'#'));
    if has_date_tok && !has_num_tok && !fmt.contains(';') {
        let chars: Vec<char> = fmt.chars().collect();
        let mut i = 0usize;
        let mut total = bracket_literal_w;
        while i < chars.len() {
            let c = chars[i];
            if c == '"' {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    total += if (chars[i] as u32) >= 0x2e80 || !chars[i].is_ascii() {
                        2
                    } else {
                        1
                    };
                    i += 1;
                }
                i += 1;
            } else if c == '\\' {
                i += 1;
                if i < chars.len() {
                    total += if (chars[i] as u32) >= 0x2e80 || !chars[i].is_ascii() {
                        2
                    } else {
                        1
                    };
                    i += 1;
                }
            } else if matches!(c, 'y' | 'Y') {
                let start = i;
                while i < chars.len() && matches!(chars[i], 'y' | 'Y') {
                    i += 1;
                }
                total += if i - start <= 2 { 2 } else { 4 };
            } else if matches!(c, 'm' | 'M' | 'd' | 'D' | 'h' | 'H' | 's' | 'S') {
                let start = i;
                let low = c.to_ascii_lowercase();
                while i < chars.len() && chars[i].to_ascii_lowercase() == low {
                    i += 1;
                }
                if i - start >= 3 {
                    return AutofitNumericFmt::None;
                }
                total += 2;
            } else if matches!(c, '-' | '/' | ':' | '.' | ',' | ' ') {
                total += 1;
                i += 1;
            } else if matches!(c, '年' | '月' | '日' | '时' | '分' | '秒') {
                total += 2;
                i += 1;
            } else {
                return AutofitNumericFmt::None;
            }
        }
        if total > 0 && total < AUTOFIT_ASCII_LEN_CAP {
            return AutofitNumericFmt::DateFixed {
                max_chars: total as u8,
            };
        }
        return AutofitNumericFmt::None;
    }
    if !has_num_tok || fmt.contains('/') {
        return AutofitNumericFmt::None;
    }
    let sections: Vec<&str> = fmt.split(';').collect();
    if sections.is_empty() || sections.len() > 4 {
        return AutofitNumericFmt::None;
    }
    let num_sections = &sections[..sections.len().min(3)];
    let mut max_decimals = 0u8;
    let mut max_min_zeros = 0u8;
    let mut any_comma = false;
    let mut any_percent = false;
    let mut max_literals = 0u8;
    for &sec in num_sections {
        let chars: Vec<char> = sec.chars().collect();
        let mut i = 0usize;
        let mut in_dec = false;
        let mut dec = 0u8;
        let mut min_zeros = 0u8;
        let mut literals = bracket_literal_w.min(255) as u8;
        let mut saw_digit = false;
        let mut trailing_comma = false;
        while i < chars.len() {
            let c = chars[i];
            match c {
                '"' => {
                    i += 1;
                    while i < chars.len() && chars[i] != '"' {
                        let w = if (chars[i] as u32) >= 0x2e80 || !chars[i].is_ascii() {
                            2u8
                        } else {
                            1u8
                        };
                        literals = literals.saturating_add(w);
                        i += 1;
                    }
                }
                '\\' | '!' | '_' => {
                    literals = literals.saturating_add(2);
                    i += 1;
                }
                '0' => {
                    saw_digit = true;
                    trailing_comma = false;
                    if in_dec {
                        dec = dec.saturating_add(1);
                    } else {
                        min_zeros = min_zeros.saturating_add(1);
                    }
                }
                '#' => {
                    saw_digit = true;
                    trailing_comma = false;
                    if in_dec {
                        dec = dec.saturating_add(1);
                    }
                }
                '.' => {
                    if in_dec {
                        return AutofitNumericFmt::None;
                    }
                    in_dec = true;
                    trailing_comma = false;
                }
                ',' => {
                    if saw_digit && !in_dec {
                        any_comma = true;
                        trailing_comma = true;
                    } else {
                        literals = literals.saturating_add(1);
                    }
                }
                '%' => {
                    any_percent = true;
                    literals = literals.saturating_add(1);
                }
                _ => {
                    let w = if (c as u32) >= 0x2e80 || !c.is_ascii() {
                        2u8
                    } else {
                        1u8
                    };
                    literals = literals.saturating_add(w);
                }
            }
            i += 1;
        }
        if trailing_comma || dec > 30 {
            return AutofitNumericFmt::None;
        }
        max_decimals = max_decimals.max(dec);
        max_min_zeros = max_min_zeros.max(min_zeros);
        max_literals = max_literals.max(literals);
    }
    AutofitNumericFmt::Numeric {
        decimals: max_decimals,
        min_int_zeros: max_min_zeros,
        comma: any_comma,
        percent: any_percent,
        max_literals,
        has_neg_section: num_sections.len() >= 2,
    }
}

fn build_one_autofit_style_bound(st: &sheetcore::style::CellStyle) -> AutofitStyleBound {
    const ZEROS: &str = "0000000000000000000000000000000000000000";
    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
    let font = if st.font.trim().is_empty() {
        "等线"
    } else {
        st.font.as_str()
    };
    let fmt = if st.wrap {
        AutofitNumericFmt::None
    } else {
        classify_autofit_numeric_fmt(&st.format)
    };
    let mut ascii_px = [17.0f32; AUTOFIT_ASCII_LEN_CAP];
    for len in 1..AUTOFIT_ASCII_LEN_CAP {
        let chars = sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
            &ZEROS[..len],
            st.bold,
            st.indent,
            false,
            font_size,
            font,
        );
        ascii_px[len] = chars * 8.0 + 5.0;
    }
    let text_passthrough = st.format.is_empty()
        || st.format == "@"
        || sheetcore::style::is_general_format_code(st.format.trim());
    AutofitStyleBound {
        fmt,
        ascii_px,
        text_passthrough,
        empty_format: st.format.is_empty(),
        wrap: st.wrap,
        bold: st.bold,
        indent: st.indent,
        font_size,
    }
}

#[cfg(test)]
mod tests {
    use super::SheetApp;
    use crate::test_env::TestEnv;
    use eframe::egui;
    use sheetcore::{Cell, Value};

    #[test]
    fn wrapped_autofit_survives_default_row_height_above_409() {
        let _env = TestEnv::new("autofit-tall-default-row");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let wrap = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        }) as u16;
        let sheet = app.wb.sheet_mut(0);
        sheet.rows.set_default(600.0);
        sheet.set(1, 0, Cell { value: Value::Text("one\ntwo\nthree".into()), formula: None });
        sheet.set_style(1, 0, wrap);
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        // 先不带字体走估算分支，再在真实帧里走排版分支；两者过去都会因上下界颠倒而 panic。
        let cell = app.wb.sheet(0).get_view(1, 0).expect("cell");
        let estimated = app.measure_cell_row_height(1, 0, &cell, true, false, None);
        assert_eq!(estimated, Some(600.0));
        let _ = ctx.run(Default::default(), |ctx| app.ribbon_action("AutofitRowHeight", ctx));
        assert!(app.wb.sheet(0).rows.size(1) > 0.0);
    }

    #[test]
    fn ribbon_autofit_selected_rows_limits_changes_and_undoes_once() {
        let _env = TestEnv::new("ribbon-autofit-selected-rows");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let wrap = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        }) as u16;
        let before = [99.0, 130.0, 145.0, 91.0];
        let sheet = app.wb.sheet_mut(0);
        for (row, height) in before.iter().enumerate() {
            sheet.rows.set(row as u32, *height);
        }
        for (row, text) in [(1, "one"), (2, "one\ntwo\nthree")] {
            sheet.set(row, 0, Cell { value: Value::Text(text.into()), formula: None });
        }
        sheet.set_style(2, 0, wrap);
        app.sel = (2, 0);
        app.sel_end = (1, 0);

        let _ = ctx.run(Default::default(), |ctx| app.ribbon_action("AutofitRowHeight", ctx));
        let heights = |app: &SheetApp| [0, 1, 2, 3].map(|row| app.wb.sheet(0).rows.size(row));
        let after = heights(&app);
        assert_eq!((after[0], after[3]), (before[0], before[3]));
        assert!(after[1] < before[1] && after[2] < before[2]);
        assert!(after[2] > after[1]);
        assert_eq!(app.undo.depth(), (1, 0));

        app.ribbon_action("Undo", &ctx);
        assert_eq!(heights(&app), before);
        assert_eq!(app.undo.depth(), (0, 1));
    }

    #[test]
    fn autofit_text_units_matches_char_scan_across_unicode_boundaries() {
        let samples = [
            "",
            "ASCII-1234567890",
            "\u{007F}\u{0080}\u{07FF}\u{0800}",
            "\u{2E7E}\u{2E7F}\u{2E80}\u{2E81}",
            "财务对账明细说明文本",
            "第10500行财务对账核验明细说明文本-超长列宽自适应测试样本",
            "café naïve \u{2E7F} 汉字 \u{FFFF} \u{10000} 🚀",
            "\u{4E00}\u{9FFF}\u{3000}\u{FF01}\u{1F600}",
        ];
        for s in samples {
            let expected_units: usize = s
                .chars()
                .map(|c| if (c as u32) >= 0x2E80 { 2 } else { 1 })
                .sum();
            let expected_pure_cjk =
                !s.is_empty() && s.chars().all(|c| (c as u32) >= 0x2E80);
            let (units, pure_cjk) = super::autofit_text_units(s);
            assert_eq!(units, expected_units, "units mismatch for {s:?}");
            assert_eq!(pure_cjk, expected_pure_cjk, "pure_cjk mismatch for {s:?}");
        }
    }

    #[test]
    fn autofit_mixed_numeric_styles_match_across_parallel_scan_threshold() {
        let _env = TestEnv::new("autofit-numeric-styles");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.tabular_nums = true;
        let amount = sheetcore::style::CellStyle {
            format: "#,##0.00".into(),
            size: 11.0,
            ..Default::default()
        };
        let tabular = app.wb.styles.intern(amount.clone());
        let proportional = [0, 1, 2, 3].map(|shade| {
            app.wb.styles.intern(sheetcore::style::CellStyle {
                font: "Arial".into(),
                color: [shade, 0, 0],
                ..amount.clone()
            })
        });
        // 首行带的四种样式与末行带的等宽金额有相同字符数。
        let sh = app.wb.sheet_mut(0);
        for row in 0..32_767 {
            let sid = if row == 32_766 { tabular } else { proportional[row as usize % 4] };
            sh.set(row, 0, Cell { value: Value::Number(15_509.38), formula: None });
            sh.set_style(row, 0, sid);
        }
        let _ = ctx.run(Default::default(), |_| {});
        let text_width = ctx.fonts(|fonts| {
            fonts
                .layout_no_wrap(
                    "15,509.38".into(),
                    egui::FontId::new(11.0 * 4.0 / 3.0, crate::system_fonts::tabular_family()),
                    egui::Color32::BLACK,
                )
                .size()
                .x
        });
        let widths = [32_767, 32_768, 32_769].map(|count| {
            if count > 32_767 {
                app.wb.sheet_mut(0).set(count - 1, 0, Cell {
                    value: Value::Number(1.0),
                    formula: None,
                });
            }
            assert_eq!(app.wb.sheet(0).len(), count as usize);
            let width = app.compute_autofit_cols(&ctx, 0, 0)[0].1;
            assert!(width - 6.0 >= text_width, "count={count} width={width}");
            width
        });
        assert_eq!(widths, [widths[0]; 3]);
    }

    #[test]
    fn noncontig_multicol_autofit_matches_single_col_baseline_exact() {
        let _env = TestEnv::new("noncontig-multicol-autofit-exact");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let title_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            size: 13.0,
            ..Default::default()
        });
        let general_14_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            size: 14.0,
            ..Default::default()
        });
        let wide_num_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            size: 12.0,
            format: "#,##0.000000".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            // Cross-column merged title A1:J1 (must be skipped by single-column autofit)
            sh.set(0, 0, Cell { value: Value::Text("2026年度全公司业务经营超长跨列合并标题文本测试".into()), formula: None });
            for c in 0..=9 {
                sh.set_style(0, c, title_sid);
            }
            sh.merge_range(0, 0, 0, 9);
            // AutoFilter header on row 1 (must add filter button allowance)
            for (c, hdr) in [(3, "常规小数"), (4, "高精度大额"), (5, "未选中列"), (7, "明细说明备注")] {
                sh.set(1, c, Cell { value: Value::Text(hdr.into()), formula: None });
            }
            sh.filter = Some(sheetcore::sort_filter::Filter::new(1, 0, 400, 9));
            // Single-column vertical merge in col 3 (must still be measured)
            sh.merge_range(2, 3, 4, 3);
            for r in 2..=400u32 {
                sh.set(r, 3, Cell { value: Value::Number(-123_456_789.0 - f64::from(r) * 0.375), formula: None });
                sh.set_style(r, 3, general_14_sid);
                sh.set(r, 4, Cell { value: Value::Number(1_234_567.890123 + f64::from(r) * 17.123456), formula: None });
                sh.set_style(r, 4, wide_num_sid);
                sh.set(r, 5, Cell { value: Value::Text("不应该被修改列宽的中间列超长文本内容".into()), formula: None });
                sh.set(
                    r,
                    7,
                    Cell {
                        value: Value::Text(format!("第{r}行财务对账核验明细说明文本-超长列宽自适应样本").into()),
                        formula: None,
                    },
                );
            }
            sh.cols.set(3, 62.0);
            sh.cols.set(4, 48.0);
            sh.cols.set(5, 55.0);
            sh.cols.set(7, 48.0);
        }

        // Baseline: single-range compute_autofit_cols for each selected column independently
        let base_d = app.compute_autofit_cols(&ctx, 3, 3);
        let base_e = app.compute_autofit_cols(&ctx, 4, 4);
        let base_h = app.compute_autofit_cols(&ctx, 7, 7);
        assert_eq!(base_d.len(), 1);
        assert_eq!(base_e.len(), 1);
        assert_eq!(base_h.len(), 1);

        // Multi-range selection D + E + H (skipping F & G)
        app.sel = (0, 4);
        app.sel_end = (1_048_575, 4);
        app.doc.view.extra_sel = vec![(0, 7, 1_048_575, 7), (0, 3, 1_048_575, 3)];
        app.doc.view.bump_extra_sel_rev();
        app.undo.clear();

        app.autofit_sel_cols(&ctx);

        assert_eq!(app.wb.sheet(0).cols.size(3), base_d[0].1);
        assert_eq!(app.wb.sheet(0).cols.size(4), base_e[0].1);
        assert_eq!(app.wb.sheet(0).cols.size(5), 55.0, "unselected column F must remain untouched");
        assert_eq!(app.wb.sheet(0).cols.size(7), base_h[0].1);
        assert_eq!(app.undo.depth(), (1, 0), "non-contiguous multi-col autofit must commit as single undo step");
    }

    #[test]
    fn wrap_text_full_lifecycle_triggers_single_undo_shrink_and_protection() {
        use crate::ribbon::ui::CompactRibbonHost;
        let env = TestEnv::new("wrap-text-full-lifecycle");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        // Run one frame so real fonts are ready in `caches.ui_ctx`.
        let _ = ctx.run(Default::default(), |ctx| {
            app.caches.ui_ctx = Some(ctx.clone());
        });
        let default_h = sheetcore::layout::DEFAULT_ROW_H;

        // 1) Ribbon WrapText ON grows row (6 CJK chars exceed 72px col width when measured in px),
        //    clears shrink_to_fit, marks auto_row_heights & layout_dirty, and commits as 1 Undo step.
        let shrink_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            shrink_to_fit: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("自动换行测试文本".into()), formula: None });
            sh.set_style(0, 0, shrink_sid);
            // Row 1 has an explicit manual row height (50px) that must never shrink automatically.
            sh.set(1, 0, Cell { value: Value::Text("手动行高保留内容测试".into()), formula: None });
            sh.set_manual_row_height(1, 50.0);
            // Row 2600 (> old 2048 cap) and hidden row 2601 in column A.
            sh.set(2600, 0, Cell { value: Value::Text("超过两千行的自动换行单元格内容测试".into()), formula: None });
            sh.set(2601, 0, Cell { value: Value::Text("隐藏行不应被自动换行改高\n第二行\n第三行".into()), formula: None });
            sh.hidden_rows_user.insert(2601);
        }
        app.undo.clear();
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.ribbon_action("WrapText", &ctx);
        let h_wrapped = app.wb.sheet(0).rows.size(0);
        let st0 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
        assert!(st0.wrap && !st0.shrink_to_fit, "WrapText ON must set wrap and clear shrink_to_fit");
        assert!(h_wrapped > default_h + 10.0, "6+ CJK chars at 72px col must wrap and grow row 0, got {h_wrapped}");
        assert!(app.wb.sheet(0).auto_row_heights.contains(&0), "auto-grown row must be tracked");
        assert!(app.wb.sheet(0).layout_dirty, "row height change must set layout_dirty");
        assert_eq!(app.undo.depth(), (1, 0), "WrapText ON + row height must be 1 Undo step");

        // Single Ctrl+Z reverts BOTH wrap style and row height together.
        assert!(app.apply_undo(false));
        assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).wrap);
        assert!((app.wb.sheet(0).rows.size(0) - default_h).abs() < 0.01);
        assert!(!app.wb.sheet(0).auto_row_heights.contains(&0));
        assert!(app.apply_undo(true));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).wrap);
        assert!((app.wb.sheet(0).rows.size(0) - h_wrapped).abs() < 0.01);

        // Ribbon WrapText OFF shrinks auto-grown row 0 back to default in 1 Undo step.
        app.ribbon_action("WrapText", &ctx);
        assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).wrap);
        assert!((app.wb.sheet(0).rows.size(0) - default_h).abs() < 0.01, "WrapText OFF must shrink auto row");
        assert!(!app.wb.sheet(0).auto_row_heights.contains(&0));
        assert_eq!(app.undo.depth(), (2, 0));
        assert!(app.apply_undo(false));
        assert!((app.wb.sheet(0).rows.size(0) - h_wrapped).abs() < 0.01);

        // 2) Manual row height (row 1 = 50px) is NEVER auto-shrunk when WrapText toggles OFF.
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.ribbon_action("WrapText", &ctx);
        app.ribbon_action("WrapText", &ctx);
        assert!((app.wb.sheet(0).rows.size(1) - 50.0).abs() < 0.01, "manual row height must never shrink");
        assert!(!app.wb.sheet(0).auto_row_heights.contains(&1));

        // 3) Whole-column selection reaches row 2600 (> 2048) and skips hidden row 2601.
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 0);
        // Ensure A1 is unwrapped first so clicking WrapText turns wrap ON across the whole column.
        app.wb.sheet_mut(0).set_style(0, 0, 0);
        app.ribbon_action("WrapText", &ctx);
        assert!(
            app.wb.sheet(0).rows.size(2600) > default_h + 10.0,
            "whole-column WrapText must expand wrapped cell at row 2600 (>2048), got {}",
            app.wb.sheet(0).rows.size(2600)
        );
        assert!(
            (app.wb.sheet(0).rows.size(2601) - default_h).abs() < 0.01,
            "hidden row 2601 must be skipped"
        );

        // 4) Font size & indent changes on wrapped row 3 grow/shrink in 1 Undo step.
        let wrap_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(3, 1, Cell { value: Value::Text("短文".into()), formula: None });
            sh.set_style(3, 1, wrap_sid);
        }
        app.undo.clear();
        app.sel = (3, 1);
        app.sel_end = (3, 1);
        app.compact_set_font_size(24.0);
        let h_24pt = app.wb.sheet(0).rows.size(3);
        assert!(h_24pt > default_h + 12.0, "24pt wrapped cell must grow row height, got {h_24pt}");
        assert_eq!(app.undo.depth(), (1, 0));
        app.compact_set_font_size(11.0);
        assert!((app.wb.sheet(0).rows.size(3) - default_h).abs() < 0.01, "shrinking font to 11pt must restore default row height");
        assert_eq!(app.undo.depth(), (2, 0));
        app.do_undo(false);
        assert!((app.wb.sheet(0).rows.size(3) - h_24pt).abs() < 0.01);

        // 5) Format Cells dialog enables Wrap, mutually excludes Shrink, expands row in 1 Undo step.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(4, 1, Cell { value: Value::Text("格式对话框自动换行触发行高展开测试".into()), formula: None });
            sh.set_style(4, 1, shrink_sid);
        }
        app.undo.clear();
        app.sel = (4, 1);
        app.sel_end = (4, 1);
        crate::cell_edit_ops::open_format_dialog(&mut *app);
        app.dialogs.format.fmt_state.wrap = true;
        app.dialogs.format.fmt_touched.wrap = true;
        crate::cell_edit_ops::apply_format_dialog(&mut *app);
        let st4 = app.wb.styles.get(app.wb.sheet(0).style_of(4, 1));
        assert!(st4.wrap && !st4.shrink_to_fit, "Format dialog wrap=true must clear shrink_to_fit");
        assert!(app.wb.sheet(0).rows.size(4) > default_h + 10.0, "Format dialog must expand wrapped row");
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.apply_undo(false));
        assert!((app.wb.sheet(0).rows.size(4) - default_h).abs() < 0.01);

        // 6) commit_edit + xlsx save/reload + shrink on shorten + clear_values shrink + Ctrl+Enter formula fill.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set_style(5, 1, wrap_sid);
            sh.set_style(6, 1, wrap_sid);
            sh.set_style(7, 1, wrap_sid);
        }
        app.undo.clear();
        app.sel = (5, 1);
        app.sel_end = (5, 1);
        app.begin_edit(Some("第一行\n第二行\n第三行".into()));
        assert!(app.commit_edit(None));
        let h_r5 = app.wb.sheet(0).rows.size(5);
        assert!(h_r5 > default_h + 20.0);
        assert!(app.wb.sheet(0).layout_dirty);
        assert_eq!(app.undo.depth(), (1, 0), "commit_edit wrap growth must join edit's Undo step");
        // Save & reload preserves grown auto row height.
        let save_path = env.path("wrap-commit-roundtrip.xlsx");
        sheetcore::xlsx::save(&save_path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&save_path).unwrap();
        assert!((reopened.sheet(0).rows.size(5) - h_r5).abs() < 0.5);
        assert!(reopened.sheet(0).auto_row_heights.contains(&5));
        // Shortening text in A6 shrinks auto row back to default in 1 Undo step.
        app.begin_edit(Some("短".into()));
        assert!(app.commit_edit(None));
        assert!((app.wb.sheet(0).rows.size(5) - default_h).abs() < 0.01, "shortening text must shrink auto row");
        assert!(app.apply_undo(false));
        assert!((app.wb.sheet(0).rows.size(5) - h_r5).abs() < 0.01);
        // Clearing contents shrinks auto row back to default in 1 Undo step.
        app.clear_values();
        assert!((app.wb.sheet(0).rows.size(5) - default_h).abs() < 0.01, "clear_values must shrink auto row");
        assert!(app.apply_undo(false));
        assert!((app.wb.sheet(0).rows.size(5) - h_r5).abs() < 0.01);
        // Ctrl+Enter formula fill across wrapped cells expands rows in 1 Undo step.
        app.undo.clear();
        app.sel = (6, 1);
        app.sel_end = (7, 1);
        app.begin_edit(Some("=REPT(\"换行填充\",3)".into()));
        assert!(app.commit_edit_fill_selection());
        assert!(app.wb.sheet(0).rows.size(6) > default_h + 10.0);
        assert!(app.wb.sheet(0).rows.size(7) > default_h + 10.0);
        assert_eq!(app.undo.depth(), (1, 0));

        // 7) Column drag narrows -> auto wrapped row grows; widens -> auto row shrinks; manual row untouched; 1 Undo step.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(8, 2, Cell { value: Value::Text("列宽联动自动换行测试内容".into()), formula: None });
            sh.set_style(8, 2, wrap_sid);
            sh.set(9, 2, Cell { value: Value::Text("列宽联动手动行高不改动测试".into()), formula: None });
            sh.set_style(9, 2, wrap_sid);
            sh.set_manual_row_height(9, 44.0);
        }
        app.undo.clear();
        app.bind_layout_drag();
        let old_col_w = app.wb.sheet(0).cols.size(2);
        app.interaction.col_drag = Some(crate::AxisDrag {
            anchor: 2,
            targets: vec![(2, old_col_w)].into(),
            start_pos: 0.0,
            start_size: old_col_w,
            unhiding: false,
            preview: Some((36.0, std::sync::Arc::new(app.wb.sheet(0).cols.clone()))),
        });
        app.finish_axis_drag(true);
        let h_narrow = app.wb.sheet(0).rows.size(8);
        assert!(h_narrow > default_h + 20.0, "narrowing col must expand auto wrapped row, got {h_narrow}");
        assert!((app.wb.sheet(0).rows.size(9) - 44.0).abs() < 0.01, "narrowing col must not touch manual row");
        assert_eq!(app.undo.depth(), (1, 0), "col drag + wrap reflow must be 1 Undo step");
        // Widen column back to 260px -> auto wrapped row 8 shrinks back to default.
        app.bind_layout_drag();
        app.interaction.col_drag = Some(crate::AxisDrag {
            anchor: 2,
            targets: vec![(2, 36.0)].into(),
            start_pos: 0.0,
            start_size: 36.0,
            unhiding: false,
            preview: Some((260.0, std::sync::Arc::new(app.wb.sheet(0).cols.clone()))),
        });
        app.finish_axis_drag(true);
        assert!((app.wb.sheet(0).rows.size(8) - default_h).abs() < 0.01, "widening col must shrink auto wrapped row back to default");
        assert!((app.wb.sheet(0).rows.size(9) - 44.0).abs() < 0.01, "widening col must keep manual row");
        assert!(app.apply_undo(false));
        assert!((app.wb.sheet(0).cols.size(2) - 36.0).abs() < 0.1);
        assert!((app.wb.sheet(0).rows.size(8) - h_narrow).abs() < 0.1);

        // 8) Sheet protection: FormatCells allowed but FormatRows denied -> WrapText sets style without touching row height.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(10, 3, Cell { value: Value::Text("受保护工作表禁止改行高长文本自动换行".into()), formula: None });
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.perms.format_cells = true;
            prot.perms.format_rows = false;
            sh.protection = Some(prot);
        }
        app.sel = (10, 3);
        app.sel_end = (10, 3);
        app.ribbon_action("WrapText", &ctx);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 3)).wrap);
        assert!(
            (app.wb.sheet(0).rows.size(10) - default_h).abs() < 0.01,
            "FormatRows-denied protection must block automatic wrap row-height mutation"
        );
    }
}

#[cfg(test)]
mod m5p2c_q;
