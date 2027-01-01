use super::*;
use crate::canvas_sync::{
    MAX_CANVAS_OBJECTS_PER_SHEET, PortableChart, PortablePictureMeta, PortableTextBox,
};
use crate::cf::CfSheet;
use crate::layout::{Axis as LayoutAxis, DEFAULT_COL_W, DEFAULT_ROW_H, HiddenIndices};
use crate::page::PageSetup;
use crate::protection::{ProtectedRange, SheetProtection};
use crate::sort_filter::{ColorFilter, Criterion, DateGroupItem, DynamicFilter, Filter, TopFilter};
use crate::table::Table;
use base64::Engine as _;

pub const CURRENT_OVERLAY_FORMAT_VERSION: u8 = 1;

#[cfg(test)]
thread_local! {
    static HYDRATE_META_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
const MAX_AXIS_SIZE: f32 = 100_000.0;
/// Excel 允许表格名、列名与受保护区域标题最长 255 个 Unicode 字符（UTF-8 最长 1020 字节）。
const MAX_EXCEL_LABEL_CHARS: usize = 255;
const MAX_EXCEL_LABEL_BYTES: usize = 1024;
/// 单文件共享快照允许随同携带的图片体积上限（单图 8 MiB、总计 24 MiB，base64 后仍在 48 MiB 帧上限内）。
const MAX_OVERLAY_PICTURE_BYTES: usize = 8 * 1024 * 1024;
const MAX_OVERLAY_TOTAL_PICTURE_BYTES: usize = 24 * 1024 * 1024;
const MAX_OVERLAY_PICTURE_B64_BYTES: usize = MAX_OVERLAY_PICTURE_BYTES * 4 / 3 + 16;
const MAX_OVERLAY_TOTAL_PICTURE_B64_BYTES: usize = MAX_OVERLAY_TOTAL_PICTURE_BYTES * 4 / 3 + 1024;
/// Gen 9 轻量级快照单工作表最多携带的浮动图片元数据条目数。
pub const MAX_OVERLAY_PICTURES_PER_SHEET: usize = 16_384;
/// Gen 9 轻量级快照整簿媒体摘要清单（`picture_media_manifest` / `cell_image_metas`）条目数上限。
pub const MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES: usize = 32_768;

#[inline]
const fn base64_encoded_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}

fn is_zero_crop(v: &[f32; 4]) -> bool {
    v.iter().all(|x| *x == 0.0)
}

pub(crate) fn valid_excel_label(s: &str) -> bool {
    s.len() <= MAX_EXCEL_LABEL_BYTES && s.chars().count() <= MAX_EXCEL_LABEL_CHARS
}

fn default_row_axis() -> OverlayAxis {
    OverlayAxis {
        default: DEFAULT_ROW_H,
        spans: Vec::new(),
    }
}

fn default_col_axis() -> OverlayAxis {
    OverlayAxis {
        default: DEFAULT_COL_W,
        spans: Vec::new(),
    }
}

fn is_default_row_axis(ax: &OverlayAxis) -> bool {
    ax.spans.is_empty() && ax.default.to_bits() == DEFAULT_ROW_H.to_bits()
}

fn is_default_col_axis(ax: &OverlayAxis) -> bool {
    ax.spans.is_empty() && ax.default.to_bits() == DEFAULT_COL_W.to_bits()
}

fn is_default_page(p: &PageSetup) -> bool {
    *p == PageSetup::default()
}

fn is_default_scenario_settings(s: &OverlayScenarioSettings) -> bool {
    s.current.is_none() && s.show.is_none() && s.sqref.is_none()
}

pub(crate) fn valid_row_intervals(intervals: &[(u32, u32)]) -> bool {
    valid_intervals(intervals, crate::sync::MAX_ROWS)
}

fn valid_intervals(intervals: &[(u32, u32)], limit: u32) -> bool {
    let mut prev_hi: Option<u32> = None;
    for &(lo, hi) in intervals {
        if lo > hi || hi >= limit {
            return false;
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return false;
        }
        prev_hi = Some(hi);
    }
    true
}

pub(crate) fn valid_page_setup(p: &PageSetup) -> bool {
    let max_text = crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES;
    p.margins
        .iter()
        .all(|m| m.is_finite() && (0.0..=100.0).contains(m))
        && p.watermark.font_size.is_finite()
        && p.watermark.angle_deg.is_finite()
        && p.watermark.opacity.is_finite()
        && p.header.len() <= max_text
        && p.footer.len() <= max_text
        && p.first_header.len() <= max_text
        && p.first_footer.len() <= max_text
        && p.even_header.len() <= max_text
        && p.even_footer.len() <= max_text
        && p.watermark.text.len() <= max_text
        && p.print_area.as_ref().is_none_or(valid_rect)
        && (p.print_area_union.is_empty()
            || ((2..=65_536).contains(&p.print_area_union.len())
                && p.print_area_union.first().copied() == p.print_area
                && p.print_area_union.iter().all(valid_rect)))
        && p.title_rows
            .is_none_or(|(a, b)| a <= b && b < crate::sync::MAX_ROWS)
        && p.title_cols
            .is_none_or(|(a, b)| a <= b && b < crate::sync::MAX_COLS)
        && p.row_breaks.len() <= 65_536
        && p.col_breaks.len() <= crate::sync::MAX_COLS as usize
        && p.row_breaks.iter().all(|&r| r < crate::sync::MAX_ROWS)
        && p.col_breaks.iter().all(|&c| c < crate::sync::MAX_COLS)
}

fn truncate_utf8_bytes(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

fn sanitize_page_setup(src: &PageSetup) -> PageSetup {
    let mut p = src.clone();
    let max_text = crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES;
    for m in &mut p.margins {
        if !m.is_finite() {
            *m = 0.75;
        } else {
            *m = m.clamp(0.0, 100.0);
        }
    }
    if !p.watermark.font_size.is_finite() {
        p.watermark.font_size = 48.0;
    }
    if !p.watermark.angle_deg.is_finite() {
        p.watermark.angle_deg = -35.0;
    }
    if !p.watermark.opacity.is_finite() {
        p.watermark.opacity = 0.15;
    }
    truncate_utf8_bytes(&mut p.header, max_text);
    truncate_utf8_bytes(&mut p.footer, max_text);
    truncate_utf8_bytes(&mut p.first_header, max_text);
    truncate_utf8_bytes(&mut p.first_footer, max_text);
    truncate_utf8_bytes(&mut p.even_header, max_text);
    truncate_utf8_bytes(&mut p.even_footer, max_text);
    truncate_utf8_bytes(&mut p.watermark.text, max_text);
    p.print_area = p.print_area.and_then(|(r1, c1, r2, c2)| {
        let norm = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
        valid_rect(&norm).then_some(norm)
    });
    // Stale primary-only callers must not resurrect the old list by
    // reopening the same primary after an explicit replacement.
    if p.print_area_union.len() < 2 || p.print_area_union.first().copied() != p.print_area {
        p.print_area_union.clear();
    }
    p.title_rows = p
        .title_rows
        .map(|(a, b)| (a.min(b), a.max(b)))
        .filter(|&(_, b)| b < crate::sync::MAX_ROWS);
    p.title_cols = p
        .title_cols
        .map(|(a, b)| (a.min(b), a.max(b)))
        .filter(|&(_, b)| b < crate::sync::MAX_COLS);
    p.row_breaks.retain(|&r| r < crate::sync::MAX_ROWS);
    p.col_breaks.retain(|&c| c < crate::sync::MAX_COLS);
    p
}

pub(crate) fn valid_table(t: &Table) -> bool {
    let max_short = crate::sync::MAX_SHORT_TEXT;
    let max_cols = crate::sync::MAX_COLS as usize;
    valid_rect(&t.range)
        && valid_excel_label(&t.name)
        && valid_excel_label(&t.display)
        && t.style_name.len() <= max_short
        && t.columns.len() <= max_cols
        && t.calculated_columns.len() <= max_cols
        && t.calculated_columns.iter().all(|(name, formula)| valid_excel_label(name) && formula.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES)
        && t.column_ids.len() <= max_cols
        && t.totals_fns.len() <= max_cols
        && t.columns.iter().all(|c| valid_excel_label(c))
        && t.totals_fns.iter().all(|f| f.len() <= max_short)
        && t.filter.as_deref().is_none_or(|f| {
            t.filter_range().is_some_and(|range| OverlayFilter::capture(f).valid_for_table(range))
        })
}

pub(crate) fn valid_sheet_protection(p: &SheetProtection) -> bool {
    let max_short = crate::sync::MAX_SHORT_TEXT;
    p.algorithm.len() <= max_short
        && p.hash.len() <= max_short
        && p.salt.len() <= max_short
        && p.spin <= 10_000_000
}

pub(crate) fn valid_workbook_protection(p: &crate::protection::WorkbookProtection) -> bool {
    let max_short = crate::sync::MAX_SHORT_TEXT;
    p.algorithm.len() <= max_short
        && p.hash.len() <= max_short
        && p.salt.len() <= max_short
        && p.spin <= 10_000_000
        && p.revisions_algorithm.len() <= max_short
        && p.revisions_hash.len() <= max_short
        && p.revisions_salt.len() <= max_short
        && p.revisions_spin <= 10_000_000
}

pub(crate) fn valid_protected_range(pr: &ProtectedRange) -> bool {
    let max_short = crate::sync::MAX_SHORT_TEXT;
    valid_excel_label(&pr.title)
        && pr.security_descriptor.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
        && pr.algorithm.len() <= max_short
        && pr.hash.len() <= max_short
        && pr.salt.len() <= max_short
        && pr.spin <= 10_000_000
        && pr.sqref.iter().all(valid_rect)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct OverlayAxis {
    default: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    spans: Vec<(u32, u32, f32)>,
}

impl OverlayAxis {
    fn capture(ax: &LayoutAxis) -> Self {
        Self {
            default: ax.default_size(),
            spans: ax.spans().iter().map(|s| (s.start, s.end, s.size)).collect(),
        }
    }

    fn valid(&self, limit: u32) -> bool {
        if !self.default.is_finite() || !(0.0..=MAX_AXIS_SIZE).contains(&self.default) {
            return false;
        }
        let mut prev_hi: Option<u32> = None;
        for &(lo, hi, sz) in &self.spans {
            if lo > hi
                || hi >= limit
                || !sz.is_finite()
                || !(0.0..=MAX_AXIS_SIZE).contains(&sz)
            {
                return false;
            }
            if let Some(p) = prev_hi
                && lo <= p
            {
                return false;
            }
            prev_hi = Some(hi);
        }
        true
    }

    fn to_axis(&self) -> LayoutAxis {
        LayoutAxis::from_default_and_spans(self.default, self.spans.clone())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PictureGeometry {
    part: String,
    rect: Rect,
    off: [i64; 4],
}

impl PictureGeometry {
    fn read(pic: &crate::pic::Picture) -> Self {
        Self {
            part: pic.part.clone(),
            rect: pic.rect,
            off: pic.off,
        }
    }

    fn valid(&self) -> bool {
        self.part.len() <= crate::sync::MAX_SHORT_TEXT && valid_rect(&self.rect)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TextBoxGeometry {
    id: u32,
    from: (u32, i64, u32, i64),
    to: (u32, i64, u32, i64),
}

impl TextBoxGeometry {
    fn read(tb: &crate::textbox::TextBox) -> Self {
        Self {
            id: tb.id,
            from: tb.from,
            to: tb.to,
        }
    }

    fn valid(&self) -> bool {
        // TextBox anchors store `(col, col_off_emu, row, row_off_emu)`.
        valid_point(self.from.2, self.from.0) && valid_point(self.to.2, self.to.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct OverlayLayout {
    #[serde(default = "default_row_axis", skip_serializing_if = "is_default_row_axis")]
    rows: OverlayAxis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_row_heights: Option<Vec<(u32, u32)>>,
    #[serde(default = "default_col_axis", skip_serializing_if = "is_default_col_axis")]
    cols: OverlayAxis,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hidden_rows: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    in_place_adv: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hidden_rows_user: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hidden_cols: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    row_levels: Vec<(u32, u8)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    col_levels: Vec<(u32, u8)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outline_summary_below: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outline_summary_right: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outline_symbols: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    freeze: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "is_default_page")]
    page: PageSetup,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pictures: Vec<PictureGeometry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    textboxes: Vec<TextBoxGeometry>,
}

impl Default for OverlayLayout {
    fn default() -> Self {
        Self {
            rows: default_row_axis(),
            auto_row_heights: None,
            cols: default_col_axis(),
            hidden_rows: Vec::new(),
            in_place_adv: false,
            hidden_rows_user: Vec::new(),
            hidden_cols: Vec::new(),
            row_levels: Vec::new(),
            col_levels: Vec::new(),
            outline_summary_below: None,
            outline_summary_right: None,
            outline_symbols: None,
            freeze: None,
            page: PageSetup::default(),
            pictures: Vec::new(),
            textboxes: Vec::new(),
        }
    }
}

impl OverlayLayout {
    fn is_default(&self) -> bool {
        is_default_row_axis(&self.rows)
            && self.auto_row_heights.as_deref().is_none_or(<[_]>::is_empty)
            && is_default_col_axis(&self.cols)
            && self.hidden_rows.is_empty()
            && self.hidden_rows_user.is_empty()
            && self.hidden_cols.is_empty()
            && self.row_levels.is_empty()
            && self.col_levels.is_empty()
            && self.outline_summary_below.is_none()
            && self.outline_summary_right.is_none()
            && self.outline_symbols.is_none()
            && self.freeze.is_none()
            && is_default_page(&self.page)
            && self.pictures.is_empty()
            && self.textboxes.is_empty()
    }

    fn item_count(&self) -> usize {
        self.rows
            .spans
            .len()
            .saturating_add(self.auto_row_heights.as_ref().map_or(0, Vec::len))
            .saturating_add(self.cols.spans.len())
            .saturating_add(self.hidden_rows.len())
            .saturating_add(self.hidden_rows_user.len())
            .saturating_add(self.hidden_cols.len())
            .saturating_add(self.row_levels.len())
            .saturating_add(self.col_levels.len())
            .saturating_add(self.page.row_breaks.len())
            .saturating_add(self.page.col_breaks.len())
            .saturating_add(self.pictures.len())
            .saturating_add(self.textboxes.len())
    }

    fn valid(&self) -> bool {
        self.rows.valid(crate::sync::MAX_ROWS)
            && self
                .auto_row_heights
                .as_deref()
                .is_none_or(|v| valid_intervals(v, crate::sync::MAX_ROWS))
            && self.cols.valid(crate::sync::MAX_COLS)
            && valid_intervals(&self.hidden_rows, crate::sync::MAX_ROWS)
            && valid_intervals(&self.hidden_rows_user, crate::sync::MAX_ROWS)
            && valid_intervals(&self.hidden_cols, crate::sync::MAX_COLS)
            && self.row_levels.iter().all(|&(r, _)| r < crate::sync::MAX_ROWS)
            && self.col_levels.iter().all(|&(c, _)| c < crate::sync::MAX_COLS)
            && self
                .freeze
                .is_none_or(|(r, c)| r < crate::sync::MAX_ROWS && c < crate::sync::MAX_COLS)
            && valid_page_setup(&self.page)
            && self.pictures.iter().all(PictureGeometry::valid)
            && self.textboxes.iter().all(TextBoxGeometry::valid)
    }

    fn capture(sh: &Sheet) -> Self {
        let mut row_levels: Vec<(u32, u8)> = sh
            .row_levels
            .iter()
            .filter(|&(&k, _)| k < crate::sync::MAX_ROWS)
            .map(|(&k, &v)| (k, v))
            .collect();
        row_levels.sort_unstable_by_key(|&(k, _)| k);
        let mut col_levels: Vec<(u32, u8)> = sh
            .col_levels
            .iter()
            .filter(|&(&k, _)| k < crate::sync::MAX_COLS)
            .map(|(&k, &v)| (k, v))
            .collect();
        col_levels.sort_unstable_by_key(|&(k, _)| k);
        let pictures = sh
            .pictures
            .iter()
            .filter_map(|pic| {
                let mut g = PictureGeometry::read(pic);
                let (r1, c1, r2, c2) = g.rect;
                g.rect = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
                g.valid().then_some(g)
            })
            .collect();
        let textboxes = sh
            .textboxes
            .iter()
            .map(TextBoxGeometry::read)
            .filter(TextBoxGeometry::valid)
            .collect();
        let rows = OverlayAxis::capture(&sh.rows);
        let auto_intervals: Vec<(u32, u32)> = sh
            .auto_row_heights
            .intervals()
            .iter()
            .copied()
            .filter(|&(lo, hi)| lo <= hi && hi < crate::sync::MAX_ROWS)
            .collect();
        let auto_row_heights = if !is_default_row_axis(&rows) || !auto_intervals.is_empty() {
            Some(auto_intervals)
        } else {
            None
        };
        Self {
            rows,
            auto_row_heights,
            cols: OverlayAxis::capture(&sh.cols),
            hidden_rows: sh
                .hidden_rows
                .intervals()
                .iter()
                .copied()
                .filter(|&(lo, hi)| lo <= hi && hi < crate::sync::MAX_ROWS)
                .collect(),
            in_place_adv: sh.has_active_in_place_advanced_filter(),
            hidden_rows_user: sh
                .hidden_rows_user
                .intervals()
                .iter()
                .copied()
                .filter(|&(lo, hi)| lo <= hi && hi < crate::sync::MAX_ROWS)
                .collect(),
            hidden_cols: sh
                .hidden_cols
                .intervals()
                .iter()
                .copied()
                .filter(|&(lo, hi)| lo <= hi && hi < crate::sync::MAX_COLS)
                .collect(),
            row_levels,
            col_levels,
            outline_summary_below: (!sh.outline_summary_below).then_some(false),
            outline_summary_right: (!sh.outline_summary_right).then_some(false),
            outline_symbols: (!sh.outline_symbols).then_some(false),
            freeze: sh
                .freeze
                .filter(|&(r, c)| r < crate::sync::MAX_ROWS && c < crate::sync::MAX_COLS),
            page: sanitize_page_setup(&sh.page),
            pictures,
            textboxes,
        }
    }

    fn apply(&self, sh: &mut Sheet, apply_legacy_canvas_geo: bool, has_gen6_metadata: bool) -> bool {
        let mut changed = false;
        let mut layout_changed = false;
        let desired_rows = self.rows.to_axis();
        if sh.rows != desired_rows {
            sh.rows = desired_rows;
            layout_changed = true;
        }
        let clip_to_custom_rows = |intervals: &[(u32, u32)], rows: &crate::layout::Axis| -> HiddenIndices {
            let mut out = Vec::new();
            let spans = rows.spans();
            let (mut i, mut j) = (0usize, 0usize);
            while i < intervals.len() && j < spans.len() {
                let (a1, a2) = intervals[i];
                let (b1, b2) = (spans[j].start, spans[j].end);
                let lo = a1.max(b1);
                let hi = a2.min(b2);
                if lo <= hi {
                    out.push((lo, hi));
                }
                if a2 < b2 {
                    i += 1;
                } else {
                    j += 1;
                }
            }
            HiddenIndices::from_intervals(out)
        };
        if let Some(arh) = &self.auto_row_heights {
            let desired_arh = clip_to_custom_rows(arh, &sh.rows);
            if sh.auto_row_heights != desired_arh {
                sh.auto_row_heights = desired_arh;
                layout_changed = true;
            }
        } else if !sh.auto_row_heights.is_empty() {
            let pruned = clip_to_custom_rows(sh.auto_row_heights.intervals(), &sh.rows);
            if sh.auto_row_heights != pruned {
                sh.auto_row_heights = pruned;
                layout_changed = true;
            }
        }
        let desired_cols = self.cols.to_axis();
        if sh.cols != desired_cols {
            sh.cols = desired_cols;
            layout_changed = true;
        }
        let desired_hr = HiddenIndices::from_intervals(self.hidden_rows.iter().copied());
        if sh.hidden_rows != desired_hr {
            sh.hidden_rows = desired_hr;
            sh.filter_dirty = true;
            layout_changed = true;
        }
        let desired_hru = HiddenIndices::from_intervals(self.hidden_rows_user.iter().copied());
        if sh.hidden_rows_user != desired_hru {
            sh.hidden_rows_user = desired_hru;
            layout_changed = true;
        }
        let desired_hc = HiddenIndices::from_intervals(self.hidden_cols.iter().copied());
        if sh.hidden_cols != desired_hc {
            sh.hidden_cols = desired_hc;
            layout_changed = true;
        }
        let desired_rl: crate::model::CellMetadata<u32, u8> =
            self.row_levels.iter().copied().collect();
        if sh.row_levels != desired_rl {
            sh.row_levels = desired_rl;
            layout_changed = true;
        }
        let desired_cl: crate::model::CellMetadata<u32, u8> =
            self.col_levels.iter().copied().collect();
        if sh.col_levels != desired_cl {
            sh.col_levels = desired_cl;
            layout_changed = true;
        }
        if layout_changed {
            sh.layout_dirty = true;
            changed = true;
        }
        let apply_outline_pr = has_gen6_metadata
            || self.outline_summary_below.is_some()
            || self.outline_summary_right.is_some()
            || self.outline_symbols.is_some();
        if apply_outline_pr {
            let below = self.outline_summary_below.unwrap_or(true);
            let right = self.outline_summary_right.unwrap_or(true);
            let symbols = self.outline_symbols.unwrap_or(true);
            if sh.outline_summary_below != below
                || sh.outline_summary_right != right
                || sh.outline_symbols != symbols
            {
                sh.outline_summary_below = below;
                sh.outline_summary_right = right;
                sh.outline_symbols = symbols;
                sh.outline_pr_dirty = true;
                changed = true;
            }
        }
        if sh.freeze != self.freeze {
            sh.freeze = self.freeze;
            sh.freeze_dirty = true;
            changed = true;
        }
        if sanitize_page_setup(&sh.page) != self.page {
            sh.page.clone_from(&self.page);
            sh.page_dirty = true;
            changed = true;
        }
        if apply_legacy_canvas_geo
            && !self.pictures.is_empty()
            && sh.pictures.len() == self.pictures.len()
        {
            let mut pic_changed = false;
            for (geo, pic) in self.pictures.iter().zip(sh.pictures.iter_mut()) {
                if pic.part == geo.part && (pic.rect != geo.rect || pic.off != geo.off) {
                    pic.rect = geo.rect;
                    pic.off = geo.off;
                    pic_changed = true;
                }
            }
            sh.pictures_dirty |= pic_changed;
            changed |= pic_changed;
        }
        if apply_legacy_canvas_geo
            && !self.textboxes.is_empty()
            && sh.textboxes.len() == self.textboxes.len()
        {
            let mut tb_changed = false;
            for (geo, tb) in self.textboxes.iter().zip(sh.textboxes.iter_mut()) {
                if tb.id == geo.id && (tb.from != geo.from || tb.to != geo.to) {
                    tb.from = geo.from;
                    tb.to = geo.to;
                    tb_changed = true;
                }
            }
            sh.textboxes_dirty |= tb_changed;
            changed |= tb_changed;
        }
        changed
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayFilter {
    range: Rect,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allows: Vec<(u32, Vec<String>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    criteria: Vec<(u32, Criterion)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    date_groups: Vec<(u32, Vec<DateGroupItem>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    color_filters: Vec<(u32, ColorFilter)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    multi_color_filters: Vec<(u32, Vec<ColorFilter>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    top_filters: Vec<(u32, TopFilter)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dynamic_filters: Vec<(u32, DynamicFilter)>,
}

impl OverlayFilter {
    pub fn uses_filter_time(&self) -> bool {
        self.date_groups
            .iter()
            .any(|(_, groups)| groups.iter().any(|g| !g.clock.is_unspecified()))
    }

    pub(crate) fn table_uses_filter_time(t: &Table) -> bool {
        t.filter.as_deref().is_some_and(Filter::uses_filter_time)
    }
    pub fn capture(f: &Filter) -> Self {
        let mut allows: Vec<(u32, Vec<String>)> = f
            .allows
            .iter()
            .map(|(&c, set)| {
                let mut vals: Vec<String> = set.iter().cloned().collect();
                vals.sort_unstable();
                (c, vals)
            })
            .collect();
        allows.sort_unstable_by_key(|(c, _)| *c);
        let mut criteria: Vec<(u32, Criterion)> =
            f.criteria.iter().map(|(&c, v)| (c, v.clone())).collect();
        criteria.sort_unstable_by_key(|(c, _)| *c);
        let mut date_groups: Vec<(u32, Vec<DateGroupItem>)> = f
            .date_groups
            .iter()
            .map(|(&c, v)| {
                let mut items = v.clone();
                items.sort_unstable();
                (c, items)
            })
            .collect();
        date_groups.sort_unstable_by_key(|(c, _)| *c);
        let mut color_filters: Vec<(u32, ColorFilter)> =
            f.color_filters.iter().map(|(&c, &v)| (c, v)).collect();
        color_filters.sort_unstable_by_key(|(c, _)| *c);
        let mut multi_color_filters: Vec<(u32, Vec<ColorFilter>)> = f
            .multi_color_filters
            .iter()
            .map(|(&c, v)| (c, v.clone()))
            .collect();
        multi_color_filters.sort_unstable_by_key(|(c, _)| *c);
        let mut top_filters: Vec<(u32, TopFilter)> =
            f.top_filters.iter().map(|(&c, &v)| (c, v)).collect();
        top_filters.sort_unstable_by_key(|(c, _)| *c);
        let mut dynamic_filters: Vec<(u32, DynamicFilter)> =
            f.dynamic_filters.iter().map(|(&c, &v)| (c, v)).collect();
        dynamic_filters.sort_unstable_by_key(|(c, _)| *c);
        Self {
            range: f.range,
            allows,
            criteria,
            date_groups,
            color_filters,
            multi_color_filters,
            top_filters,
            dynamic_filters,
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut total = size_of::<Self>()
            + self.allows.capacity() * size_of::<(u32, Vec<String>)>()
            + self.criteria.capacity() * size_of::<(u32, Criterion)>()
            + self.date_groups.capacity() * size_of::<(u32, Vec<DateGroupItem>)>()
            + self.color_filters.capacity() * size_of::<(u32, ColorFilter)>()
            + self.multi_color_filters.capacity() * size_of::<(u32, Vec<ColorFilter>)>()
            + self.top_filters.capacity() * size_of::<(u32, TopFilter)>()
            + self.dynamic_filters.capacity() * size_of::<(u32, DynamicFilter)>();
        for (_, vals) in &self.allows {
            total = total.saturating_add(vals.capacity() * size_of::<String>());
            for s in vals {
                total = total.saturating_add(s.len());
            }
        }
        for (_, cr) in &self.criteria {
            total = total
                .saturating_add(cr.val.len())
                .saturating_add(cr.val2.as_ref().map_or(0, String::len))
                .saturating_add(cr.second.as_ref().map_or(0, |(_, _, v)| v.len()));
        }
        for (_, dg) in &self.date_groups {
            total = total.saturating_add(dg.capacity() * size_of::<DateGroupItem>());
        }
        for (_, mc) in &self.multi_color_filters {
            total = total.saturating_add(mc.capacity() * size_of::<ColorFilter>());
        }
        total
    }

    pub fn item_count(&self) -> usize {
        1usize
            .saturating_add(self.allows.iter().map(|(_, v)| 1 + v.len()).sum())
            .saturating_add(self.criteria.len())
            .saturating_add(self.date_groups.iter().map(|(_, v)| 1 + v.len()).sum())
            .saturating_add(self.color_filters.len())
            .saturating_add(self.multi_color_filters.iter().map(|(_, v)| 1 + v.len()).sum())
            .saturating_add(self.top_filters.len())
            .saturating_add(self.dynamic_filters.len())
    }

    pub fn valid(&self) -> bool {
        let max_text = crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES;
        valid_rect(&self.range)
            && self.allows.iter().all(|(c, vals)| {
                *c < crate::sync::MAX_COLS && vals.iter().all(|v| v.len() <= max_text)
            })
            && self.criteria.iter().all(|(c, cr)| {
                *c < crate::sync::MAX_COLS
                    && cr.val.len() <= max_text
                    && cr.val2.as_ref().is_none_or(|v| v.len() <= max_text)
                    && cr
                        .second
                        .as_ref()
                        .is_none_or(|(_, _, v)| v.len() <= max_text)
            })
            && self
                .date_groups
                .iter()
                .all(|(c, groups)| *c < crate::sync::MAX_COLS
                    && groups.iter().all(DateGroupItem::valid_clock))
            && self
                .color_filters
                .iter()
                .all(|(c, _)| *c < crate::sync::MAX_COLS)
            && self
                .multi_color_filters
                .iter()
                .all(|(c, _)| *c < crate::sync::MAX_COLS)
            && self
                .top_filters
                .iter()
                .all(|(c, _)| *c < crate::sync::MAX_COLS)
            && self
                .dynamic_filters
                .iter()
                .all(|(c, _)| *c < crate::sync::MAX_COLS)
    }

    #[inline]
    pub fn range(&self) -> Rect {
        self.range
    }

    pub fn valid_for_sheet(&self) -> bool {
        self.valid_for_table(self.range)
    }

    pub(crate) fn valid_for_table(&self, range: Rect) -> bool {
        let in_table = |c: u32| (range.1..=range.3).contains(&c);
        self.range == range && self.valid()
            && self.allows.iter().all(|(c, _)| in_table(*c))
            && self.criteria.iter().all(|(c, _)| in_table(*c))
            && self.date_groups.iter().all(|(c, _)| in_table(*c))
            && self.color_filters.iter().all(|(c, _)| in_table(*c))
            && self.multi_color_filters.iter().all(|(c, _)| in_table(*c))
            && self.top_filters.iter().all(|(c, _)| in_table(*c))
            && self.dynamic_filters.iter().all(|(c, _)| in_table(*c))
    }

    pub fn to_filter(&self) -> Filter {
        Filter {
            range: self.range,
            allows: self
                .allows
                .iter()
                .map(|(c, vals)| (*c, vals.iter().cloned().collect()))
                .collect(),
            criteria: self.criteria.iter().cloned().collect(),
            date_groups: self.date_groups.iter().cloned().collect(),
            color_filters: self.color_filters.iter().copied().collect(),
            multi_color_filters: self.multi_color_filters.iter().cloned().collect(),
            top_filters: self.top_filters.iter().copied().collect(),
            dynamic_filters: self.dynamic_filters.iter().copied().collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayScenario {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub comment: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<((u32, u32), String)>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default)]
    pub explicit_count: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_properties: Vec<((u32, u32), Vec<(String, String)>)>,
}

impl OverlayScenario {
    pub fn capture(sc: &crate::scenarios::Scenario) -> Self {
        Self {
            name: sc.name.clone(),
            comment: sc.comment.clone(),
            cells: sc.cells.clone(),
            hidden: sc.hidden,
            locked: sc.locked,
            user: sc.user().map(str::to_owned),
            explicit_count: sc.explicit_count(),
            input_properties: sc.sorted_input_properties(),
        }
    }

    pub fn item_count(&self) -> usize {
        1usize
            .saturating_add(self.cells.len())
            .saturating_add(self.input_properties.iter().map(|(_, p)| 1 + p.len()).sum())
    }

    pub fn valid(&self) -> bool {
        let max_short = crate::sync::MAX_SHORT_TEXT;
        let max_text = crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES;
        self.name.len() <= max_short
            && self.comment.len() <= max_text
            && self.user.as_ref().is_none_or(|u| u.len() <= max_short)
            && self
                .cells
                .iter()
                .all(|((r, c), v)| valid_point(*r, *c) && v.len() <= max_text)
            && self.input_properties.iter().all(|((r, c), props)| {
                valid_point(*r, *c)
                    && props
                        .iter()
                        .all(|(k, v)| k.len() <= max_short && v.len() <= max_short)
            })
    }

    pub fn to_scenario(&self) -> crate::scenarios::Scenario {
        crate::scenarios::Scenario::from_portable(
            self.name.clone(),
            self.comment.clone(),
            self.cells.clone(),
            self.hidden,
            self.locked,
            self.user.clone(),
            self.explicit_count,
            self.input_properties.clone(),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OverlayScenarioSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sqref: Option<String>,
}

impl OverlayScenarioSettings {
    fn capture(s: &crate::scenarios::ScenarioSettings) -> Self {
        Self {
            current: s.current,
            show: s.show,
            sqref: s.sqref.clone(),
        }
    }

    fn valid(&self) -> bool {
        self.sqref
            .as_ref()
            .is_none_or(|s| s.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PivotGeometry {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    imported_part: Option<String>,
    source_sheet: String,
    target_sheet: usize,
    anchor: (u32, u32),
    rect: Rect,
    last_meta_anchor: (u32, u32),
    last_meta_rect: Rect,
    source: Rect,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    row_cols: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    col_cols: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    val_cols: Vec<(u32, Option<u32>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    filter_cols: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    slicer_cols: Vec<u32>,
}

impl PivotGeometry {
    fn read(p: &crate::pivot_engine::PivotTableModel) -> Self {
        Self {
            name: p.name.clone(),
            imported_part: p.imported_part.clone(),
            source_sheet: p.source_sheet.clone(),
            target_sheet: p.target_sheet,
            anchor: p.anchor,
            rect: p.rect,
            last_meta_anchor: p.last_meta.anchor,
            last_meta_rect: p.last_meta.rect,
            source: p.spec.source,
            row_cols: p.spec.rows.iter().map(|f| f.col).collect(),
            col_cols: p.spec.cols.iter().map(|f| f.col).collect(),
            val_cols: p
                .spec
                .values
                .iter()
                .map(|f| (f.col, f.base.as_ref().map(|(c, _)| *c)))
                .collect(),
            filter_cols: p.spec.filters.iter().map(|f| f.col).collect(),
            slicer_cols: p.options.slicers.iter().map(|s| s.col).collect(),
        }
    }

    fn item_count(&self) -> usize {
        1usize
            .saturating_add(self.row_cols.len())
            .saturating_add(self.col_cols.len())
            .saturating_add(self.val_cols.len())
            .saturating_add(self.filter_cols.len())
            .saturating_add(self.slicer_cols.len())
    }

    fn valid(&self, sheet_count: usize) -> bool {
        let max_short = crate::sync::MAX_SHORT_TEXT;
        let max_c = crate::sync::MAX_COLS;
        self.name.len() <= max_short
            && self.source_sheet.len() <= max_short
            && self
                .imported_part
                .as_ref()
                .is_none_or(|p| p.len() <= max_short)
            && self.target_sheet < sheet_count
            && valid_point(self.anchor.0, self.anchor.1)
            && valid_rect(&self.rect)
            && valid_point(self.last_meta_anchor.0, self.last_meta_anchor.1)
            && valid_rect(&self.last_meta_rect)
            && valid_rect(&self.source)
            && self.row_cols.iter().all(|&c| c < max_c)
            && self.col_cols.iter().all(|&c| c < max_c)
            && self
                .val_cols
                .iter()
                .all(|&(c, b)| c < max_c && b.is_none_or(|bc| bc < max_c))
            && self.filter_cols.iter().all(|&c| c < max_c)
            && self.slicer_cols.iter().all(|&c| c < max_c)
    }

    fn matches_local(&self, p: &crate::pivot_engine::PivotTableModel) -> bool {
        match (&self.imported_part, &p.imported_part) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.name == p.name,
            _ => false,
        }
    }

    fn apply_to(
        &self,
        p: &mut crate::pivot_engine::PivotTableModel,
        sheets: &[Sheet],
    ) -> bool {
        let mut changed = false;
        if p.source_sheet != self.source_sheet {
            p.source_sheet.clone_from(&self.source_sheet);
            changed = true;
        }
        let resolved_sid = sheets
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(&self.source_sheet))
            .map(|s| s.identity);
        if p.source_sheet_id.is_some() && p.source_sheet_id != resolved_sid {
            p.source_sheet_id = resolved_sid;
        }
        if p.target_sheet != self.target_sheet {
            p.target_sheet = self.target_sheet;
            changed = true;
        }
        if p.anchor != self.anchor {
            p.anchor = self.anchor;
            changed = true;
        }
        if p.rect != self.rect {
            p.rect = self.rect;
            changed = true;
        }
        if p.last_meta.anchor != self.last_meta_anchor {
            p.last_meta.anchor = self.last_meta_anchor;
            changed = true;
        }
        if p.last_meta.rect != self.last_meta_rect {
            p.last_meta.rect = self.last_meta_rect;
            changed = true;
        }
        if p.spec.source != self.source {
            p.spec.source = self.source;
            changed = true;
        }
        if p.spec.rows.len() == self.row_cols.len() {
            for (f, &nc) in p.spec.rows.iter_mut().zip(&self.row_cols) {
                if f.col != nc {
                    f.col = nc;
                    changed = true;
                }
            }
        }
        if p.spec.cols.len() == self.col_cols.len() {
            for (f, &nc) in p.spec.cols.iter_mut().zip(&self.col_cols) {
                if f.col != nc {
                    f.col = nc;
                    changed = true;
                }
            }
        }
        if p.spec.values.len() == self.val_cols.len() {
            for (f, &(nc, nb)) in p.spec.values.iter_mut().zip(&self.val_cols) {
                if f.col != nc {
                    f.col = nc;
                    changed = true;
                }
                match (&mut f.base, nb) {
                    (Some((bc, _)), Some(nbc)) if *bc != nbc => {
                        *bc = nbc;
                        changed = true;
                    }
                    (Some(_), None) => {
                        f.base = None;
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        if p.spec.filters.len() == self.filter_cols.len() {
            let multiple = p.spec.filters.iter().zip(&self.filter_cols)
                .filter_map(|(f, &next)| p.options.page_multiple.contains(&f.col).then_some(next)).collect();
            for (f, &nc) in p.spec.filters.iter_mut().zip(&self.filter_cols) {
                if f.col != nc {
                    f.col = nc;
                    changed = true;
                }
            }
            p.options.page_multiple = multiple;
        }
        if p.options.slicers.len() == self.slicer_cols.len() {
            for (s, &nc) in p.options.slicers.iter_mut().zip(&self.slicer_cols) {
                if s.col != nc {
                    s.col = nc;
                    changed = true;
                }
            }
        }
        if changed {
            p.modified = true;
        }
        changed
    }
}

enum OverlayCaptureMode<'a> {
    LegacyInline,
    DeferredMedia {
        known_digests: &'a std::collections::BTreeMap<String, crate::pic::MediaDigest>,
        finalize_missing: bool,
    },
}

/// Gen 9+ content-addressed floating-picture media descriptor carried in lightweight overlays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayMediaEntry {
    pub part: String,
    #[serde(with = "crate::sync::hex32_serde")]
    pub sha256: [u8; 32],
    pub byte_len: u64,
    /// True when the host's authoritative bytes live in RAM (`pic.data.is_some()`) rather than
    /// the on-disk base package, preventing shared-drive peers from trusting a stale disk part.
    #[serde(default, skip_serializing_if = "is_false")]
    pub in_memory: bool,
}

impl OverlayMediaEntry {
    pub fn valid(&self) -> bool {
        crate::pic::valid_media_part(&self.part)
            && self.byte_len > 0
            && self.byte_len <= crate::sync::MAX_MEDIA_ASSET_BYTES
    }
}

/// Gen 9+ content-addressed WPS `_xlfn.DISPIMG` cell-image descriptor carried in lightweight overlays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayCellImageMeta {
    pub id: String,
    pub ext: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alt: String,
    pub width: u32,
    pub height: u32,
    #[serde(with = "crate::sync::hex32_serde")]
    pub sha256: [u8; 32],
    pub byte_len: u64,
}

impl OverlayCellImageMeta {
    pub fn valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 32_767
            && !self.id.chars().any(char::is_control)
            && !self.ext.is_empty()
            && self.ext.len() <= 16
            && self.ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && self.alt.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES
            && self.width > 0
            && self.height > 0
            && self.byte_len > 0
            && self.byte_len <= crate::sync::MAX_MEDIA_ASSET_BYTES
    }

    pub fn to_cell_image(&self, data: std::sync::Arc<Vec<u8>>) -> crate::cell_images::CellImage {
        crate::cell_images::CellImage {
            data,
            ext: self.ext.clone(),
            alt: self.alt.clone(),
            width: self.width,
            height: self.height,
        }
    }
}

#[inline]
fn is_default_picture_placement(p: &crate::pic::PicturePlacement) -> bool {
    p.is_default()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct OverlayPictureAsset {
    part: String,
    rect: Rect,
    off: [i64; 4],
    #[serde(default, skip_serializing_if = "is_default_picture_placement")]
    placement: crate::pic::PicturePlacement,
    ext: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    rot_deg: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    flip_h: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    flip_v: bool,
    #[serde(default, skip_serializing_if = "is_zero_crop")]
    crop: [f32; 4],
    data_b64: String,
}

impl OverlayPictureAsset {
    fn valid(&self) -> bool {
        let max_short = crate::sync::MAX_SHORT_TEXT;
        self.part.len() <= max_short
            && !self.ext.is_empty()
            && self.ext.len() <= 16
            && self.name.len() <= max_short
            && valid_rect(&self.rect)
            && self.placement.is_valid_wire()
            && self.rot_deg.is_finite()
            && self
                .crop
                .iter()
                .all(|v| v.is_finite() && (0.0..=0.95).contains(v))
            && !self.data_b64.is_empty()
            && self.data_b64.len() <= MAX_OVERLAY_PICTURE_B64_BYTES
    }

    fn to_picture(&self) -> Option<crate::pic::Picture> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.data_b64)
            .ok()?;
        if bytes.is_empty() || bytes.len() > MAX_OVERLAY_PICTURE_BYTES {
            return None;
        }
        Some(crate::pic::Picture {
            rect: self.rect,
            off: self.off,
            placement: self.placement,
            part: self.part.clone(),
            data: Some(std::sync::Arc::new(bytes)),
            ext: self.ext.clone(),
            name: self.name.clone(),
            rot_deg: self.rot_deg,
            flip_h: self.flip_h,
            flip_v: self.flip_v,
            crop: self.crop,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SheetOverlay {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_part: Option<String>,
    styles: OverlayStyles,
    notes: Vec<((u32, u32), Note)>,
    threads: Vec<((u32, u32), ThreadedComment)>,
    rich: Vec<((u32, u32), Vec<RichRun>)>,
    // None = legacy/no provenance. Some(empty) explicitly removes prior bindings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_vm: Option<Vec<((u32, u32), u32)>>,
    links: Vec<((u32, u32), Hyperlink)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ignored_errors: Vec<(u32, u32)>,
    merges: Vec<Rect>,
    cf: CfSheet,
    dv: Vec<DataValidation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chart_refs: Vec<ChartRefsSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chart_anchors: Vec<(String, Rect)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sparklines: Vec<crate::sparkline::Sparkline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tables: Vec<Table>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filter: Option<OverlayFilter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    arrays: Vec<((u32, u32), Rect)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    spilled: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    spill_shapes: Vec<((u32, u32), (u32, u32))>,
    // Older peers omitted declarations; absence must not erase the file's metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declared_dynamic_formulas: Option<Vec<(u32, u32)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scenarios: Vec<OverlayScenario>,
    #[serde(default, skip_serializing_if = "is_default_scenario_settings")]
    scenario_settings: OverlayScenarioSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protection: Option<SheetProtection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    protected_ranges: Vec<ProtectedRange>,
    #[serde(default, skip_serializing_if = "OverlayLayout::is_default")]
    layout: OverlayLayout,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    picture_assets: Vec<OverlayPictureAsset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    textboxes: Option<Vec<PortableTextBox>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    charts: Option<Vec<PortableChart>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deleted_charts: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    picture_metas: Option<Vec<PortablePictureMeta>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tab_color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_gridlines: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_headings: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zoom_scale: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sheet_visibility: Option<u8>,
}

/// Current metadata of the authoritative workbook. Captured at join time, so
/// subsequent ordinary edits or a structural move take precedence over history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellShiftOverlay {
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    format_version: u8,
    sheets: Vec<SheetOverlay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cell_images: Option<crate::cell_images::Assets>,
    palette: Vec<(CellStyle, StyleExtras)>,
    sources: Vec<(String, SourceGeometry)>,
    names: Vec<(String, Option<usize>, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pivots: Vec<PivotGeometry>,
    /// Authoritative full pivot table models (absent from legacy overlays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pivot_models: Option<Vec<crate::pivot_sync::PortablePivotModel>>,
    /// Removed imported pivot table XML parts so delegated/host saves strip deleted pivots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pivots_removed_parts: Vec<String>,
    /// Workbook-level pivot calculated fields `(sheet_idx, name, formula)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pivot_calc_fields: Vec<(usize, String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pivot_shifts: Vec<(String, u8, u32, u32, bool)>,
    /// The part of `pivot_shifts` which the file named by `ooxml_source` already contains.
    /// Older hosts omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_shifts: Option<Vec<(String, u8, u32, u32, bool)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    date_system_1904: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compatibility_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calc_manual: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    precision_as_displayed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calc_iterate: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calc_max_iterations: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calc_max_change: Option<f64>,
    /// 宿主是否权威携带了各工作表的保护状态（旧版 1.90 宿主省略此字段时为 false，
    /// 防止新版访客连接旧宿主时把缺失的 protection 误解释成“关闭本地保护”）。
    #[serde(default, skip_serializing_if = "is_false")]
    has_protection_state: bool,
    /// 快照捕获期间因超限或原图无法读取而未能随同发送的图片数量（用于向访客显式提示，不再静默丢图）。
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    skipped_pictures: u32,
    /// 宿主当前绑定的 BIFF8 `.xls` 原文件 SHA-256 摘要（非 BIFF8 与旧版宿主省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    biff8_source: Option<[u8; 32]>,
    /// 宿主相对于 `biff8_source` 尚未写回磁盘的整行增删记录（供共享盘成员顺延接管时无损写回）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    biff8_row_ops: Vec<crate::model::BiffRowOp>,
    /// 同一记录中的整列增删，附其在完整记录里的位置。单独成字段，只认识整行操作的旧版会忽略它。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    biff8_col_ops: Vec<(u32, crate::model::BiffRowOp)>,
    /// 宿主当前绑定的 OOXML（`.xlsx`/`.xlsm`）原文件 SHA-256 摘要（非 OOXML、未命名、已签名或旧版宿主省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ooxml_source: Option<[u8; 32]>,
    /// 捕获快照时宿主工作簿是否处于干净状态（`!wb.dirty`）：
    /// `Some(true)` 表示宿主相对磁盘文件无任何未保存改动；`Some(false)` 表示宿主有未保存改动；`None` 为旧版宿主。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_clean: Option<bool>,
    /// Gen 5+ 宿主是否权威携带完整画布对象快照（`textboxes` / `charts` + `deleted_charts` / `picture_metas`）；
    /// 旧版 Gen 4 宿主省略此字段时为 `false`，回退旧版局部几何同步路径。
    #[serde(default, skip_serializing_if = "is_false")]
    has_canvas_objects: bool,
    /// Gen 6+ 宿主是否权威携带扩展元数据（工作簿保护、写保留策略、大纲摘要设置、缺省视图重置）；
    /// 旧版 Gen 5 宿主省略此字段时为 `false`，不得将缺失字段误判为清除本地状态。
    #[serde(default, skip_serializing_if = "is_false")]
    has_gen6_metadata: bool,
    /// Some source objects could not be represented. This is not a deletion.
    #[serde(default, skip_serializing_if = "is_false")]
    incomplete_collections: bool,
    /// Only identities are sent. External cache members, credentials and
    /// source connections must stay in the matching original OOXML package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    external_pivot_parts: Vec<(usize, String, Rect)>,
    /// 工作簿级结构/窗口保护（`<workbookProtection>`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wb_protection: Option<crate::protection::WorkbookProtection>,
    /// 工作簿写保留策略（`<fileSharing>`，不含本地 `authorized` 授权标记）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_sharing: Option<crate::file_sharing::FileSharing>,
    /// 宿主当前是否设置了工作簿打开密码（仅布尔态，严禁在快照中传递明文密码）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    has_open_password: Option<bool>,
    /// 宿主当前打开的源文件是否携带文档数字签名（仅布尔提示，不伪造本地 `document_signature_source`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    has_document_signature: Option<bool>,
    /// Gen 6+ 宿主权威外部工作簿链接集合（空时省略，借助 `has_gen6_metadata` 区分空列表与旧版 Gen 5 宿主）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_links: Option<Vec<crate::xlinks::ExternalBook>>,
    /// Gen 6+ 宿主因外部链接超预算或非法而有意省略 `external_links` 时置 true，防止覆盖磁盘副本已有 `wb.links`。
    #[serde(default, skip_serializing_if = "is_false")]
    external_links_omitted: bool,
    /// Gen 6+ 宿主是否曾断开外部工作簿链接（决定写回 `.xlsx` 时清理旧外部链接部件）。
    #[serde(default, skip_serializing_if = "is_false")]
    links_removed: bool,
    /// Gen 6+ 宿主权威外部数据源完整定义（`wb.sources`，空时省略；旧版 `sources` 保留供 Gen 5 互操作）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    full_sources: Vec<crate::external::Source>,
    /// Gen 6+ 宿主因 `wb.sources` 超预算或含非法项而有意省略 `full_sources` 时置 true，防止覆盖磁盘副本已有 `wb.sources`。
    #[serde(default, skip_serializing_if = "is_false")]
    full_sources_omitted: bool,
    /// Gen 9+ 去重后的浮动图片内容摘要清单（`Some` 表示宿主启用独立二进制媒体通道，不内联 `picture_assets`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    picture_media_manifest: Option<Vec<OverlayMediaEntry>>,
    /// Gen 9+ 去重后的单元格嵌入图片（`_xlfn.DISPIMG`）元数据与内容摘要清单（取代内联 Base64 `cell_images`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cell_image_metas: Option<Vec<OverlayCellImageMeta>>,
    /// Host-local (non-wire) set of disk-backed picture part names still awaiting background
    /// digest hydration via [`Self::hydrate_media_manifest`]. Always empty after
    /// [`Self::capture_for_media_channel`], finalization (`finalize_missing = true`), or deserialization.
    #[serde(skip)]
    media_manifest_unresolved: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct OverlayStyles {
    // Column, inclusive first/last row, portable palette index.
    runs: Vec<(u32, u32, u32, u16)>,
    rows: Vec<(u32, u16)>,
    cols: Vec<(u32, u16)>,
}

impl OverlayStyles {
    fn covers_edits(
        &self, wb: &Workbook, sheet: &Sheet, saved: Option<&Sheet>, palette: &[(CellStyle, StyleExtras)],
    ) -> bool {
        let same_style = |id, idx: u16| palette.get(idx as usize).is_some_and(|(style, extras)| {
            wb.styles.get(id) == style && StyleExtras::read(wb, id) == *extras
        });
        for (dirty, local, prior, remote) in [
            (sheet.row_styles_dirty, &sheet.row_styles, saved.map(|s| &s.row_styles), &self.rows),
            (sheet.col_styles_dirty, &sheet.col_styles, saved.map(|s| &s.col_styles), &self.cols),
        ] {
            if !dirty { continue; }
            if let Some(prior) = prior {
                if !local.keys().chain(prior.keys()).all(|at| {
                    if local.get(at) == prior.get(at) { return true; }
                    let next = remote.binary_search_by_key(at, |&(key, _)| key).ok();
                    match (local.get(at), next) {
                        (Some(&id), Some(i)) => same_style(id, remote[i].1),
                        (None, None) => true,
                        _ => false,
                    }
                }) { return false; }
            } else if local.len() != remote.len() || !remote.iter().all(|&(at, i)|
                local.get(&at).is_some_and(|&id| same_style(id, i))) {
                return false;
            }
        }
        if !sheet.styles_dirty && sheet.style_edits.is_empty() {
            return true;
        }
        let mut edits = crate::CellJournal::default();
        if let Some(prior) = saved {
            edits = sheet.style_edits.clone();
            edits.subtract(&prior.style_edits);
            sheet.styles.diff_into_journal(&prior.styles, &mut edits);
        } else {
            // Without the original style map a missing entry may be a deletion.
            let count: u64 = self.runs.iter().map(|&(_, lo, hi, _)| u64::from(hi - lo) + 1).sum();
            if count != sheet.styles.len() as u64 {
                return false;
            }
            for (key, _) in sheet.styles.iter() {
                edits.insert(key);
            }
        }
        if !edits.rects().is_empty() {
            let mut local_cols = HashMap::<u32, Vec<(u32, u32, u16)>>::new();
            sheet.styles.visit_rect_style_runs(
                (0, 0, crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1),
                |c, r1, r2, sid| {
                    local_cols.entry(c).or_default().push((r1, r2, sid));
                    std::ops::ControlFlow::Continue(())
                },
            );
            let mut remote_cols = HashMap::<u32, Vec<(u32, u32, u16)>>::new();
            for &(c, lo, hi, idx) in &self.runs {
                remote_cols.entry(c).or_default().push((lo, hi, idx));
            }
            let intersects_edits = |col: u32, lo: u32, hi: u32| -> bool {
                if edits
                    .rects()
                    .iter()
                    .any(|&(r1, c1, r2, c2)| col >= c1 && col <= c2 && r1 <= hi && r2 >= lo)
                {
                    return true;
                }
                if !edits.page_masks().is_empty() {
                    let p_lo = lo / crate::store::PAGE_ROWS;
                    let p_hi = hi / crate::store::PAGE_ROWS;
                    for p in p_lo..=p_hi {
                        if let Some(bits) = edits.page_masks().get(&(p, col)) {
                            let base = p * crate::store::PAGE_ROWS;
                            let rel_lo = lo.max(base) - base;
                            let rel_hi = hi.min(base + crate::store::PAGE_ROWS - 1) - base;
                            for (w, &word) in bits.iter().enumerate() {
                                if word == 0 {
                                    continue;
                                }
                                let w_lo = (w * 64) as u32;
                                let w_hi = w_lo + 63;
                                if rel_lo <= w_hi && rel_hi >= w_lo {
                                    let a = rel_lo.max(w_lo) - w_lo;
                                    let b = rel_hi.min(w_hi) - w_lo;
                                    let mask = (!0u64 >> (63 - (b - a))) << a;
                                    if (word & mask) != 0 {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
                false
            };
            let check_col = |col: u32, l: &[(u32, u32, u16)], r: &[(u32, u32, u16)]| -> bool {
                let mut li = 0usize;
                let mut ri = 0usize;
                let mut cur = 0u32;
                while li < l.len() || ri < r.len() {
                    while li < l.len() && l[li].1 < cur {
                        li += 1;
                    }
                    while ri < r.len() && r[ri].1 < cur {
                        ri += 1;
                    }
                    let l_cur = l.get(li).copied();
                    let r_cur = r.get(ri).copied();
                    let next_start = match (l_cur, r_cur) {
                        (Some(a), Some(b)) => a.0.min(b.0),
                        (Some(a), None) => a.0,
                        (None, Some(b)) => b.0,
                        (None, None) => break,
                    };
                    let seg_lo = cur.max(next_start);
                    let l_active = l_cur.filter(|a| a.0 <= seg_lo);
                    let r_active = r_cur.filter(|b| b.0 <= seg_lo);
                    let mut seg_hi = u32::MAX;
                    if let Some(a) = l_active {
                        seg_hi = seg_hi.min(a.1);
                    } else if let Some(a) = l_cur {
                        seg_hi = seg_hi.min(a.0 - 1);
                    }
                    if let Some(b) = r_active {
                        seg_hi = seg_hi.min(b.1);
                    } else if let Some(b) = r_cur {
                        seg_hi = seg_hi.min(b.0 - 1);
                    }
                    let matches = match (l_active, r_active) {
                        (Some(a), Some(b)) => same_style(a.2, b.2),
                        (None, None) => true,
                        _ => false,
                    };
                    if !matches && intersects_edits(col, seg_lo, seg_hi) {
                        return false;
                    }
                    match seg_hi.checked_add(1) {
                        Some(nxt) => cur = nxt,
                        None => break,
                    }
                }
                true
            };
            for (&col, l_runs) in &local_cols {
                let r_runs = remote_cols.get(&col).map(Vec::as_slice).unwrap_or(&[]);
                if !check_col(col, l_runs, r_runs) {
                    return false;
                }
            }
            for (&col, r_runs) in &remote_cols {
                if !local_cols.contains_key(&col) && !check_col(col, &[], r_runs) {
                    return false;
                }
            }
            return true;
        }
        // The overlay replaces the preliminary style frames. Index only changed
        // columns, keeping uniform full-column formats as runs.
        let mut columns = HashMap::<u32, Vec<(u32, u32, u16)>>::new();
        for &(_, c) in edits.page_masks().keys() {
            columns.entry(c).or_default();
        }
        for &(c, lo, hi, idx) in &self.runs {
            if let Some(runs) = columns.get_mut(&c) {
                runs.push((lo, hi, idx));
            }
        }
        edits.iter().all(|key| {
            let runs = &columns[&key.col];
            let desired = runs.get(runs.partition_point(|&(_, hi, _)| hi < key.row))
                .filter(|&&(lo, _, _)| lo <= key.row);
            match (sheet.styles.get(&key), desired) {
                (Some(&id), Some(&(_, _, idx))) => same_style(id, idx),
                (None, None) => true,
                _ => false,
            }
        })
    }

    fn capture(sh: &Sheet, mut palette: impl FnMut(u16) -> u16) -> Self {
        let mut out = Self::default();
        let mut last = HashMap::<u32, usize>::new();
        sh.styles.visit_column_style_runs(|col, r1, r2, id| {
            let idx = palette(id);
            if let Some((_, _, end, prev)) = last.get(&col).and_then(|&i| out.runs.get_mut(i))
                && *end + 1 == r1
                && *prev == idx
            {
                *end = r2;
            } else {
                last.insert(col, out.runs.len());
                out.runs.push((col, r1, r2, idx));
            }
        });
        for (map, items) in [
            (&sh.row_styles, &mut out.rows),
            (&sh.col_styles, &mut out.cols),
        ] {
            let mut ids: Vec<_> = map.iter().collect();
            ids.sort_unstable_by_key(|(at, _)| **at);
            items.extend(ids.into_iter().map(|(&at, &id)| (at, palette(id))));
        }
        out
    }

    fn valid(&self, palette: usize) -> bool {
        self.runs
            .iter()
            .all(|&(c, r1, r2, i)| r1 <= r2 && valid_point(r2, c) && (i as usize) < palette)
            && self
                .rows
                .iter()
                .all(|&(r, i)| valid_point(r, 0) && (i as usize) < palette)
            && self
                .cols
                .iter()
                .all(|&(c, i)| valid_point(0, c) && (i as usize) < palette)
    }

    fn apply(&self, sh: &mut Sheet, ids: &[u16], styles: &crate::style::StyleTable) -> bool {
        #[inline]
        fn same_effective_style(styles: &crate::style::StyleTable, a: u16, b: u16) -> bool {
            a == b
                || (styles.get(a) == styles.get(b)
                    && styles.theme_of(a) == styles.theme_of(b)
                    && styles.pattern_of(a) == styles.pattern_of(b)
                    && styles.quote_of(a) == styles.quote_of(b))
        }
        fn axis_semantically_same(
            styles: &crate::style::StyleTable,
            cur: &crate::model::AxisStyles,
            desired: &crate::model::AxisStyles,
        ) -> bool {
            let mut same = true;
            cur.visit_diff_spans(desired, |_, _, a, b| {
                if !same_effective_style(styles, a.unwrap_or(0), b.unwrap_or(0)) {
                    same = false;
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            });
            same
        }
        let mut desired = crate::store::CellStyles::default();
        for &(c, r1, r2, i) in &self.runs {
            desired.insert_rect(r1, c, r2, c, ids[i as usize]);
        }
        let rows = self
            .rows
            .iter()
            .map(|&(r, i)| (r, ids[i as usize]))
            .collect::<crate::model::AxisStyles>();
        let cols = self
            .cols
            .iter()
            .map(|&(c, i)| (c, ids[i as usize]))
            .collect::<crate::model::AxisStyles>();
        let mut changed = false;
        if sh.styles != desired {
            let mut diff = crate::CellJournal::default();
            sh.styles.diff_into_journal(&desired, &mut diff);
            let mut semantic_diff = false;
            'scan: for (&(pi, c), &words) in diff.page_masks() {
                let base_r = pi * crate::store::PAGE_ROWS;
                for (wi, &word) in words.iter().enumerate() {
                    let mut m = word;
                    while m != 0 {
                        let bit = m.trailing_zeros();
                        m &= m - 1;
                        let r = base_r + (wi as u32) * 64 + bit;
                        let key = CellRef::new(r, c);
                        // An explicit General cell also blocks future row and
                        // column formats, even when both sides look alike now.
                        let same = match (sh.styles.get(&key), desired.get(&key)) {
                            (Some(&a), Some(&b)) => same_effective_style(styles, a, b),
                            (None, None) => true,
                            _ => false,
                        };
                        if !same {
                            semantic_diff = true;
                            break 'scan;
                        }
                    }
                }
            }
            if semantic_diff {
                sh.styles.diff_into_journal(&desired, &mut sh.style_edits);
                sh.styles = desired;
                changed = true;
            }
        }
        if sh.row_styles != rows && !axis_semantically_same(styles, &sh.row_styles, &rows) {
            sh.row_styles = rows;
            sh.row_styles_dirty = true;
            changed = true;
        }
        if sh.col_styles != cols && !axis_semantically_same(styles, &sh.col_styles, &cols) {
            sh.col_styles = cols;
            sh.col_styles_dirty = true;
            changed = true;
        }
        if changed {
            sh.styles_dirty = true;
            sh.bump_display_style_revision();
        }
        changed
    }
}

fn entries<K: Point, V: Clone>(map: &HashMap<K, V>) -> Vec<((u32, u32), V)> {
    let mut out: Vec<_> = map.iter().map(|(k, v)| (k.coords(), v.clone())).collect();
    out.sort_unstable_by_key(|(k, _)| *k);
    out
}

pub(crate) fn merge_overlay_full_sources(
    local: &[crate::external::Source],
    remote: &[crate::external::Source],
    adopt_sheets: bool,
) -> Vec<crate::external::Source> {
    if adopt_sheets {
        return remote.to_vec();
    }
    let mut out = Vec::with_capacity(remote.len());
    let local_by_name = local.iter().map(|s| (s.name.as_str(), s)).collect::<HashMap<_, _>>();
    for r in remote {
        if let Some(l) = local_by_name.get(r.name.as_str()) {
            let local_csv_path = match &l.kind {
                Kind::Csv { path, .. } => Some(path.as_str()),
                Kind::Unbound(inner) => match inner.as_ref() {
                    Kind::Csv { path, .. } => Some(path.as_str()),
                    _ => None,
                },
                _ => None,
            };
            let mut merged = r.clone();
            if let Some(lpath) = local_csv_path {
                match &mut merged.kind {
                    Kind::Csv { path, .. } => *path = lpath.to_owned(),
                    Kind::Unbound(inner) => {
                        if let Kind::Csv { path, .. } = inner.as_mut() {
                            *path = lpath.to_owned();
                        }
                    }
                    _ => {}
                }
            }
            out.push(merged);
        } else {
            out.push(r.clone());
        }
    }
    out
}

fn covers_entries<K: Point, V: PartialEq>(
    local: &HashMap<K, V>,
    saved: Option<&HashMap<K, V>>,
    incoming: &[((u32, u32), V)],
) -> bool {
    if let Some(prior) = saved {
        return local.keys().chain(prior.keys()).all(|k| {
            if local.get(k) == prior.get(k) { return true; }
            let next = incoming.binary_search_by_key(&k.coords(), |(at, _)| *at)
                .ok().map(|i| &incoming[i].1);
            local.get(k) == next
        });
    }
    local.len() == incoming.len()
        && incoming.iter().all(|((r, c), v)| local.get(&K::point(*r, *c)) == Some(v))
}

fn replace_entries<K: Point, V: PartialEq + Clone>(
    map: &mut HashMap<K, V>,
    items: &[((u32, u32), V)],
) -> bool {
    if covers_entries(map, None, items) {
        return false;
    }
    map.clear();
    map.extend(
        items
            .iter()
            .map(|((r, c), v)| (K::point(*r, *c), v.clone())),
    );
    true
}

impl SheetOverlay {
    fn covers_charts(&self, sheet: &Sheet, has_canvas_objects: bool, same_ooxml_source: bool) -> bool {
        if !sheet.charts_dirty {
            return true;
        }
        has_canvas_objects
            && self.deleted_charts == sheet.deleted_charts
            && self.charts.as_ref().is_some_and(|remote_charts| {
                remote_charts.len() == sheet.charts.len()
                    && remote_charts.iter().zip(sheet.charts.iter()).all(|(w, l)| {
                        w.part == l.part
                            && w.drawing == l.drawing
                            && (l.part.is_empty() || same_ooxml_source)
                            && l.ref_fixes.is_empty()
                            && w.matches_live(l)
                            && w.title_ref == l.title_ref
                            && w.extra_refs == l.extra_refs
                    })
            })
    }

    fn covers_settings(&self, sheet: &Sheet, has_canvas_objects: bool, same_ooxml_source: bool) -> bool {
        let layout = &self.layout;
        let visibility = if sheet.very_hidden { 2 } else { u8::from(sheet.hidden) };
        if (sheet.tab_color_dirty && self.tab_color != sheet.tab_color)
            || (sheet.hidden_dirty && self.sheet_visibility.unwrap_or(0) != visibility)
            || (sheet.view_dirty && (self.show_gridlines.unwrap_or(true) != sheet.show_gridlines
                || self.show_headings.unwrap_or(true) != sheet.show_headings))
            || (sheet.tables_dirty && self.tables != sheet.tables)
            || (sheet.filter_dirty && self.filter != sheet.filter.as_ref().map(OverlayFilter::capture))
            || ((sheet.tables_dirty || sheet.filter_dirty || sheet.layout_dirty)
                && layout.hidden_rows != sheet.hidden_rows.intervals())
            || (sheet.protect_dirty && self.protection != sheet.protection)
            || (sheet.protected_ranges_dirty && self.protected_ranges != sheet.protected_ranges)
            || (sheet.sparklines_dirty && self.sparklines != sheet.sparklines)
            || (sheet.ignored_errors_dirty && (self.ignored_errors.len() != sheet.ignored_errors.len()
                || !self.ignored_errors.iter().all(|k| sheet.ignored_errors.contains(k))))
            || (sheet.scenarios_dirty && (self.scenario_settings != OverlayScenarioSettings::capture(&sheet.scenario_settings)
                || self.scenarios.len() != sheet.scenarios.len()
                || !self.scenarios.iter().zip(&sheet.scenarios).all(|(a, b)| *a == OverlayScenario::capture(b))))
            || (sheet.outline_pr_dirty && (layout.outline_summary_below.unwrap_or(true) != sheet.outline_summary_below
                || layout.outline_summary_right.unwrap_or(true) != sheet.outline_summary_right
                || layout.outline_symbols.unwrap_or(true) != sheet.outline_symbols))
        {
            return false;
        }
        // A drawing's geometry alone cannot prove that the successor has the
        // edited assets or package parts needed for the next file save.
        // Charts with full Gen-5+ `PortableChart` coverage (matching package source & empty ref_fixes)
        // are verified explicitly via `covers_charts`.
        if sheet.pictures_dirty
            || !self.covers_charts(sheet, has_canvas_objects, same_ooxml_source)
            || sheet.textboxes_dirty
            || sheet.foreign_anchors_dirty
        {
            return false;
        }
        (!sheet.freeze_dirty || layout.freeze == sheet.freeze)
            && (!sheet.page_dirty || layout.page == sanitize_page_setup(&sheet.page))
            && (!sheet.layout_dirty
                || (layout.rows == OverlayAxis::capture(&sheet.rows)
                    && layout.auto_row_heights.as_deref().unwrap_or(&[])
                        == sheet.auto_row_heights.intervals()
                    && layout.cols == OverlayAxis::capture(&sheet.cols)
                    && layout.hidden_rows_user == sheet.hidden_rows_user.intervals()
                    && layout.hidden_cols == sheet.hidden_cols.intervals()
                    && layout.row_levels.len() == sheet.row_levels.len()
                    && layout.row_levels.iter().all(|(r, v)| sheet.row_levels.get(r) == Some(v))
                    && layout.col_levels.len() == sheet.col_levels.len()
                    && layout.col_levels.iter().all(|(c, v)| sheet.col_levels.get(c) == Some(v))))
    }
}

/// Metadata replaced by a full introduction, excluding the potentially huge
/// link caches. Link order determines the meaning of numbered formula references.
#[derive(Clone)]
pub struct TakeoverSettings {
    links: Vec<(usize, String, Option<String>)>,
    calc: crate::sync::CalcSettings,
}

impl TakeoverSettings {
    pub fn capture(wb: &Workbook) -> Self {
        Self {
            links: wb.links.iter().map(|b| (b.index, b.target.clone(), b.abs.clone())).collect(),
            calc: wb.capture_calc_settings(),
        }
    }

    fn same_links(&self, wb: &Workbook) -> bool {
        self.links.len() == wb.links.len() && self.links.iter().zip(&wb.links).all(|((id, target, abs), b)| {
            *id == b.index && target == &b.target && abs == &b.abs
        })
    }
}

impl CellShiftOverlay {
    #[inline]
    pub fn format_version(&self) -> u8 {
        self.format_version
    }

    #[inline]
    pub fn is_full_state(&self) -> bool {
        self.format_version >= 1 && self.format_version <= CURRENT_OVERLAY_FORMAT_VERSION
    }

    pub fn has_native_state(&self) -> bool {
        self.sheets.iter().any(|s| s.native_vm.is_some())
    }

    pub fn needs_native_state(wb: &Workbook) -> bool {
        wb.sheets.iter().any(|s| !s.rich_vm.is_empty()
            || !s.overwritten_vm.is_empty()
            || s.source_cells.as_ref().is_some_and(|src| !src.rich_vm.is_empty()))
    }

    /// Opening a new room is different from saving locally. Only active
    /// bindings are sent. Do not reject a cleared sheet for a retired handle.
    pub fn native_room_ready(wb: &Workbook) -> bool {
        wb.sheets.iter().all(|s| s.rich_vm.values().copied().all(portable_native_slot))
    }

    /// Prepared introductions are encoded directly, without wire_valid().
    /// Keep this check limited to the VM list to avoid rescanning other media.
    pub fn portable_native_slots(&self) -> bool {
        self.sheets.iter().all(|s| {
            s.native_vm.as_ref().is_none_or(|entries| {
                entries.iter().all(|&(_, id)| portable_native_slot(id))
            })
        })
    }

    /// Called before Welcome consumes any local state. Match package identities,
    /// not paths or error placeholders. No synchronous hashing on the UI thread.
    pub fn allows_native_intro(&self, wb: &Workbook, incoming: Option<&[Sheet]>) -> bool {
        if !self.allows_external_pivot_intro(wb) {
            return false;
        }
        if !self.has_native_state() && !Self::needs_native_state(wb) {
            return true;
        }
        let Some(pages) = incoming else { return false };
        self.is_full_state()
            && Self::native_room_ready(wb)
            && self.ooxml_source.is_some_and(|id| {
                wb.native_source_revision()
                    .is_some_and(|(_, current)| current == id)
            })
            && self.sheets.iter().enumerate().all(|(si, s)| {
                s.native_vm.as_ref().is_some_and(|bindings| {
                    bindings.iter().all(|&((r, c), id)| {
                        portable_native_slot(id)
                            && pages.get(si).is_some_and(|page| {
                                page.formula_of(r, c).is_none()
                                    && matches!(
                                        page.value_ref(r, c).as_ref(),
                                        crate::Value::Error(_)
                                    )
                                    && s.spilled.binary_search(&(r, c)).is_err()
                            })
                    })
                })
            })
    }

    /// Acknowledgement by the old host does not prove that the successor
    /// inherited the unsaved edits. Check the actual cells and final overlay
    /// before installing either. No workbook copy or file access is needed.
    pub fn covers_pending_edits(&self, wb: &Workbook, incoming: &[Sheet], saved: &[Sheet]) -> bool {
        self.covers_pending_edits_since(wb, incoming, saved, None)
    }

    /// Compare against the saved file and, on retry, against the last confirmed
    /// room independently. Changes made only by the successor are allowed.
    pub fn covers_pending_edits_since(
        &self, wb: &Workbook, incoming: &[Sheet], saved: &[Sheet], prior: Option<&TakeoverSettings>,
    ) -> bool {
        if !prior.is_some_and(|old| old.same_links(wb)) {
            let remote = self.external_links.as_deref().unwrap_or_default();
            if self.external_links_omitted || remote.len() != wb.links.len()
                || remote.iter().zip(&wb.links).any(|(a, b)| {
                    a.index != b.index || a.target != b.target || a.abs != b.abs
                })
            {
                return false;
            }
        }
        let calc = wb.capture_calc_settings();
        if !prior.is_some_and(|old| old.calc == calc)
            && (self.calc_manual != Some(calc.calc_manual)
                || self.calc_iterate != Some(calc.calc_iterate)
                || self.calc_max_iterations != Some(calc.calc_max_iterations)
                || self.calc_max_change != Some(calc.calc_max_change)
                || self.precision_as_displayed != Some(calc.precision_as_displayed)
                || self.date_system_1904.unwrap_or(false) != calc.date_1904)
        {
            return false;
        }
        // A deleted final tab has no surviving local sheet to check below.
        let tabs_unchanged = saved.iter().map(|s| &s.name).eq(wb.sheets.iter().map(|s| &s.name));
        if !self.is_full_state()
            || !self.allows_native_intro(wb, Some(incoming))
            || (!tabs_unchanged && self.sheets.len() != wb.sheets.len())
            || (wb.names_dirty && self.names != wb.names)
            || (wb.protection_dirty && (!self.has_gen6_metadata || self.wb_protection != wb.protection))
            || (wb.links_removed && !self.links_removed)
            || (!wb.biff8_row_ops.is_empty() && self.biff8_row_ops() != wb.biff8_row_ops)
        {
            return false;
        }
        // Pivot options and names can change without changing a single output
        // cell. The full overlay replaces the models as a group.
        if (!wb.pivots.is_empty() || !wb.pivots_removed_parts.is_empty()
            || !wb.pivot_calc_fields.is_empty() || !wb.pivot_shifts.is_empty())
            && (self.pivots_removed_parts != wb.pivots_removed_parts
                || self.pivot_calc_fields != wb.pivot_calc_fields
                || self.pivot_shifts != wb.pivot_shifts
                || !self.pivot_models.as_ref().is_some_and(|models| {
                    models.len() == wb.pivots.len() && models.iter().zip(&wb.pivots).all(|(a, b)| {
                        *a == crate::pivot_sync::PortablePivotModel::from_model(b, wb)
                    })
                }))
        {
            return false;
        }
        wb.sheets.iter().enumerate().all(|(index, sheet)| {
            let Some(remote) = self.sheets.get(index).filter(|s| s.name == sheet.name) else {
                return false;
            };
            let cells = incoming.get(index);
            let prior = saved.get(index).filter(|s| s.identity == sheet.identity && s.name == sheet.name);
            let Some(declared) = remote.declared_dynamic_formulas.as_deref() else { return false };
            if !declared.windows(2).all(|w| w[0] < w[1]) {
                return false;
            }
            let same_declaration = |key: &CellRef| {
                sheet.is_declared_dynamic_formula(key.row, key.col)
                    == declared.binary_search(&(key.row, key.col)).is_ok()
            };
            let same_input = |key: CellRef| {
                if !same_declaration(&key) { return false; }
                let local = sheet.get_view(key.row, key.col)
                    .filter(|v| !sheet.spilled.contains(&key) && !v.is_blank());
                let other = cells.and_then(|s| s.get_view(key.row, key.col))
                    .filter(|v| !v.is_blank() && remote.spilled.binary_search(&(key.row, key.col)).is_err());
                match (local, other) {
                    (Some(a), Some(b)) => a.same_input(&b),
                    (None, None) => true,
                    _ => false,
                }
            };
            let covered = if let Some(before) = prior {
                let unchanged_or_covered = |key: CellRef| {
                    let original = before.get_view(key.row, key.col)
                        .filter(|v| !before.spilled.contains(&key) && !v.is_blank());
                    let local = sheet.get_view(key.row, key.col)
                        .filter(|v| !sheet.spilled.contains(&key) && !v.is_blank());
                    let unchanged = match (original, local) {
                        (Some(a), Some(b)) => a.same_input(&b),
                        (None, None) => true,
                        _ => false,
                    };
                    unchanged || same_input(key)
                };
                // A changed cache isn't an edit. A changed declaration is an
                // edit even when the formula text and cached value are equal.
                sheet.dynamic_formula_declarations().symmetric_difference(before.dynamic_formula_declarations())
                    .copied().all(same_input)
                    // A cell created and then deleted can be blank in both the
                    // saved baseline and the live book while a lagging peer still has it.
                    && if sheet.cleared.rects().is_empty() {
                        sheet.cleared.iter().filter(|k| !before.cleared.contains(k)).all(same_input)
                    } else {
                        let in_new_cleared = |k: &CellRef| {
                            sheet.cleared.contains(k) && !before.cleared.contains(k)
                        };
                        sheet.dynamic_formula_declarations().iter().copied()
                            .filter(|k| in_new_cleared(k)).all(same_input)
                            && declared.iter().map(|&(r, c)| CellRef::new(r, c))
                                .filter(|k| in_new_cleared(k)).all(same_input)
                            && sheet.iter_views().map(|(k, _)| k)
                                .filter(|k| in_new_cleared(k)).all(same_input)
                            && cells.is_none_or(|s| {
                                s.iter_views().map(|(k, _)| k)
                                    .filter(|k| in_new_cleared(k)).all(same_input)
                            })
                    }
                    && sheet.spilled.symmetric_difference(&before.spilled).copied().all(unchanged_or_covered)
                    && sheet.cells.all_input_changes(&before.cells, unchanged_or_covered)
            } else {
                // No verified baseline. Check the sparse inputs in
                // both directions since a missing local entry can mean a deletion.
                sheet.dynamic_formula_declarations().len() == declared.len()
                    && sheet.dynamic_formula_declarations().iter().all(same_declaration)
                    && cells.map_or_else(
                        || sheet.iter_views().all(|(key, _)| same_input(key)),
                        |s| {
                            // A literal and a computed spill result may have the
                            // same stored value, but different input ownership.
                            sheet.spilled.iter().copied().all(same_input)
                                && remote.spilled.iter().all(|&(r, c)| same_input(CellRef::new(r, c)))
                                && sheet.cells.all_input_changes(&s.cells, same_input)
                        },
                    )
            };
            if !covered || !remote.styles.covers_edits(wb, sheet, prior, &self.palette)
                || (sheet.notes_dirty && !covers_entries(&sheet.notes, prior.map(|s| &*s.notes), &remote.notes))
                || (sheet.threads_dirty && !covers_entries(&sheet.threads, None, &remote.threads))
                || (sheet.rich_dirty && !covers_entries(&sheet.rich, prior.map(|s| &*s.rich), &remote.rich))
                || !covers_entries(&sheet.rich_vm, prior.map(|s| &*s.rich_vm),
                    remote.native_vm.as_deref().unwrap_or_default())
                || (sheet.hyperlinks_dirty && !covers_entries(&sheet.hyperlinks, prior.map(|s| &*s.hyperlinks), &remote.links))
                || (sheet.merges_dirty && !sheet.merges.iter().eq(remote.merges.iter()))
                || (sheet.cf_dirty && sheet.cf != remote.cf)
                || (sheet.dv_dirty && sheet.dv != remote.dv)
            {
                return false;
            }
            let has_canvas_objects = self.has_canvas_objects && !self.incomplete_collections;
            let same_ooxml_source = self.ooxml_source.is_some()
                && wb
                    .shared_disk_digest_for_current_path()
                    .is_some_and(|d| Some(d) == self.ooxml_source);
            remote.covers_settings(sheet, has_canvas_objects, same_ooxml_source)
        })
    }

    #[inline]
    pub fn has_cell_images(&self) -> bool {
        self.cell_images
            .as_ref()
            .is_some_and(|images| !images.is_empty())
            || self
                .cell_image_metas
                .as_ref()
                .is_some_and(|metas| !metas.is_empty())
    }

    pub fn has_extended_layout(&self) -> bool {
        self.sheets.iter().any(|s| {
            !s.layout.page.print_area_union.is_empty() || crate::sync::extended_cf(&s.cf)
        })
    }

    pub fn needs_extended_layout(wb: &Workbook) -> bool {
        wb.sheets.iter().any(|s| {
            !s.page.print_area_union.is_empty() || crate::sync::extended_cf(&s.cf)
        })
    }

    /// An older host already lost the sub-day fields before encoding its overlay.
    /// Check only the local filter descriptors, never rows or displayed values.
    pub fn needs_filter_time(wb: &Workbook) -> bool {
        wb.sheets.iter().any(|s| {
            s.filter.as_ref().is_some_and(Filter::uses_filter_time)
                || s.tables.iter().any(OverlayFilter::table_uses_filter_time)
        })
    }

    pub fn has_filter_time(&self) -> bool {
        self.sheets.iter().any(|s| {
            s.filter
                .as_ref()
                .is_some_and(OverlayFilter::uses_filter_time)
                || s.tables.iter().any(OverlayFilter::table_uses_filter_time)
        })
    }

    #[inline]
    pub fn has_chart_filters(&self) -> bool {
        self.sheets.iter().any(|sheet| {
            sheet
                .charts
                .as_ref()
                .is_some_and(|charts| charts.iter().any(PortableChart::uses_chart_filter))
                || sheet
                    .chart_refs
                    .iter()
                    .any(ChartRefsSnapshot::uses_chart_filter)
        })
    }

    #[inline]
    pub fn uses_media_channel(&self) -> bool {
        self.picture_media_manifest.is_some()
    }

    #[inline]
    pub fn picture_media_manifest(&self) -> Option<&[OverlayMediaEntry]> {
        self.picture_media_manifest.as_deref()
    }

    #[inline]
    pub fn cell_image_metas(&self) -> Option<&[OverlayCellImageMeta]> {
        self.cell_image_metas.as_deref()
    }

    /// True when this Gen 9 overlay still references disk-backed picture parts awaiting background
    /// digest hydration via [`Self::hydrate_media_manifest`]. Always `false` after
    /// [`Self::capture_for_media_channel`], finalization (`finalize_missing = true`), or deserialization.
    #[inline]
    pub fn has_unresolved_media_manifest(&self) -> bool {
        !self.media_manifest_unresolved.is_empty()
    }

    pub fn skipped_pictures(&self) -> u32 {
        self.skipped_pictures
    }

    pub fn biff8_source(&self) -> Option<[u8; 32]> {
        self.biff8_source
    }

    /// Row and column operations in the order in which they were made.
    pub fn biff8_row_ops(&self) -> Vec<crate::model::BiffRowOp> {
        crate::model::join_axis_ops(&self.biff8_row_ops, &self.biff8_col_ops)
    }

    pub fn ooxml_source(&self) -> Option<[u8; 32]> {
        self.ooxml_source
    }

    pub fn host_clean(&self) -> Option<bool> {
        self.host_clean
    }

    pub fn has_gen6_metadata(&self) -> bool {
        self.has_gen6_metadata
    }

    pub fn wb_protection(&self) -> Option<&crate::protection::WorkbookProtection> {
        self.wb_protection.as_ref()
    }

    pub fn file_sharing(&self) -> Option<&crate::file_sharing::FileSharing> {
        self.file_sharing.as_ref()
    }

    pub fn has_open_password(&self) -> Option<bool> {
        self.has_open_password
    }

    pub fn has_document_signature(&self) -> Option<bool> {
        self.has_document_signature
    }

    pub fn chart_ref_count(&self) -> usize {
        self.sheets.iter().map(|s| s.chart_refs.len()).sum()
    }

    pub fn sheet_count(&self) -> usize {
        self.sheets.len()
    }

    pub fn sheet_names(&self) -> Vec<&str> {
        self.sheets.iter().map(|s| s.name.as_str()).collect()
    }

    /// Legacy peers advertise neither their label limits nor support for importing picture assets.
    /// Only admit them when the complete authoritative overlay can be sent without dropping data.
    pub fn check_legacy_v190_compatibility(&self) -> Result<(), &'static str> {
        let max_short = crate::sync::MAX_SHORT_TEXT;
        for sheet in &self.sheets {
            if sheet.tables.iter().any(|t| {
                t.name.len() > max_short
                    || t.display.len() > max_short
                    || t.columns.iter().any(|c| c.len() > max_short)
            }) {
                return Err("工作簿含有较长的表格名或列名，请升级客户端后加入，以保留完整表格。");
            }
            if sheet.protected_ranges.iter().any(|pr| pr.title.len() > max_short) {
                return Err("工作簿含有较长的可编辑区域名称，请升级客户端后加入，以保留工作表的编辑权限。");
            }
        }
        if self.skipped_pictures != 0
            || self.sheets.iter().any(|s| {
                !s.picture_assets.is_empty()
                    || s.picture_metas.as_ref().is_some_and(|m| !m.is_empty())
            })
            || self
                .picture_media_manifest
                .as_ref()
                .is_some_and(|m| !m.is_empty())
        {
            return Err("工作簿含有嵌入图片，当前客户端未声明图片同步能力，请升级客户端后加入。");
        }
        Ok(())
    }

    pub fn allows_external_pivot_intro(&self, wb: &Workbook) -> bool {
        if self.external_pivot_parts.is_empty() && wb.source_external_pivots().next().is_none() {
            return true;
        }
        if self.ooxml_source.is_none()
            || self.ooxml_source != wb.try_shared_disk_digest_for_current_path()
        {
            return false;
        }
        // Match both ways. Unmatched local objects may disappear only through
        // an explicit removal from this same package, never by mere omission.
        let mut local = std::collections::BTreeMap::new();
        for pivot in wb.source_external_pivots() {
            let Some(sh) = wb.sheets.iter().find(|s| s.identity == pivot.sheet_id) else {
                return false;
            };
            if local.insert(pivot.part.as_str(), (sh.name.as_str(), pivot.rect)).is_some() {
                return false;
            }
        }
        for (si, part, rect) in &self.external_pivot_parts {
            let Some(sh) = self.sheets.get(*si) else { return false };
            if local.remove(part.as_str()) != Some((sh.name.as_str(), *rect)) {
                return false;
            }
        }
        self.pivots_removed_parts.iter().for_each(|part| { local.remove(part.as_str()); });
        local.is_empty()
    }

    pub fn wire_valid(&self) -> bool {
        if self.incomplete_collections
            || self.external_pivot_parts.len() > crate::pivot_sync::MAX_PIVOT_MODELS_PER_BOOK
            || self.external_pivot_parts.iter().any(|(si, part, rect)|
                *si >= self.sheets.len() || part.is_empty() || part.len() > crate::sync::MAX_SHORT_TEXT || !valid_rect(rect))
        {
            return false;
        }
        if self.cell_images.as_ref().is_some_and(|assets| assets.iter().any(|(id, a)| !crate::cell_images::valid_asset(id, a))) {
            return false;
        }
        if self.format_version > CURRENT_OVERLAY_FORMAT_VERSION {
            return false;
        }
        if self.has_native_state()
            && (!self.is_full_state()
                || self.ooxml_source.is_none()
                || self.sheets.iter().any(|s| s.native_vm.is_none()))
        {
            return false;
        }
        let mut count: usize = 0;
        for s in &self.sheets {
            count = count
                .saturating_add(s.notes.len())
                .saturating_add(s.threads.len())
                .saturating_add(s.rich.len())
                .saturating_add(s.native_vm.as_ref().map_or(0, Vec::len))
                .saturating_add(s.links.len())
                .saturating_add(s.ignored_errors.len())
                .saturating_add(s.merges.len())
                .saturating_add(s.cf.blocks.len())
                .saturating_add(s.dv.len())
                .saturating_add(s.chart_refs.len())
                .saturating_add(s.chart_anchors.len())
                .saturating_add(s.sparklines.len())
                .saturating_add(s.styles.rows.len())
                .saturating_add(s.styles.cols.len())
                .saturating_add(s.styles.runs.len())
                .saturating_add(
                    s.tables
                        .iter()
                        .map(|t| {
                            1usize
                                .saturating_add(t.columns.len())
                                .saturating_add(t.column_ids.len())
                                .saturating_add(t.totals_fns.len())
                                .saturating_add(t.filter.as_deref().map_or(0, |f| {
                                    OverlayFilter::capture(f).item_count()
                                }))
                        })
                        .fold(0usize, usize::saturating_add),
                )
                .saturating_add(s.filter.as_ref().map_or(0, OverlayFilter::item_count))
                .saturating_add(s.arrays.len())
                .saturating_add(s.spilled.len())
                .saturating_add(s.spill_shapes.len())
                .saturating_add(s.declared_dynamic_formulas.as_ref().map_or(0, Vec::len))
                .saturating_add(
                    s.scenarios
                        .iter()
                        .map(OverlayScenario::item_count)
                        .fold(0usize, usize::saturating_add),
                )
                .saturating_add(
                    s.protected_ranges
                        .iter()
                        .map(|pr| 1usize.saturating_add(pr.sqref.len()))
                        .fold(0usize, usize::saturating_add),
                )
                .saturating_add(s.layout.item_count())
                .saturating_add(s.picture_assets.len())
                .saturating_add(s.textboxes.as_ref().map_or(0, Vec::len))
                .saturating_add(s.charts.as_ref().map_or(0, Vec::len))
                .saturating_add(s.deleted_charts.len())
                .saturating_add(s.picture_metas.as_ref().map_or(0, Vec::len));
        }
        let total_pic_b64: usize = self
            .sheets
            .iter()
            .flat_map(|s| &s.picture_assets)
            .map(|p| p.data_b64.len())
            .fold(0usize, usize::saturating_add);
        count = count
            .saturating_add(self.sources.len())
            .saturating_add(self.names.len())
            .saturating_add(
                self.pivots
                    .iter()
                    .map(PivotGeometry::item_count)
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(self.pivot_models.as_ref().map_or(0, |models| {
                models
                    .iter()
                    .map(crate::pivot_sync::PortablePivotModel::item_count)
                    .fold(0usize, usize::saturating_add)
            }))
            .saturating_add(self.pivots_removed_parts.len())
            .saturating_add(self.pivot_calc_fields.len())
            .saturating_add(self.pivot_shifts.len())
            .saturating_add(self.saved_shifts.as_ref().map_or(0, Vec::len))
            .saturating_add(self.biff8_row_ops.len())
            .saturating_add(self.biff8_col_ops.len())
            .saturating_add(self.external_links.as_ref().map_or(0, Vec::len))
            .saturating_add(self.full_sources.len())
            .saturating_add(self.picture_media_manifest.as_ref().map_or(0, Vec::len))
            .saturating_add(self.cell_image_metas.as_ref().map_or(0, Vec::len));

        let sheet_count = self.sheets.len();
        sheet_count <= crate::sync::MAX_SHEET_INDEX
            && self.palette.len() <= u16::MAX as usize
            && self
                .sheets
                .iter()
                .flat_map(|s| &s.styles.runs)
                // Applying a uniform full column creates at most one slot
                // per storage page. Bound the work of decoding long runs.
                .map(|&(_, a, b, _)| {
                    u64::from(
                        (b / crate::store::PAGE_ROWS).saturating_sub(a / crate::store::PAGE_ROWS),
                    ) + 1
                })
                .sum::<u64>()
                <= crate::sync::MAX_BATCH_ITEMS as u64
            && count <= crate::sync::MAX_BATCH_ITEMS
            && self.names.iter().all(|(n, scope, text)| {
                valid_defined_name(n, *scope)
                    && super::valid_name_formula(text)
                    && scope.is_none_or(|i| i < sheet_count)
            })
            && self.sheets.iter().all(|s| {
                s.name.len() <= crate::sync::MAX_SHORT_TEXT
                    && s.source_part
                        .as_ref()
                        .is_none_or(|p| p.len() <= crate::sync::MAX_SHORT_TEXT)
                    && s.styles.valid(self.palette.len())
                    && s.merges.iter().all(valid_rect)
                    && s.notes
                        .iter()
                        .all(|&((r, c), ref n)| valid_point(r, c) && valid_note(r, c, n))
                    && s.threads
                        .iter()
                        .all(|&((r, c), ref t)| valid_point(r, c) && valid_thread(r, c, t))
                    && s.links
                        .iter()
                        .all(|&((r, c), ref l)| valid_point(r, c) && valid_link(r, c, l))
                    && s.rich.iter().all(|((r, c), _)| valid_point(*r, *c))
                    && s.native_vm.as_ref().is_none_or(|entries| {
                        entries.windows(2).all(|w| w[0].0 < w[1].0)
                            && entries
                                .iter()
                                .all(|&((r, c), id)| portable_native_slot(id) && valid_point(r, c))
                    })
                    && s.ignored_errors.iter().all(|&(r, c)| valid_point(r, c))
                    && s.cf.blocks.iter().flat_map(|b| &b.ranges).all(valid_rect)
                    && s.dv.iter().flat_map(|d| &d.ranges).all(valid_rect)
                    && s.chart_refs.iter().all(ChartRefsSnapshot::valid)
                    && s.chart_anchors
                        .iter()
                        .all(|(part, rect)| part.len() <= crate::sync::MAX_SHORT_TEXT && valid_rect(rect))
                    && s.sparklines.iter().all(valid_sparkline)
                    && s.tables.iter().all(valid_table)
                    && s.filter.as_ref().is_none_or(OverlayFilter::valid)
                    && s.arrays
                        .iter()
                        .all(|((r, c), rect)| valid_point(*r, *c) && valid_rect(rect))
                    && s.spilled.iter().all(|&(r, c)| valid_point(r, c))
                    && s.declared_dynamic_formulas.iter().flatten().all(|&(r, c)| valid_point(r, c))
                    && s.spill_shapes.iter().all(|&((r, c), (h, w))| {
                        valid_point(r, c)
                            && (h == 0 || r.checked_add(h - 1).is_some_and(|e| e < crate::sync::MAX_ROWS))
                            && (w == 0 || c.checked_add(w - 1).is_some_and(|e| e < crate::sync::MAX_COLS))
                    })
                    && s.scenarios.iter().all(OverlayScenario::valid)
                    && s.scenario_settings.valid()
                    && s.protection.as_ref().is_none_or(valid_sheet_protection)
                    && s.protected_ranges.iter().all(valid_protected_range)
                    && s.layout.valid()
                    && s.picture_assets.iter().all(OverlayPictureAsset::valid)
                    && s.textboxes.as_ref().is_none_or(|v| {
                        v.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
                            && v.iter().all(PortableTextBox::valid)
                    })
                    && s.charts.as_ref().is_none_or(|v| {
                        v.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
                            && v.iter().all(PortableChart::valid)
                    })
                    && s.deleted_charts.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
                    && s.deleted_charts.iter().all(|(d, p)| {
                        !d.is_empty()
                            && d.len() <= crate::sync::MAX_SHORT_TEXT
                            && !p.is_empty()
                            && p.len() <= crate::sync::MAX_SHORT_TEXT
                    })
                    && s.picture_metas.as_ref().is_none_or(|v| {
                        v.len() <= MAX_OVERLAY_PICTURES_PER_SHEET
                            && v.iter().all(PortablePictureMeta::valid)
                    })
                    && s.zoom_scale.is_none_or(|z| (10..=400).contains(&z))
                    && s.sheet_visibility.is_none_or(|v| v <= 2)
            })
            && total_pic_b64 <= MAX_OVERLAY_TOTAL_PICTURE_B64_BYTES
            && self
                .calc_max_iterations
                .is_none_or(|n| (1..=10_000).contains(&n))
            && self
                .calc_max_change
                .is_none_or(|v| v.is_finite() && v >= 0.0)
            && self
                .sources
                .iter()
                .all(|(n, g)| n.len() <= crate::sync::MAX_SHORT_TEXT && g.valid())
            && self.pivots.iter().all(|p| p.valid(sheet_count))
            && self.pivot_models.as_ref().is_none_or(|models| {
                models.len() <= crate::pivot_sync::MAX_PIVOT_MODELS_PER_BOOK
                    && models.iter().all(|m| m.valid(sheet_count))
            })
            && self.pivots_removed_parts.len() <= crate::pivot_sync::MAX_PIVOT_MODELS_PER_BOOK
            && self
                .pivots_removed_parts
                .iter()
                .all(|p| p.len() <= crate::sync::MAX_SHORT_TEXT)
            && self.pivot_calc_fields.len() <= 10_000
            && self.pivot_calc_fields.iter().all(|(si, n, f)| {
                *si < sheet_count
                    && n.len() <= crate::sync::MAX_SHORT_TEXT
                    && f.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
            })
            && self.pivot_shifts.iter().chain(self.saved_shifts.iter().flatten()).all(|(name, axis, at, n, _)| {
                name.len() <= crate::sync::MAX_SHORT_TEXT
                    && *axis <= 1
                    && {
                        let lim = if *axis == 0 {
                            crate::sync::MAX_ROWS
                        } else {
                            crate::sync::MAX_COLS
                        };
                        *at < lim && *n <= lim
                    }
            })
            && (self.biff8_source.is_some()
                || (self.biff8_row_ops.is_empty() && self.biff8_col_ops.is_empty()))
            && !(self.biff8_source.is_some() && self.ooxml_source.is_some())
            && self
                .biff8_row_ops
                .iter()
                .all(|op| op.is_valid_for_sheets(sheet_count) && !op.is_column())
            && crate::model::valid_col_ops(&self.biff8_col_ops)
            && self.biff8_col_ops.iter().all(|(_, op)| op.is_valid_for_sheets(sheet_count))
            && self
                .wb_protection
                .as_ref()
                .is_none_or(valid_workbook_protection)
            && self
                .file_sharing
                .as_ref()
                .is_none_or(crate::file_sharing::FileSharing::is_valid)
            && (!self.external_links_omitted || self.external_links.is_none())
            && self.external_links.as_deref().is_none_or(|links| {
                crate::peer_meta::valid_external_links_list(links)
                    && crate::peer_meta::external_links_cache_budget_ok(links.iter())
            })
            && (!self.full_sources_omitted || self.full_sources.is_empty())
            && crate::peer_meta::valid_external_sources_list(&self.full_sources)
            && self.picture_media_manifest.as_ref().is_none_or(|entries| {
                entries.len() <= MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES && {
                    let mut seen = std::collections::HashSet::with_capacity(entries.len());
                    entries
                        .iter()
                        .all(|e| e.valid() && seen.insert(e.part.as_str()))
                }
            })
            && self.cell_image_metas.as_ref().is_none_or(|metas| {
                self.cell_images.is_none()
                    && metas.len() <= MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES
                    && {
                        let mut seen = std::collections::HashSet::with_capacity(metas.len());
                        metas
                            .iter()
                            .all(|m| m.valid() && seen.insert(m.id.as_str()))
                    }
            })
    }

    pub fn external_links_omitted(&self) -> bool {
        self.external_links_omitted
    }

    pub fn full_sources_omitted(&self) -> bool {
        self.full_sources_omitted
    }

    /// Legacy Gen 8 / inline-Base64 overlay capture (bounded at 8 MiB/image, 24 MiB total).
    /// Uses single-open `MediaZipSource` internally instead of reopening the `.xlsx` ZIP per picture.
    pub fn capture(wb: &Workbook) -> Self {
        Self::capture_inner(wb, OverlayCaptureMode::LegacyInline)
    }

    /// Gen 9 zero-disk-I/O lightweight overlay capture: emits complete picture & `DISPIMG` metadata
    /// plus SHA-256 digests from in-memory bytes and `known_digests`, with zero ZIP reads and zero Base64.
    /// Call [`Self::hydrate_media_manifest`] on a background worker if any disk-backed parts were not
    /// yet present in `known_digests`.
    pub fn capture_deferred_media(
        wb: &Workbook,
        known_digests: &std::collections::BTreeMap<String, crate::pic::MediaDigest>,
    ) -> Self {
        Self::capture_inner(
            wb,
            OverlayCaptureMode::DeferredMedia {
                known_digests,
                finalize_missing: false,
            },
        )
    }

    /// Gen 9 complete lightweight overlay capture for background snapshot workers & tests:
    /// batch-indexes disk picture digests in a single ZIP open / OLE decrypt (O(1) streaming RAM),
    /// emits zero Base64 `picture_assets` / `cell_images`, and marks only truly unreadable or >64 MiB
    /// images as `skipped_pictures`.
    pub fn capture_for_media_channel(wb: &Workbook) -> Self {
        let digests = wb.index_picture_media_digests();
        Self::capture_inner(
            wb,
            OverlayCaptureMode::DeferredMedia {
                known_digests: &digests,
                finalize_missing: true,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn last_hydrate_media_meta_visits_for_test() -> usize {
        HYDRATE_META_VISITS.with(|c| c.get())
    }

    /// Fill any unresolved disk-backed entries in `picture_media_manifest` from a precomputed digest
    /// map before wire transmission. When `finalize_missing` is true, parts that remain missing
    /// (e.g. deleted/corrupt source file or >64 MiB) are counted in `skipped_pictures` once and cleared
    /// from the unresolved set so subsequent calls are idempotent and never double-count.
    pub fn hydrate_media_manifest(
        &mut self,
        digests: &std::collections::BTreeMap<String, crate::pic::MediaDigest>,
        finalize_missing: bool,
    ) {
        #[cfg(test)]
        HYDRATE_META_VISITS.with(|c| c.set(0));
        let Some(manifest) = &mut self.picture_media_manifest else {
            return;
        };
        if self.media_manifest_unresolved.is_empty() {
            return;
        }
        let mut by_part: std::collections::BTreeMap<String, OverlayMediaEntry> = manifest
            .drain(..)
            .map(|e| (e.part.clone(), e))
            .collect();
        let mut still_unresolved = BTreeSet::new();
        let mut finalized_missing: Vec<String> = Vec::new();
        for part in std::mem::take(&mut self.media_manifest_unresolved) {
            if by_part.contains_key(&part) {
                continue;
            }
            if let Some(d) = digests.get(&part)
                && d.byte_len > 0
                && d.byte_len <= crate::sync::MAX_MEDIA_ASSET_BYTES
                && crate::pic::valid_media_part(&part)
                && by_part.len() < MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES
            {
                by_part.insert(
                    part.clone(),
                    OverlayMediaEntry {
                        part,
                        sha256: d.sha256,
                        byte_len: d.byte_len,
                        in_memory: false,
                    },
                );
            } else if finalize_missing {
                finalized_missing.push(part);
            } else {
                still_unresolved.insert(part);
            }
        }
        if !finalized_missing.is_empty() {
            if finalized_missing.len() == 1 {
                let target = finalized_missing[0].as_str();
                let mut occurrences = 0u32;
                for m in self
                    .sheets
                    .iter()
                    .filter_map(|s| s.picture_metas.as_deref())
                    .flat_map(|metas| metas.iter())
                {
                    #[cfg(test)]
                    HYDRATE_META_VISITS.with(|c| c.set(c.get() + 1));
                    if m.part == target {
                        occurrences = occurrences.saturating_add(1);
                    }
                }
                self.skipped_pictures = self.skipped_pictures.saturating_add(occurrences.max(1));
            } else {
                let mut counts: HashMap<&str, u32> =
                    HashMap::with_capacity(finalized_missing.len());
                for part in &finalized_missing {
                    counts.insert(part.as_str(), 0);
                }
                for m in self
                    .sheets
                    .iter()
                    .filter_map(|s| s.picture_metas.as_deref())
                    .flat_map(|metas| metas.iter())
                {
                    #[cfg(test)]
                    HYDRATE_META_VISITS.with(|c| c.set(c.get() + 1));
                    if let Some(cnt) = counts.get_mut(m.part.as_str()) {
                        *cnt = cnt.saturating_add(1);
                    }
                }
                for &occurrences in counts.values() {
                    self.skipped_pictures =
                        self.skipped_pictures.saturating_add(occurrences.max(1));
                }
            }
        }
        self.media_manifest_unresolved = still_unresolved;
        *manifest = by_part.into_values().collect();
    }

    fn capture_inner(wb: &Workbook, mode: OverlayCaptureMode<'_>) -> Self {
        use crate::participant::CoordParticipant;

        let is_deferred = matches!(mode, OverlayCaptureMode::DeferredMedia { .. });
        let mut total_pic_bytes = 0usize;
        let mut total_pic_b64 = 0usize;
        let mut skipped_pictures = 0u32;
        let (biff8_row_ops, biff8_col_ops) = if wb.biff8_source.is_some() {
            crate::model::split_axis_ops(&wb.biff8_row_ops)
        } else {
            Default::default()
        };
        let mut zip_source: Option<Option<crate::pic::MediaZipSource>> = None;
        let mut deferred_manifest: std::collections::BTreeMap<String, OverlayMediaEntry> =
            std::collections::BTreeMap::new();
        let mut deferred_invalid_parts: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut deferred_unresolved: BTreeSet<String> = BTreeSet::new();
        let mut pending_disk_counts: HashMap<String, u32> = HashMap::new();
        let (external_links, external_links_omitted) = if wb.links.is_empty() {
            (None, false)
        } else if crate::peer_meta::valid_external_links_list(&wb.links)
            && crate::peer_meta::external_links_cache_budget_ok(wb.links.iter())
        {
            (Some(wb.links.clone()), false)
        } else {
            (None, true)
        };
        let (full_sources, full_sources_omitted) = if wb.sources.is_empty() {
            (Vec::new(), false)
        } else if crate::peer_meta::valid_external_sources_list(&wb.sources) {
            (wb.sources.clone(), false)
        } else {
            (Vec::new(), true)
        };
        let (cell_images, cell_image_metas) = if is_deferred {
            let assets = crate::cell_images::used_assets(wb);
            let mut metas = Vec::with_capacity(assets.len());
            for (id, img) in assets {
                if metas.len() >= MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES {
                    break;
                }
                if !crate::cell_images::valid_asset(&id, &img)
                    || (img.data.len() as u64) > crate::sync::MAX_MEDIA_ASSET_BYTES
                {
                    continue;
                }
                let digest = crate::pic::MediaDigest::of_arc(&img.data);
                let meta = OverlayCellImageMeta {
                    id,
                    ext: img.ext,
                    alt: img.alt,
                    width: img.width,
                    height: img.height,
                    sha256: digest.sha256,
                    byte_len: digest.byte_len,
                };
                if meta.valid() {
                    metas.push(meta);
                }
            }
            (None, Some(metas))
        } else {
            (Some(crate::cell_images::used_assets(wb)), None)
        };
        let pic_meta_cap = if is_deferred {
            MAX_OVERLAY_PICTURES_PER_SHEET
        } else {
            MAX_CANVAS_OBJECTS_PER_SHEET
        };
        let mut overlay = Self {
            format_version: CURRENT_OVERLAY_FORMAT_VERSION,
            cell_images,
            sheets: wb
                .sheets
                .iter()
                .map(|s| {
                    let mut name = s.name.clone();
                    truncate_utf8_bytes(&mut name, crate::sync::MAX_SHORT_TEXT);
                    let sheet_visibility = if s.very_hidden {
                        Some(2)
                    } else if s.hidden {
                        Some(1)
                    } else {
                        Some(0)
                    };
                    let mut picture_assets = Vec::new();
                    let mut picture_metas = Vec::with_capacity(s.pictures.len().min(pic_meta_cap));
                    match mode {
                        OverlayCaptureMode::LegacyInline => {
                            for pic in &s.pictures {
                                let (r1, c1, r2, c2) = pic.rect;
                                let norm_rect =
                                    (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
                                if !valid_rect(&norm_rect)
                                    || pic.part.len() > crate::sync::MAX_SHORT_TEXT
                                {
                                    skipped_pictures = skipped_pictures.saturating_add(1);
                                    continue;
                                }
                                let raw_bytes: Option<std::borrow::Cow<'_, [u8]>> = pic
                                    .data
                                    .as_deref()
                                    .map(|b| std::borrow::Cow::Borrowed(b.as_slice()))
                                    .or_else(|| {
                                        let src_opt = zip_source
                                            .get_or_insert_with(|| wb.open_media_zip_source());
                                        src_opt
                                            .as_mut()
                                            .and_then(|src| {
                                                src.read_part(&pic.part, MAX_OVERLAY_PICTURE_BYTES)
                                            })
                                            .map(std::borrow::Cow::Owned)
                                    });
                                let Some(bytes) = raw_bytes else {
                                    skipped_pictures = skipped_pictures.saturating_add(1);
                                    continue;
                                };
                                let encoded_len = base64_encoded_len(bytes.len());
                                if bytes.is_empty()
                                    || bytes.len() > MAX_OVERLAY_PICTURE_BYTES
                                    || encoded_len > MAX_OVERLAY_PICTURE_B64_BYTES
                                    || total_pic_bytes.saturating_add(bytes.len())
                                        > MAX_OVERLAY_TOTAL_PICTURE_BYTES
                                    || total_pic_b64.saturating_add(encoded_len)
                                        > MAX_OVERLAY_TOTAL_PICTURE_B64_BYTES
                                {
                                    skipped_pictures = skipped_pictures.saturating_add(1);
                                    continue;
                                }
                                let ext = if pic.ext.trim().is_empty() {
                                    "png".to_string()
                                } else {
                                    let mut e = pic.ext.trim().to_ascii_lowercase();
                                    truncate_utf8_bytes(&mut e, 16);
                                    e
                                };
                                let mut pic_name = pic.name.clone();
                                truncate_utf8_bytes(&mut pic_name, crate::sync::MAX_SHORT_TEXT);
                                let rot_deg = if pic.rot_deg.is_finite() {
                                    pic.rot_deg
                                } else {
                                    0.0
                                };
                                let mut crop = pic.crop;
                                for v in &mut crop {
                                    if !v.is_finite() {
                                        *v = 0.0;
                                    } else {
                                        *v = v.clamp(0.0, 0.95);
                                    }
                                }
                                let asset = OverlayPictureAsset {
                                    part: pic.part.clone(),
                                    rect: norm_rect,
                                    off: pic.off,
                                    placement: pic.placement,
                                    ext,
                                    name: pic_name,
                                    rot_deg,
                                    flip_h: pic.flip_h,
                                    flip_v: pic.flip_v,
                                    crop,
                                    data_b64: base64::engine::general_purpose::STANDARD
                                        .encode(bytes.as_ref()),
                                };
                                if asset.valid() {
                                    total_pic_bytes = total_pic_bytes.saturating_add(bytes.len());
                                    total_pic_b64 =
                                        total_pic_b64.saturating_add(asset.data_b64.len());
                                    picture_assets.push(asset);
                                } else {
                                    skipped_pictures = skipped_pictures.saturating_add(1);
                                }
                            }
                            picture_metas.extend(
                                s.pictures
                                    .iter()
                                    .map(PortablePictureMeta::from_picture)
                                    .filter(PortablePictureMeta::valid)
                                    .take(pic_meta_cap),
                            );
                        }
                        OverlayCaptureMode::DeferredMedia {
                            known_digests,
                            finalize_missing,
                        } => {
                            for pic in &s.pictures {
                                let meta = PortablePictureMeta::from_picture(pic);
                                if picture_metas.len() >= pic_meta_cap
                                    || !meta.valid()
                                    || !crate::pic::valid_media_part(&meta.part)
                                {
                                    skipped_pictures = skipped_pictures.saturating_add(1);
                                    continue;
                                }
                                picture_metas.push(meta);
                                if let Some(data) = &pic.data {
                                    if !data.is_empty()
                                        && (data.len() as u64)
                                            <= crate::sync::MAX_MEDIA_ASSET_BYTES
                                    {
                                        let already_mem = deferred_manifest
                                            .get(&pic.part)
                                            .is_some_and(|e| e.in_memory);
                                        if !already_mem
                                            && (deferred_manifest.contains_key(&pic.part)
                                                || deferred_manifest.len()
                                                    < MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES)
                                        {
                                            let d = crate::pic::MediaDigest::of_arc(data);
                                            deferred_manifest.insert(
                                                pic.part.clone(),
                                                OverlayMediaEntry {
                                                    part: pic.part.clone(),
                                                    sha256: d.sha256,
                                                    byte_len: d.byte_len,
                                                    in_memory: true,
                                                },
                                            );
                                            deferred_invalid_parts.remove(&pic.part);
                                            deferred_unresolved.remove(&pic.part);
                                            pending_disk_counts.remove(&pic.part);
                                        }
                                    } else {
                                        // Oversized (>64 MiB) or empty in-memory image is permanently
                                        // unservable: count once now and never leave unresolved so
                                        // `hydrate_media_manifest` cannot resurrect a stale disk digest.
                                        deferred_invalid_parts.insert(pic.part.clone());
                                        deferred_unresolved.remove(&pic.part);
                                        let prior_pending =
                                            pending_disk_counts.remove(&pic.part).unwrap_or(0);
                                        skipped_pictures = skipped_pictures
                                            .saturating_add(1)
                                            .saturating_add(prior_pending);
                                    }
                                } else if !deferred_manifest.contains_key(&pic.part)
                                    && !deferred_invalid_parts.contains(&pic.part)
                                {
                                    if let Some(d) = known_digests.get(&pic.part)
                                        && d.byte_len > 0
                                        && d.byte_len <= crate::sync::MAX_MEDIA_ASSET_BYTES
                                        && deferred_manifest.len()
                                            < MAX_OVERLAY_MEDIA_MANIFEST_ENTRIES
                                    {
                                        deferred_manifest.insert(
                                            pic.part.clone(),
                                            OverlayMediaEntry {
                                                part: pic.part.clone(),
                                                sha256: d.sha256,
                                                byte_len: d.byte_len,
                                                in_memory: false,
                                            },
                                        );
                                    } else if finalize_missing {
                                        skipped_pictures = skipped_pictures.saturating_add(1);
                                    } else {
                                        deferred_unresolved.insert(pic.part.clone());
                                        *pending_disk_counts.entry(pic.part.clone()).or_insert(0) +=
                                            1;
                                    }
                                } else if deferred_invalid_parts.contains(&pic.part) {
                                    skipped_pictures = skipped_pictures.saturating_add(1);
                                }
                            }
                        }
                    }
                    SheetOverlay {
                        name,
                        source_part: s
                            .source_part
                            .as_ref()
                            .filter(|p| p.len() <= crate::sync::MAX_SHORT_TEXT)
                            .cloned(),
                        styles: OverlayStyles::default(),
                        notes: Vec::new(),
                        threads: Vec::new(),
                        rich: Vec::new(),
                        native_vm: None,
                        links: Vec::new(),
                        ignored_errors: Vec::new(),
                        merges: Vec::new(),
                        cf: CfSheet::default(),
                        dv: Vec::new(),
                        chart_refs: Vec::new(),
                        chart_anchors: Vec::new(),
                        sparklines: Vec::new(),
                        tables: Vec::new(),
                        filter: None,
                        arrays: Vec::new(),
                        spilled: Vec::new(),
                        spill_shapes: Vec::new(),
                        declared_dynamic_formulas: None,
                        scenarios: Vec::new(),
                        scenario_settings: OverlayScenarioSettings::default(),
                        protection: s
                            .protection
                            .as_ref()
                            .filter(|p| valid_sheet_protection(p))
                            .cloned(),
                        protected_ranges: Vec::new(),
                        layout: OverlayLayout::default(),
                        picture_assets,
                        textboxes: Some(
                            s.textboxes
                                .iter()
                                .map(PortableTextBox::from_textbox)
                                .filter(PortableTextBox::valid)
                                .take(MAX_CANVAS_OBJECTS_PER_SHEET)
                                .collect(),
                        ),
                        charts: Some(
                            s.charts
                                .iter()
                                .map(PortableChart::from_chart)
                                .filter(PortableChart::valid)
                                .take(MAX_CANVAS_OBJECTS_PER_SHEET)
                                .collect(),
                        ),
                        deleted_charts: s
                            .deleted_charts
                            .iter()
                            .filter(|(d, p)| {
                                !d.is_empty()
                                    && d.len() <= crate::sync::MAX_SHORT_TEXT
                                    && !p.is_empty()
                                    && p.len() <= crate::sync::MAX_SHORT_TEXT
                            })
                            .take(MAX_CANVAS_OBJECTS_PER_SHEET)
                            .cloned()
                            .collect(),
                        picture_metas: Some(picture_metas),
                        tab_color: s.tab_color,
                        show_gridlines: (!s.show_gridlines).then_some(false),
                        show_headings: (!s.show_headings).then_some(false),
                        zoom_scale: (10..=400).contains(&s.zoom_scale)
                            .then_some(s.zoom_scale),
                        sheet_visibility,
                    }
                })
                .collect(),
            palette: Vec::new(),
            sources: Vec::new(),
            names: Vec::new(),
            pivots: Vec::new(),
            pivot_models: None,
            pivots_removed_parts: Vec::new(),
            pivot_calc_fields: Vec::new(),
            pivot_shifts: Vec::new(),
            saved_shifts: None,
            date_system_1904: Some(wb.date_system == crate::model::DateSystem::D1904),
            compatibility_version: Some(wb.compatibility_version),
            // 始终显式携带布尔/数值（Some(false)/Some(true)），以便与省略这些字段的旧版 1.90 宿主（None）严格区分
            calc_manual: Some(wb.calc_manual),
            precision_as_displayed: Some(wb.precision_as_displayed),
            calc_iterate: Some(wb.calc_iterate),
            calc_max_iterations: (1..=10_000)
                .contains(&wb.calc_max_iterations)
                .then_some(wb.calc_max_iterations),
            calc_max_change: (wb.calc_max_change.is_finite() && wb.calc_max_change >= 0.0)
                .then_some(wb.calc_max_change),
            has_protection_state: true,
            skipped_pictures,
            biff8_source: wb.biff8_source,
            biff8_row_ops,
            biff8_col_ops,
            ooxml_source: if wb.biff8_source.is_none()
                && wb.document_signature_source.is_none()
                && wb.decrypted.is_none()
                && (!wb.load_incomplete || wb.xlsb_source.is_some())
            {
                wb.shared_disk_digest_for_current_path()
            } else {
                None
            },
            host_clean: Some(!wb.dirty),
            has_canvas_objects: true,
            has_gen6_metadata: true,
            wb_protection: wb
                .protection
                .as_ref()
                .filter(|p| valid_workbook_protection(p))
                .cloned(),
            incomplete_collections: false,
            external_pivot_parts: wb.source_external_pivots().filter_map(|p| {
                let si = wb.sheets.iter().position(|sh| sh.identity == p.sheet_id)?;
                Some((si, p.part.clone(), p.rect))
            }).collect(),
            file_sharing: wb
                .file_sharing
                .as_ref()
                .filter(|f| f.is_valid())
                .cloned(),
            has_open_password: Some(wb.has_open_password() || wb.host_has_open_password),
            has_document_signature: Some(wb.document_signature_source.is_some()),
            external_links,
            external_links_omitted,
            links_removed: wb.links_removed,
            full_sources,
            full_sources_omitted,
            picture_media_manifest: is_deferred
                .then(|| deferred_manifest.into_values().collect()),
            cell_image_metas,
            media_manifest_unresolved: deferred_unresolved,
        };
        let mut ids = HashMap::new();
        for participant in CoordParticipant::ALL {
            overlay.capture_participant(participant, wb, &mut ids);
        }
        overlay.incomplete_collections = wb.file_sharing.is_some() != overlay.file_sharing.is_some()
            || overlay.external_pivot_parts.len() != wb.source_external_pivots().count()
            || overlay.sheets.iter().zip(&wb.sheets).any(|(wire, live)| {
                wire.notes.len() != live.notes.len()
                    || wire.threads.len() != live.threads.len()
                    || wire.charts.as_ref().is_none_or(|v| v.len() != live.charts.len())
                    || wire.textboxes.as_ref().is_none_or(|v| v.len() != live.textboxes.len())
                    || wire.deleted_charts.len() != live.deleted_charts.len()
            });
        overlay
    }

    /// Exhaustive per-participant snapshot capture driven by `CoordParticipant::ALL`.
    fn capture_participant(
        &mut self,
        participant: crate::participant::CoordParticipant,
        wb: &Workbook,
        ids: &mut HashMap<u16, u16>,
    ) {
        use crate::participant::CoordParticipant as P;
        let sheet_count = self.sheets.len();
        match participant {
            P::CellsAndStyles => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.styles = OverlayStyles::capture(s, |id| {
                        *ids.entry(id).or_insert_with(|| {
                            let i = self.palette.len() as u16;
                            self.palette
                                .push((wb.styles.get(id).clone(), StyleExtras::read(wb, id)));
                            i
                        })
                    });
                }
            }
            P::CellNotesAndThreads => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.notes = entries(&s.notes)
                        .into_iter()
                        .filter(|&((r, c), ref n)| valid_point(r, c) && valid_note(r, c, n))
                        .collect();
                    dst.threads = entries(&s.threads)
                        .into_iter()
                        .filter(|&((r, c), ref t)| valid_point(r, c) && valid_thread(r, c, t))
                        .collect();
                }
            }
            P::RichAndHyperlinks => {
                let native = Self::needs_native_state(wb);
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    if native {
                        dst.native_vm = Some(entries(&s.rich_vm));
                    }
                    dst.rich = entries(&s.rich)
                        .into_iter()
                        .filter(|&((r, c), _)| valid_point(r, c))
                        .collect();
                    dst.links = entries(&s.hyperlinks)
                        .into_iter()
                        .filter(|&((r, c), ref l)| valid_point(r, c) && valid_link(r, c, l))
                        .collect();
                }
            }
            P::Merges => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.merges = s
                        .merges
                        .to_vec()
                        .into_iter()
                        .filter(valid_rect)
                        .collect();
                }
            }
            P::ConditionalAndValidation => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    let mut cf = s.cf.clone();
                    for b in &mut cf.blocks {
                        b.ranges.retain(valid_rect);
                    }
                    dst.cf = cf;
                    let mut dv = s.dv.clone();
                    for d in &mut dv {
                        d.ranges.retain(valid_rect);
                    }
                    dst.dv = dv;
                }
            }
            P::Charts => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.chart_refs = s
                        .charts
                        .iter()
                        .map(ChartRefsSnapshot::read)
                        .filter(ChartRefsSnapshot::valid)
                        .collect();
                    dst.chart_anchors = s
                        .charts
                        .iter()
                        .filter_map(|ch| {
                            let (r1, c1, r2, c2) = ch.anchor;
                            let norm = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
                            (ch.part.len() <= crate::sync::MAX_SHORT_TEXT && valid_rect(&norm))
                                .then(|| (ch.part.clone(), norm))
                        })
                        .collect();
                }
            }
            P::Sparklines => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    let mut v: Vec<_> = s
                        .sparklines
                        .iter()
                        .filter(|sp| valid_sparkline(sp))
                        .cloned()
                        .collect();
                    v.sort_by_key(|sp| (sp.r, sp.c));
                    dst.sparklines = v;
                }
            }
            P::DefinedNames => {
                self.names = wb
                    .names
                    .iter()
                    .filter(|(n, scope, text)| {
                        valid_defined_name(n, *scope)
                            && super::valid_name_formula(text)
                            && scope.is_none_or(|i| i < sheet_count)
                    })
                    .cloned()
                    .collect();
            }
            P::ExternalSources => {
                self.sources = wb
                    .sources
                    .iter()
                    .filter_map(|s| {
                        let g = SourceGeometry::read(s);
                        (s.name.len() <= crate::sync::MAX_SHORT_TEXT && g.valid())
                            .then(|| (s.name.clone(), g))
                    })
                    .collect();
            }
            P::IgnoredErrors => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    let mut v: Vec<_> = s
                        .ignored_errors
                        .iter()
                        .copied()
                        .filter(|&(r, c)| valid_point(r, c))
                        .collect();
                    v.sort_unstable();
                    dst.ignored_errors = v;
                }
            }
            P::Tables => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.tables = s
                        .tables
                        .iter()
                        .filter(|t| valid_table(t))
                        .cloned()
                        .collect();
                }
            }
            P::AutoFilter => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.filter = s
                        .filter
                        .as_ref()
                        .map(OverlayFilter::capture)
                        .filter(OverlayFilter::valid);
                }
            }
            P::ArraysAndSpills => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.arrays = s
                        .arrays
                        .iter()
                        .filter(|&&(anchor, rect)| {
                            valid_point(anchor.row, anchor.col) && valid_rect(&rect)
                        })
                        .map(|&(anchor, rect)| ((anchor.row, anchor.col), rect))
                        .collect();
                    let mut sp: Vec<(u32, u32)> = s
                        .spilled
                        .iter()
                        .map(|k| (k.row, k.col))
                        .filter(|&(r, c)| valid_point(r, c))
                        .collect();
                    sp.sort_unstable();
                    dst.spilled = sp;
                    let mut declarations: Vec<_> = s.declared_dynamic_formulas.iter()
                        .map(|k| (k.row, k.col)).collect();
                    declarations.sort_unstable();
                    dst.declared_dynamic_formulas = Some(declarations);
                    dst.spill_shapes = entries(&s.spill_shapes)
                        .into_iter()
                        .filter(|&((r, c), (h, w))| {
                            valid_point(r, c)
                                && (h == 0
                                    || r.checked_add(h - 1)
                                        .is_some_and(|e| e < crate::sync::MAX_ROWS))
                                && (w == 0
                                    || c.checked_add(w - 1)
                                        .is_some_and(|e| e < crate::sync::MAX_COLS))
                        })
                        .collect();
                }
            }
            P::ScenariosAndProtectedRanges => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.scenarios = s
                        .scenarios
                        .iter()
                        .map(OverlayScenario::capture)
                        .filter(OverlayScenario::valid)
                        .collect();
                    let ss = OverlayScenarioSettings::capture(&s.scenario_settings);
                    dst.scenario_settings = if ss.valid() {
                        ss
                    } else {
                        OverlayScenarioSettings::default()
                    };
                    dst.protected_ranges = s
                        .protected_ranges
                        .iter()
                        .filter(|pr| valid_protected_range(pr))
                        .cloned()
                        .collect();
                }
            }
            P::LayoutAndPage => {
                for (dst, s) in self.sheets.iter_mut().zip(&wb.sheets) {
                    dst.layout = OverlayLayout::capture(s);
                }
            }
            P::Pivots => {
                self.pivots = wb
                    .pivots
                    .iter()
                    .map(PivotGeometry::read)
                    .filter(|p| p.valid(sheet_count))
                    .collect();
                self.pivot_models = Some(
                    wb.pivots
                        .iter()
                        .map(|p| crate::pivot_sync::PortablePivotModel::from_model(p, wb))
                        .filter(|p| p.valid(sheet_count))
                        .collect(),
                );
                self.pivots_removed_parts = wb
                    .pivots_removed_parts
                    .iter()
                    .filter(|p| p.len() <= crate::sync::MAX_SHORT_TEXT)
                    .cloned()
                    .collect();
                self.pivot_calc_fields = wb
                    .pivot_calc_fields
                    .iter()
                    .filter(|(si, n, f)| {
                        *si < sheet_count
                            && n.len() <= crate::sync::MAX_SHORT_TEXT
                            && f.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
                    })
                    .cloned()
                    .collect();
                self.pivot_shifts = wb
                    .pivot_shifts
                    .iter()
                    .filter(|(name, axis, at, n, _)| {
                        name.len() <= crate::sync::MAX_SHORT_TEXT
                            && *axis <= 1
                            && {
                                let lim = if *axis == 0 {
                                    crate::sync::MAX_ROWS
                                } else {
                                    crate::sync::MAX_COLS
                                };
                                *at < lim && *n <= lim
                            }
                    })
                    .cloned()
                    .collect();
                self.saved_shifts = self
                    .ooxml_source
                    .filter(|digest| !self.pivot_shifts.is_empty() && wb.template_is(*digest))
                    .map(|_| wb.committed_shifts.under_live_names(wb));
            }
        }
    }

    /// Whether this overlay carries an authoritative `pivot_models` list (true for
    /// current producers; false for legacy overlays that omitted `pivot_models`).
    pub fn has_pivot_models(&self) -> bool {
        self.pivot_models.is_some()
    }

    /// Reconcile `wb.sheets` to match this authoritative overlay's sheet list
    /// BEFORE applying cell snapshots and calling [`Self::apply_to`] /
    /// [`Self::apply_to_adopting_sheets`].
    ///
    /// - Matches existing sheets first by OOXML `source_part` (surviving renames
    ///   and reorders on disk-backed `.xlsx` files), then by case-insensitive name.
    /// - When `preserve_local_extras` is `true` (disk-backed join/resync), matched
    ///   worksheets retain their unmodeled local extras (`charts`, `pictures`,
    ///   `textboxes`, `source_part`, `identity`, `saved_cells`, `source_cells`),
    ///   host-added sheets become fresh [`Sheet::new_blank`] instances, and host-deleted
    ///   sheets are dropped.
    /// - When `preserve_local_extras` is `false` (blank/single-file join), every
    ///   sheet is cleanly aligned to the overlay (preserving matched `identity`
    ///   when names match, without retaining stale local cells or drawings).
    pub fn reconcile_sheets(&self, wb: &mut Workbook, preserve_local_extras: bool) -> bool {
        if !self.wire_valid() || self.sheets.is_empty() {
            return false;
        }
        let unchanged = wb.sheets.len() == self.sheets.len()
            && wb.sheets.iter().zip(&self.sheets).all(|(local, ov)| {
                local.name == ov.name
                    && (!preserve_local_extras
                        || ov.source_part.is_none()
                        || local.source_part == ov.source_part)
            });
        if unchanged && preserve_local_extras {
            return true;
        }

        let mut old_sheets: Vec<Option<Sheet>> = wb.sheets.drain(..).map(Some).collect();
        let mut reconciled: Vec<Option<Sheet>> = vec![None; self.sheets.len()];

        // Pass 1: exact OOXML `source_part` match (handles renames + reorders).
        for (dst_idx, ov) in self.sheets.iter().enumerate() {
            let Some(part) = ov.source_part.as_deref().filter(|p| !p.is_empty()) else {
                continue;
            };
            if let Some(slot) = old_sheets
                .iter_mut()
                .find(|s| s.as_ref().is_some_and(|sh| sh.source_part.as_deref() == Some(part)))
            {
                let mut matched = slot.take().unwrap();
                if preserve_local_extras {
                    if matched.name != ov.name {
                        matched.name.clone_from(&ov.name);
                    }
                    reconciled[dst_idx] = Some(matched);
                } else {
                    let mut fresh = Sheet::new_blank(ov.name.clone());
                    fresh.identity = matched.identity;
                    reconciled[dst_idx] = Some(fresh);
                }
            }
        }

        // Pass 2: case-insensitive name match for remaining slots.
        for (dst_idx, ov) in self.sheets.iter().enumerate() {
            if reconciled[dst_idx].is_some() {
                continue;
            }
            if let Some(slot) = old_sheets
                .iter_mut()
                .find(|s| s.as_ref().is_some_and(|sh| sh.name.eq_ignore_ascii_case(&ov.name)))
            {
                let mut matched = slot.take().unwrap();
                if preserve_local_extras {
                    if matched.name != ov.name {
                        matched.name.clone_from(&ov.name);
                    }
                    reconciled[dst_idx] = Some(matched);
                } else {
                    let mut fresh = Sheet::new_blank(ov.name.clone());
                    fresh.identity = matched.identity;
                    reconciled[dst_idx] = Some(fresh);
                }
            }
        }

        // Pass 3: create fresh sheets for any host-added worksheets.
        wb.sheets = reconciled
            .into_iter()
            .enumerate()
            .map(|(i, opt)| opt.unwrap_or_else(|| Sheet::new_blank(self.sheets[i].name.clone())))
            .collect();
        wb.calc_pending_sheets.retain(|&si| si < wb.sheets.len());
        wb.bump_coord_epoch();
        wb.dirty = true;
        true
    }

    pub fn apply_to(&self, wb: &mut Workbook) -> bool {
        self.apply_to_inner(wb, false)
    }

    /// Authoritative full-snapshot install when joining without a local `.xlsx`
    /// file (single-file LAN share starting from a blank workbook): adopts the
    /// host's sheet count, sheet names, view flags, and all 16 metadata subsystems.
    pub fn apply_to_adopting_sheets(&self, wb: &mut Workbook) -> bool {
        self.apply_to_inner(wb, true)
    }

    fn apply_to_inner(&self, wb: &mut Workbook, adopt_sheets: bool) -> bool {
        use crate::participant::CoordParticipant;

        if !self.wire_valid() || self.sheets.is_empty()
            || !self.allows_native_intro(wb, Some(&wb.sheets)) {
            return false;
        }
        // When both peer and host hold the exact same clean on-disk BIFF8 `.xls`
        // (`biff8_source` matches, zero pending row ops / pivot shifts, `!wb.dirty`,
        // and `host_clean == Some(true)`), any overlay differences are pure post-save
        // in-memory-vs-disk BIFF8 projections (e.g. bottom-pinned CF/DV `65537` vs
        // `65536`, omitted default row heights, quantized styles) and must NOT
        // spuriously dirty a freshly opened read-only peer.
        let is_clean_biff8_match = !adopt_sheets
            && !wb.dirty
            && self.host_clean == Some(true)
            && self.biff8_row_ops.is_empty()
            && self.biff8_col_ops.is_empty()
            && self.pivot_shifts.is_empty()
            && wb.biff8_source.is_some()
            && wb.biff8_source == self.biff8_source;
        let mut changed = false;
        if adopt_sheets {
            if wb.sheets.len() != self.sheets.len() {
                changed = true;
            }
            while wb.sheets.len() < self.sheets.len() {
                let idx = wb.sheets.len();
                wb.sheets.push(Sheet::new_blank(self.sheets[idx].name.clone()));
            }
            wb.sheets.truncate(self.sheets.len());
            for (src, dst) in self.sheets.iter().zip(&mut wb.sheets) {
                if dst.name != src.name {
                    dst.name.clone_from(&src.name);
                    changed = true;
                }
            }
        } else if self.sheets.len() != wb.sheets.len()
            || self
                .sheets
                .iter()
                .zip(&wb.sheets)
                .any(|(a, b)| a.name != b.name)
        {
            return false;
        }
        if let Some(metas) = &self.cell_image_metas {
            let meta_by_id: HashMap<&str, &OverlayCellImageMeta> =
                metas.iter().map(|m| (m.id.as_str(), m)).collect();
            let prev_len = wb.cell_images.len();
            wb.cell_images.retain(|id, img| {
                meta_by_id.get(id.as_str()).is_some_and(|m| {
                    img.ext == m.ext
                        && img.alt == m.alt
                        && img.width == m.width
                        && img.height == m.height
                        && img.data.len() as u64 == m.byte_len
                        && crate::pic::MediaDigest::of_arc(&img.data).sha256 == m.sha256
                })
            });
            let mut unretired = false;
            for m in metas {
                unretired |= wb.retired_cell_images.remove(&m.id);
            }
            let desired_catalog: std::collections::BTreeSet<String> =
                wb.cell_images.keys().cloned().collect();
            if wb.cell_images.len() != prev_len
                || wb.cell_image_catalog != desired_catalog
                || unretired
            {
                wb.cell_image_catalog = desired_catalog;
                changed = true;
            }
        } else if let Some(assets) = &self.cell_images {
            let mut unretired = false;
            for id in assets.keys() {
                unretired |= wb.retired_cell_images.remove(id);
            }
            let desired_catalog: std::collections::BTreeSet<String> =
                assets.keys().cloned().collect();
            if wb.cell_images != *assets
                || wb.cell_image_catalog != desired_catalog
                || unretired
            {
                wb.cell_image_catalog = desired_catalog;
                wb.cell_images.clone_from(assets);
                changed = true;
            }
        }
        let target_ds = if let Some(d1904) = self.date_system_1904 {
            Some(if d1904 {
                crate::model::DateSystem::D1904
            } else {
                crate::model::DateSystem::D1900
            })
        } else if adopt_sheets {
            Some(crate::model::DateSystem::D1900)
        } else {
            None
        };
        if let Some(ds) = target_ds
            && wb.date_system != ds
        {
            wb.date_system = ds;
            changed = true;
        }
        let palette: Vec<_> = self
            .palette
            .iter()
            .map(|(s, e)| {
                wb.styles
                    .intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote)
            })
            .collect();
        for participant in CoordParticipant::ALL {
            changed |= self.apply_participant(participant, wb, &palette, adopt_sheets);
        }
        for (src, dst) in self.sheets.iter().zip(&mut wb.sheets) {
            let mut sheet_changed = false;
            if src.tab_color.is_some() || adopt_sheets || self.has_gen6_metadata {
                if dst.tab_color != src.tab_color {
                    dst.tab_color = src.tab_color;
                    dst.tab_color_dirty = true;
                    sheet_changed = true;
                }
            }
            if let Some(grid) = src.show_gridlines {
                if dst.show_gridlines != grid {
                    dst.show_gridlines = grid;
                    dst.view_dirty = true;
                    sheet_changed = true;
                }
            } else if (adopt_sheets || self.has_gen6_metadata) && !dst.show_gridlines {
                dst.show_gridlines = true;
                dst.view_dirty = true;
                sheet_changed = true;
            }
            if let Some(head) = src.show_headings {
                if dst.show_headings != head {
                    dst.show_headings = head;
                    dst.view_dirty = true;
                    sheet_changed = true;
                }
            } else if (adopt_sheets || self.has_gen6_metadata) && !dst.show_headings {
                dst.show_headings = true;
                dst.view_dirty = true;
                sheet_changed = true;
            }
            if let Some(z) = src.zoom_scale {
                if dst.zoom_scale != z {
                    dst.zoom_scale = z;
                    dst.view_dirty = true;
                    sheet_changed = true;
                }
            } else if adopt_sheets && dst.zoom_scale != 100 {
                dst.zoom_scale = 100;
                dst.view_dirty = true;
                sheet_changed = true;
            }
            if let Some(vis) = src.sheet_visibility {
                let (h, vh) = (vis >= 1, vis == 2);
                if dst.hidden != h || dst.very_hidden != vh {
                    dst.hidden = h;
                    dst.very_hidden = vh;
                    dst.hidden_dirty = true;
                    sheet_changed = true;
                }
            } else if adopt_sheets && (dst.hidden || dst.very_hidden) {
                dst.hidden = false;
                dst.very_hidden = false;
                dst.hidden_dirty = true;
                sheet_changed = true;
            }
            if !self.has_canvas_objects {
                if adopt_sheets && !src.picture_assets.is_empty() {
                    let decoded: Vec<_> = src
                        .picture_assets
                        .iter()
                        .filter_map(OverlayPictureAsset::to_picture)
                        .collect();
                    if dst.pictures != decoded {
                        dst.pictures = decoded;
                        dst.pictures_dirty = true;
                        sheet_changed = true;
                    }
                } else if adopt_sheets && !dst.pictures.is_empty() && src.picture_assets.is_empty() {
                    dst.pictures.clear();
                    dst.pictures_dirty = true;
                    sheet_changed = true;
                }
            }
            changed |= sheet_changed;
        }
        if self.has_canvas_objects {
            let disk_pkg = (!adopt_sheets).then(|| wb.media_package_source()).flatten();
            let is_disk_backed = disk_pkg.is_some();
            let mut local_package_parts: Option<std::collections::HashSet<String>> = None;
            let mut disk_has_part = |part: &str| -> bool {
                let parts = local_package_parts.get_or_insert_with(|| {
                    let Some(pkg) = disk_pkg.as_ref() else {
                        return std::collections::HashSet::new();
                    };
                    crate::pic::MediaZipSource::open_path_with_optional_password(
                        &pkg.path,
                        pkg.enc_password.as_deref(),
                    )
                    .map(|src| src.part_names())
                    .unwrap_or_default()
                });
                parts.contains(part)
            };
            let manifest_by_part: Option<HashMap<&str, &OverlayMediaEntry>> = self
                .picture_media_manifest
                .as_deref()
                .map(|entries| entries.iter().map(|e| (e.part.as_str(), e)).collect());
            let mut charts_to_refresh: Vec<(usize, Vec<usize>)> = Vec::new();
            for (si, (src, dst)) in self.sheets.iter().zip(&mut wb.sheets).enumerate() {
                // 1. Shapes / TextBoxes full convergence
                if let Some(want_tbs) = &src.textboxes {
                    let same = dst.textboxes.len() == want_tbs.len()
                        && want_tbs
                            .iter()
                            .zip(dst.textboxes.iter())
                            .all(|(w, l)| w.matches_live(l));
                    if !same {
                        dst.textboxes = want_tbs.iter().map(PortableTextBox::to_textbox).collect();
                        dst.textboxes_dirty = true;
                        changed = true;
                    }
                }
                // 2. Charts + deleted_charts full convergence (preserving ChartUid / ref_fixes)
                if let Some(want_charts) = &src.charts {
                    let chart_matches_live = |w: &PortableChart, l: &crate::charts::Chart| {
                        w.matches_live(l)
                            && w.title_ref == l.title_ref
                            && w.extra_refs == l.extra_refs
                    };
                    let charts_same = dst.charts.len() == want_charts.len()
                        && want_charts
                            .iter()
                            .zip(dst.charts.iter())
                            .all(|(w, l)| chart_matches_live(w, l));
                    let del_same = dst.deleted_charts == src.deleted_charts;
                    if charts_same && del_same {
                        // Even when semantically equal, stamp host-persisted (part, drawing) onto
                        // previously unsaved local slots without dirtying clean joins.
                        let needs_part_stamp = want_charts
                            .iter()
                            .zip(dst.charts.iter())
                            .any(|(w, l)| !w.part.is_empty() && l.part.is_empty());
                        if needs_part_stamp {
                            for (w, l) in want_charts.iter().zip(dst.charts.iter_mut()) {
                                if !w.part.is_empty() && l.part.is_empty() {
                                    l.part.clone_from(&w.part);
                                    l.drawing.clone_from(&w.drawing);
                                    l.content_dirty = false;
                                }
                            }
                        }
                    } else {
                        let live_before = dst.charts.to_vec();
                        let mut used = vec![false; live_before.len()];
                        let mut next_charts = Vec::with_capacity(want_charts.len());
                        let mut refresh_indices = Vec::new();
                        for w in want_charts {
                            let matched_idx = if !w.part.is_empty() {
                                live_before
                                    .iter()
                                    .enumerate()
                                    .position(|(i, l)| !used[i] && l.part == w.part)
                            } else {
                                None
                            }
                            .or_else(|| {
                                live_before
                                    .iter()
                                    .enumerate()
                                    .position(|(i, l)| !used[i] && chart_matches_live(w, l))
                            });
                            if let Some(mi) = matched_idx {
                                used[mi] = true;
                                let live = &live_before[mi];
                                let live_p = PortableChart::from_chart(live);
                                let content_same = w.same_chart_content(&live_p)
                                    && w.title_ref == live.title_ref
                                    && w.extra_refs == live.extra_refs;
                                if chart_matches_live(w, live) {
                                    let mut kept = live.clone();
                                    if !w.part.is_empty() && kept.part.is_empty() {
                                        kept.part.clone_from(&w.part);
                                        kept.drawing.clone_from(&w.drawing);
                                        kept.content_dirty = false;
                                    }
                                    next_charts.push(kept);
                                } else {
                                    let mut ch = w.to_chart(
                                        Some(live.uid),
                                        if content_same {
                                            live.content_dirty
                                        } else {
                                            true
                                        },
                                    );
                                    if ch.part.is_empty() && !live.part.is_empty() {
                                        ch.part.clone_from(&live.part);
                                        ch.drawing.clone_from(&live.drawing);
                                    }
                                    if content_same {
                                        ch.ref_fixes.clone_from(&live.ref_fixes);
                                        PortableChart::preserve_live_series_cache(&mut ch, live);
                                    } else {
                                        if !live.part.is_empty() || !ch.part.is_empty() {
                                            ch.ref_fixes.clone_from(&live.ref_fixes);
                                            for (old, new) in [
                                                (&live.title_ref, &ch.title_ref),
                                                (&live.x_axis.title_ref, &ch.x_axis.title_ref),
                                                (&live.y_axis.title_ref, &ch.y_axis.title_ref),
                                                (&live.y2_axis.title_ref, &ch.y2_axis.title_ref),
                                            ] {
                                                if old != new {
                                                    ch.ref_fixes.push((old.clone(), new.clone()));
                                                }
                                            }
                                            for (ls, cs) in live.series.iter().zip(&ch.series) {
                                                for (old, new) in [
                                                    (&ls.name_ref, &cs.name_ref),
                                                    (&ls.cat_ref, &cs.cat_ref),
                                                    (&ls.val_ref, &cs.val_ref),
                                                    (&ls.size_ref, &cs.size_ref),
                                                ] {
                                                    if old != new {
                                                        ch.ref_fixes
                                                            .push((old.clone(), new.clone()));
                                                    }
                                                }
                                                for (old_eb, new_eb) in ls
                                                    .raw_custom_err_bars
                                                    .iter()
                                                    .zip(&cs.raw_custom_err_bars)
                                                {
                                                    crate::charts::push_xml_fragment_ref_fixes(
                                                        &mut ch.ref_fixes,
                                                        old_eb,
                                                        new_eb,
                                                        "numRef",
                                                    );
                                                }
                                                if ls.raw_ser_ext != cs.raw_ser_ext
                                                    && (ls.raw_ser_ext.contains("datalabelsRange")
                                                        || cs
                                                            .raw_ser_ext
                                                            .contains("datalabelsRange"))
                                                {
                                                    crate::charts::push_xml_fragment_ref_fixes(
                                                        &mut ch.ref_fixes,
                                                        &ls.raw_ser_ext,
                                                        &cs.raw_ser_ext,
                                                        "datalabelsRange",
                                                    );
                                                }
                                            }
                                            for (old, new) in
                                                live.extra_refs.iter().zip(&ch.extra_refs)
                                            {
                                                if old != new {
                                                    ch.ref_fixes.push((old.clone(), new.clone()));
                                                }
                                            }
                                        }
                                        refresh_indices.push(next_charts.len());
                                    }
                                    next_charts.push(ch);
                                }
                            } else {
                                let ch = w.to_chart(None, w.part.is_empty());
                                refresh_indices.push(next_charts.len());
                                next_charts.push(ch);
                            }
                        }
                        if !refresh_indices.is_empty() {
                            charts_to_refresh.push((si, refresh_indices));
                        }
                        dst.charts = next_charts.into();
                        dst.deleted_charts.clone_from(&src.deleted_charts);
                        dst.charts_dirty = true;
                        changed = true;
                    }
                }
                // 3. Floating Pictures full convergence:
                //    - Blank invite guest (`adopt_sheets` or `wb.path.is_none()`): NEVER install a
                //      `Picture` with `data: None` for host-skipped oversized/unreadable images.
                //    - Disk-backed shared-file peer (`!adopt_sheets && wb.path.is_some()`): preserve
                //      local disk `data: None` on matching parts for zero-dirty clean joins, while
                //      attaching `Some(Arc<bytes>)` from `picture_assets` for new in-memory images.
                if let Some(want_metas) = &src.picture_metas {
                    let mut decoded_by_part: std::collections::BTreeMap<&str, std::sync::Arc<Vec<u8>>> =
                        std::collections::BTreeMap::new();
                    for asset in &src.picture_assets {
                        if let Some(pic) = asset.to_picture()
                            && let Some(data) = pic.data
                        {
                            decoded_by_part.entry(asset.part.as_str()).or_insert(data);
                        }
                    }
                    let mut existing_by_part: std::collections::BTreeMap<
                        String,
                        Option<std::sync::Arc<Vec<u8>>>,
                    > = std::collections::BTreeMap::new();
                    for p in &dst.pictures {
                        existing_by_part
                            .entry(p.part.clone())
                            .and_modify(|slot| {
                                if slot.is_none() && p.data.is_some() {
                                    *slot = p.data.clone();
                                }
                            })
                            .or_insert_with(|| p.data.clone());
                    }
                    let bytes_match_entry = |bytes: &std::sync::Arc<Vec<u8>>, entry: &OverlayMediaEntry| -> bool {
                        bytes.len() as u64 == entry.byte_len
                            && crate::pic::MediaDigest::of_arc(bytes).sha256 == entry.sha256
                    };
                    let mut desired = Vec::with_capacity(want_metas.len());
                    for meta in want_metas {
                        let resolved_data = if let Some(manifest_map) = &manifest_by_part {
                            if let Some(&entry) = manifest_map.get(meta.part.as_str()) {
                                if adopt_sheets || !is_disk_backed {
                                    // Gen 9 blank invite guest: install ALL manifest-backed pictures
                                    // (`data: None` pending media-channel pull), reusing already-hydrated
                                    // local `Arc` bytes whenever the SHA-256 & length still match.
                                    existing_by_part
                                        .get(&meta.part)
                                        .and_then(|opt| opt.clone())
                                        .filter(|b| bytes_match_entry(b, entry))
                                        .or_else(|| {
                                            decoded_by_part
                                                .get(meta.part.as_str())
                                                .cloned()
                                                .filter(|b| bytes_match_entry(b, entry))
                                        })
                                } else if let Some(existing_arc) = existing_by_part
                                    .get(&meta.part)
                                    .and_then(|opt| opt.as_ref())
                                    .filter(|b| bytes_match_entry(b, entry))
                                {
                                    Some(existing_arc.clone())
                                } else if !decoded_by_part.is_empty()
                                    && !entry.in_memory
                                    && disk_has_part(&meta.part)
                                {
                                    // Shared-drive disk-backed peer prefers lazy local base part over inline bytes.
                                    None
                                } else if let Some(data) = decoded_by_part
                                    .get(meta.part.as_str())
                                    .cloned()
                                    .filter(|b| bytes_match_entry(b, entry))
                                {
                                    Some(data)
                                } else {
                                    // Either already lazy on local disk or pending media-channel pull:
                                    // install `data: None` with zero UI-thread SMB/OLE disk I/O.
                                    None
                                }
                            } else if is_disk_backed && disk_has_part(&meta.part) {
                                None
                            } else {
                                // Host marked this part unreadable or >64 MiB (absent from manifest).
                                continue;
                            }
                        } else if adopt_sheets || !is_disk_backed {
                            let bytes = decoded_by_part.get(meta.part.as_str()).cloned().or_else(|| {
                                existing_by_part
                                    .get(&meta.part)
                                    .and_then(|opt| opt.clone())
                            });
                            let Some(data) = bytes else {
                                // Skip pictures whose bytes exceeded snapshot budget on invite guests.
                                continue;
                            };
                            Some(data)
                        } else if let Some(existing_slot) = existing_by_part.get(&meta.part) {
                            // Disk-backed peer already has this part locally (keep `None` if on disk,
                            // or `Some(Arc)` if previously added in-memory).
                            existing_slot.clone()
                        } else if let Some(data) = decoded_by_part.get(meta.part.as_str()).cloned() {
                            // Newly added picture on host with inline bytes carried in snapshot.
                            Some(data)
                        } else if disk_has_part(&meta.part) {
                            // Oversized (>8 MiB) or restored picture that actually exists in our
                            // local on-disk package: keep lazy `None` so it renders & saves cleanly.
                            None
                        } else {
                            // Unsaved >8 MiB picture skipped by host during snapshot capture is not
                            // present in our local package; omit it rather than installing a dangling
                            // `data: None` entry that would break failover `.xlsx` saves.
                            continue;
                        };
                        desired.push(meta.to_picture(resolved_data));
                    }
                    let pics_same = dst.pictures.len() == desired.len()
                        && dst.pictures.iter().zip(desired.iter()).all(|(cur, want)| {
                            PortablePictureMeta::from_picture(cur)
                                == PortablePictureMeta::from_picture(want)
                                && ((is_disk_backed && manifest_by_part.is_none())
                                    || cur.data.is_some() == want.data.is_some())
                        });
                    if !pics_same {
                        dst.pictures = desired;
                        dst.pictures_dirty = true;
                        changed = true;
                    }
                }
            }
            for (si, indices) in charts_to_refresh {
                let mut charts_vec = wb.sheets[si].charts.to_vec();
                for ci in indices {
                    if let Some(ch) = charts_vec.get_mut(ci) {
                        crate::charts::refresh_chart_from_sheets(
                            ch,
                            &wb.sheets,
                            si,
                            Some(&wb.styles),
                            wb.date_system,
                        );
                    }
                }
                wb.sheets[si].charts = charts_vec.into();
            }
        }
        // 仅当新版宿主显式携带计算模式字段（Some）时才覆盖；旧版 1.90 宿主省略字段（None）时，
        // 已有本地文件的访客必须保留其本地计算设置，仅空白单文件访客按默认初始化。
        let target_manual = self.calc_manual.or_else(|| adopt_sheets.then_some(false));
        if let Some(manual) = target_manual
            && wb.calc_manual != manual
        {
            wb.calc_manual = manual;
            changed = true;
        }
        if let Some(version) = self.compatibility_version
            && wb.compatibility_version != version
        {
            wb.compatibility_version = version;
            changed = true;
        }
        let target_disp = self
            .precision_as_displayed
            .or_else(|| adopt_sheets.then_some(false));
        if let Some(displayed) = target_disp
            && wb.precision_as_displayed != displayed
        {
            wb.precision_as_displayed = displayed;
            changed = true;
        }
        let target_iter = self.calc_iterate.or_else(|| adopt_sheets.then_some(false));
        if let Some(iterate) = target_iter
            && wb.calc_iterate != iterate
        {
            wb.calc_iterate = iterate;
            changed = true;
        }
        let target_max_iter = self
            .calc_max_iterations
            .or_else(|| adopt_sheets.then_some(100));
        if let Some(max_iter) = target_max_iter
            && wb.calc_max_iterations != max_iter
        {
            wb.calc_max_iterations = max_iter;
            changed = true;
        }
        let target_max_chg = self
            .calc_max_change
            .or_else(|| adopt_sheets.then_some(0.001));
        if let Some(max_chg) = target_max_chg
            && wb.calc_max_change.to_bits() != max_chg.to_bits()
        {
            wb.calc_max_change = max_chg;
            changed = true;
        }
        if self.has_gen6_metadata || self.wb_protection.is_some() {
            if wb.protection != self.wb_protection {
                wb.protection.clone_from(&self.wb_protection);
                wb.protection_dirty = true;
                changed = true;
            }
        }
        if self.has_gen6_metadata || self.file_sharing.is_some() {
            let same = match (&wb.file_sharing, &self.file_sharing) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_policy(b),
                _ => false,
            };
            if !same {
                wb.file_sharing.clone_from(&self.file_sharing);
                wb.protection_dirty = true;
                changed = true;
            }
        }
        if self.has_open_password == Some(false) && wb.has_open_password() {
            wb.encryption = None;
            changed = true;
        }
        if let Some(protected) = self.has_open_password {
            wb.host_has_open_password = protected && !wb.has_open_password();
        }
        if self.has_gen6_metadata {
            if !self.external_links_omitted {
                let desired_links = self.external_links.as_deref().unwrap_or(&[]);
                if wb.links.as_slice() != desired_links {
                    wb.links = desired_links.to_vec();
                    changed = true;
                }
                if wb.links_removed != self.links_removed {
                    wb.links_removed = self.links_removed;
                    changed = true;
                }
            }
            if !self.full_sources_omitted {
                let merged_sources =
                    merge_overlay_full_sources(&wb.sources, &self.full_sources, adopt_sheets);
                if wb.sources != merged_sources {
                    wb.sources = merged_sources;
                    changed = true;
                }
            }
        }
        if !adopt_sheets
            && wb.biff8_source.is_some()
            && let Some(host_biff8_source) = self.biff8_source
        {
            if wb.biff8_source != Some(host_biff8_source) {
                wb.biff8_source = Some(host_biff8_source);
                changed = true;
            }
            let ops = self.biff8_row_ops();
            if wb.biff8_row_ops != ops {
                wb.biff8_row_ops = ops;
                changed = true;
            }
        }
        for dst in &mut wb.sheets {
            dst.coordinates_shifted();
        }
        wb.bump_coord_epoch();
        if is_clean_biff8_match {
            wb.clear_clean_snapshot_dirty_flags();
        } else if changed || (!adopt_sheets && self.host_clean == Some(false)) {
            wb.dirty = true;
        }
        true
    }

    /// Exhaustive per-participant overlay application driven by `CoordParticipant::ALL`.
    fn apply_participant(
        &self,
        participant: crate::participant::CoordParticipant,
        wb: &mut Workbook,
        palette: &[u16],
        adopt_sheets: bool,
    ) -> bool {
        use crate::participant::CoordParticipant as P;
        let full = self.is_full_state();
        let mut changed = false;
        match participant {
            P::CellsAndStyles => {
                let styles = &wb.styles;
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    changed |= overlay.styles.apply(sh, palette, styles);
                }
            }
            P::CellNotesAndThreads => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    let n = replace_entries(&mut sh.notes, &overlay.notes);
                    let t = replace_entries(&mut sh.threads, &overlay.threads);
                    sh.notes_dirty |= n;
                    sh.threads_dirty |= t;
                    changed |= n || t;
                }
            }
            P::RichAndHyperlinks => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    let r = replace_entries(&mut sh.rich, &overlay.rich);
                    if let Some(entries) = &overlay.native_vm {
                        if replace_entries(&mut sh.rich_vm, entries) {
                            sh.bump_display_style_revision();
                            sh.edited = true;
                            changed = true;
                        }
                        // A definitive snapshot ends the legacy replay channel.
                        sh.overwritten_vm.clear();
                    }
                    let l = replace_entries(&mut sh.hyperlinks, &overlay.links);
                    sh.rich_dirty |= r;
                    sh.hyperlinks_dirty |= l;
                    changed |= r || l;
                }
            }
            P::Merges => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    if sh.merges != overlay.merges {
                        sh.merges = overlay.merges.clone().into();
                        sh.merges_dirty = true;
                        changed = true;
                    }
                }
            }
            P::ConditionalAndValidation => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    if sh.cf != overlay.cf {
                        sh.cf.clone_from(&overlay.cf);
                        sh.cf_dirty = true;
                        changed = true;
                    }
                    if sh.dv != overlay.dv {
                        sh.dv.clone_from(&overlay.dv);
                        sh.dv_dirty = true;
                        changed = true;
                    }
                }
            }
            P::Charts => {
                if !self.has_canvas_objects {
                    for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                        if !overlay.chart_refs.is_empty()
                            && sh.charts.len() == overlay.chart_refs.len()
                        {
                            let mut c = false;
                            for (snap, ch) in overlay.chart_refs.iter().zip(sh.charts.iter_mut()) {
                                c |= snap.apply_to_chart(ch);
                            }
                            sh.charts_dirty |= c;
                            changed |= c;
                        }
                        if !overlay.chart_anchors.is_empty()
                            && sh.charts.len() == overlay.chart_anchors.len()
                        {
                            let mut c = false;
                            for ((part, anchor), ch) in
                                overlay.chart_anchors.iter().zip(sh.charts.iter_mut())
                            {
                                if ch.part == *part && ch.anchor != *anchor {
                                    ch.anchor = *anchor;
                                    c = true;
                                }
                            }
                            sh.charts_dirty |= c;
                            changed |= c;
                        }
                    }
                }
            }
            P::Sparklines => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    let mut cur = sh.sparklines.clone();
                    cur.sort_by_key(|sp| (sp.r, sp.c));
                    if cur != overlay.sparklines {
                        sh.sparklines.clone_from(&overlay.sparklines);
                        sh.sparklines_dirty = true;
                        changed = true;
                    }
                }
            }
            P::DefinedNames => {
                if !wb
                    .names
                    .iter()
                    .filter(|(n, _, _)| shared_name(n))
                    .eq(&self.names)
                {
                    wb.names.retain(|(n, _, _)| !shared_name(n));
                    wb.names.extend_from_slice(&self.names);
                    wb.names_dirty = true;
                    changed = true;
                }
            }
            P::ExternalSources => {
                for (name, geo) in &self.sources {
                    if let Some(src) = wb.sources.iter_mut().find(|local| local.name == *name) {
                        if SourceGeometry::read(src) != *geo {
                            geo.write(src);
                            changed = true;
                        }
                    }
                }
            }
            P::IgnoredErrors => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    let mut cur: Vec<_> = sh.ignored_errors.iter().copied().collect();
                    cur.sort_unstable();
                    if cur != overlay.ignored_errors {
                        sh.ignored_errors = overlay.ignored_errors.iter().copied().collect();
                        sh.ignored_errors_dirty = true;
                        changed = true;
                    }
                }
            }
            P::Tables => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    if (full || !overlay.tables.is_empty()) && sh.tables != overlay.tables {
                        sh.tables.clone_from(&overlay.tables);
                        sh.tables_dirty = true;
                        changed = true;
                    }
                }
            }
            P::AutoFilter => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    if full || overlay.filter.is_some() {
                        let desired = overlay.filter.as_ref().map(OverlayFilter::to_filter);
                        if sh.filter != desired {
                            sh.filter = desired;
                            sh.filter_dirty = true;
                            changed = true;
                        }
                    }
                }
            }
            P::ArraysAndSpills => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    if let Some(declarations) = &overlay.declared_dynamic_formulas {
                        let declared = declarations.iter().map(|&(r, c)| CellRef::new(r, c)).collect();
                        if sh.declared_dynamic_formulas != declared {
                            sh.declared_dynamic_formulas = declared;
                            changed = true;
                        }
                    }
                    let has_any = !overlay.arrays.is_empty()
                        || !overlay.spilled.is_empty()
                        || !overlay.spill_shapes.is_empty();
                    if !(full || has_any) {
                        continue;
                    }
                    let desired_arrays: Vec<(CellRef, Rect)> = overlay
                        .arrays
                        .iter()
                        .map(|&((r, c), rect)| (CellRef::new(r, c), rect))
                        .collect();
                    if sh.arrays != desired_arrays {
                        sh.arrays = desired_arrays;
                        changed = true;
                    }
                    let mut cur_spilled: Vec<(u32, u32)> =
                        sh.spilled.iter().map(|k| (k.row, k.col)).collect();
                    cur_spilled.sort_unstable();
                    if cur_spilled != overlay.spilled {
                        sh.spilled = overlay
                            .spilled
                            .iter()
                            .map(|&(r, c)| CellRef::new(r, c))
                            .collect();
                        changed = true;
                    }
                    changed |= replace_entries(&mut sh.spill_shapes, &overlay.spill_shapes);
                }
            }
            P::ScenariosAndProtectedRanges => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    let has_scenarios = !overlay.scenarios.is_empty()
                        || !is_default_scenario_settings(&overlay.scenario_settings);
                    if full || has_scenarios {
                        let mut desired_scenarios: Vec<_> = overlay
                            .scenarios
                            .iter()
                            .map(OverlayScenario::to_scenario)
                            .collect();
                        if sh.scenarios != desired_scenarios {
                            if !adopt_sheets {
                                crate::scenarios::rebind_local_sources(
                                    &sh.scenarios,
                                    &mut desired_scenarios,
                                );
                            }
                            sh.scenarios = desired_scenarios;
                            sh.scenarios_dirty = true;
                            changed = true;
                        }
                        if sh.scenario_settings.current != overlay.scenario_settings.current
                            || sh.scenario_settings.show != overlay.scenario_settings.show
                            || sh.scenario_settings.sqref != overlay.scenario_settings.sqref
                        {
                            sh.scenario_settings.current = overlay.scenario_settings.current;
                            sh.scenario_settings.show = overlay.scenario_settings.show;
                            sh.scenario_settings
                                .sqref
                                .clone_from(&overlay.scenario_settings.sqref);
                            sh.scenarios_dirty = true;
                            changed = true;
                        }
                    }
                    if (self.has_protection_state || overlay.protection.is_some())
                        && sh.protection != overlay.protection
                    {
                        sh.protection.clone_from(&overlay.protection);
                        sh.protect_dirty = true;
                        changed = true;
                    }
                    if (full || !overlay.protected_ranges.is_empty())
                        && sh.protected_ranges != overlay.protected_ranges
                    {
                        sh.protected_ranges.clone_from(&overlay.protected_ranges);
                        sh.protected_ranges_dirty = true;
                        changed = true;
                    }
                }
            }
            P::LayoutAndPage => {
                for (overlay, sh) in self.sheets.iter().zip(&mut wb.sheets) {
                    if full || !overlay.layout.is_default() {
                        changed |= overlay.layout.apply(
                            sh,
                            !self.has_canvas_objects,
                            self.has_gen6_metadata,
                        );
                    }
                }
                for si in 0..self.sheets.len().min(wb.sheets.len()) {
                    if full || !self.sheets[si].layout.is_default() {
                        wb.sync_in_place_advanced_filter_flag(si);
                        let sh = &mut wb.sheets[si];
                        if self.sheets[si].layout.in_place_adv
                            && sh.ordinary_filter().is_none()
                            && !sh.hidden_rows.is_empty()
                        {
                            sh.in_place_advanced_filter = true;
                        }
                    }
                }
            }
            P::Pivots => {
                if let Some(models) = &self.pivot_models {
                    let before_digest = if models.is_empty() && wb.pivots.is_empty() {
                        None
                    } else {
                        Some(crate::pivot_sync::pivots_digest(wb))
                    };
                    if !models.is_empty() || !wb.pivots.is_empty() {
                        wb.pivots = models.iter().map(|m| m.to_model(wb)).collect();
                    }
                    // Keep definitions from a matching source package, including for a member
                    // joining between deletion and undo. Only the author owns a history step.
                    for i in (0..wb.external_pivots.len()).rev() {
                        if self.pivots_removed_parts.contains(&wb.external_pivots[i].part) {
                            let p = wb.external_pivots.remove(i);
                            wb.retired_external_pivots.push((p,None));
                            changed = true;
                        }
                    }
                    for i in (0..wb.retired_external_pivots.len()).rev() {
                        let p = &wb.retired_external_pivots[i].0;
                        if !self.pivots_removed_parts.contains(&p.part)
                            && self.external_pivot_parts.iter().any(|(_,part,rect)| *part == p.part && *rect == p.rect)
                        {
                            let (p,_) = wb.retired_external_pivots.remove(i);
                            wb.external_pivots.push(p);
                            changed = true;
                        }
                    }
                    if wb.pivots_removed_parts != self.pivots_removed_parts {
                        wb.pivots_removed_parts
                            .clone_from(&self.pivots_removed_parts);
                        changed = true;
                    }
                    if wb.pivot_calc_fields != self.pivot_calc_fields {
                        wb.pivot_calc_fields.clone_from(&self.pivot_calc_fields);
                        changed = true;
                    }
                    if let Some(before) = before_digest
                        && crate::pivot_sync::pivots_digest(wb) != before
                    {
                        changed = true;
                    }
                } else if full || !self.pivots.is_empty() {
                    let mut used = vec![false; self.pivots.len()];
                    let sheets_ref = &wb.sheets;
                    let removed_parts = &mut wb.pivots_removed_parts;
                    let mut pivot_changed = false;
                    wb.pivots.retain_mut(|local| {
                        if let Some((idx, geo)) = self
                            .pivots
                            .iter()
                            .enumerate()
                            .find(|(i, g)| !used[*i] && g.matches_local(local))
                        {
                            used[idx] = true;
                            pivot_changed |= geo.apply_to(local, sheets_ref);
                            true
                        } else if full {
                            if let Some(part) = local.imported_part.take()
                                && !removed_parts.contains(&part)
                            {
                                removed_parts.push(part);
                            }
                            pivot_changed = true;
                            false
                        } else {
                            true
                        }
                    });
                    changed |= pivot_changed;
                }
                if (full || !self.pivot_shifts.is_empty()) && wb.pivot_shifts != self.pivot_shifts {
                    // The room's history can start before the file this peer opened. When the
                    // host cannot say which moves that file holds, replay none of them.
                    let at_host_file = self.ooxml_source.is_some_and(|digest| wb.template_is(digest));
                    let saved = self.saved_shifts.as_ref().filter(|_| at_host_file);
                    let known = wb.committed_shifts.under_live_names(wb);
                    if saved.is_some() || known.is_empty() || !self.pivot_shifts.starts_with(&known) {
                        let journal = saved.unwrap_or(&self.pivot_shifts).clone();
                        wb.committed_shifts = crate::model::CommittedShifts::new(wb, journal);
                    }
                    wb.pivot_shifts.clone_from(&self.pivot_shifts);
                    changed = true;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod pivot_overlay_tests {
    use super::*;
    use crate::charts::{Chart, ChartKind};
    use crate::model::{Cell, Value};
    use crate::pic::Picture;
    use crate::pivot::Agg;
    use crate::pivot_engine::{
        PivotStyleTheme, PivotTableModel, compute_table_with_styles, write_table_styled,
    };
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    use crate::textbox::TextBox;

    #[test]
    fn takeover_independent_pages_check_last_edit_and_deletion() {
        // Rebuild the same sheet independently, as happens after loading a
        // replacement snapshot. Identical content need not share any pages.
        const N: u32 = 131_072;
        let make = || {
            let mut wb = Workbook::new_blank();
            for row in 0..N {
                wb.sheets[0].set(row, 0, Cell { value: Value::Number(row as f64), formula: None });
            }
            wb
        };
        let mut local = make();
        let mut base = make();
        base.sheets[0].identity = local.sheets[0].identity;
        let mut successor = make();
        let overlay = CellShiftOverlay::capture(&successor);
        let check = |wb: &Workbook, incoming: &Workbook, saved: &[Sheet]| {
            overlay.covers_pending_edits(wb, &incoming.sheets, saved)
        };
        let start = std::time::Instant::now();
        assert!(check(&local, &successor, &base.sheets));
        let independent = start.elapsed();
        let start = std::time::Instant::now();
        assert!(check(&local, &successor, &[]));
        let no_base = start.elapsed();
        let start = std::time::Instant::now();
        assert!(check(&local, &successor, &local.sheets));
        eprintln!("takeover {N} inputs: independent={independent:?}, no_base={no_base:?}, shared={:?}", start.elapsed());

        let set = |wb: &mut Workbook, value| wb.sheets[0].set(N - 1, 0, Cell { value, formula: None });
        set(&mut local, Value::Number(-1.0));
        assert!(!check(&local, &successor, &base.sheets));
        assert!(!check(&local, &successor, &[]));
        set(&mut successor, Value::Number(-1.0));
        assert!(check(&local, &successor, &base.sheets));
        set(&mut local, Value::Empty);
        assert!(!check(&local, &successor, &base.sheets));
        assert!(!check(&local, &successor, &[]));
        set(&mut successor, Value::Empty);
        assert!(check(&local, &successor, &base.sheets));
    }

    #[test]
    fn takeover_sparse_pages_keep_input_ownership_and_exact_numbers() {
        let mut local = Workbook::new_blank();
        let n = |v| Cell { value: Value::Number(v), formula: None };
        local.sheets[0].set(255, 7, n(0.0));
        local.sheets[0].set(256, 2, Cell { value: Value::Number(1.), formula: Some("=1".into()) });
        let before = local.sheets.clone();
        let mut remote = local.clone();
        let check = |local: &Workbook, remote: &Workbook, saved: &[Sheet]| {
            CellShiftOverlay::capture(remote).covers_pending_edits(local, &remote.sheets, saved)
        };
        local.sheets[0].set_formula_cache(256, 2, Value::Number(42.));
        assert!(check(&local, &remote, &[]));
        remote.sheets[0].set(256, 2, n(42.));
        assert!(!check(&local, &remote, &[]));
        remote.sheets = before.clone();
        local.sheets[0].set(255, 7, n(-0.0));
        assert!(!check(&local, &remote, &before));
        assert!(!check(&local, &remote, &[]));
        remote.sheets[0].set(255, 7, n(-0.0));
        assert!(check(&local, &remote, &before));
        remote.sheets[0].spilled.insert(CellRef::new(255, 7));
        assert!(!check(&local, &remote, &[]));
        remote.sheets = local.sheets.clone();
        remote.sheets[0].set(1_048_575, 16_383, n(7.));
        assert!(!check(&local, &remote, &[]));
        assert!(check(&local, &remote, &before));
        assert!(!check(&local, &remote, &remote.sheets));
    }

    fn make_sales_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sales".into();
        wb.sheets[0].source_part = Some("xl/worksheets/sheet1.xml".into());
        wb.sheets[0].set(0, 0, Cell { value: Value::text("区域"), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::text("金额"), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::text("华东"), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(120.0), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::text("华北"), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(80.0), formula: None });
        wb
    }

    #[test]
    fn overlay_captures_and_restores_full_pivot_models_and_legacy_fallback() {
        let mut host = make_sales_wb();
        let spec = PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: Some("合计".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "PivotOverlay1".into(),
            "Sales".into(),
            Some(host.sheets[0].identity),
            0,
            (0, 4),
            spec,
        );
        model.options.style_theme = PivotStyleTheme::Amber;
        let computed = compute_table_with_styles(&host.sheets[0], &host.styles, &model);
        let rect = write_table_styled(&mut host.sheets[0], &mut host.styles, (0, 4), &computed, &model);
        model.rect = rect;
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        host.pivots.push(model.clone());
        host.pivots_removed_parts.push("xl/pivotTables/pivotTable9.xml".into());
        host.pivot_calc_fields.push((0, "税额".into(), "=金额*0.13".into()));

        let overlay = CellShiftOverlay::capture(&host);
        assert_eq!(overlay.format_version(), CURRENT_OVERLAY_FORMAT_VERSION);
        assert_eq!(CURRENT_OVERLAY_FORMAT_VERSION, 1);
        assert!(overlay.wire_valid());
        assert!(overlay.pivot_models.is_some());
        assert_eq!(overlay.pivots.len(), 1, "legacy PivotGeometry must still be emitted");

        assert!(overlay.covers_pending_edits(&host, &host.sheets, &host.sheets));
        let mut renamed = host.clone();
        renamed.pivots[0].name = "RenamedAfterLastSave".into();
        assert!(!overlay.covers_pending_edits(&renamed, &host.sheets, &host.sheets));
        let mut deleted_tab = host.clone();
        deleted_tab.sheets.push(Sheet::new("Removed"));
        assert!(!CellShiftOverlay::capture(&deleted_tab)
            .covers_pending_edits(&host, &deleted_tab.sheets, &deleted_tab.sheets));

        let json = serde_json::to_string(&overlay).unwrap();
        let decoded: CellShiftOverlay = serde_json::from_str(&json).unwrap();
        assert!(decoded.wire_valid());

        // Blank guest joins with cells copied + overlay applied.
        let mut guest = Workbook::new_blank();
        assert!(decoded.reconcile_sheets(&mut guest, false));
        for (k, view) in host.sheets[0].iter_views() {
            guest.sheets[0].set(k.row, k.col, view.to_cell());
        }
        assert!(decoded.apply_to_adopting_sheets(&mut guest));
        assert_eq!(guest.pivots.len(), 1);
        assert_eq!(guest.pivots[0].name, "PivotOverlay1");
        assert_eq!(guest.pivots[0].options.style_theme, PivotStyleTheme::Amber);
        assert_eq!(guest.pivots[0].source_sheet_id, Some(guest.sheets[0].identity));
        assert!(!guest.pivots[0].last_meta.filter_buttons.is_empty());
        assert_eq!(guest.pivots_removed_parts, vec!["xl/pivotTables/pivotTable9.xml"]);
        assert_eq!(guest.pivot_calc_fields, vec![(0, "税额".into(), "=金额*0.13".into())]);

        // Legacy overlay JSON omitting `pivot_models` falls back to `PivotGeometry`.
        let mut legacy = decoded.clone();
        legacy.pivot_models = None;
        legacy.pivots_removed_parts.clear();
        legacy.pivot_calc_fields.clear();
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy_json.contains("pivot_models"));
        let legacy_decoded: CellShiftOverlay = serde_json::from_str(&legacy_json).unwrap();
        assert!(legacy_decoded.wire_valid());
        let mut legacy_guest = make_sales_wb();
        legacy_guest.pivots.push(model.clone());
        legacy_guest.pivots[0].anchor = (9, 9);
        assert!(legacy_decoded.apply_to(&mut legacy_guest));
        assert_eq!(legacy_guest.pivots.len(), 1);
        assert_eq!(legacy_guest.pivots[0].anchor, (0, 4));
    }

    #[test]
    fn m5p2e_1476_invite_and_rejoin_honor_omitted_and_explicit_grids() {
        let mut host = Workbook::new_blank();
        host.sheets.push(Sheet::new_blank("Added"));
        for (legacy, height) in [(true, 18.), (false, 18.), (false, 20.)] {
            for sheet in &mut host.sheets {
                sheet.rows.set_default(height);
            }
            let mut packet = CellShiftOverlay::capture(&host);
            if legacy {
                packet.format_version = 0;
                for sheet in &mut packet.sheets {
                    sheet.layout = OverlayLayout::default();
                }
            }
            let bytes = serde_json::to_vec(&packet).unwrap();
            let decoded: CellShiftOverlay = serde_json::from_slice(&bytes).unwrap();
            assert!(decoded.wire_valid());
            if legacy {
                assert!(decoded.sheets.iter().all(|s| s.layout.is_default()));
            }

            for reconcile in [false, true] {
                let mut guest = Workbook::new_blank();
                if reconcile {
                    assert!(decoded.reconcile_sheets(&mut guest, false));
                }
                decoded.apply_to_adopting_sheets(&mut guest);
                assert_eq!(guest.sheets.len(), 2);
                for sheet in &guest.sheets {
                    assert_eq!(sheet.rows.default_size(), height, "{legacy} {reconcile}");
                    if height == 18. {
                        assert!(!sheet.layout_dirty);
                    }
                }
            }
        }
    }

    #[test]
    fn overlay_reconcile_sheets_preserves_disk_backed_extras_across_insert_rename_and_delete() {
        // Host started from sheet1.xml ("Sales"), renamed it to "销售明细", and inserted a new pivot sheet at index 0.
        let mut host = make_sales_wb();
        host.sheets[0].name = "销售明细".into();
        let new_pivot_sheet = Sheet::new("透视汇总");
        assert!(crate::sheet_ops::insert_sheet(&mut host, 0, new_pivot_sheet));
        let overlay = CellShiftOverlay::capture(&host);
        assert_eq!(overlay.sheet_names(), vec!["透视汇总", "销售明细"]);

        // Disk-backed guest opened the original file before host's edits: [Sales (sheet1.xml, chart, pic, textbox), ExtraOld].
        let mut guest = make_sales_wb();
        let orig_identity = guest.sheets[0].identity;
        guest.sheets[0].charts.push(Chart {
            kind: ChartKind::Column,
            title: "KeepMe".into(),
            part: "xl/charts/chart1.xml".into(),
            ..Chart::default()
        });
        guest.sheets[0].pictures.push(Picture {
            rect: (1, 1, 5, 5),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: None,
            ext: "png".into(),
            name: "Pic1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        guest.sheets[0].textboxes.push(TextBox {
            id: 7,
            from: (0, 0, 0, 0),
            to: (2, 0, 2, 0),
            text: "KeepTextBox".into(),
            ..TextBox::default()
        });
        guest.sheets.push(Sheet::new("ExtraOld"));

        assert!(overlay.reconcile_sheets(&mut guest, true));
        assert_eq!(guest.sheets.len(), 2);
        assert_eq!(guest.sheets[0].name, "透视汇总");
        assert!(guest.sheets[0].source_part.is_none());
        assert!(guest.sheets[0].charts.is_empty());
        assert_eq!(guest.sheets[1].name, "销售明细");
        assert_eq!(guest.sheets[1].identity, orig_identity);
        assert_eq!(guest.sheets[1].source_part.as_deref(), Some("xl/worksheets/sheet1.xml"));
        assert_eq!(guest.sheets[1].charts.len(), 1);
        assert_eq!(guest.sheets[1].pictures.len(), 1);
        assert_eq!(guest.sheets[1].textboxes.len(), 1);
        assert!(overlay.apply_to(&mut guest));

        // Blank reconciliation (`preserve_local_extras = false`) drops stale local extras cleanly.
        let mut blank_guest = make_sales_wb();
        blank_guest.sheets[0].charts.push(Chart::default());
        assert!(overlay.reconcile_sheets(&mut blank_guest, false));
        assert_eq!(blank_guest.sheets.len(), 2);
        assert_eq!(blank_guest.sheets[0].name, "透视汇总");
        assert_eq!(blank_guest.sheets[1].name, "销售明细");
        assert!(blank_guest.sheets[1].charts.is_empty());
        assert!(blank_guest.sheets[1].source_part.is_none());
    }

    #[test]
    fn overlay_propagates_biff8_source_and_row_ops_to_shared_peer_but_not_blank_guest() {
        use crate::model::BiffRowOp;

        let mut host = make_sales_wb();
        host.biff8_source = Some([0xAB; 32]);
        host.biff8_row_ops = vec![
            BiffRowOp::InsertRows { sheet_idx: 0, at: 2, count: 1 },
            BiffRowOp::DeleteRows { sheet_idx: 0, at: 5, count: 2 },
        ];

        let overlay = CellShiftOverlay::capture(&host);
        assert!(overlay.wire_valid());
        assert_eq!(overlay.biff8_source(), Some([0xAB; 32]));
        assert_eq!(overlay.biff8_row_ops(), host.biff8_row_ops);

        let json = serde_json::to_string(&overlay).unwrap();
        let decoded: CellShiftOverlay = serde_json::from_str(&json).unwrap();
        assert!(decoded.wire_valid());

        // Disk-backed shared-file BIFF8 peer adopts authoritative digest + row ops.
        let mut shared_peer = make_sales_wb();
        shared_peer.biff8_source = Some([0x01; 32]);
        shared_peer.biff8_row_ops = vec![BiffRowOp::InsertRows { sheet_idx: 0, at: 99, count: 1 }];
        assert!(decoded.apply_to(&mut shared_peer));
        assert_eq!(shared_peer.biff8_source, Some([0xAB; 32]));
        assert_eq!(shared_peer.biff8_row_ops, host.biff8_row_ops);

        // Blank invite guest (adopting sheets, no local .xls file) must NOT bind biff8_source.
        let mut blank_guest = Workbook::new_blank();
        assert!(decoded.reconcile_sheets(&mut blank_guest, false));
        assert!(decoded.apply_to_adopting_sheets(&mut blank_guest));
        assert!(blank_guest.biff8_source.is_none());
        assert!(blank_guest.biff8_row_ops.is_empty());

        // Non-BIFF8 host omits biff8 fields on the wire and leaves peer untouched.
        let mut xlsx_host = make_sales_wb();
        xlsx_host.biff8_source = None;
        let xlsx_overlay = CellShiftOverlay::capture(&xlsx_host);
        let xlsx_json = serde_json::to_string(&xlsx_overlay).unwrap();
        assert!(!xlsx_json.contains("biff8_source"));
        assert!(!xlsx_json.contains("biff8_row_ops"));

        // Clean identical shared-file BIFF8 overlay MUST be a strict no-op (dirty stays false).
        let mut clean_host = make_sales_wb();
        clean_host.biff8_source = Some([0xCD; 32]);
        clean_host.dirty = false;
        let clean_overlay = CellShiftOverlay::capture(&clean_host);
        assert_eq!(clean_overlay.host_clean(), Some(true));
        let mut clean_peer = clean_host.clone();
        clean_peer.dirty = false;
        assert!(clean_overlay.apply_to(&mut clean_peer));
        assert!(
            !clean_peer.dirty && !clean_peer.sheets[0].styles_dirty && !clean_peer.sheets[0].layout_dirty,
            "clean identical overlay must not spuriously dirty shared peer"
        );

        // Clean late peer joining a CLEAN host on matching D2 with BIFF8 in-memory projections
        // (shifted CF 65537 vs disk 65536, #FFEB9C vs #FFFF99, omitted default row height)
        // must stay clean (`!dirty`, all sheet dirty flags false) under `apply_to_delta(..., true)`.
        let mut proj_host = make_sales_wb();
        proj_host.biff8_source = Some([0xEF; 32]);
        let h_sid = proj_host.styles.intern(CellStyle {
            bold: true,
            fill: Some([0xFF, 0xEB, 0x9C]),
            ..Default::default()
        });
        proj_host.sheets[0].set_style(1, 0, h_sid);
        proj_host.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 65_536, 0)],
            rules: Vec::new(),
            pivot: false,
        });
        proj_host.dirty = false;
        let proj_clean_ov = CellShiftOverlay::capture(&proj_host);
        assert_eq!(proj_clean_ov.host_clean(), Some(true));

        let mut late_peer_c = make_sales_wb();
        late_peer_c.biff8_source = Some([0xEF; 32]);
        let p_sid = late_peer_c.styles.intern(CellStyle {
            bold: true,
            fill: Some([0xFF, 0xFF, 0x99]),
            ..Default::default()
        });
        late_peer_c.sheets[0].set_style(1, 0, p_sid);
        late_peer_c.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 65_535, 0)],
            rules: Vec::new(),
            pivot: false,
        });
        late_peer_c.sheets[0].rows.set(8, 19.0);
        late_peer_c.dirty = false;
        assert!(proj_clean_ov.apply_to(&mut late_peer_c));
        assert!(
            !late_peer_c.dirty
                && !late_peer_c.sheets[0].cf_dirty
                && !late_peer_c.sheets[0].styles_dirty
                && !late_peer_c.sheets[0].layout_dirty,
            "clean late peer joining clean host on matching D2 must remain clean"
        );

        // When host IS dirty (`host_clean == Some(false)`), late peer MUST stay dirty for failover!
        proj_host.dirty = true;
        let proj_dirty_ov = CellShiftOverlay::capture(&proj_host);
        assert_eq!(proj_dirty_ov.host_clean(), Some(false));
        let mut late_peer_d = make_sales_wb();
        late_peer_d.biff8_source = Some([0xEF; 32]);
        late_peer_d.dirty = false;
        assert!(proj_dirty_ov.apply_to(&mut late_peer_d));
        assert!(
            late_peer_d.dirty && late_peer_d.sheets[0].cf_dirty && late_peer_d.sheets[0].styles_dirty,
            "late peer joining dirty host must mark workbook and metadata dirty for failover"
        );

        // Invalid biff8_row_ops without biff8_source or out-of-bounds sheet index is rejected.
        let mut bad = decoded.clone();
        bad.biff8_source = None;
        assert!(!bad.wire_valid());
        let mut bad_sheet = decoded;
        bad_sheet.biff8_row_ops = vec![BiffRowOp::InsertRows { sheet_idx: 9, at: 0, count: 1 }];
        assert!(!bad_sheet.wire_valid());
    }

    #[test]
    fn overlay_gen5_canvas_objects_full_convergence_clean_join_and_skipped_picture_guard() {
        use crate::charts::{Chart, ChartKind, Series};
        use crate::pic::Picture;
        use crate::textbox::{ShapeKind, TextBox};

        let sample_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        // 1. Clean shared-file join with matching shape, chart, and disk-backed picture (`data: None`)
        //    MUST be a strict no-op with zero dirty flags!
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared_canvas.xlsx");
        let mut clean_host = make_sales_wb();
        clean_host.sheets[0].textboxes.push(TextBox {
            id: 2,
            name: "SharedShape".into(),
            kind: ShapeKind::Diamond,
            text: "Clean".into(),
            ..TextBox::default()
        });
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "SharedChart".into(),
            anchor: (0, 3, 8, 9),
            content_dirty: true,
            ..Chart::default()
        };
        ch.series.push(Series {
            name_ref: "Sales!$B$1".into(),
            cat_ref: "Sales!$A$2:$A$3".into(),
            val_ref: "Sales!$B$2:$B$3".into(),
            ..Series::default()
        });
        clean_host.sheets[0].charts.push(ch);
        clean_host.sheets[0].pictures.push(Picture {
            rect: (10, 0, 14, 3),
            off: [0; 4],
            part: crate::pic_write::memory_part(&sample_png, "png"),
            data: Some(std::sync::Arc::new(sample_png.clone())),
            ext: "png".into(),
            name: "SharedPic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        crate::xlsx::save_atomic(&path, &clean_host).unwrap();
        let loaded_host = crate::xlsx::load(&path).unwrap();
        let mut loaded_guest = crate::xlsx::load(&path).unwrap();
        assert!(!loaded_host.dirty && !loaded_guest.dirty);
        assert!(loaded_guest.sheets[0].pictures[0].data.is_none());

        let clean_ov = CellShiftOverlay::capture(&loaded_host);
        assert!(clean_ov.wire_valid());
        assert!(clean_ov.has_canvas_objects);
        assert!(clean_ov.apply_to(&mut loaded_guest));
        assert!(
            !loaded_guest.dirty
                && !loaded_guest.sheets[0].textboxes_dirty
                && !loaded_guest.sheets[0].charts_dirty
                && !loaded_guest.sheets[0].pictures_dirty,
            "clean shared-file Gen 5 overlay must leave guest completely clean"
        );
        assert!(
            loaded_guest.sheets[0].pictures[0].data.is_none(),
            "disk-backed picture must stay lazy on clean join"
        );

        // 2. Host adds a second in-memory picture + an oversized (>8 MiB) picture + a new chart
        //    + a deleted_charts tombstone + a shape edit; test BOTH blank invite guest & disk-backed peer!
        let mut dirty_host = loaded_host.clone();
        dirty_host.sheets[0].textboxes[0].text = "Edited".into();
        dirty_host.sheets[0].charts.push(Chart {
            kind: ChartKind::Pie,
            title: "NewChart".into(),
            anchor: (12, 4, 20, 10),
            content_dirty: true,
            ..Chart::default()
        });
        dirty_host.sheets[0]
            .deleted_charts
            .push(("xl/drawings/drawing1.xml".into(), "xl/charts/chart99.xml".into()));
        dirty_host.sheets[0].pictures.push(Picture {
            rect: (15, 0, 18, 2),
            off: [0; 4],
            part: "xl/media/new_inline.png".into(),
            data: Some(std::sync::Arc::new(sample_png.clone())),
            ext: "png".into(),
            name: "InlinePic".into(),
            rot_deg: 30.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        dirty_host.sheets[0].pictures.push(Picture {
            rect: (20, 0, 24, 2),
            off: [0; 4],
            part: "xl/media/huge_skipped.png".into(),
            data: Some(std::sync::Arc::new(vec![0xFF; MAX_OVERLAY_PICTURE_BYTES + 1])),
            ext: "png".into(),
            name: "TooBig".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });

        let dirty_ov = CellShiftOverlay::capture(&dirty_host);
        assert!(dirty_ov.wire_valid());
        assert_eq!(dirty_ov.skipped_pictures(), 1);
        let wire = serde_json::to_string(&dirty_ov).unwrap();
        let decoded: CellShiftOverlay = serde_json::from_str(&wire).unwrap();
        assert!(decoded.wire_valid());

        // 2a. Blank invite guest (`adopt_sheets = true`): receives shape, both charts, deleted_charts,
        //     and the 2 normal pictures with `data: Some(...)`, while OMITTING the skipped >8 MiB picture!
        let mut blank_guest = Workbook::new_blank();
        assert!(decoded.reconcile_sheets(&mut blank_guest, false));
        for (k, v) in dirty_host.sheets[0].iter_views() {
            blank_guest.sheets[0].set(k.row, k.col, v.to_cell());
        }
        assert!(decoded.apply_to_adopting_sheets(&mut blank_guest));
        assert_eq!(blank_guest.sheets[0].textboxes.len(), 1);
        assert_eq!(blank_guest.sheets[0].textboxes[0].text, "Edited");
        assert_eq!(blank_guest.sheets[0].charts.len(), 2);
        assert_eq!(blank_guest.sheets[0].charts[1].title, "NewChart");
        assert_eq!(
            blank_guest.sheets[0].deleted_charts,
            vec![("xl/drawings/drawing1.xml".into(), "xl/charts/chart99.xml".into())]
        );
        assert_eq!(
            blank_guest.sheets[0].pictures.len(),
            2,
            "skipped >8 MiB picture must NOT be installed with data: None on blank invite guest"
        );
        assert!(blank_guest.sheets[0].pictures.iter().all(|p| p.data.is_some()));

        // 2b. Disk-backed shared-file late peer (`adopt_sheets = false`, `path = Some(...)`):
        //     keeps local disk picture lazy (`data: None`), attaches inline bytes for new picture,
        //     and converges shape + new chart + deleted_charts!
        let mut late_disk_guest = crate::xlsx::load(&path).unwrap();
        assert!(decoded.apply_to(&mut late_disk_guest));
        assert_eq!(late_disk_guest.sheets[0].textboxes[0].text, "Edited");
        assert_eq!(late_disk_guest.sheets[0].charts.len(), 2);
        assert_eq!(late_disk_guest.sheets[0].charts[1].title, "NewChart");
        assert_eq!(
            late_disk_guest.sheets[0].deleted_charts,
            vec![("xl/drawings/drawing1.xml".into(), "xl/charts/chart99.xml".into())]
        );
        assert_eq!(
            late_disk_guest.sheets[0].pictures.len(),
            2,
            "disk-backed late peer must NOT install phantom data: None for host-skipped >8 MiB picture not on local disk"
        );
        assert!(late_disk_guest.sheets[0].pictures[0].data.is_none());
        assert!(late_disk_guest.sheets[0].pictures[1].data.is_some());
        // Failover save from disk-backed late peer must succeed and pass package verification!
        let failover_path = dir.path().join("late_disk_failover.xlsx");
        std::fs::copy(&path, &failover_path).unwrap();
        late_disk_guest.path = Some(failover_path.clone());
        crate::xlsx::save_atomic(&failover_path, &late_disk_guest).unwrap();
        crate::xlsx::verify_saved_package(&failover_path).unwrap();
        let reloaded_failover = crate::xlsx::load(&failover_path).unwrap();
        assert_eq!(reloaded_failover.sheets[0].pictures.len(), 2);
        assert_eq!(reloaded_failover.sheets[0].charts.len(), 2);
        assert_eq!(reloaded_failover.sheets[0].textboxes.len(), 1);

        // 3. Legacy Gen 4 overlay (`has_canvas_objects == false`) falls back cleanly without erasing local objects.
        let mut legacy = decoded;
        legacy.has_canvas_objects = false;
        for s in &mut legacy.sheets {
            s.textboxes = None;
            s.charts = None;
            s.deleted_charts.clear();
            s.picture_metas = None;
        }
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy_json.contains("has_canvas_objects"));
        let legacy_decoded: CellShiftOverlay = serde_json::from_str(&legacy_json).unwrap();
        assert!(legacy_decoded.wire_valid());
        let mut gen4_guest = crate::xlsx::load(&path).unwrap();
        assert!(legacy_decoded.apply_to(&mut gen4_guest));
        assert_eq!(gen4_guest.sheets[0].charts.len(), 1);
        assert_eq!(gen4_guest.sheets[0].textboxes.len(), 1);
    }

    #[test]
    fn invite_guest_save_as_persists_remote_host_charts_pictures_and_shapes() {
        use crate::charts::{Chart, ChartKind, Series};
        use crate::pic::Picture;
        use crate::textbox::{ShapeKind, TextBox};

        let sample_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        // 1. Host saves a real `.xlsx` with a persisted chart (`part != ""`), picture, and shape.
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("host_orig.xlsx");
        let mut host = make_sales_wb();
        host.sheets[0].textboxes.push(TextBox {
            id: 2,
            name: "HostShape".into(),
            kind: ShapeKind::RoundedRect,
            text: "来自宿主".into(),
            ..TextBox::default()
        });
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "宿主已落盘图表".into(),
            anchor: (0, 3, 10, 9),
            rotation: 900_000, // 15 deg
            content_dirty: true,
            ..Chart::default()
        };
        ch.series.push(Series {
            name_ref: "Sales!$B$1".into(),
            cat_ref: "Sales!$A$2:$A$3".into(),
            val_ref: "Sales!$B$2:$B$3".into(),
            ..Series::default()
        });
        host.sheets[0].charts.push(ch);
        host.sheets[0].pictures.push(Picture {
            rect: (12, 0, 16, 3),
            off: [0; 4],
            part: crate::pic_write::memory_part(&sample_png, "png"),
            data: Some(std::sync::Arc::new(sample_png.clone())),
            ext: "png".into(),
            name: "HostPic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        crate::xlsx::save_atomic(&host_path, &host).unwrap();
        let mut loaded_host = crate::xlsx::load(&host_path).unwrap();
        assert!(!loaded_host.sheets[0].charts[0].part.is_empty());
        // Also simulate an unexportable `is_chartex` sharing the same remote drawing path so
        // `fresh_base` layout write proves it ignores non-inserted chartEx without erroring.
        let shared_drawing = loaded_host.sheets[0].charts[0].drawing.clone();
        loaded_host.sheets[0].charts.push(Chart {
            kind: ChartKind::Waterfall,
            title: "RemoteEx".into(),
            part: "xl/charts/chartEx1.xml".into(),
            drawing: shared_drawing,
            is_chartex: true,
            ..Chart::default()
        });

        // 2. Blank invite-code guest (`wb.path == None`) joins via CellShiftOverlay.
        let ov = CellShiftOverlay::capture(&loaded_host);
        assert!(ov.wire_valid());
        let mut invite_guest = Workbook::new_blank();
        assert!(ov.reconcile_sheets(&mut invite_guest, false));
        for (k, v) in loaded_host.sheets[0].iter_views() {
            invite_guest.sheets[0].set(k.row, k.col, v.to_cell());
        }
        assert!(ov.apply_to_adopting_sheets(&mut invite_guest));
        assert!(invite_guest.path.is_none());
        assert_eq!(invite_guest.sheets[0].charts.len(), 2);
        assert!(!invite_guest.sheets[0].charts[0].part.is_empty());

        // 3. Invite guest Save As (`fresh_base == true`) to a brand-new `.xlsx` path!
        let copy_path = dir.path().join("invite_guest_copy.xlsx");
        let receipt = crate::xlsx::save_atomic_with_receipt(&copy_path, &invite_guest).unwrap();
        receipt.adopt_document(&mut invite_guest, &copy_path, true);
        crate::xlsx::verify_saved_package(&copy_path).unwrap();

        // 4. Reload the saved copy and confirm the remote-persisted chart, picture, and shape survived!
        let reloaded = crate::xlsx::load(&copy_path).unwrap();
        assert_eq!(reloaded.sheets[0].textboxes.len(), 1);
        assert_eq!(reloaded.sheets[0].textboxes[0].text, "来自宿主");
        assert_eq!(reloaded.sheets[0].pictures.len(), 1);
        assert_eq!(
            reloaded.read_picture_bytes(&reloaded.sheets[0].pictures[0]),
            Some(sample_png)
        );
        assert_eq!(
            reloaded.sheets[0].charts.len(),
            1,
            "invite guest Save As must persist remote-part regular charts into fresh .xlsx"
        );
        assert_eq!(reloaded.sheets[0].charts[0].title, "宿主已落盘图表");
        assert_eq!(reloaded.sheets[0].charts[0].anchor, (0, 3, 10, 9));
        assert_eq!(reloaded.sheets[0].charts[0].rotation, 900_000);
    }

    #[test]
    fn overlay_preserves_sheet_filter_and_in_place_advanced_hidden_rows() {
        let mut host = Workbook::new_blank();
        {
            let sh = &mut host.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(50.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(90.0), formula: None });
            sh.hidden_rows_user.insert(7);
            let mut f = Filter::new(0, 0, 3, 0);
            f.criteria.insert(0, Criterion::new(crate::sort_filter::CmpOp::Gt, "20"));
            sh.set_ordinary_filter(Some(f));
            sh.hidden_rows = sh.filtered_rows(&host.styles, host.date_system);
        }

        // 1. Late-join peer receives ordinary filter + hidden rows + manual row separation.
        let ov_active = CellShiftOverlay::capture(&host);
        assert_eq!(ov_active.format_version(), CURRENT_OVERLAY_FORMAT_VERSION);
        assert_eq!(CURRENT_OVERLAY_FORMAT_VERSION, 1);
        assert!(ov_active.wire_valid());
        let mut guest = Workbook::new_blank();
        assert!(ov_active.apply_to(&mut guest));
        assert_eq!(guest.sheets[0].ordinary_filter(), host.sheets[0].ordinary_filter());
        assert_eq!(guest.sheets[0].hidden_rows, host.sheets[0].hidden_rows);
        assert!(guest.sheets[0].hidden_rows_user.contains(&7));
        assert!(guest.sheets[0].filter_dirty);

        // 2. Host disables ordinary filter and runs in-place Advanced Filter hiding rows 1 & 2.
        host.sheets[0].set_ordinary_filter(None);
        host.sheets[0].hidden_rows = HiddenIndices::from_intervals([(1, 2)]);
        let ov_adv = CellShiftOverlay::capture(&host);
        assert!(ov_adv.wire_valid());
        guest.sheets[0].filter_dirty = false;
        assert!(ov_adv.apply_to(&mut guest));
        assert!(guest.sheets[0].ordinary_filter().is_none(), "disabled filter must clear on reconnect");
        assert_eq!(guest.sheets[0].hidden_rows.intervals(), &[(1, 2)]);
        assert!(guest.sheets[0].hidden_rows_user.contains(&7));
        assert!(guest.sheets[0].filter_dirty, "in-place advanced hidden_rows update must mark filter_dirty");
    }

    #[test]
    fn gen9_lightweight_media_manifest_handles_1024_pics_over_24mb_dispimg_and_save_guard() {
        use crate::cell_images::CellImage;
        use crate::pic::{MediaDigest, Picture};
        use std::sync::Arc;

        // 1. Build a host workbook with 1024 pictures totaling >24 MiB (e.g. 1024 x 32 KiB = 32 MiB)
        //    plus 2 WPS DISPIMG cell images (sharing one blob to verify dedup).
        let mut host = make_sales_wb();
        let mut unique_blobs: Vec<(String, Arc<Vec<u8>>, MediaDigest)> = Vec::new();
        for i in 0..1024usize {
            let mut blob = vec![0u8; 32 * 1024];
            blob[0..8].copy_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
            blob[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            let arc = Arc::new(blob);
            let digest = MediaDigest::of_bytes(&arc);
            let part = format!("xl/media/swatch_{i}.png");
            host.sheets[0].pictures.push(Picture {
                rect: (i as u32, 0, i as u32 + 1, 1),
                off: [0; 4],
                part: part.clone(),
                data: Some(arc.clone()),
                ext: "png".into(),
                name: format!("Swatch {i}"),
                rot_deg: 0.0,
                crop: [0.0; 4],
                ..Default::default()
            });
            unique_blobs.push((part, arc, digest));
        }
        let sample_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let cell_img_arc = Arc::new(sample_png.clone());
        let cell_img = CellImage {
            data: cell_img_arc.clone(),
            ext: "png".into(),
            alt: "Logo".into(),
            width: 32,
            height: 32,
        };
        host.cell_images.insert("ID_SWATCH_1".into(), cell_img.clone());
        host.cell_image_catalog.insert("ID_SWATCH_1".into());
        host.cell_images.insert("ID_SWATCH_2".into(), cell_img.clone());
        host.cell_image_catalog.insert("ID_SWATCH_2".into());

        // Gen 9 lightweight capture carries ZERO inline Base64 bytes and skips 0 pictures!
        let ov = CellShiftOverlay::capture_for_media_channel(&host);
        assert!(ov.wire_valid());
        assert!(ov.uses_media_channel());
        assert_eq!(ov.skipped_pictures(), 0);
        assert!(!ov.has_unresolved_media_manifest());
        assert!(ov.has_cell_images());
        assert!(ov.cell_images.is_none(), "Gen 9 overlay must omit inline Base64 cell_images");
        assert!(ov.sheets[0].picture_assets.is_empty(), "Gen 9 overlay must omit inline Base64 picture_assets");
        assert_eq!(ov.picture_media_manifest().unwrap().len(), 1024);
        assert_eq!(ov.cell_image_metas().unwrap().len(), 2);
        assert!(ov.check_legacy_v190_compatibility().is_err());

        let wire = serde_json::to_string(&ov).unwrap();
        assert!(
            wire.len() < 1024 * 1024,
            "1024-picture Gen 9 overlay JSON must stay lightweight (<1 MiB), got {} bytes",
            wire.len()
        );
        let decoded: CellShiftOverlay = serde_json::from_str(&wire).unwrap();
        assert!(decoded.wire_valid());

        // 2. Blank invite guest adopts all 1024 picture metas with data: None (no drop!),
        //    save_atomic MUST fail closed until hydrated, and passes verify_saved_package once hydrated.
        let mut guest = Workbook::new_blank();
        assert!(decoded.reconcile_sheets(&mut guest, false));
        assert!(decoded.apply_to_adopting_sheets(&mut guest));
        assert_eq!(guest.sheets[0].pictures.len(), 1024);
        assert!(guest.sheets[0].pictures.iter().all(|p| p.data.is_none()));
        assert!(guest.cell_images.is_empty(), "blank guest leaves DISPIMG absent until hydrated");
        assert_eq!(guest.unhydrated_picture_parts().len(), 1024);

        let dir = tempfile::tempdir().unwrap();
        let bad_save = dir.path().join("incomplete_guest.xlsx");
        assert!(
            crate::xlsx::save_atomic(&bad_save, &guest).is_err(),
            "pic_write::apply must refuse saving unhydrated remote pictures with missing parts"
        );

        // Hydrate first picture and DISPIMG assets via M6-clean Workbook helpers
        assert_eq!(
            guest.hydrate_picture_parts(&[unique_blobs[0].0.clone()], unique_blobs[0].1.clone()),
            1
        );
        for meta in decoded.cell_image_metas().unwrap() {
            assert!(guest.hydrate_cell_image(
                meta.id.clone(),
                meta.to_cell_image(cell_img_arc.clone()),
            ));
        }
        assert_eq!(guest.cell_images.len(), 2);

        // Reconnect applying the same overlay must preserve already-hydrated picture & DISPIMG bytes
        let _ = decoded.apply_to_adopting_sheets(&mut guest);
        assert!(guest.sheets[0].pictures[0].data.is_some());
        assert_eq!(guest.cell_images.len(), 2);

        // Strip remaining 1023 unhydrated remote pictures (forced failover path) & save cleanly
        assert_eq!(guest.strip_unhydrated_remote_pictures(), 1023);
        assert_eq!(guest.sheets[0].pictures.len(), 1);
        assert!(guest.unhydrated_picture_parts().is_empty());
        // Replace picture 0 with valid 1x1 PNG bytes so reloaded workbook passes full package verification
        assert_eq!(
            guest.hydrate_picture_parts(&[unique_blobs[0].0.clone()], cell_img_arc.clone()),
            1
        );
        let ok_save = dir.path().join("hydrated_guest.xlsx");
        crate::xlsx::save_atomic(&ok_save, &guest).unwrap();
        crate::xlsx::verify_saved_package(&ok_save).unwrap();
        let reloaded = crate::xlsx::load(&ok_save).unwrap();
        assert_eq!(reloaded.sheets[0].pictures.len(), 1);
        assert_eq!(reloaded.read_picture_bytes(&reloaded.sheets[0].pictures[0]), Some(sample_png));
        assert_eq!(reloaded.cell_images.len(), 2);
    }

    #[test]
    fn gen9_deferred_overlay_shared_drive_zero_dirty_and_hydrate_manifest_flow() {
        use crate::pic::{MediaDigest, Picture};
        use std::sync::Arc;

        let sample_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dir = tempfile::tempdir().unwrap();
        let shared_path = dir.path().join("shared_drive.xlsx");
        let mut book = make_sales_wb();
        let part = crate::pic_write::memory_part(&sample_png, "png");
        book.sheets[0].pictures.push(Picture {
            rect: (1, 1, 4, 3),
            off: [0; 4],
            part: part.clone(),
            data: Some(Arc::new(sample_png.clone())),
            ext: "png".into(),
            name: "DiskPic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        book.sheets[0].pictures_dirty = true;
        crate::xlsx::save_atomic(&shared_path, &book).unwrap();

        let host = crate::xlsx::load(&shared_path).unwrap();
        let mut shared_guest = crate::xlsx::load(&shared_path).unwrap();
        assert!(!host.dirty && !shared_guest.dirty);

        // 1. UI-safe zero-disk-I/O capture before background indexing leaves manifest unresolved,
        //    then background worker calls hydrate_media_manifest with single-open batch digests.
        let empty = std::collections::BTreeMap::new();
        let mut deferred = CellShiftOverlay::capture_deferred_media(&host, &empty);
        assert!(deferred.uses_media_channel());
        assert!(deferred.has_unresolved_media_manifest());
        let digests = host.index_picture_media_digests();
        assert_eq!(digests.get(&part), Some(&MediaDigest::of_bytes(&sample_png)));
        deferred.hydrate_media_manifest(&digests, true);
        assert!(!deferred.has_unresolved_media_manifest());
        assert_eq!(deferred.skipped_pictures(), 0);
        assert!(deferred.wire_valid());
        let entry = &deferred.picture_media_manifest().unwrap()[0];
        assert_eq!(entry.part, part);
        assert!(!entry.in_memory, "disk-backed host part must advertise in_memory=false");

        // 2. Clean shared-drive peer stays completely clean & lazy with 0 unhydrated parts!
        assert!(deferred.apply_to(&mut shared_guest));
        assert!(!shared_guest.dirty && !shared_guest.sheets[0].pictures_dirty);
        assert!(shared_guest.sheets[0].pictures[0].data.is_none());
        assert!(shared_guest.unhydrated_picture_parts().is_empty());

        // 3. Host inserts a brand-new in-memory picture; shared-drive peer installs it for media pull.
        let mut host_edited = host.clone();
        let mut new_png = sample_png.clone();
        new_png.extend_from_slice(b"new");
        let new_part = crate::pic_write::memory_part(&new_png, "png");
        host_edited.sheets[0].pictures.push(Picture {
            rect: (6, 1, 9, 3),
            off: [0; 4],
            part: new_part.clone(),
            data: Some(Arc::new(new_png.clone())),
            ext: "png".into(),
            name: "NewRemotePic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        let ov2 = CellShiftOverlay::capture_for_media_channel(&host_edited);
        assert!(ov2.wire_valid());
        assert!(ov2
            .picture_media_manifest()
            .unwrap()
            .iter()
            .any(|e| e.part == new_part && e.in_memory));
        assert!(ov2.apply_to(&mut shared_guest));
        assert_eq!(shared_guest.sheets[0].pictures.len(), 2);
        assert_eq!(shared_guest.unhydrated_picture_parts(), vec![new_part.clone()]);
        assert_eq!(
            shared_guest.hydrate_picture_parts(&[new_part], Arc::new(new_png)),
            1
        );
        assert!(shared_guest.unhydrated_picture_parts().is_empty());
    }

    #[test]
    fn gen9_manifest_finalization_is_idempotent_and_never_resurrects_oversized_in_memory_part() {
        use crate::pic::{MediaDigest, Picture};
        use std::sync::Arc;

        // 1. Finalized missing/unreadable disk parts clear `has_unresolved_media_manifest()`
        //    and calling `hydrate_media_manifest(..., true)` again does not double-count skips.
        let mut missing_host = make_sales_wb();
        missing_host.sheets[0].pictures.push(Picture {
            rect: (0, 0, 2, 2),
            off: [0; 4],
            part: "xl/media/missing_on_disk.png".into(),
            data: None,
            ext: "png".into(),
            name: "Missing1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        missing_host.sheets[0].pictures.push(Picture {
            rect: (3, 0, 5, 2),
            off: [0; 4],
            part: "xl/media/missing_on_disk.png".into(),
            data: None,
            ext: "png".into(),
            name: "Missing2".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });

        let finalized = CellShiftOverlay::capture_for_media_channel(&missing_host);
        assert!(!finalized.has_unresolved_media_manifest());
        assert_eq!(finalized.skipped_pictures(), 2);

        let empty = std::collections::BTreeMap::new();
        let mut deferred = CellShiftOverlay::capture_deferred_media(&missing_host, &empty);
        assert!(deferred.has_unresolved_media_manifest());
        assert_eq!(deferred.skipped_pictures(), 0);
        // Non-finalizing hydration with empty map keeps unresolved intact and skipped == 0.
        deferred.hydrate_media_manifest(&empty, false);
        assert!(deferred.has_unresolved_media_manifest());
        assert_eq!(deferred.skipped_pictures(), 0);
        // Finalizing hydration clears unresolved and counts both occurrences once.
        deferred.hydrate_media_manifest(&empty, true);
        assert!(!deferred.has_unresolved_media_manifest());
        assert_eq!(deferred.skipped_pictures(), 2);
        // Second finalizing call is a strict no-op (no double-counting).
        deferred.hydrate_media_manifest(&empty, true);
        assert!(!deferred.has_unresolved_media_manifest());
        assert_eq!(deferred.skipped_pictures(), 2);

        // 2. Oversized (>64 MiB) in-memory picture sharing a disk part name must NOT be resurrected
        //    from a stale disk digest when `hydrate_media_manifest` runs later.
        let mut huge_host = make_sales_wb();
        let shared_part = "xl/media/replaced_huge.png".to_string();
        huge_host.sheets[0].pictures.push(Picture {
            rect: (0, 0, 2, 2),
            off: [0; 4],
            part: shared_part.clone(),
            data: Some(Arc::new(vec![0x77; crate::sync::MAX_MEDIA_ASSET_BYTES as usize + 1])),
            ext: "png".into(),
            name: "HugeMem".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        let mut deferred_huge = CellShiftOverlay::capture_deferred_media(&huge_host, &empty);
        assert!(!deferred_huge.has_unresolved_media_manifest());
        assert_eq!(deferred_huge.skipped_pictures(), 1);
        assert!(deferred_huge.picture_media_manifest().unwrap().is_empty());

        let mut stale_disk_digests = std::collections::BTreeMap::new();
        stale_disk_digests.insert(shared_part, MediaDigest::of_bytes(b"stale-disk-bytes"));
        deferred_huge.hydrate_media_manifest(&stale_disk_digests, true);
        assert!(
            deferred_huge.picture_media_manifest().unwrap().is_empty(),
            "stale disk digest must never resurrect an oversized in-memory picture"
        );
        assert_eq!(deferred_huge.skipped_pictures(), 1);
    }

    #[test]
    fn overlay_propagates_ooxml_source_only_for_eligible_workbooks() {
        let dir = tempfile::tempdir().unwrap();
        let plain_path = dir.path().join("plain.xlsx");
        let enc_path = dir.path().join("enc.xlsx");

        let mut base = Workbook::new_blank();
        base.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        crate::xlsx::save_atomic(&plain_path, &base).unwrap();
        let mut plain_wb = crate::xlsx::load(&plain_path).unwrap();
        let plain_digest = plain_wb.package_digest_for_current_path().unwrap();

        let plain_ov = CellShiftOverlay::capture(&plain_wb);
        assert!(plain_ov.wire_valid());
        assert_eq!(plain_ov.ooxml_source(), Some(plain_digest));
        let json = serde_json::to_string(&plain_ov).unwrap();
        let decoded: CellShiftOverlay = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.ooxml_source(), Some(plain_digest));

        // Encrypted OOXML workbook also advertises its on-disk digest.
        let mut enc_init = base.clone();
        enc_init.encryption = Some(crate::crypto::EncryptionSettings::new("pw-overlay"));
        crate::xlsx::save_atomic(&enc_path, &enc_init).unwrap();
        let enc_wb = crate::xlsx::load_with_password(&enc_path, "pw-overlay").unwrap();
        let enc_digest = enc_wb.package_digest_for_current_path().unwrap();
        let enc_ov = CellShiftOverlay::capture(&enc_wb);
        assert!(enc_ov.wire_valid());
        assert_eq!(enc_ov.ooxml_source(), Some(enc_digest));

        // Blank, BIFF8, signed, and load_incomplete workbooks omit ooxml_source.
        let blank_ov = CellShiftOverlay::capture(&Workbook::new_blank());
        assert!(blank_ov.ooxml_source().is_none());
        assert!(!serde_json::to_string(&blank_ov).unwrap().contains("ooxml_source"));

        let mut signed_wb = plain_wb.clone();
        signed_wb.document_signature_source = Some([0x11; 32]);
        assert!(CellShiftOverlay::capture(&signed_wb).ooxml_source().is_none());

        let mut incomplete_wb = plain_wb.clone();
        incomplete_wb.load_incomplete = true;
        assert!(CellShiftOverlay::capture(&incomplete_wb).ooxml_source().is_none());

        // Malformed overlay claiming both BIFF8 and OOXML sources fails wire validation.
        let mut conflicting = plain_ov.clone();
        conflicting.biff8_source = Some([0x22; 32]);
        assert!(!conflicting.wire_valid());

        // Dirty host (`host_clean == Some(false)`) marks a clean `!adopt_sheets` shared peer dirty
        // even when overlay metadata has zero differences (cell-only edits on host).
        plain_wb.dirty = true;
        let dirty_ov = CellShiftOverlay::capture(&plain_wb);
        assert_eq!(dirty_ov.host_clean(), Some(false));
        let mut clean_peer = crate::xlsx::load(&plain_path).unwrap();
        assert!(!clean_peer.dirty);
        assert!(dirty_ov.apply_to(&mut clean_peer));
        assert!(
            clean_peer.dirty,
            "clean shared peer joining dirty host must become dirty for failover"
        );
    }

    #[test]
    fn overlay_propagates_ooxml_source_for_plain_xls_office_and_xlsb() {
        let dir = tempfile::tempdir().unwrap();

        // 1) Plain `.xls` (`!ooxml_template` in package_revision).
        let xls_path = dir.path().join("plain_overlay.xls");
        let mut base = Workbook::new_blank();
        base.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        crate::xlsx::save_atomic(&xls_path, &base).unwrap();
        let xls_wb = crate::xlsx::load(&xls_path).unwrap();
        let xls_digest = xls_wb.shared_disk_digest_for_current_path().unwrap();
        let xls_ov = CellShiftOverlay::capture(&xls_wb);
        assert!(xls_ov.wire_valid());
        assert_eq!(xls_ov.ooxml_source(), Some(xls_digest));

        // 2) `office_source` (e.g. lazy_simple_biff `.xls` / `.et`).
        let mut office_wb = xls_wb.clone();
        office_wb.package_revision.set(None);
        office_wb.office_source = Some(std::sync::Arc::new(
            crate::office_compat::Source::lazy_simple_biff([0x5A; 32], xls_path.clone()),
        ));
        let office_ov = CellShiftOverlay::capture(&office_wb);
        assert!(office_ov.wire_valid());
        assert_eq!(office_ov.ooxml_source(), Some([0x5A; 32]));

        // 3) `.xlsb` (`xlsb_source` with `load_incomplete == true`).
        let mut xlsb_wb = Workbook::new_blank();
        xlsb_wb.path = Some(dir.path().join("real.xlsb"));
        xlsb_wb.xlsb_source = Some([0x6B; 32]);
        xlsb_wb.load_incomplete = true;
        let xlsb_ov = CellShiftOverlay::capture(&xlsb_wb);
        assert!(xlsb_ov.wire_valid());
        assert_eq!(xlsb_ov.ooxml_source(), Some([0x6B; 32]));

        // 4) BIFF8 (`biff8_source`) keeps `biff8_source` and omits `ooxml_source`.
        let mut biff_wb = Workbook::new_blank();
        biff_wb.path = Some(xls_path);
        biff_wb.biff8_source = Some([0x7C; 32]);
        let biff_ov = CellShiftOverlay::capture(&biff_wb);
        assert!(biff_ov.wire_valid());
        assert_eq!(biff_ov.biff8_source(), Some([0x7C; 32]));
        assert!(biff_ov.ooxml_source().is_none());
    }
}

#[cfg(test)]
mod takeover_tests {
    use super::*;
    use crate::xlinks::ExternalBook;

    #[test]
    fn m4_478_735_compare_both_baselines_without_link_cache_or_personal_zoom() {
        let mut saved = Workbook::new_blank();
        for (i, name) in ["one.xlsx", "two.xlsx"].into_iter().enumerate() {
            saved.links.push(ExternalBook {
                index: i + 1, target: name.into(), sheets: vec!["Sheet1".into()],
                ..Default::default()
            });
        }
        let mut confirmed = saved.clone();
        confirmed.links[1].target = "changed.xlsx".into();
        confirmed.calc_manual = true;
        let covers = |local: &Workbook, host: &Workbook, prior: &Workbook| {
            CellShiftOverlay::capture(host).covers_pending_edits_since(
                local, &host.sheets, &prior.sheets, Some(&TakeoverSettings::capture(prior)),
            )
        };
        assert!(!covers(&confirmed, &saved, &saved));
        assert!(covers(&saved, &confirmed, &saved));
        assert!(!covers(&saved, &confirmed, &confirmed));
        let mut local = saved.clone();
        local.links[0].cache.insert((0, 0, 0), crate::Value::Number(42.0));
        local.sheets[0].zoom_scale = 150;
        assert!(covers(&local, &saved, &saved));
        local.links.swap(0, 1);
        assert!(!covers(&local, &saved, &saved));
        local.links.swap(0, 1);
        local.links[1].abs = Some("file:///C:/other/two.xlsx".into());
        assert!(!covers(&local, &saved, &saved));
        local.links[1].abs = None;
        local.precision_as_displayed = true;
        assert!(!covers(&local, &saved, &saved));
    }

    #[test]
    fn m5p3d2_693_takeover_covers_unsaved_charts_and_rejects_drift_or_unverified_parts() {
        let saved = Workbook::new_blank();
        let mut host = saved.clone();
        host.sheets[0].set(0, 0, Cell { value: crate::Value::text("Region"), formula: None });
        host.sheets[0].set(0, 1, Cell { value: crate::Value::text("Amt"), formula: None });
        host.sheets[0].set(1, 0, Cell { value: crate::Value::text("East"), formula: None });
        host.sheets[0].set(1, 1, Cell { value: crate::Value::Number(100.0), formula: None });
        let ch = crate::chart_engine::build_smart_chart(
            &host.sheets[0],
            &host.sheets[0].name,
            (0, 0, 1, 1),
            "UnsavedChart",
            crate::charts::ChartKind::Column,
            false,
            Some(&host.styles),
            host.date_system,
        );
        host.sheets[0].charts.push(ch);
        host.sheets[0].charts_dirty = true;

        let local = host.clone();
        let covers = |local: &Workbook, host: &Workbook| {
            CellShiftOverlay::capture(host).covers_pending_edits_since(
                local,
                &host.sheets,
                &saved.sheets,
                Some(&TakeoverSettings::capture(&saved)),
            )
        };
        assert!(covers(&local, &host), "matching unsaved chart must be covered");

        let mut drifted_title = local.clone();
        drifted_title.sheets[0].charts[0].title = "OtherTitle".into();
        assert!(!covers(&drifted_title, &host), "chart title mismatch must reject takeover");

        let mut drifted_del = local.clone();
        drifted_del.sheets[0].deleted_charts.push(("xl/drawings/drawing1.xml".into(), "xl/charts/chart1.xml".into()));
        assert!(!covers(&drifted_del, &host), "deleted_charts mismatch must reject takeover");

        let mut with_ref_fixes = local.clone();
        with_ref_fixes.sheets[0].charts[0].ref_fixes.push(("A1:B2".into(), "A1:B3".into()));
        assert!(!covers(&with_ref_fixes, &host), "non-empty ref_fixes must reject takeover");

        let mut part_backed_without_source = local.clone();
        part_backed_without_source.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        let mut host_part = host.clone();
        host_part.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        assert!(
            !covers(&part_backed_without_source, &host_part),
            "part-backed dirty chart without matching ooxml_source must reject takeover"
        );
    }
}

#[cfg(test)]
mod m5p2d_sync;
