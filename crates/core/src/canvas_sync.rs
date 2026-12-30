//! Portable, wire-valid, CAS-checked collaborative room transaction patches for
//! canvas objects: Shapes / TextBoxes (`sheet.textboxes`), Regular & Pivot Charts
//! (`sheet.charts`), Floating Pictures (`sheet.pictures`, including `chart.picture_depth`
//! z-order coupling), combined Picture + TextBox edits, and atomic Picture-to-Cell embed
//! (`_xlfn.DISPIMG`).
//!
//! Carried over `Msg::RoomTx*` frames as [`crate::room_tx::RoomTxPatch::CanvasObjects`]
//! and stored in unified undo history as [`crate::tx::TxPatch::CanvasObjects`] starting
//! in Protocol Gen 5 (`PROTOCOL_GEN_CANVAS_OBJECT_TX = 5`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::cell_images::CellImage;
use crate::cell_shift_patch::{ShiftValue, valid_rect};
use crate::charts::{
    AnalyticsOpts, AxisConfig, Chart, ChartKind, ChartNameSource, ChartPlacement, ChartStyleOpts,
    ChartUid, ErrorBar, ErrorBarKind, LabelOpts, RefLineMode, ReferenceLine, Trendline,
    refresh_chart_from_sheets,
};
use crate::model::{Cell, CellRef, Sheet, Value, Workbook};
use crate::pic::Picture;
use crate::pivot_sync::PortableChartSeries;
use crate::protection::ProtOp;
use crate::richtext::RichRun;
use crate::sync::{
    MAX_COLS, MAX_ROWS, MAX_SHEET_INDEX, MAX_SHORT_TEXT, MAX_THREAD_ENTRY_TEXT_BYTES, Op,
    ValueWire,
};
use crate::textbox::{ImportedShapeGuides, ShapeArrowEnd, ShapeKind, ShapeLineDash, TextBox};

pub use crate::textbox::next_stable_textbox_id;

/// Maximum worksheets touched in a single `CanvasObjectsPatch`.
pub const MAX_CANVAS_SHEETS_PER_TX: usize = 64;
/// Maximum canvas objects of one kind per worksheet in a single patch.
pub const MAX_CANVAS_OBJECTS_PER_SHEET: usize = 4_096;
/// Maximum raw byte size of any single picture payload on the wire (8 MiB).
pub const MAX_CANVAS_PICTURE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum cumulative raw picture bytes across a single transaction (24 MiB;
/// ~32 MiB after base64, safely below the 48 MiB frame limit).
pub const MAX_CANVAS_TX_PICTURE_BYTES: usize = 24 * 1024 * 1024;

const MAX_PICTURE_B64_BYTES: usize = MAX_CANVAS_PICTURE_BYTES.div_ceil(3) * 4 + 16;
const MAX_TX_PICTURE_B64_BYTES: usize = MAX_CANVAS_TX_PICTURE_BYTES.div_ceil(3) * 4 + 1024;
const MAX_CHART_SERIES: usize = 1_024;
pub(crate) const MAX_CHART_POINTS_PER_SERIES: usize = 100_000;
const MAX_CHART_REF_LINES: usize = 256;
const MAX_CHART_TRENDLINES: usize = 64;
const MAX_CHART_RAW_XML_ITEMS: usize = 4_096;

#[inline]
fn is_false(v: &bool) -> bool {
    !*v
}

#[inline]
fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

#[inline]
fn is_255_u8(v: &u8) -> bool {
    *v == 255
}

#[inline]
fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

#[inline]
fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}

#[inline]
fn is_zero_crop(v: &[f32; 4]) -> bool {
    v.iter().all(|x| *x == 0.0)
}

#[inline]
fn default_true() -> bool {
    true
}

#[inline]
fn default_fill_alpha() -> u8 {
    255
}

#[inline]
fn canon_f32(v: f32) -> f32 {
    if !v.is_finite() || v == 0.0 {
        0.0
    } else {
        v
    }
}

#[inline]
fn canon_f64(v: f64) -> f64 {
    if !v.is_finite() || v == 0.0 {
        0.0
    } else {
        v
    }
}

#[inline]
fn canon_opt_f32(v: Option<f32>) -> Option<f32> {
    v.filter(|x| x.is_finite()).map(canon_f32)
}

#[inline]
fn canon_opt_f64(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite()).map(canon_f64)
}

#[inline]
fn depth_to_opt(depth: usize) -> Option<u32> {
    if depth == usize::MAX {
        None
    } else {
        u32::try_from(depth).ok()
    }
}

#[inline]
fn opt_to_depth(depth: Option<u32>) -> usize {
    depth.map_or(usize::MAX, |d| d as usize)
}

#[inline]
fn valid_sheet_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SHORT_TEXT
}

fn valid_sheet_name_table(sheet_names: &[(usize, String)]) -> bool {
    if sheet_names.is_empty() || sheet_names.len() > MAX_CANVAS_SHEETS_PER_TX {
        return false;
    }
    let mut seen = HashSet::with_capacity(sheet_names.len());
    sheet_names.iter().all(|(idx, name)| {
        *idx < MAX_SHEET_INDEX && valid_sheet_name(name) && seen.insert(*idx)
    })
}

fn valid_survivor_map(map: &[Option<usize>], before_len: usize, after_len: usize) -> bool {
    if map.len() != after_len {
        return false;
    }
    let mut seen = HashSet::with_capacity(map.len());
    for entry in map {
        if let Some(bi) = *entry
            && (bi >= before_len || !seen.insert(bi))
        {
            return false;
        }
    }
    true
}

fn valid_shift_value(v: &ShiftValue) -> bool {
    let val_ok = match &v.value {
        ValueWire::Number(n) => n.is_finite(),
        ValueWire::Text(s) => s.len() <= MAX_THREAD_ENTRY_TEXT_BYTES,
        ValueWire::Empty | ValueWire::Bool(_) | ValueWire::Error(_) => true,
    };
    val_ok
        && v.formula
            .as_ref()
            .is_none_or(|f| f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
}

fn valid_rich_runs(runs: &[RichRun]) -> bool {
    let mut total = 0usize;
    runs.len() <= 4_096
        && runs.iter().all(|r| {
            total = total.saturating_add(r.text.len());
            total <= MAX_THREAD_ENTRY_TEXT_BYTES
                && r.size.is_none_or(|s| s.is_finite() && s > 0.0 && s <= 1000.0)
                && r.font.as_ref().is_none_or(|f| f.len() <= MAX_SHORT_TEXT)
        })
}

/// Errors returned while preparing a [`CanvasObjectsPatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanvasPatchError {
    NoChange,
    InvalidSheet,
    PictureTooLarge {
        max_bytes: usize,
        actual_bytes: usize,
    },
    BatchPicturesTooLarge {
        max_bytes: usize,
        actual_bytes: usize,
    },
    InvalidPayload(&'static str),
    ProtectedSheet,
    CellWriteBlocked(&'static str),
}

impl CanvasPatchError {
    pub fn message(&self) -> String {
        match *self {
            Self::NoChange => "画布对象未发生变化".into(),
            Self::InvalidSheet => "目标工作表不存在".into(),
            Self::PictureTooLarge {
                max_bytes,
                actual_bytes,
            } => format!(
                "单张图片体积 {:.1} MB 超过协作上限（{:.0} MB）",
                actual_bytes as f64 / (1024.0 * 1024.0),
                max_bytes as f64 / (1024.0 * 1024.0)
            ),
            Self::BatchPicturesTooLarge {
                max_bytes,
                actual_bytes,
            } => format!(
                "本次操作的图片总体积 {:.1} MB 超过协作上限（{:.0} MB）",
                actual_bytes as f64 / (1024.0 * 1024.0),
                max_bytes as f64 / (1024.0 * 1024.0)
            ),
            Self::InvalidPayload(reason) => format!("画布对象协同载荷无效：{reason}"),
            Self::ProtectedSheet => "工作表已受保护，不允许编辑对象".into(),
            Self::CellWriteBlocked(reason) => reason.into(),
        }
    }
}

impl fmt::Display for CanvasPatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CanvasPatchError {}

// ---------------------------------------------------------------------------
// 1. Shapes & TextBoxes
// ---------------------------------------------------------------------------

/// Wire-portable representation of [`ImportedShapeGuides`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableImportedShapeGuides {
    pub kind: ShapeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adj1: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adj2: Option<f32>,
    pub preset: String,
    pub av_lst: String,
}

impl PortableImportedShapeGuides {
    pub fn from_guides(g: &ImportedShapeGuides) -> Self {
        Self {
            kind: g.kind(),
            adj1: canon_opt_f32(g.adj1()),
            adj2: canon_opt_f32(g.adj2()),
            preset: g.preset().to_owned(),
            av_lst: g.av_lst().to_owned(),
        }
    }

    pub fn valid(&self) -> bool {
        self.adj1.is_none_or(f32::is_finite)
            && self.adj2.is_none_or(f32::is_finite)
            && ImportedShapeGuides::is_valid_wire(&self.preset, &self.av_lst)
    }

    pub fn to_guides(&self) -> Option<Arc<ImportedShapeGuides>> {
        ImportedShapeGuides::from_wire(
            self.kind,
            canon_opt_f32(self.adj1),
            canon_opt_f32(self.adj2),
            self.preset.clone(),
            self.av_lst.clone(),
        )
        .map(Arc::new)
    }
}

/// Wire-portable, canonical representation of a [`TextBox`] / vector shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableTextBox {
    pub id: u32,
    pub name: String,
    #[serde(default)]
    pub kind: ShapeKind,
    pub from: (u32, i64, u32, i64),
    pub to: (u32, i64, u32, i64),
    /// Left out by clients before protocol generation 15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_as: Option<crate::textbox::AnchorEditAs>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    pub size: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underline: bool,
    pub color: [u8; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<[u8; 3]>,
    #[serde(default = "default_fill_alpha", skip_serializing_if = "is_255_u8")]
    pub fill_alpha: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<[u8; 3]>,
    pub line_width_pt: f32,
    #[serde(default)]
    pub line_dash: ShapeLineDash,
    #[serde(default)]
    pub head_arrow: ShapeArrowEnd,
    #[serde(default)]
    pub tail_arrow: ShapeArrowEnd,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub rot_deg: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_h: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_v: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adj1: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adj2: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_guides: Option<PortableImportedShapeGuides>,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub align: u8,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub v_align: u8,
    #[serde(default = "default_true")]
    pub wrap: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub shadow: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lock_aspect: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub textlink: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub macro_name: String,
}

impl PortableTextBox {
    pub fn from_textbox(tb: &TextBox) -> Self {
        Self {
            id: tb.id,
            name: tb.name.clone(),
            kind: tb.kind,
            from: tb.from,
            to: tb.to,
            edit_as: Some(tb.edit_as),
            text: tb.text.clone(),
            size: canon_f32(tb.size),
            bold: tb.bold,
            italic: tb.italic,
            underline: tb.underline,
            color: tb.color,
            fill: tb.fill,
            fill_alpha: tb.fill_alpha,
            line: tb.line,
            line_width_pt: canon_f32(tb.line_width_pt),
            line_dash: tb.line_dash,
            head_arrow: tb.head_arrow,
            tail_arrow: tb.tail_arrow,
            rot_deg: canon_f32(tb.rot_deg),
            flip_h: tb.flip_h,
            flip_v: tb.flip_v,
            adj1: canon_opt_f32(tb.adj1),
            adj2: canon_opt_f32(tb.adj2),
            imported_guides: tb
                .imported_guides
                .as_deref()
                .map(PortableImportedShapeGuides::from_guides),
            align: tb.align,
            v_align: tb.v_align,
            wrap: tb.wrap,
            shadow: tb.shadow,
            lock_aspect: tb.lock_aspect,
            textlink: tb.textlink.clone(),
            macro_name: tb.macro_name.clone(),
        }
    }

    pub fn to_textbox(&self) -> TextBox {
        TextBox {
            id: self.id,
            name: self.name.clone(),
            kind: self.kind,
            from: self.from,
            to: self.to,
            edit_as: self.edit_as.unwrap_or(crate::textbox::AnchorEditAs::OneCell),
            text: self.text.clone(),
            size: canon_f32(self.size),
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            color: self.color,
            fill: self.fill,
            fill_alpha: self.fill_alpha,
            line: self.line,
            line_width_pt: canon_f32(self.line_width_pt),
            line_dash: self.line_dash,
            head_arrow: self.head_arrow,
            tail_arrow: self.tail_arrow,
            rot_deg: canon_f32(self.rot_deg),
            flip_h: self.flip_h,
            flip_v: self.flip_v,
            adj1: canon_opt_f32(self.adj1),
            adj2: canon_opt_f32(self.adj2),
            imported_guides: self
                .imported_guides
                .as_ref()
                .and_then(PortableImportedShapeGuides::to_guides),
            align: self.align,
            v_align: self.v_align,
            wrap: self.wrap,
            shadow: self.shadow,
            lock_aspect: self.lock_aspect,
            textlink: self.textlink.clone(),
            macro_name: self.macro_name.clone(),
        }
    }

    pub fn valid(&self) -> bool {
        self.name.len() <= MAX_SHORT_TEXT
            && self.text.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.textlink.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.macro_name.len() <= MAX_SHORT_TEXT
            && self.from.0 < MAX_COLS
            && self.from.2 < MAX_ROWS
            && self.to.0 < MAX_COLS
            && self.to.2 < MAX_ROWS
            && self.size.is_finite()
            && self.size > 0.0
            && self.size <= 1_000.0
            && self.line_width_pt.is_finite()
            && (0.0..=100.0).contains(&self.line_width_pt)
            && self.rot_deg.is_finite()
            && self.adj1.is_none_or(f32::is_finite)
            && self.adj2.is_none_or(f32::is_finite)
            && self.align <= 2
            && self.v_align <= 2
            && self
                .imported_guides
                .as_ref()
                .is_none_or(PortableImportedShapeGuides::valid)
    }

    pub fn matches_live(&self, live: &TextBox) -> bool {
        let live = Self::from_textbox(live);
        *self == live || {
            let mut known = self.clone();
            known.keep_unsent(self, &live);
            known == live
        }
    }

    /// Older clients leave these fields out. When both sides of their edit
    /// lack one, it was not cleared: keep what the live shape has.
    fn keep_unsent(&mut self, before: &Self, live: &Self) {
        if self.edit_as.is_none() {
            self.edit_as = live.edit_as;
        }
        if self.textlink.is_empty() && before.textlink.is_empty() {
            self.textlink.clone_from(&live.textlink);
        }
        if self.macro_name.is_empty() && before.macro_name.is_empty() {
            self.macro_name.clone_from(&live.macro_name);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasTextBoxDiff {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<PortableTextBox>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<PortableTextBox>,
    /// Length equals `after.len()`; `survivor_map[j] == Some(bi)` means `after[j]`
    /// corresponds to `before[bi]` across edits/reorders.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub survivor_map: Vec<Option<usize>>,
}

impl CanvasTextBoxDiff {
    pub fn from_slices(before_tbs: &[TextBox], after_tbs: &[TextBox]) -> Option<Self> {
        let before: Vec<PortableTextBox> =
            before_tbs.iter().map(PortableTextBox::from_textbox).collect();
        let after: Vec<PortableTextBox> =
            after_tbs.iter().map(PortableTextBox::from_textbox).collect();
        if before == after {
            return None;
        }
        let survivor_map = infer_textbox_survivors(&before, &after);
        Some(Self {
            before,
            after,
            survivor_map,
        })
    }

    pub fn wire_valid(&self) -> bool {
        self.before != self.after
            && self.before.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
            && self.after.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
            && valid_survivor_map(&self.survivor_map, self.before.len(), self.after.len())
            && self.before.iter().all(PortableTextBox::valid)
            && self.after.iter().all(PortableTextBox::valid)
    }

    pub fn matches(&self, sh: &Sheet, forward: bool) -> bool {
        let expected = if forward { &self.before } else { &self.after };
        sh.textboxes.len() == expected.len()
            && expected
                .iter()
                .zip(sh.textboxes.iter())
                .all(|(want, live)| want.matches_live(live))
    }

    pub fn apply_committed(&self, sh: &mut Sheet, forward: bool) {
        let (from, desired) = if forward { (&self.before, &self.after) } else { (&self.after, &self.before) };
        sh.textboxes = desired
            .iter()
            .enumerate()
            .map(|(i, target)| {
                let source = if forward {
                    self.survivor_map.get(i).copied().flatten()
                } else {
                    self.survivor_map.iter().position(|&bi| bi == Some(i))
                };
                let mut target = target.clone();
                if let Some((before, live)) = source.and_then(|k| from.get(k).zip(sh.textboxes.get(k))) {
                    target.keep_unsent(before, &PortableTextBox::from_textbox(live));
                }
                target.to_textbox()
            })
            .collect();
        sh.textboxes_dirty = true;
    }

    pub fn remap_index(&self, old_idx: usize, forward: bool) -> Option<usize> {
        if forward {
            self.survivor_map
                .iter()
                .position(|&bi| bi == Some(old_idx))
        } else {
            self.survivor_map.get(old_idx).copied().flatten()
        }
    }
}

fn infer_textbox_survivors(
    before: &[PortableTextBox],
    after: &[PortableTextBox],
) -> Vec<Option<usize>> {
    let mut map = vec![None; after.len()];
    let mut used = vec![false; before.len()];
    // Pass 1: exact match (untouched shapes stay mapped even if IDs ever collided).
    for (j, a) in after.iter().enumerate() {
        if let Some(i) = before.iter().enumerate().position(|(i, b)| !used[i] && b == a) {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    // Pass 2: match by stable OOXML cNvPr id.
    for (j, a) in after.iter().enumerate() {
        if map[j].is_some() || a.id == 0 {
            continue;
        }
        if let Some(i) = before
            .iter()
            .enumerate()
            .position(|(i, b)| !used[i] && b.id == a.id)
        {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// 2. Charts (Regular Charts + PivotCharts)
// ---------------------------------------------------------------------------

fn canon_axis_config(ax: &AxisConfig) -> AxisConfig {
    AxisConfig {
        title: ax.title.clone(),
        title_ref: ax.title_ref.clone(),
        min: canon_opt_f64(ax.min),
        max: canon_opt_f64(ax.max),
        major_unit: canon_opt_f64(ax.major_unit),
        log_base: canon_opt_f64(ax.log_base),
        reverse: ax.reverse,
        num_fmt: ax.num_fmt.clone(),
        show_major_grid: ax.show_major_grid,
        show_minor_grid: ax.show_minor_grid,
        hidden: ax.hidden,
        is_date_axis: ax.is_date_axis,
        base_time_unit: ax.base_time_unit.clone(),
        major_time_unit: ax.major_time_unit.clone(),
        minor_time_unit: ax.minor_time_unit.clone(),
    }
}

fn valid_axis_config(ax: &AxisConfig) -> bool {
    ax.title.len() <= MAX_SHORT_TEXT
        && ax.title_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && ax.num_fmt.len() <= MAX_SHORT_TEXT
        && ax.base_time_unit.len() <= 32
        && ax.major_time_unit.len() <= 32
        && ax.minor_time_unit.len() <= 32
        && ax.min.is_none_or(f64::is_finite)
        && ax.max.is_none_or(f64::is_finite)
        && ax.major_unit.is_none_or(|v| v.is_finite() && v > 0.0)
        && ax.log_base.is_none_or(|v| v.is_finite() && v > 1.0)
}

fn canon_ref_line(rl: &ReferenceLine) -> ReferenceLine {
    let mode = match rl.mode {
        RefLineMode::Fixed(v) => RefLineMode::Fixed(canon_f64(v)),
        RefLineMode::Percentile(v) => RefLineMode::Percentile(canon_f64(v)),
        RefLineMode::Band { low, high } => RefLineMode::Band {
            low: canon_f64(low),
            high: canon_f64(high),
        },
        RefLineMode::Mean => RefLineMode::Mean,
        RefLineMode::Median => RefLineMode::Median,
        RefLineMode::Min => RefLineMode::Min,
        RefLineMode::Max => RefLineMode::Max,
        RefLineMode::StdDevBand => RefLineMode::StdDevBand,
    };
    ReferenceLine {
        label: rl.label.clone(),
        axis: rl.axis,
        mode,
        color: rl.color,
        dash: rl.dash,
    }
}

fn valid_ref_line(rl: &ReferenceLine) -> bool {
    rl.label.len() <= MAX_SHORT_TEXT
        && match rl.mode {
            RefLineMode::Fixed(v) | RefLineMode::Percentile(v) => v.is_finite(),
            RefLineMode::Band { low, high } => low.is_finite() && high.is_finite(),
            RefLineMode::Mean
            | RefLineMode::Median
            | RefLineMode::Min
            | RefLineMode::Max
            | RefLineMode::StdDevBand => true,
        }
}

fn canon_trendline(tl: &Trendline) -> Trendline {
    Trendline {
        kind: tl.kind,
        name: tl.name.clone(),
        forward: canon_f64(tl.forward),
        backward: canon_f64(tl.backward),
        show_equation: tl.show_equation,
        show_r2: tl.show_r2,
        color: tl.color,
        dash: tl.dash,
    }
}

fn valid_trendline(tl: &Trendline) -> bool {
    tl.name.len() <= MAX_SHORT_TEXT && tl.forward.is_finite() && tl.backward.is_finite()
}

fn canon_error_bar(eb: &ErrorBar) -> ErrorBar {
    let kind = match eb.kind {
        ErrorBarKind::Fixed(v) => ErrorBarKind::Fixed(canon_f64(v)),
        ErrorBarKind::Percent(v) => ErrorBarKind::Percent(canon_f64(v)),
        ErrorBarKind::StdDev(v) => ErrorBarKind::StdDev(canon_f64(v)),
        ErrorBarKind::StdErr => ErrorBarKind::StdErr,
    };
    ErrorBar {
        kind,
        dir: eb.dir,
        color: eb.color,
    }
}

fn valid_error_bar(eb: &ErrorBar) -> bool {
    match eb.kind {
        ErrorBarKind::Fixed(v) | ErrorBarKind::Percent(v) | ErrorBarKind::StdDev(v) => {
            v.is_finite() && v >= 0.0
        }
        ErrorBarKind::StdErr => true,
    }
}

fn canon_portable_series(mut s: PortableChartSeries) -> PortableChartSeries {
    for v in &mut s.vals {
        *v = canon_opt_f64(*v);
    }
    for v in &mut s.xv {
        *v = canon_opt_f64(*v);
    }
    for v in &mut s.sizes {
        *v = canon_opt_f64(*v);
    }
    s.line_width = canon_f32(s.line_width);
    s.trendlines = s.trendlines.iter().map(canon_trendline).collect();
    s.error_bars = s.error_bars.as_ref().map(canon_error_bar);
    s
}

fn valid_portable_series(s: &PortableChartSeries) -> bool {
    s.name.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && s.name_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && s.cat_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && s.val_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && s.size_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && s.cats.len() <= MAX_CHART_POINTS_PER_SERIES
        && s.cats.iter().all(|c| c.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && s.vals.len() <= MAX_CHART_POINTS_PER_SERIES
        && s.vals.iter().all(|v| v.is_none_or(f64::is_finite))
        && s.xv.len() <= MAX_CHART_POINTS_PER_SERIES
        && s.xv.iter().all(|v| v.is_none_or(f64::is_finite))
        && s.sizes.len() <= MAX_CHART_POINTS_PER_SERIES
        && s.sizes.iter().all(|v| v.is_none_or(f64::is_finite))
        && s.line_width.is_finite()
        && (0.0..=100.0).contains(&s.line_width)
        && s.trendlines.len() <= MAX_CHART_TRENDLINES
        && s.trendlines.iter().all(valid_trendline)
        && s.error_bars.as_ref().is_none_or(valid_error_bar)
        && s.raw_custom_err_bars.len() <= 8
        && s.raw_custom_err_bars
            .iter()
            .all(|x| x.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && s.point_colors.len() <= MAX_CHART_RAW_XML_ITEMS
        && s.raw_dpts.len() <= MAX_CHART_RAW_XML_ITEMS
        && s.raw_dpts
            .iter()
            .all(|x| x.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && s.raw_dlbls.len() <= MAX_CHART_RAW_XML_ITEMS
        && s.raw_dlbls
            .iter()
            .all(|x| x.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && s.raw_dlbls_ext.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        && s.raw_ser_ext.len() <= crate::cell_shift_patch::MAX_CHART_FRAGMENT_BYTES
}

fn valid_label_opts(l: &LabelOpts) -> bool {
    l.position.len() <= 32
        && l.num_fmt.len() <= MAX_SHORT_TEXT
        && l.raw_dlbls.len() <= MAX_CHART_RAW_XML_ITEMS
        && l.raw_dlbls
            .iter()
            .all(|x| x.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
        && l.raw_dlbls_ext.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
}

fn valid_analytics_opts(a: &AnalyticsOpts) -> bool {
    a.waterfall_totals.len() <= MAX_CHART_POINTS_PER_SERIES
        && a.waterfall_deltas.len() <= MAX_CHART_POINTS_PER_SERIES
        && a.waterfall_deltas.iter().all(|&i| i < crate::sync::MAX_ROWS as usize)
        && a.center_kpi_title.len() <= MAX_SHORT_TEXT
}

fn series_matches_live(want: &PortableChartSeries, live: &PortableChartSeries) -> bool {
    want.name_ref == live.name_ref
        && want.cat_ref == live.cat_ref
        && want.val_ref == live.val_ref
        && want.size_ref == live.size_ref
        && want.color == live.color
        && want.kind == live.kind
        && want.secondary == live.secondary
        && want.smooth == live.smooth
        && want.stepped == live.stepped
        && want.marker == live.marker
        && want.line_width == live.line_width
        && want.dash == live.dash
        && want.hidden == live.hidden
        && want.trendlines == live.trendlines
        && want.error_bars == live.error_bars
        && want.raw_custom_err_bars == live.raw_custom_err_bars
        && want.point_colors == live.point_colors
        && want.raw_dpts == live.raw_dpts
        && want.raw_dlbls == live.raw_dlbls
        && want.raw_dlbls_ext == live.raw_dlbls_ext
        && want.raw_ser_ext == live.raw_ser_ext
        // Compare cached literals only when there is no live cell reference backing them.
        && (!want.name_ref.is_empty() || want.name == live.name)
        && (!want.cat_ref.is_empty() || (want.cats == live.cats && want.xv == live.xv))
        && (!want.val_ref.is_empty() || want.vals == live.vals)
        && (!want.size_ref.is_empty() || want.sizes == live.sizes)
}

/// Wire-portable, canonical representation of a [`Chart`] (regular or PivotChart).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableChart {
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub rotation: i32,
    /// `None` encodes `usize::MAX` (above all pictures).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_depth: Option<u32>,
    pub kind: ChartKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<PortableChartSeries>,
    #[serde(default = "default_true")]
    pub legend: bool,
    pub anchor: (u32, u32, u32, u32),
    #[serde(default, skip_serializing_if = "ChartPlacement::is_cell_fit")]
    pub placement: ChartPlacement,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lock_aspect: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub legend_pos: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub drawing: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub show_labels: bool,
    #[serde(default)]
    pub label_opts: LabelOpts,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub radar_style: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub axis_x: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub axis_y: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub y_fmt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_max: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_range: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pivot_source: String,
    #[serde(default)]
    pub style: ChartStyleOpts,
    #[serde(default)]
    pub x_axis: AxisConfig,
    #[serde(default)]
    pub y_axis: AxisConfig,
    #[serde(default)]
    pub y2_axis: AxisConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_lines: Vec<ReferenceLine>,
    #[serde(default)]
    pub analytics: AnalyticsOpts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_categories: Vec<usize>,
    #[serde(default, skip_serializing_if = "ChartNameSource::is_auto")]
    pub series_name_mode: ChartNameSource,
    #[serde(default, skip_serializing_if = "ChartNameSource::is_auto")]
    pub cat_name_mode: ChartNameSource,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_chartex: bool,
}

impl PortableChart {
    pub fn from_chart(ch: &Chart) -> Self {
        let mut hidden_categories = ch.hidden_categories.clone();
        hidden_categories.sort_unstable();
        hidden_categories.dedup();
        Self {
            rotation: ch.rotation,
            picture_depth: depth_to_opt(ch.picture_depth),
            kind: ch.kind,
            title: ch.title.clone(),
            title_ref: ch.title_ref.clone(),
            extra_refs: ch.extra_refs.clone(),
            series: ch
                .series
                .iter()
                .map(|s| canon_portable_series(PortableChartSeries::from_series(s)))
                .collect(),
            legend: ch.legend,
            anchor: ch.anchor,
            placement: ch.placement.normalized(),
            lock_aspect: ch.lock_aspect,
            legend_pos: ch.legend_pos.clone(),
            part: ch.part.clone(),
            drawing: ch.drawing.clone(),
            show_labels: ch.show_labels,
            label_opts: ch.label_opts.clone(),
            radar_style: ch.radar_style.clone(),
            axis_x: ch.axis_x.clone(),
            axis_y: ch.axis_y.clone(),
            y_fmt: ch.y_fmt.clone(),
            y_min: canon_opt_f64(ch.y_min),
            y_max: canon_opt_f64(ch.y_max),
            subtitle: ch.subtitle.clone(),
            source_range: ch.source_range.clone(),
            pivot_source: ch.pivot_source.clone(),
            style: ch.style.normalized(),
            x_axis: canon_axis_config(&ch.x_axis),
            y_axis: canon_axis_config(&ch.y_axis),
            y2_axis: canon_axis_config(&ch.y2_axis),
            ref_lines: ch.ref_lines.iter().map(canon_ref_line).collect(),
            analytics: ch.analytics.clone(),
            hidden_categories,
            series_name_mode: ch.series_name_mode,
            cat_name_mode: ch.cat_name_mode,
            is_chartex: ch.is_chartex,
        }
    }

    /// Preserve live cached series point arrays (`name`/`cats`/`vals`/`xv`/`sizes`) when a
    /// ref-backed [`PortableChart`] omits them on the wire and chart content did not change.
    pub fn preserve_live_series_cache(ch: &mut Chart, live: &Chart) {
        for (dst, src) in ch.series.iter_mut().zip(live.series.iter()) {
            if !dst.name_ref.is_empty() && dst.name.is_empty() && dst.name_ref == src.name_ref {
                dst.name.clone_from(&src.name);
            }
            if !dst.cat_ref.is_empty()
                && dst.cats.is_empty()
                && dst.xv.is_empty()
                && dst.cat_ref == src.cat_ref
            {
                dst.cats.clone_from(&src.cats);
                dst.xv.clone_from(&src.xv);
            }
            if !dst.val_ref.is_empty() && dst.vals.is_empty() && dst.val_ref == src.val_ref {
                dst.vals.clone_from(&src.vals);
            }
            if !dst.size_ref.is_empty() && dst.sizes.is_empty() && dst.size_ref == src.size_ref {
                dst.sizes.clone_from(&src.sizes);
            }
        }
    }

    /// Clients of protocol generation 12 leave the raw series XML out. When both sides of their
    /// edit lack it, it was not cleared: keep what the live chart has.
    fn keep_unsent_series_xml(ch: &mut Chart, before: Option<&Self>, live: &Chart) {
        let Some(before) = before else { return };
        if ch.series.len() != live.series.len() || before.series.len() != live.series.len() {
            return;
        }
        for ((dst, old), now) in ch.series.iter_mut().zip(&before.series).zip(&live.series) {
            if dst.raw_custom_err_bars.is_empty() && old.raw_custom_err_bars.is_empty() {
                dst.raw_custom_err_bars.clone_from(&now.raw_custom_err_bars);
            }
            if dst.raw_ser_ext.is_empty() && old.raw_ser_ext.is_empty() {
                dst.raw_ser_ext.clone_from(&now.raw_ser_ext);
            }
        }
    }

    pub fn to_chart(&self, uid: Option<ChartUid>, content_dirty: bool) -> Chart {
        Chart {
            uid: uid.unwrap_or_else(ChartUid::next),
            rotation: self.rotation,
            picture_depth: opt_to_depth(self.picture_depth),
            kind: self.kind,
            title: self.title.clone(),
            title_ref: self.title_ref.clone(),
            extra_refs: self.extra_refs.clone(),
            series: self.series.iter().map(PortableChartSeries::to_series).collect(),
            legend: self.legend,
            anchor: self.anchor,
            placement: self.placement.normalized(),
            lock_aspect: self.lock_aspect,
            legend_pos: self.legend_pos.clone(),
            part: self.part.clone(),
            drawing: self.drawing.clone(),
            show_labels: self.show_labels,
            label_opts: self.label_opts.clone(),
            radar_style: self.radar_style.clone(),
            ref_fixes: Vec::new(),
            axis_x: self.axis_x.clone(),
            axis_y: self.axis_y.clone(),
            y_fmt: self.y_fmt.clone(),
            y_min: canon_opt_f64(self.y_min),
            y_max: canon_opt_f64(self.y_max),
            subtitle: self.subtitle.clone(),
            source_range: self.source_range.clone(),
            pivot_source: self.pivot_source.clone(),
            style: self.style.normalized(),
            x_axis: canon_axis_config(&self.x_axis),
            y_axis: canon_axis_config(&self.y_axis),
            y2_axis: canon_axis_config(&self.y2_axis),
            ref_lines: self.ref_lines.iter().map(canon_ref_line).collect(),
            analytics: self.analytics.clone(),
            hidden_categories: {
                let mut v = self.hidden_categories.clone();
                v.sort_unstable();
                v.dedup();
                v
            },
            series_name_mode: self.series_name_mode,
            cat_name_mode: self.cat_name_mode,
            content_dirty,
            is_chartex: self.is_chartex,
        }
    }

    /// True when this chart carries non-default chart-filter state (`hidden_categories`,
    /// `series_name_mode`, or `cat_name_mode`) requiring `supports_chart_filter_sync()`.
    pub fn uses_chart_filter(&self) -> bool {
        !self.hidden_categories.is_empty()
            || !self.series_name_mode.is_auto()
            || !self.cat_name_mode.is_auto()
    }

    pub fn valid(&self) -> bool {
        valid_rect(&self.anchor)
            && self.placement.valid()
            && self.style.valid()
            && self.title.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.title_ref.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.extra_refs.len() <= MAX_CHART_RAW_XML_ITEMS
            && self
                .extra_refs
                .iter()
                .all(|r| r.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            && self.subtitle.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.legend_pos.len() <= 32
            && self.part.len() <= MAX_SHORT_TEXT
            && self.drawing.len() <= MAX_SHORT_TEXT
            && self.radar_style.len() <= 32
            && self.axis_x.len() <= MAX_SHORT_TEXT
            && self.axis_y.len() <= MAX_SHORT_TEXT
            && self.y_fmt.len() <= MAX_SHORT_TEXT
            && self.y_min.is_none_or(f64::is_finite)
            && self.y_max.is_none_or(f64::is_finite)
            && self.source_range.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
            && self.pivot_source.len() <= MAX_SHORT_TEXT
            && self.series.len() <= MAX_CHART_SERIES
            && self.series.iter().all(valid_portable_series)
            && valid_label_opts(&self.label_opts)
            && valid_axis_config(&self.x_axis)
            && valid_axis_config(&self.y_axis)
            && valid_axis_config(&self.y2_axis)
            && self.ref_lines.len() <= MAX_CHART_REF_LINES
            && self.ref_lines.iter().all(valid_ref_line)
            && valid_analytics_opts(&self.analytics)
            && self.hidden_categories.len() <= MAX_CHART_POINTS_PER_SERIES
            && self.hidden_categories.windows(2).all(|w| w[0] < w[1])
            && self
                .hidden_categories
                .last()
                .is_none_or(|&last| last < 1_048_576)
    }

    /// Returns `true` when two `PortableChart` snapshots have identical chart-part
    /// XML content (ignoring drawing-level `anchor`, `rotation`, `picture_depth`,
    /// and package paths `part`/`drawing`).
    pub fn same_chart_content(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.title == other.title
            && self.title_ref == other.title_ref
            && self.extra_refs == other.extra_refs
            && self.legend == other.legend
            && self.legend_pos == other.legend_pos
            && self.show_labels == other.show_labels
            && self.label_opts == other.label_opts
            && self.radar_style == other.radar_style
            && self.axis_x == other.axis_x
            && self.axis_y == other.axis_y
            && self.y_fmt == other.y_fmt
            && self.y_min == other.y_min
            && self.y_max == other.y_max
            && self.subtitle == other.subtitle
            && self.source_range == other.source_range
            && self.pivot_source == other.pivot_source
            && self.style == other.style
            && self.x_axis == other.x_axis
            && self.y_axis == other.y_axis
            && self.y2_axis == other.y2_axis
            && self.ref_lines == other.ref_lines
            && self.analytics == other.analytics
            && self.hidden_categories == other.hidden_categories
            && self.series_name_mode == other.series_name_mode
            && self.cat_name_mode == other.cat_name_mode
            && self.is_chartex == other.is_chartex
            && self.series.len() == other.series.len()
            && self
                .series
                .iter()
                .zip(other.series.iter())
                .all(|(a, b)| series_matches_live(a, b))
    }

    #[inline]
    pub fn same_chart_layout(&self, other: &Self) -> bool {
        self.anchor == other.anchor
            && self.placement == other.placement
            && self.lock_aspect == other.lock_aspect
            && self.rotation == other.rotation
            && self.picture_depth == other.picture_depth
    }

    /// Semantic CAS comparison against a live [`Chart`].
    ///
    /// - Tolerates empty-vs-assigned `(part, drawing)` across delegated saves.
    /// - Ignores volatile runtime fields (`uid`, `content_dirty`, `ref_fixes`).
    /// - Ignores cached series arrays whenever the corresponding `*_ref` is non-empty.
    pub fn matches_live(&self, live: &Chart) -> bool {
        let live_p = Self::from_chart(live);
        let mut known = std::borrow::Cow::Borrowed(self);
        if !self.same_chart_content(&live_p) && self.series.len() == live_p.series.len() {
            for ((dst, src), now) in known.to_mut().series.iter_mut().zip(&self.series).zip(&live_p.series) {
                if src.raw_custom_err_bars.is_empty() {
                    dst.raw_custom_err_bars.clone_from(&now.raw_custom_err_bars);
                }
                if src.raw_ser_ext.is_empty() {
                    dst.raw_ser_ext.clone_from(&now.raw_ser_ext);
                }
            }
        }
        let part_ok = self.part.is_empty()
            || live_p.part.is_empty()
            || (self.part == live_p.part
                && (self.drawing.is_empty()
                    || live_p.drawing.is_empty()
                    || self.drawing == live_p.drawing));
        part_ok
            && self.rotation == live_p.rotation
            && self.picture_depth == live_p.picture_depth
            && self.anchor == live_p.anchor
            && self.placement == live_p.placement
            && self.lock_aspect == live_p.lock_aspect
            && known.same_chart_content(&live_p)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasChartDiff {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<PortableChart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<PortableChart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_before: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_after: Vec<(String, String)>,
    /// Length equals `after.len()`; `survivor_map[j] == Some(bi)` means `after[j]`
    /// corresponds to `before[bi]` so live `ChartUid` / `(part, drawing)` / `ref_fixes`
    /// survive edits & reorders intact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub survivor_map: Vec<Option<usize>>,
}

impl CanvasChartDiff {
    pub fn uses_chart_filter(&self) -> bool {
        self.before.iter().any(PortableChart::uses_chart_filter)
            || self.after.iter().any(PortableChart::uses_chart_filter)
    }

    pub fn from_slices(
        before_charts: &[Chart],
        after_charts: &[Chart],
        deleted_before: &[(String, String)],
        deleted_after: &[(String, String)],
    ) -> Option<Self> {
        let before: Vec<PortableChart> = before_charts.iter().map(PortableChart::from_chart).collect();
        let after: Vec<PortableChart> = after_charts.iter().map(PortableChart::from_chart).collect();
        if before == after && deleted_before == deleted_after {
            return None;
        }
        let survivor_map = infer_chart_survivors(before_charts, after_charts);
        Some(Self {
            before,
            after,
            deleted_before: deleted_before.to_vec(),
            deleted_after: deleted_after.to_vec(),
            survivor_map,
        })
    }

    pub fn wire_valid(&self) -> bool {
        let valid_del = |v: &[(String, String)]| {
            v.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
                && v.iter().all(|(d, p)| {
                    !d.is_empty()
                        && d.len() <= MAX_SHORT_TEXT
                        && !p.is_empty()
                        && p.len() <= MAX_SHORT_TEXT
                })
        };
        (self.before != self.after || self.deleted_before != self.deleted_after)
            && self.before.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
            && self.after.len() <= MAX_CANVAS_OBJECTS_PER_SHEET
            && valid_survivor_map(&self.survivor_map, self.before.len(), self.after.len())
            && self.before.iter().all(PortableChart::valid)
            && self.after.iter().all(PortableChart::valid)
            && valid_del(&self.deleted_before)
            && valid_del(&self.deleted_after)
    }

    pub fn matches(&self, sh: &Sheet, forward: bool) -> bool {
        let expected = if forward { &self.before } else { &self.after };
        sh.charts.len() == expected.len()
            && expected
                .iter()
                .zip(sh.charts.iter())
                .all(|(want, live)| want.matches_live(live))
    }

    /// Canonicalize `(part, drawing)` and `deleted_after` against the host's live sheet
    /// so a guest proposing an edit before observing an `OoxmlChartSaveReceipt` never
    /// overwrites an already-persisted `(part, drawing)` with `""`.
    pub fn canonicalize_with_live(&self, sh: &Sheet) -> Self {
        let mut out = self.clone();
        out.deleted_before = sh.deleted_charts.clone();
        for (i, b) in out.before.iter_mut().enumerate() {
            if let Some(live) = sh.charts.get(i)
                && !live.part.is_empty()
            {
                b.part = live.part.clone();
                b.drawing = live.drawing.clone();
            }
        }
        let mut survived = vec![false; out.before.len()];
        for (j, a) in out.after.iter_mut().enumerate() {
            if let Some(bi) = out.survivor_map.get(j).copied().flatten() {
                if bi < survived.len() {
                    survived[bi] = true;
                }
                if let Some(live) = sh.charts.get(bi)
                    && !live.part.is_empty()
                {
                    a.part = live.part.clone();
                    a.drawing = live.drawing.clone();
                }
            }
        }
        // Rebuild canonical `deleted_after` from live `deleted_charts` + any deleted
        // live chart that already has a persisted `(drawing, part)`.
        let mut del_after = sh.deleted_charts.clone();
        for (i, is_kept) in survived.iter().enumerate() {
            if !is_kept
                && let Some(live) = sh.charts.get(i)
                && !live.part.is_empty()
                && !live.drawing.is_empty()
            {
                let pair = (live.drawing.clone(), live.part.clone());
                if !del_after.contains(&pair) {
                    del_after.push(pair);
                }
            }
        }
        out.deleted_after = del_after;
        out
    }

    pub fn apply_committed(&self, wb: &mut Workbook, sheet: usize, forward: bool) {
        let live_before: Vec<Chart> = wb.sheets[sheet].charts.to_vec();
        let mut live_deleted = wb.sheets[sheet].deleted_charts.clone();
        let mut new_charts: Vec<Chart> = Vec::new();
        let mut needs_refresh: Vec<usize> = Vec::new();

        if forward {
            let mut survived = vec![false; live_before.len()];
            for (j, target) in self.after.iter().enumerate() {
                if let Some(bi) = self.survivor_map.get(j).copied().flatten()
                    && let Some(live) = live_before.get(bi)
                {
                    survived[bi] = true;
                    let unchanged_from_before = self
                        .before
                        .get(bi)
                        .is_some_and(|b| b == target || (b.same_chart_content(target) && b.same_chart_layout(target)));
                    if unchanged_from_before {
                        // Untouched sibling chart: keep live instance verbatim (uid, part, drawing, ref_fixes, content_dirty).
                        new_charts.push(live.clone());
                    } else {
                        let content_same = self
                            .before
                            .get(bi)
                            .is_some_and(|b| b.same_chart_content(target));
                        let mut ch = target.to_chart(
                            Some(live.uid),
                            if content_same { live.content_dirty } else { true },
                        );
                        PortableChart::keep_unsent_series_xml(&mut ch, self.before.get(bi), live);
                        if ch.part.is_empty() && !live.part.is_empty() {
                            ch.part = live.part.clone();
                            ch.drawing = live.drawing.clone();
                        }
                        if content_same {
                            ch.ref_fixes = live.ref_fixes.clone();
                            PortableChart::preserve_live_series_cache(&mut ch, live);
                        } else if !ch.part.is_empty() {
                            let mut fixes = live.ref_fixes.clone();
                            append_chart_ref_fixes(&mut fixes, live, &ch);
                            ch.ref_fixes = fixes;
                        }
                        if !content_same {
                            needs_refresh.push(new_charts.len());
                        }
                        new_charts.push(ch);
                    }
                } else {
                    // Newly inserted chart.
                    let mut ch = target.to_chart(None, true);
                    if !ch.part.is_empty() && !ch.drawing.is_empty() {
                        let pair = (ch.drawing.clone(), ch.part.clone());
                        if let Some(pos) = live_deleted.iter().position(|d| *d == pair) {
                            live_deleted.remove(pos);
                            // Preserve rewrite for native charts so unsaved pre-delete content edits
                            // are never silently dropped on save; keep external chartEx/Unknown lossless.
                            ch.content_dirty =
                                !ch.is_chartex && !matches!(ch.kind, ChartKind::Unknown);
                        } else {
                            // Previously saved & purged part cannot be reused blindly.
                            ch.part.clear();
                            ch.drawing.clear();
                            ch.content_dirty = true;
                        }
                    }
                    needs_refresh.push(new_charts.len());
                    new_charts.push(ch);
                }
            }
            // Deleted charts: only register `(live.drawing, live.part)` when the live chart
            // actually has an on-disk part (safe for post-save Undo -> Redo!).
            for (bi, is_kept) in survived.iter().enumerate() {
                if !is_kept
                    && let Some(live) = live_before.get(bi)
                    && !live.part.is_empty()
                    && !live.drawing.is_empty()
                {
                    let pair = (live.drawing.clone(), live.part.clone());
                    if !live_deleted.contains(&pair) {
                        live_deleted.push(pair);
                    }
                }
            }
        } else {
            // Undo: map each `before[bi]` back to its surviving `after[j]` if present.
            let mut reverse_map: Vec<Option<usize>> = vec![None; self.before.len()];
            let mut kept_after = vec![false; live_before.len()];
            for (j, entry) in self.survivor_map.iter().enumerate() {
                if let Some(bi) = *entry
                    && bi < reverse_map.len()
                    && j < live_before.len()
                {
                    reverse_map[bi] = Some(j);
                    kept_after[j] = true;
                }
            }
            for (bi, target) in self.before.iter().enumerate() {
                if let Some(ai) = reverse_map[bi]
                    && let Some(live) = live_before.get(ai)
                {
                    let unchanged_from_after = self
                        .after
                        .get(ai)
                        .is_some_and(|a| a == target || (a.same_chart_content(target) && a.same_chart_layout(target)));
                    if unchanged_from_after {
                        new_charts.push(live.clone());
                    } else {
                        let content_same = self
                            .after
                            .get(ai)
                            .is_some_and(|a| a.same_chart_content(target));
                        let mut ch = target.to_chart(
                            Some(live.uid),
                            if content_same { live.content_dirty } else { true },
                        );
                        PortableChart::keep_unsent_series_xml(&mut ch, self.after.get(ai), live);
                        if ch.part.is_empty() && !live.part.is_empty() {
                            ch.part = live.part.clone();
                            ch.drawing = live.drawing.clone();
                        }
                        if content_same {
                            ch.ref_fixes = live.ref_fixes.clone();
                            PortableChart::preserve_live_series_cache(&mut ch, live);
                        } else if !ch.part.is_empty() {
                            let mut fixes = live.ref_fixes.clone();
                            append_chart_ref_fixes(&mut fixes, live, &ch);
                            ch.ref_fixes = fixes;
                        }
                        if !content_same {
                            needs_refresh.push(new_charts.len());
                        }
                        new_charts.push(ch);
                    }
                } else {
                    // Restoring a chart that was deleted on forward:
                    // If its `(drawing, part)` is still pending in `deleted_charts`, un-delete it
                    // in-place; if a delegated save already purged it from disk, clear `(part, drawing)`
                    // and mark `content_dirty = true` so the next save re-materializes it cleanly!
                    let mut ch = target.to_chart(None, true);
                    if !ch.part.is_empty() && !ch.drawing.is_empty() {
                        let pair = (ch.drawing.clone(), ch.part.clone());
                        if let Some(pos) = live_deleted.iter().position(|d| *d == pair) {
                            live_deleted.remove(pos);
                            // Preserve rewrite for native charts so unsaved pre-delete content edits
                            // are never silently dropped on save; keep external chartEx/Unknown lossless.
                            ch.content_dirty =
                                !ch.is_chartex && !matches!(ch.kind, ChartKind::Unknown);
                        } else {
                            ch.part.clear();
                            ch.drawing.clear();
                            ch.content_dirty = true;
                        }
                    }
                    needs_refresh.push(new_charts.len());
                    new_charts.push(ch);
                }
            }
            // Any newly inserted chart that got persisted to disk before Undo must be queued
            // in `deleted_charts` so the next save strips it from the `.xlsx` package.
            for (ai, is_kept) in kept_after.iter().enumerate() {
                if !is_kept
                    && let Some(live) = live_before.get(ai)
                    && !live.part.is_empty()
                    && !live.drawing.is_empty()
                {
                    let pair = (live.drawing.clone(), live.part.clone());
                    if !live_deleted.contains(&pair) {
                        live_deleted.push(pair);
                    }
                }
            }
        }

        // Refresh ref-backed series values against live sheets.
        for idx in needs_refresh {
            if let Some(ch) = new_charts.get_mut(idx) {
                refresh_chart_from_sheets(
                    ch,
                    &wb.sheets,
                    sheet,
                    Some(&wb.styles),
                    wb.date_system,
                );
            }
        }

        let sh = &mut wb.sheets[sheet];
        sh.charts = new_charts.into();
        sh.deleted_charts = live_deleted;
        sh.charts_dirty = true;
    }

    pub fn remap_index(&self, old_idx: usize, forward: bool) -> Option<usize> {
        if forward {
            self.survivor_map
                .iter()
                .position(|&bi| bi == Some(old_idx))
        } else {
            self.survivor_map.get(old_idx).copied().flatten()
        }
    }
}

fn push_chart_ref_fix(out: &mut Vec<(String, String)>, old: &str, new: &str) {
    if !old.is_empty() && !new.is_empty() && old != new {
        out.push((old.to_owned(), new.to_owned()));
    }
}

fn append_chart_ref_fixes(out: &mut Vec<(String, String)>, old: &Chart, new: &Chart) {
    push_chart_ref_fix(out, &old.title_ref, &new.title_ref);
    push_chart_ref_fix(out, &old.x_axis.title_ref, &new.x_axis.title_ref);
    push_chart_ref_fix(out, &old.y_axis.title_ref, &new.y_axis.title_ref);
    push_chart_ref_fix(out, &old.y2_axis.title_ref, &new.y2_axis.title_ref);
    for (o, n) in old.extra_refs.iter().zip(new.extra_refs.iter()) {
        push_chart_ref_fix(out, o, n);
    }
    for (os, ns) in old.series.iter().zip(new.series.iter()) {
        push_chart_ref_fix(out, &os.name_ref, &ns.name_ref);
        push_chart_ref_fix(out, &os.cat_ref, &ns.cat_ref);
        push_chart_ref_fix(out, &os.val_ref, &ns.val_ref);
        push_chart_ref_fix(out, &os.size_ref, &ns.size_ref);
        for (o_eb, n_eb) in os.raw_custom_err_bars.iter().zip(ns.raw_custom_err_bars.iter()) {
            crate::charts::push_xml_fragment_ref_fixes(out, o_eb, n_eb, "numRef");
        }
        if os.raw_ser_ext != ns.raw_ser_ext
            && (os.raw_ser_ext.contains("datalabelsRange")
                || ns.raw_ser_ext.contains("datalabelsRange"))
        {
            crate::charts::push_xml_fragment_ref_fixes(
                out,
                &os.raw_ser_ext,
                &ns.raw_ser_ext,
                "datalabelsRange",
            );
        }
    }
}

fn infer_chart_survivors(before: &[Chart], after: &[Chart]) -> Vec<Option<usize>> {
    let mut map = vec![None; after.len()];
    let mut used = vec![false; before.len()];
    // Pass 1: runtime ChartUid match (exact for every UI edit / reorder / clone).
    for (j, a) in after.iter().enumerate() {
        let uid = a.uid.raw();
        if uid == 0 {
            continue;
        }
        if let Some(i) = before
            .iter()
            .enumerate()
            .position(|(i, b)| !used[i] && b.uid.raw() == uid)
        {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    // Pass 2: persisted OOXML part match.
    for (j, a) in after.iter().enumerate() {
        if map[j].is_some() || a.part.is_empty() {
            continue;
        }
        if let Some(i) = before
            .iter()
            .enumerate()
            .position(|(i, b)| !used[i] && b.part == a.part)
        {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    // Pass 3: exact same-slot fallback when counts are identical and parts don't conflict.
    if before.len() == after.len() {
        for j in 0..after.len() {
            if map[j].is_none()
                && !used[j]
                && (before[j].part == after[j].part
                    || (before[j].part.is_empty() && after[j].part.is_empty()))
            {
                used[j] = true;
                map[j] = Some(j);
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// 3. Floating Pictures + `chart.picture_depth` z-order coupling
// ---------------------------------------------------------------------------

#[inline]
fn is_default_picture_placement(p: &crate::pic::PicturePlacement) -> bool {
    p.is_default()
}

/// Wire-portable picture metadata (without image bytes; raw bytes live in
/// [`CanvasObjectsPatch::picture_assets`] only for inserted/deleted parts).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortablePictureMeta {
    pub rect: (u32, u32, u32, u32),
    pub off: [i64; 4],
    #[serde(default, skip_serializing_if = "is_default_picture_placement")]
    pub placement: crate::pic::PicturePlacement,
    pub part: String,
    pub ext: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub rot_deg: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_h: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_v: bool,
    #[serde(default, skip_serializing_if = "is_zero_crop")]
    pub crop: [f32; 4],
    /// Content digest of a deleted picture whose raw bytes exceed inline wire limits
    /// (>8 MiB single or >24 MiB batch), allowing Undo to restore from Host retained
    /// undo backup or hydrate over Gen 9 `collab_media` on Guests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
}

impl PortablePictureMeta {
    pub fn from_picture(pic: &Picture) -> Self {
        Self {
            rect: pic.rect,
            off: pic.off,
            placement: pic.placement,
            part: pic.part.clone(),
            ext: pic.ext.clone(),
            name: pic.name.clone(),
            rot_deg: canon_f32(pic.rot_deg),
            flip_h: pic.flip_h,
            flip_v: pic.flip_v,
            crop: [
                canon_f32(pic.crop[0]),
                canon_f32(pic.crop[1]),
                canon_f32(pic.crop[2]),
                canon_f32(pic.crop[3]),
            ],
            sha256: None,
            byte_len: None,
        }
    }

    pub fn to_picture(&self, data: Option<Arc<Vec<u8>>>) -> Picture {
        Picture {
            rect: self.rect,
            off: self.off,
            placement: self.placement,
            part: self.part.clone(),
            data,
            ext: self.ext.clone(),
            name: self.name.clone(),
            rot_deg: canon_f32(self.rot_deg),
            flip_h: self.flip_h,
            flip_v: self.flip_v,
            crop: [
                canon_f32(self.crop[0]),
                canon_f32(self.crop[1]),
                canon_f32(self.crop[2]),
                canon_f32(self.crop[3]),
            ],
        }
    }

    pub fn valid(&self) -> bool {
        valid_rect(&self.rect)
            && self.placement.is_valid_wire()
            && !self.part.is_empty()
            && self.part.len() <= MAX_SHORT_TEXT
            && !self.ext.is_empty()
            && self.ext.len() <= 16
            && self.ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && self.name.len() <= MAX_SHORT_TEXT
            && self.rot_deg.is_finite()
            && self
                .crop
                .iter()
                .all(|&v| v.is_finite() && (0.0..=1.0).contains(&v))
            && self.sha256.is_some() == self.byte_len.is_some()
            && self
                .byte_len
                .is_none_or(|len| len > 0 && len <= crate::sync::MAX_MEDIA_ASSET_BYTES)
    }

    pub fn matches_live(&self, live: &Picture) -> bool {
        let other = Self::from_picture(live);
        self.rect == other.rect
            && self.off == other.off
            && self.placement == other.placement
            && self.part == other.part
            && self.ext == other.ext
            && self.name == other.name
            && self.rot_deg == other.rot_deg
            && self.flip_h == other.flip_h
            && self.flip_v == other.flip_v
            && self.crop == other.crop
    }
}

/// Coupled `Chart::picture_depth` update accompanying a picture insert/delete/reorder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartDepthChange {
    pub chart_index: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chart_part: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_depth: Option<u32>,
}

impl ChartDepthChange {
    pub fn valid(&self) -> bool {
        self.chart_index < MAX_CANVAS_OBJECTS_PER_SHEET
            && self.chart_part.len() <= MAX_SHORT_TEXT
            && self.before_depth != self.after_depth
    }

    pub fn matches(&self, sh: &Sheet, forward: bool) -> bool {
        let Some(ch) = sh.charts.get(self.chart_index) else {
            return false;
        };
        let part_ok =
            self.chart_part.is_empty() || ch.part.is_empty() || ch.part == self.chart_part;
        let expected = if forward {
            self.before_depth
        } else {
            self.after_depth
        };
        part_ok && depth_to_opt(ch.picture_depth) == expected
    }
}

/// Compute all [`ChartDepthChange`] entries between two slices of charts of equal length.
pub fn compute_chart_depth_changes(before: &[Chart], after: &[Chart]) -> Vec<ChartDepthChange> {
    before
        .iter()
        .zip(after.iter())
        .enumerate()
        .filter_map(|(idx, (b, a))| {
            let bd = depth_to_opt(b.picture_depth);
            let ad = depth_to_opt(a.picture_depth);
            (bd != ad).then(|| ChartDepthChange {
                chart_index: idx,
                chart_part: b.part.clone(),
                before_depth: bd,
                after_depth: ad,
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasPictureDiff {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<PortablePictureMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<PortablePictureMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub survivor_map: Vec<Option<usize>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chart_depths: Vec<ChartDepthChange>,
}

impl CanvasPictureDiff {
    pub fn from_slices(
        before_pics: &[Picture],
        after_pics: &[Picture],
        chart_depths: Vec<ChartDepthChange>,
    ) -> Option<Self> {
        let before: Vec<PortablePictureMeta> = before_pics
            .iter()
            .map(PortablePictureMeta::from_picture)
            .collect();
        let after: Vec<PortablePictureMeta> = after_pics
            .iter()
            .map(PortablePictureMeta::from_picture)
            .collect();
        if before == after && chart_depths.is_empty() {
            return None;
        }
        let survivor_map = infer_picture_survivors(&before, &after);
        Some(Self {
            before,
            after,
            survivor_map,
            chart_depths,
        })
    }

    pub fn wire_valid(&self) -> bool {
        if (self.before == self.after && self.chart_depths.is_empty())
            || self.before.len() > MAX_CANVAS_OBJECTS_PER_SHEET
            || self.after.len() > MAX_CANVAS_OBJECTS_PER_SHEET
            || self.chart_depths.len() > MAX_CANVAS_OBJECTS_PER_SHEET
            || !valid_survivor_map(&self.survivor_map, self.before.len(), self.after.len())
            || !self.before.iter().all(PortablePictureMeta::valid)
            || !self.after.iter().all(PortablePictureMeta::valid)
        {
            return false;
        }
        let mut seen_charts = HashSet::with_capacity(self.chart_depths.len());
        self.chart_depths
            .iter()
            .all(|cd| cd.valid() && seen_charts.insert(cd.chart_index))
    }

    pub fn matches(&self, sh: &Sheet, forward: bool) -> bool {
        let expected = if forward { &self.before } else { &self.after };
        sh.pictures.len() == expected.len()
            && expected
                .iter()
                .zip(sh.pictures.iter())
                .all(|(want, live)| want.matches_live(live))
            && self
                .chart_depths
                .iter()
                .all(|cd| cd.matches(sh, forward))
    }

    pub fn apply_committed(
        &self,
        wb: &mut Workbook,
        sheet: usize,
        decoded_assets: &BTreeMap<String, Arc<Vec<u8>>>,
        forward: bool,
    ) {
        // Index any already-loaded picture bytes across the workbook as a fallback pool.
        let mut existing_by_part: BTreeMap<String, Arc<Vec<u8>>> = BTreeMap::new();
        for s in &wb.sheets {
            for p in &s.pictures {
                if let Some(data) = &p.data {
                    existing_by_part
                        .entry(p.part.clone())
                        .or_insert_with(|| data.clone());
                }
            }
        }
        let sh = &mut wb.sheets[sheet];
        let live_before = sh.pictures.clone();

        let next_pics: Vec<Picture> = if forward {
            self.after
                .iter()
                .enumerate()
                .map(|(j, meta)| {
                    let data = self
                        .survivor_map
                        .get(j)
                        .copied()
                        .flatten()
                        .and_then(|bi| live_before.get(bi))
                        .map(|live| live.data.clone())
                        .unwrap_or_else(|| {
                            existing_by_part
                                .get(&meta.part)
                                .or_else(|| decoded_assets.get(&meta.part))
                                .cloned()
                        });
                    meta.to_picture(data)
                })
                .collect()
        } else {
            let mut reverse_map: Vec<Option<usize>> = vec![None; self.before.len()];
            for (j, entry) in self.survivor_map.iter().enumerate() {
                if let Some(bi) = *entry
                    && bi < reverse_map.len()
                    && j < live_before.len()
                {
                    reverse_map[bi] = Some(j);
                }
            }
            self.before
                .iter()
                .enumerate()
                .map(|(bi, meta)| {
                    let data = reverse_map[bi]
                        .and_then(|ai| live_before.get(ai))
                        .map(|live| live.data.clone())
                        .unwrap_or_else(|| {
                            existing_by_part
                                .get(&meta.part)
                                .or_else(|| decoded_assets.get(&meta.part))
                                .cloned()
                        });
                    meta.to_picture(data)
                })
                .collect()
        };

        sh.pictures = next_pics;
        sh.pictures_dirty = true;

        if !self.chart_depths.is_empty() {
            let mut touched_chart = false;
            for cd in &self.chart_depths {
                if let Some(ch) = sh.charts.get_mut(cd.chart_index) {
                    let target_depth = opt_to_depth(if forward {
                        cd.after_depth
                    } else {
                        cd.before_depth
                    });
                    if ch.picture_depth != target_depth {
                        ch.picture_depth = target_depth;
                        touched_chart = true;
                    }
                }
            }
            sh.charts_dirty |= touched_chart;
        }
    }

    pub fn remap_index(&self, old_idx: usize, forward: bool) -> Option<usize> {
        if forward {
            self.survivor_map
                .iter()
                .position(|&bi| bi == Some(old_idx))
        } else {
            self.survivor_map.get(old_idx).copied().flatten()
        }
    }
}

fn infer_picture_survivors(
    before: &[PortablePictureMeta],
    after: &[PortablePictureMeta],
) -> Vec<Option<usize>> {
    let mut map = vec![None; after.len()];
    let mut used = vec![false; before.len()];
    // Pass 1: exact metadata match.
    for (j, a) in after.iter().enumerate() {
        if let Some(i) = before.iter().enumerate().position(|(i, b)| !used[i] && b == a) {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    // Pass 2: same `(part, name)`.
    for (j, a) in after.iter().enumerate() {
        if map[j].is_some() {
            continue;
        }
        if let Some(i) = before
            .iter()
            .enumerate()
            .position(|(i, b)| !used[i] && b.part == a.part && b.name == a.name)
        {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    // Pass 3: same `part`.
    for (j, a) in after.iter().enumerate() {
        if map[j].is_some() {
            continue;
        }
        if let Some(i) = before
            .iter()
            .enumerate()
            .position(|(i, b)| !used[i] && b.part == a.part)
        {
            used[i] = true;
            map[j] = Some(i);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// 4. Atomic Floating Picture -> Cell Image Embed (`_xlfn.DISPIMG`)
// ---------------------------------------------------------------------------

/// Whether a picture may go into or out of this cell on its own.
fn image_cell_writable(wb: &Workbook, sheet: usize, r: u32, c: u32) -> Result<(), &'static str> {
    let sh = wb.sheets.get(sheet).ok_or("目标工作表不存在")?;
    if sh.protection.is_some() {
        let unlocked_by_range = sh
            .protected_ranges
            .iter()
            .any(|pr| pr.contains(r, c) && !pr.has_password());
        if !unlocked_by_range && wb.styles.get(sh.style_of(r, c)).locked {
            return Err("工作表已受保护，目标单元格处于锁定状态");
        }
    }
    if sh.merges.at(r, c).is_some_and(|(r1, c1, _, _)| (r1, c1) != (r, c)) {
        return Err("目标单元格不是合并单元格的左上角，不能放入或取出图片");
    }
    if sh.spilled.contains(&CellRef::new(r, c)) {
        return Err("目标单元格位于动态数组溢出区域，不能放入或取出图片");
    }
    let within = |(r1, c1, r2, c2): (u32, u32, u32, u32)| (r1..=r2).contains(&r) && (c1..=c2).contains(&c);
    if sh.arrays.iter().any(|(_, rect)| within(*rect)) {
        return Err("目标单元格位于数组公式区域，不能放入或取出图片");
    }
    if wb.pivots.iter().any(|p| p.target_sheet == sheet && within(p.rect)) {
        return Err("目标单元格位于数据透视表区域，不能放入或取出图片");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasCellEmbed {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before: ShiftValue,
    pub after: ShiftValue,
    #[serde(default, skip_serializing_if = "is_false")]
    pub before_dynamic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_rich: Option<Vec<RichRun>>,
    pub image_id: String,
    pub image_asset: CellImage,
    #[serde(default, skip_serializing_if = "is_false")]
    pub added_image: bool,
}

impl CanvasCellEmbed {
    pub fn wire_valid(&self) -> bool {
        let expected_formula = format!("_xlfn.DISPIMG(\"{}\",1)", self.image_id);
        self.sheet < MAX_SHEET_INDEX
            && self.row < MAX_ROWS
            && self.col < MAX_COLS
            && valid_shift_value(&self.before)
            && valid_shift_value(&self.after)
            && self.after.formula.as_deref() == Some(expected_formula.as_str())
            && self
                .before_rich
                .as_deref()
                .is_none_or(valid_rich_runs)
            && crate::cell_images::valid_asset(&self.image_id, &self.image_asset)
            && self.image_asset.data.len() <= MAX_CANVAS_PICTURE_BYTES
    }

    pub fn matches_cell(&self, wb: &Workbook, forward: bool) -> bool {
        let Some(sh) = wb.sheets.get(self.sheet) else {
            return false;
        };
        let expected_sv = if forward { &self.before } else { &self.after };
        if ShiftValue::read(sh, self.row, self.col) != *expected_sv {
            return false;
        }
        let expected_rich = if forward {
            self.before_rich.as_deref()
        } else {
            None
        };
        sh.rich.get(&(self.row, self.col)).map(Vec::as_slice) == expected_rich
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) {
        if forward {
            wb.retired_cell_images.remove(&self.image_id);
            wb.cell_images
                .insert(self.image_id.clone(), self.image_asset.clone());
            wb.cell_image_catalog.insert(self.image_id.clone());
            let sh = &mut wb.sheets[self.sheet];
            let cell = Cell {
                value: Value::Text(self.image_asset.alt.clone().into()),
                formula: self.after.formula.as_deref().map(Into::into),
            };
            sh.set_with_dynamic_declaration(self.row, self.col, cell, false);
            if sh.rich.remove(&(self.row, self.col)).is_some() {
                sh.rich_dirty = true;
            }
        } else {
            {
                let sh = &mut wb.sheets[self.sheet];
                sh.set_with_dynamic_declaration(
                    self.row,
                    self.col,
                    self.before.to_cell(),
                    self.before_dynamic,
                );
                match &self.before_rich {
                    Some(runs) => {
                        sh.rich.insert((self.row, self.col), runs.clone());
                        sh.rich_dirty = true;
                    }
                    None => {
                        if sh.rich.remove(&(self.row, self.col)).is_some() {
                            sh.rich_dirty = true;
                        }
                    }
                }
            }
            if self.added_image {
                crate::cell_images::undo_image_additions(
                    wb,
                    std::iter::once(self.image_id.clone()),
                );
            }
        }
    }

    pub fn to_op(&self, forward: bool, site: u32, ts: u64) -> Op {
        let sv = if forward { &self.after } else { &self.before };
        Op {
            sheet: self.sheet,
            row: self.row,
            col: self.col,
            value: sv.value.clone(),
            formula: sv.formula.as_deref().map(Into::into),
            ts,
            site,
        }
    }
}

/// Most cells one transaction may empty. The size of their pictures usually sets the limit.
pub const MAX_CANVAS_RELEASED_CELLS: usize = 256;

/// A cell emptied by [`CanvasCellRelease`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReleasedCell {
    pub row: u32,
    pub col: u32,
    pub before: ShiftValue,
    #[serde(default, skip_serializing_if = "is_false")]
    pub before_dynamic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_rich: Option<Vec<RichRun>>,
    pub image_id: String,
}

/// The way back from [`CanvasCellEmbed`]: cells give up their pictures, which the same transaction
/// adds to the sheet as floating ones. Needs `cell_float_version >= 1` in the whole room.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasCellRelease {
    pub sheet: usize,
    pub cells: Vec<ReleasedCell>,
    /// The pictures of these cells, so that every peer can undo.
    pub images: crate::cell_images::Assets,
}

impl CanvasCellRelease {
    fn read(wb: &Workbook, sheet: usize, coords: &[(u32, u32)]) -> Result<Self, CanvasPatchError> {
        use CanvasPatchError::{CellWriteBlocked, InvalidPayload};
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if coords.len() > MAX_CANVAS_RELEASED_CELLS {
            return Err(InvalidPayload("一次最多转换 256 张单元格图片"));
        }
        let mut out = Self { sheet, cells: Vec::new(), images: Default::default() };
        for &(row, col) in coords {
            image_cell_writable(wb, sheet, row, col).map_err(CellWriteBlocked)?;
            let before = ShiftValue::read(sh, row, col);
            let formula = before.formula.as_deref().filter(|f| crate::cell_images::is_direct_image_formula(f));
            let image = formula
                .and_then(|f| crate::cell_images::resolve(wb, sheet, row, col, f))
                .filter(|image| !image.remote)
                .ok_or(InvalidPayload("单元格里没有内嵌图片"))?;
            let asset = wb.cell_images.get(&image.source).ok_or(InvalidPayload("单元格图片数据尚未就绪"))?;
            if asset.data.len() > MAX_CANVAS_PICTURE_BYTES {
                return Err(CanvasPatchError::PictureTooLarge {
                    max_bytes: MAX_CANVAS_PICTURE_BYTES,
                    actual_bytes: asset.data.len(),
                });
            }
            out.images.insert(image.source.clone(), asset.clone());
            out.cells.push(ReleasedCell {
                row,
                col,
                before,
                before_dynamic: sh.is_declared_dynamic_formula(row, col),
                before_rich: sh.rich.get(&(row, col)).cloned(),
                image_id: image.source,
            });
        }
        Ok(out)
    }

    pub fn wire_valid(&self) -> bool {
        let mut coords = HashSet::new();
        let ids: HashSet<&String> = self.cells.iter().map(|c| &c.image_id).collect();
        self.sheet < MAX_SHEET_INDEX
            && (1..=MAX_CANVAS_RELEASED_CELLS).contains(&self.cells.len())
            && self.cells.iter().all(|c| {
                c.row < MAX_ROWS
                    && c.col < MAX_COLS
                    && coords.insert((c.row, c.col))
                    && valid_shift_value(&c.before)
                    && c.before.formula.as_deref().is_some_and(crate::cell_images::is_direct_image_formula)
                    && c.before_rich.as_deref().is_none_or(valid_rich_runs)
            })
            && ids.len() == self.images.len()
            && self.images.iter().all(|(id, image)| {
                ids.contains(id)
                    && crate::cell_images::valid_asset(id, image)
                    && image.data.len() <= MAX_CANVAS_PICTURE_BYTES
            })
    }

    fn matches_cells(&self, wb: &Workbook, forward: bool) -> bool {
        // A member who opened the saved file has the same formula in the file's spelling.
        fn formula(v: &ShiftValue) -> Option<&str> {
            let f = v.formula.as_deref()?.trim_start_matches('=');
            Some(f.strip_prefix("_xlfn.").unwrap_or(f))
        }
        wb.sheets.get(self.sheet).is_some_and(|sh| {
            self.cells.iter().all(|c| {
                let now = ShiftValue::read(sh, c.row, c.col);
                let rich = sh.rich.get(&(c.row, c.col));
                if forward {
                    formula(&now).is_some() && formula(&now) == formula(&c.before) && rich == c.before_rich.as_ref()
                } else {
                    now == ShiftValue { value: ValueWire::Empty, formula: None } && rich.is_none()
                }
            })
        })
    }

    fn apply_committed(&self, wb: &mut Workbook, forward: bool) {
        if !forward {
            for (id, image) in &self.images {
                wb.retired_cell_images.remove(id);
                wb.cell_images.insert(id.clone(), image.clone());
                wb.cell_image_catalog.insert(id.clone());
            }
        }
        let sh = &mut wb.sheets[self.sheet];
        for c in &self.cells {
            let mut cell = Cell::default();
            let mut rich = None;
            if !forward {
                cell = c.before.to_cell();
                cell.value = Value::Text(self.images[&c.image_id].alt.clone().into());
                rich = c.before_rich.clone();
            }
            sh.set_with_dynamic_declaration(c.row, c.col, cell, !forward && c.before_dynamic);
            sh.rich_dirty |= match rich {
                Some(runs) => {
                    sh.rich.insert((c.row, c.col), runs);
                    true
                }
                None => sh.rich.remove(&(c.row, c.col)).is_some(),
            };
        }
        if forward {
            // Other cells may show the same picture.
            crate::cell_images::undo_image_additions(wb, self.images.keys().cloned());
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        let cells = self.cells.iter().map(|c| {
            std::mem::size_of::<ReleasedCell>()
                + c.before.estimated_bytes()
                + crate::undo::estimate_rich_runs_opt_bytes(&c.before_rich)
                + c.image_id.len()
        });
        let images = self.images.iter().map(|(id, image)| {
            std::mem::size_of::<CellImage>() + id.len() + image.data.len() + image.alt.len() + image.ext.len()
        });
        cells.sum::<usize>() + images.sum::<usize>()
    }
}

// ---------------------------------------------------------------------------
// 5. Per-Sheet & Unified Multi-Sheet Canvas Transaction Patch
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasSheetPatch {
    pub sheet: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub textboxes: Option<CanvasTextBoxDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charts: Option<CanvasChartDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pictures: Option<CanvasPictureDiff>,
}

impl CanvasSheetPatch {
    pub fn is_empty(&self) -> bool {
        self.textboxes.is_none() && self.charts.is_none() && self.pictures.is_none()
    }

    pub fn wire_valid(&self) -> bool {
        self.sheet < MAX_SHEET_INDEX
            && !self.is_empty()
            && self
                .textboxes
                .as_ref()
                .is_none_or(CanvasTextBoxDiff::wire_valid)
            && self.charts.as_ref().is_none_or(CanvasChartDiff::wire_valid)
            && self
                .pictures
                .as_ref()
                .is_none_or(CanvasPictureDiff::wire_valid)
    }

    pub fn matches(&self, sh: &Sheet, forward: bool) -> bool {
        self.textboxes
            .as_ref()
            .is_none_or(|d| d.matches(sh, forward))
            && self.charts.as_ref().is_none_or(|d| d.matches(sh, forward))
            && self
                .pictures
                .as_ref()
                .is_none_or(|d| d.matches(sh, forward))
    }
}

/// Recommended post-commit canvas focus target for the originating peer after a
/// committed `CanvasObjectsPatch` applies (Forward, Undo, or Redo).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanvasPostCommitFocus {
    Shape { sheet: usize, index: usize, id: u32 },
    Chart { sheet: usize, index: usize },
    Picture { sheet: usize, index: usize },
    GridCell { sheet: usize, row: u32, col: u32 },
    Clear { sheet: usize },
}

/// Unified portable CAS-checked collaborative room transaction patch covering
/// Shapes/TextBoxes, Charts, Floating Pictures, and atomic Picture-to-Cell embed.
///
/// The top-level `canvas_sheets` field is mutually disjoint from every other
/// `TxPatch` variant (`ConditionalPaste`, `CellShift`, `AxisPermute`,
/// `DefinedNames`, `SheetTab`) so `#[serde(untagged)]` deserialization is unambiguous.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasObjectsPatch {
    pub label: String,
    pub sheet_names: Vec<(usize, String)>,
    pub canvas_sheets: Vec<CanvasSheetPatch>,
    /// Deduplicated raw picture bytes (`part -> base64`) carried ONLY for inserted
    /// or deleted picture parts. Pure move/resize/rotate/crop/z-order patches leave
    /// this map empty (0 image bytes on the wire).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub picture_assets: BTreeMap<String, String>,
    /// Optional atomic cell-image embed (`_xlfn.DISPIMG`) paired with removing a
    /// floating picture in `canvas_sheets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_embed: Option<CanvasCellEmbed>,
    /// Cells emptied because their pictures become floating ones in `canvas_sheets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_release: Option<CanvasCellRelease>,
    /// Never sent. Only the deletion kept in the local history carries it.
    #[serde(skip)]
    pub deleted_media: DeletedMedia,
}

/// Bytes of deleted pictures that are too large to travel with the patch.
///
/// The history owns them, so undo finds them after leaving the room or once caches have moved
/// on, and dropping the history entry frees them. They say nothing about the edit itself, so
/// they do not take part in comparing patches.
#[derive(Clone, Default)]
pub struct DeletedMedia(BTreeMap<[u8; 32], Arc<Vec<u8>>>);

impl DeletedMedia {
    pub(crate) fn get(&self, sha256: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        self.0.get(sha256).cloned()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.0.values().map(|data| data.len()).sum()
    }
}

impl PartialEq for DeletedMedia {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for DeletedMedia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeletedMedia({} pictures, {} bytes)", self.0.len(), self.bytes())
    }
}

impl CanvasObjectsPatch {
    /// Collect the bytes that undoing this deletion will need. Call it before applying the
    /// patch, while `wb` still has the pictures.
    pub fn keep_deleted_media(&mut self, wb: &Workbook) {
        for sp in &self.canvas_sheets {
            let (Some(pd), Some(sh)) = (&sp.pictures, wb.sheets.get(sp.sheet)) else { continue };
            for (i, meta) in pd.before.iter().enumerate() {
                let Some(sha256) = meta.sha256 else { continue };
                if self.picture_assets.contains_key(&meta.part)
                    || self.deleted_media.0.contains_key(&sha256)
                    || pd.after.iter().any(|m| m.part == meta.part)
                {
                    continue;
                }
                let live = sh
                    .pictures
                    .get(i)
                    .filter(|p| p.part == meta.part)
                    .or_else(|| sh.pictures.iter().find(|p| p.part == meta.part));
                if let Some(pic) = live
                    && let Some(data) =
                        pic.data.clone().or_else(|| wb.read_picture_bytes(pic).map(Arc::new))
                    && crate::pic::MediaDigest::of_arc(&data).sha256 == sha256
                {
                    self.deleted_media.0.insert(sha256, data);
                }
            }
        }
    }

    /// Prepare a collaborative patch for a worksheet's Shapes / TextBoxes (`sheet.textboxes`).
    pub fn prepare_textboxes(
        wb: &Workbook,
        sheet: usize,
        after: &[TextBox],
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if !sheet_allows_object_edit(sh) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        let diff = CanvasTextBoxDiff::from_slices(&sh.textboxes, after)
            .ok_or(CanvasPatchError::NoChange)?;
        let patch = Self {
            label: sanitize_label(label.into(), "编辑形状"),
            sheet_names: vec![(sheet, sh.name.clone())],
            canvas_sheets: vec![CanvasSheetPatch {
                sheet,
                textboxes: Some(diff),
                charts: None,
                pictures: None,
            }],
            picture_assets: BTreeMap::new(),
            cell_embed: None,
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("形状数据超限或格式无效"));
        }
        Ok(patch)
    }

    /// Prepare a collaborative patch for a worksheet's Charts (`sheet.charts`).
    pub fn prepare_charts(
        wb: &Workbook,
        sheet: usize,
        after: &[Chart],
        deleted_after: &[(String, String)],
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if !sheet_allows_object_edit(sh) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        let diff = CanvasChartDiff::from_slices(
            sh.charts.as_slice(),
            after,
            &sh.deleted_charts,
            deleted_after,
        )
        .ok_or(CanvasPatchError::NoChange)?;
        let patch = Self {
            label: sanitize_label(label.into(), "编辑图表"),
            sheet_names: vec![(sheet, sh.name.clone())],
            canvas_sheets: vec![CanvasSheetPatch {
                sheet,
                textboxes: None,
                charts: Some(diff),
                pictures: None,
            }],
            picture_assets: BTreeMap::new(),
            cell_embed: None,
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("图表数据超限或格式无效"));
        }
        Ok(patch)
    }

    /// Prepare a collaborative / atomic two-sheet patch that moves a single standard chart
    /// from `from_sheet` to `to_sheet`, automatically qualifying unqualified data references
    /// with the source sheet name so cross-sheet charts keep live data links intact.
    pub fn prepare_move_chart(
        wb: &Workbook,
        from_sheet: usize,
        chart_idx: usize,
        to_sheet: usize,
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        if from_sheet == to_sheet {
            return Err(CanvasPatchError::NoChange);
        }
        let src = wb.sheets.get(from_sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        let dst = wb.sheets.get(to_sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        Self::prepare_chart_pair(src, from_sheet, chart_idx, dst, to_sheet, label)
    }

    /// Prepare against the exact sheet the caller will append, without touching the live book.
    pub fn prepare_move_chart_to_append(
        wb: &Workbook,
        from_sheet: usize,
        chart_idx: usize,
        dst: &Sheet,
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let src = wb
            .sheets
            .get(from_sheet)
            .ok_or(CanvasPatchError::InvalidSheet)?;
        Self::prepare_chart_pair(src, from_sheet, chart_idx, dst, wb.sheets.len(), label)
    }

    fn prepare_chart_pair(
        src: &Sheet,
        from_sheet: usize,
        chart_idx: usize,
        dst: &Sheet,
        to_sheet: usize,
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        if !sheet_allows_object_edit(src) || !sheet_allows_object_edit(dst) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        let Some(orig) = src.charts.get(chart_idx) else {
            return Err(CanvasPatchError::NoChange);
        };
        if orig.is_chartex || matches!(orig.kind, ChartKind::Unknown) {
            return Err(CanvasPatchError::InvalidPayload(
                "外部扩展图表为只读部件，暂不支持跨工作表移动",
            ));
        }
        let mut src_after = src.charts.to_vec();
        let mut moved = src_after.remove(chart_idx);
        let mut src_deleted = src.deleted_charts.clone();
        if !moved.part.is_empty() && !moved.drawing.is_empty() {
            src_deleted.push((moved.drawing.clone(), moved.part.clone()));
        }

        moved.qualify_unqualified_refs_with_sheet(&src.name);
        moved.uid = ChartUid::next();
        moved.part.clear();
        moved.drawing.clear();
        moved.picture_depth = usize::MAX;
        moved.content_dirty = true;
        if moved.placement.is_free() {
            let (r1, c1, _, _) = moved.anchor;
            moved.anchor = (r1, c1, r1 + 1, c1 + 1);
            moved.sync_free_anchor_span_on_sheet(dst);
        }

        let mut dst_after = dst.charts.to_vec();
        dst_after.push(moved);

        let src_diff = CanvasChartDiff::from_slices(
            src.charts.as_slice(),
            &src_after,
            &src.deleted_charts,
            &src_deleted,
        )
        .ok_or(CanvasPatchError::NoChange)?;
        let dst_diff = CanvasChartDiff::from_slices(
            dst.charts.as_slice(),
            &dst_after,
            &dst.deleted_charts,
            &dst.deleted_charts,
        )
        .ok_or(CanvasPatchError::NoChange)?;

        let patch = Self {
            label: sanitize_label(label.into(), "移动图表"),
            sheet_names: vec![(from_sheet, src.name.clone()), (to_sheet, dst.name.clone())],
            canvas_sheets: vec![
                CanvasSheetPatch {
                    sheet: from_sheet,
                    textboxes: None,
                    charts: Some(src_diff),
                    pictures: None,
                },
                CanvasSheetPatch {
                    sheet: to_sheet,
                    textboxes: None,
                    charts: Some(dst_diff),
                    pictures: None,
                },
            ],
            picture_assets: BTreeMap::new(),
            cell_embed: None,
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("移动图表载荷超限或格式无效"));
        }
        Ok(patch)
    }

    /// Prepare a collaborative patch for a single worksheet's Floating Pictures
    /// (plus any coupled `ChartDepthChange` adjustments).
    pub fn prepare_pictures(
        wb: &Workbook,
        sheet: usize,
        after: &[Picture],
        chart_depths: Vec<ChartDepthChange>,
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        Self::prepare_multi_sheet_pictures(
            wb,
            &[(sheet, after.to_vec(), chart_depths)],
            label,
        )
    }

    /// Prepare a multi-sheet Floating Picture patch (e.g. AI Python inserting charts/pictures
    /// across multiple worksheets in one atomic room transaction).
    pub fn prepare_multi_sheet_pictures(
        wb: &Workbook,
        edits: &[(usize, Vec<Picture>, Vec<ChartDepthChange>)],
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        if edits.is_empty() {
            return Err(CanvasPatchError::NoChange);
        }
        if edits.len() > MAX_CANVAS_SHEETS_PER_TX {
            return Err(CanvasPatchError::InvalidPayload("单次涉及工作表数超限"));
        }
        let mut sheet_names = Vec::new();
        let mut canvas_sheets = Vec::new();
        let mut seen_sheets = BTreeSet::new();
        let mut picture_assets = BTreeMap::new();
        let mut total_raw_bytes = 0usize;

        for (sheet, after, depths) in edits {
            if !seen_sheets.insert(*sheet) {
                return Err(CanvasPatchError::InvalidPayload("工作表重复出现"));
            }
            let sh = wb.sheets.get(*sheet).ok_or(CanvasPatchError::InvalidSheet)?;
            if !sheet_allows_object_edit(sh) {
                return Err(CanvasPatchError::ProtectedSheet);
            }
            let Some(mut diff) = CanvasPictureDiff::from_slices(&sh.pictures, after, depths.clone())
            else {
                continue;
            };
            collect_picture_assets_for_diff(
                wb,
                &sh.pictures,
                after,
                &mut diff,
                &mut picture_assets,
                &mut total_raw_bytes,
            )?;
            sheet_names.push((*sheet, sh.name.clone()));
            canvas_sheets.push(CanvasSheetPatch {
                sheet: *sheet,
                textboxes: None,
                charts: None,
                pictures: Some(diff),
            });
        }
        if canvas_sheets.is_empty() {
            return Err(CanvasPatchError::NoChange);
        }
        let patch = Self {
            label: sanitize_label(label.into(), "编辑图片"),
            sheet_names,
            canvas_sheets,
            picture_assets,
            cell_embed: None,
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("图片数据超限或格式无效"));
        }
        Ok(patch)
    }

    /// Prepare an atomic combined Picture + TextBox edit on a single worksheet
    /// (e.g. Delete selected floating pictures + textboxes together in one Undo step).
    pub fn prepare_pictures_and_textboxes(
        wb: &Workbook,
        sheet: usize,
        after_pics: &[Picture],
        chart_depths: Vec<ChartDepthChange>,
        after_tbs: &[TextBox],
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if !sheet_allows_object_edit(sh) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        let mut pic_diff = CanvasPictureDiff::from_slices(&sh.pictures, after_pics, chart_depths);
        let tb_diff = CanvasTextBoxDiff::from_slices(&sh.textboxes, after_tbs);
        if pic_diff.is_none() && tb_diff.is_none() {
            return Err(CanvasPatchError::NoChange);
        }
        let mut picture_assets = BTreeMap::new();
        let mut total_raw_bytes = 0usize;
        if let Some(diff) = &mut pic_diff {
            collect_picture_assets_for_diff(
                wb,
                &sh.pictures,
                after_pics,
                diff,
                &mut picture_assets,
                &mut total_raw_bytes,
            )?;
        }
        let patch = Self {
            label: sanitize_label(label.into(), "编辑画布对象"),
            sheet_names: vec![(sheet, sh.name.clone())],
            canvas_sheets: vec![CanvasSheetPatch {
                sheet,
                textboxes: tb_diff,
                charts: None,
                pictures: pic_diff,
            }],
            picture_assets,
            cell_embed: None,
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("画布对象数据超限或格式无效"));
        }
        Ok(patch)
    }

    /// Prepare an atomic deletion of a mixed set of charts, floating pictures and
    /// shapes/text boxes on one worksheet (e.g. Go To → Objects, then Delete) as a
    /// single room transaction and therefore a single room Undo step.
    pub fn prepare_delete_objects(
        wb: &Workbook,
        sheet: usize,
        charts: &[usize],
        pictures: &[usize],
        shapes: &[usize],
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if !sheet_allows_object_edit(sh) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        let plan = CanvasDeletePlan::new(sh, charts, pictures, shapes)
            .ok_or(CanvasPatchError::InvalidPayload("对象已不存在，请重新选择"))?;
        let tb_diff = CanvasTextBoxDiff::from_slices(&sh.textboxes, &plan.shapes_after);
        let chart_diff = CanvasChartDiff::from_slices(
            sh.charts.as_slice(),
            &plan.charts_after,
            &sh.deleted_charts,
            &plan.deleted_charts_after,
        );
        let mut pic_diff = CanvasPictureDiff::from_slices(&sh.pictures, &plan.pictures_after, Vec::new());
        if tb_diff.is_none() && chart_diff.is_none() && pic_diff.is_none() {
            return Err(CanvasPatchError::NoChange);
        }
        let mut picture_assets = BTreeMap::new();
        let mut total_raw_bytes = 0usize;
        if let Some(diff) = &mut pic_diff {
            collect_picture_assets_for_diff(
                wb,
                &sh.pictures,
                &plan.pictures_after,
                diff,
                &mut picture_assets,
                &mut total_raw_bytes,
            )?;
        }
        let patch = Self {
            label: sanitize_label(label.into(), "删除对象"),
            sheet_names: vec![(sheet, sh.name.clone())],
            canvas_sheets: vec![CanvasSheetPatch {
                sheet,
                textboxes: tb_diff,
                charts: chart_diff,
                pictures: pic_diff,
            }],
            picture_assets,
            cell_embed: None,
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("画布对象数据超限或格式无效"));
        }
        Ok(patch)
    }

    /// Prepare an atomic floating-picture-to-cell embed transaction: removes
    /// `sheet.pictures[pic_index]`, decrements `chart.picture_depth` for any chart
    /// above it, registers `image_asset` under `image_id`, and writes
    /// `_xlfn.DISPIMG("<image_id>",1)` into `anchor`.
    pub fn prepare_embed_picture_to_cell(
        wb: &Workbook,
        sheet: usize,
        pic_index: usize,
        anchor: (u32, u32),
        image_id: String,
        image_asset: CellImage,
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if !sheet_allows_object_edit(sh) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        if pic_index >= sh.pictures.len() {
            return Err(CanvasPatchError::InvalidPayload("目标浮动图片不存在"));
        }
        if !crate::cell_images::valid_asset(&image_id, &image_asset) {
            return Err(CanvasPatchError::InvalidPayload("单元格图片资源无效"));
        }
        if image_asset.data.len() > MAX_CANVAS_PICTURE_BYTES {
            return Err(CanvasPatchError::PictureTooLarge {
                max_bytes: MAX_CANVAS_PICTURE_BYTES,
                actual_bytes: image_asset.data.len(),
            });
        }

        let (row, col) = anchor;
        let formula = format!("_xlfn.DISPIMG(\"{image_id}\",1)");
        let embed = CanvasCellEmbed {
            sheet,
            row,
            col,
            before: ShiftValue::read(sh, row, col),
            after: ShiftValue {
                value: ValueWire::Empty,
                formula: Some(formula),
            },
            before_dynamic: sh.is_declared_dynamic_formula(row, col),
            before_rich: sh.rich.get(&(row, col)).cloned(),
            added_image: !wb.cell_images.contains_key(&image_id),
            image_id,
            image_asset,
        };
        image_cell_writable(wb, sheet, row, col).map_err(CanvasPatchError::CellWriteBlocked)?;

        let mut after_pics = sh.pictures.clone();
        after_pics.remove(pic_index);
        let mut chart_depths = Vec::new();
        for (ci, ch) in sh.charts.iter().enumerate() {
            if ch.picture_depth != usize::MAX && pic_index < ch.picture_depth {
                chart_depths.push(ChartDepthChange {
                    chart_index: ci,
                    chart_part: ch.part.clone(),
                    before_depth: depth_to_opt(ch.picture_depth),
                    after_depth: depth_to_opt(ch.picture_depth - 1),
                });
            }
        }
        let mut pic_diff = CanvasPictureDiff::from_slices(&sh.pictures, &after_pics, chart_depths)
            .ok_or(CanvasPatchError::NoChange)?;

        let mut picture_assets = BTreeMap::new();
        let mut total_raw_bytes = embed.image_asset.data.len();
        collect_picture_assets_for_diff(
            wb,
            &sh.pictures,
            &after_pics,
            &mut pic_diff,
            &mut picture_assets,
            &mut total_raw_bytes,
        )?;

        let patch = Self {
            label: sanitize_label(label.into(), "图片嵌入单元格"),
            sheet_names: vec![(sheet, sh.name.clone())],
            canvas_sheets: vec![CanvasSheetPatch {
                sheet,
                textboxes: None,
                charts: None,
                pictures: Some(pic_diff),
            }],
            picture_assets,
            cell_embed: Some(embed),
            cell_release: None,
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("图片嵌入单元格载荷无效"));
        }
        Ok(patch)
    }

    /// Prepare the way back: the pictures of `coords` leave their cells and `added` joins the
    /// sheet's floating pictures, in one transaction.
    pub fn prepare_float_cell_pictures(
        wb: &Workbook,
        sheet: usize,
        coords: &[(u32, u32)],
        added: Vec<Picture>,
        label: impl Into<String>,
    ) -> Result<Self, CanvasPatchError> {
        let sh = wb.sheets.get(sheet).ok_or(CanvasPatchError::InvalidSheet)?;
        if !sheet_allows_object_edit(sh) {
            return Err(CanvasPatchError::ProtectedSheet);
        }
        let release = CanvasCellRelease::read(wb, sheet, coords)?;
        let mut after = sh.pictures.clone();
        after.extend(added);
        let mut diff = CanvasPictureDiff::from_slices(&sh.pictures, &after, Vec::new())
            .ok_or(CanvasPatchError::NoChange)?;
        let mut picture_assets = BTreeMap::new();
        let mut total_raw_bytes = release.images.values().map(|image| image.data.len()).sum();
        collect_picture_assets_for_diff(
            wb,
            &sh.pictures,
            &after,
            &mut diff,
            &mut picture_assets,
            &mut total_raw_bytes,
        )?;
        let patch = Self {
            label: sanitize_label(label.into(), "单元格图片转为浮动图片"),
            sheet_names: vec![(sheet, sh.name.clone())],
            canvas_sheets: vec![CanvasSheetPatch {
                sheet,
                textboxes: None,
                charts: None,
                pictures: Some(diff),
            }],
            picture_assets,
            cell_embed: None,
            cell_release: Some(release),
            deleted_media: DeletedMedia::default(),
        };
        if !patch.wire_valid() {
            return Err(CanvasPatchError::InvalidPayload("单元格图片转为浮动图片的数据超限或无效"));
        }
        Ok(patch)
    }

    pub fn label(&self) -> &str {
        if self.label.is_empty() {
            "编辑画布对象"
        } else {
            self.label.as_str()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.canvas_sheets.is_empty() && self.cell_embed.is_none() && self.cell_release.is_none()
    }

    pub fn target_sheet(&self) -> usize {
        self.cell_embed
            .as_ref()
            .map(|e| e.sheet)
            .or_else(|| self.canvas_sheets.first().map(|s| s.sheet))
            .or_else(|| self.sheet_names.first().map(|(i, _)| *i))
            .unwrap_or(0)
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut out: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn cell_op_count_for_phase(&self, _forward: bool) -> usize {
        self.cell_coords().len()
    }

    /// Cells written together with the objects.
    pub fn cell_coords(&self) -> Vec<(usize, u32, u32)> {
        let embed = self.cell_embed.iter().map(|e| (e.sheet, e.row, e.col));
        let release = self.cell_release.iter().flat_map(|r| r.cells.iter().map(|c| (r.sheet, c.row, c.col)));
        embed.chain(release).collect()
    }

    /// The writes to these cells for last-writer-wins accounting, with timestamps from `first_ts`.
    pub fn cell_ops(&self, forward: bool, site: u32, first_ts: u64) -> Vec<Op> {
        if let Some(embed) = &self.cell_embed {
            return vec![embed.to_op(forward, site, first_ts)];
        }
        let Some(release) = &self.cell_release else {
            return Vec::new();
        };
        let op = |(ts, c): (u64, &ReleasedCell)| Op {
            sheet: release.sheet,
            row: c.row,
            col: c.col,
            value: ValueWire::Empty,
            formula: c.before.formula.as_deref().filter(|_| !forward).map(Into::into),
            ts,
            site,
        };
        (first_ts..).zip(&release.cells).map(op).collect()
    }

    /// Protection and layout of the cells this patch writes to.
    pub fn check_cells_writable(&self, wb: &Workbook) -> Result<(), &'static str> {
        self.cell_coords().into_iter().try_for_each(|(sheet, row, col)| image_cell_writable(wb, sheet, row, col))
    }

    /// Raw bytes of the cell pictures carried along.
    fn cell_image_bytes(&self) -> usize {
        let embed = self.cell_embed.iter().map(|e| &e.image_asset);
        let release = self.cell_release.iter().flat_map(|r| r.images.values());
        embed.chain(release).map(|image| image.data.len()).sum()
    }

    pub fn uses_chart_filter(&self) -> bool {
        self.canvas_sheets
            .iter()
            .any(|s| s.charts.as_ref().is_some_and(CanvasChartDiff::uses_chart_filter))
    }

    pub fn affects_charts(&self, sheet: usize) -> bool {
        self.canvas_sheets.iter().any(|s| {
            s.sheet == sheet
                && (s.charts.is_some()
                    || s.pictures
                        .as_ref()
                        .is_some_and(|p| !p.chart_depths.is_empty()))
        })
    }

    pub fn affects_pictures(&self, sheet: usize) -> bool {
        self.canvas_sheets
            .iter()
            .any(|s| s.sheet == sheet && s.pictures.is_some())
    }

    pub fn affects_textboxes(&self, sheet: usize) -> bool {
        self.canvas_sheets
            .iter()
            .any(|s| s.sheet == sheet && s.textboxes.is_some())
    }

    pub fn remap_picture_index(&self, sheet: usize, old_idx: usize, forward: bool) -> Option<usize> {
        let Some(diff) = self
            .canvas_sheets
            .iter()
            .find(|s| s.sheet == sheet)
            .and_then(|s| s.pictures.as_ref())
        else {
            return Some(old_idx);
        };
        diff.remap_index(old_idx, forward)
    }

    pub fn remap_chart_index(&self, sheet: usize, old_idx: usize, forward: bool) -> Option<usize> {
        let Some(diff) = self
            .canvas_sheets
            .iter()
            .find(|s| s.sheet == sheet)
            .and_then(|s| s.charts.as_ref())
        else {
            return Some(old_idx);
        };
        diff.remap_index(old_idx, forward)
    }

    pub fn remap_textbox_index(&self, sheet: usize, old_idx: usize, forward: bool) -> Option<usize> {
        let Some(diff) = self
            .canvas_sheets
            .iter()
            .find(|s| s.sheet == sheet)
            .and_then(|s| s.textboxes.as_ref())
        else {
            return Some(old_idx);
        };
        diff.remap_index(old_idx, forward)
    }

    pub fn post_commit_focus(&self, forward: bool) -> Option<CanvasPostCommitFocus> {
        if let Some(embed) = &self.cell_embed {
            if forward {
                return Some(CanvasPostCommitFocus::GridCell {
                    sheet: embed.sheet,
                    row: embed.row,
                    col: embed.col,
                });
            }
            if let Some(sp) = self.canvas_sheets.iter().find(|s| s.sheet == embed.sheet)
                && let Some(pd) = &sp.pictures
            {
                let restored = (0..pd.before.len())
                    .find(|bi| !pd.survivor_map.contains(&Some(*bi)))
                    .unwrap_or(0);
                if restored < pd.before.len() {
                    return Some(CanvasPostCommitFocus::Picture {
                        sheet: embed.sheet,
                        index: restored,
                    });
                }
            }
            return Some(CanvasPostCommitFocus::Clear { sheet: embed.sheet });
        }
        if let Some(CanvasCellRelease { sheet, cells, .. }) = &self.cell_release {
            let sheet = *sheet;
            if !forward {
                let ReleasedCell { row, col, .. } = cells[0];
                return Some(CanvasPostCommitFocus::GridCell { sheet, row, col });
            }
            if cells.len() > 1 {
                return Some(CanvasPostCommitFocus::Clear { sheet });
            }
        }

        let sp = self.canvas_sheets.first()?;
        let sheet = sp.sheet;
        if let Some(td) = &sp.textboxes {
            if forward {
                if let Some(j) = td.survivor_map.iter().rposition(Option::is_none) {
                    return Some(CanvasPostCommitFocus::Shape {
                        sheet,
                        index: j,
                        id: td.after[j].id,
                    });
                }
                if let Some(j) = td.after.iter().enumerate().find_map(|(j, a)| {
                    let bi = td.survivor_map.get(j).copied().flatten()?;
                    (td.before.get(bi) != Some(a)).then_some(j)
                }) {
                    return Some(CanvasPostCommitFocus::Shape {
                        sheet,
                        index: j,
                        id: td.after[j].id,
                    });
                }
                if td.after.len() < td.before.len() {
                    return Some(CanvasPostCommitFocus::Clear { sheet });
                }
            } else {
                if let Some(bi) = (0..td.before.len()).find(|bi| !td.survivor_map.contains(&Some(*bi))) {
                    return Some(CanvasPostCommitFocus::Shape {
                        sheet,
                        index: bi,
                        id: td.before[bi].id,
                    });
                }
                if let Some(bi) = td.after.iter().enumerate().find_map(|(j, a)| {
                    let bi = td.survivor_map.get(j).copied().flatten()?;
                    (td.before.get(bi) != Some(a)).then_some(bi)
                }) {
                    return Some(CanvasPostCommitFocus::Shape {
                        sheet,
                        index: bi,
                        id: td.before[bi].id,
                    });
                }
                if td.before.len() < td.after.len() {
                    return Some(CanvasPostCommitFocus::Clear { sheet });
                }
            }
        }
        if let Some(cd) = &sp.charts {
            if forward {
                if let Some(j) = cd.survivor_map.iter().rposition(Option::is_none) {
                    return Some(CanvasPostCommitFocus::Chart { sheet, index: j });
                }
                if let Some(j) = cd.after.iter().enumerate().find_map(|(j, a)| {
                    let bi = cd.survivor_map.get(j).copied().flatten()?;
                    (cd.before.get(bi) != Some(a)).then_some(j)
                }) {
                    return Some(CanvasPostCommitFocus::Chart { sheet, index: j });
                }
                if cd.after.len() < cd.before.len() {
                    return Some(CanvasPostCommitFocus::Clear { sheet });
                }
            } else {
                if let Some(bi) = (0..cd.before.len()).find(|bi| !cd.survivor_map.contains(&Some(*bi))) {
                    return Some(CanvasPostCommitFocus::Chart { sheet, index: bi });
                }
                if let Some(bi) = cd.after.iter().enumerate().find_map(|(j, a)| {
                    let bi = cd.survivor_map.get(j).copied().flatten()?;
                    (cd.before.get(bi) != Some(a)).then_some(bi)
                }) {
                    return Some(CanvasPostCommitFocus::Chart { sheet, index: bi });
                }
                if cd.before.len() < cd.after.len() {
                    return Some(CanvasPostCommitFocus::Clear { sheet });
                }
            }
        }
        if let Some(pd) = &sp.pictures {
            if forward {
                if let Some(j) = pd.survivor_map.iter().rposition(Option::is_none) {
                    return Some(CanvasPostCommitFocus::Picture { sheet, index: j });
                }
                if let Some(j) = pd.after.iter().enumerate().find_map(|(j, a)| {
                    let bi = pd.survivor_map.get(j).copied().flatten()?;
                    (pd.before.get(bi) != Some(a)).then_some(j)
                }) {
                    return Some(CanvasPostCommitFocus::Picture { sheet, index: j });
                }
                if pd.after.len() < pd.before.len() {
                    return Some(CanvasPostCommitFocus::Clear { sheet });
                }
            } else {
                if let Some(bi) = (0..pd.before.len()).find(|bi| !pd.survivor_map.contains(&Some(*bi))) {
                    return Some(CanvasPostCommitFocus::Picture { sheet, index: bi });
                }
                if let Some(bi) = pd.after.iter().enumerate().find_map(|(j, a)| {
                    let bi = pd.survivor_map.get(j).copied().flatten()?;
                    (pd.before.get(bi) != Some(a)).then_some(bi)
                }) {
                    return Some(CanvasPostCommitFocus::Picture { sheet, index: bi });
                }
                if pd.before.len() < pd.after.len() {
                    return Some(CanvasPostCommitFocus::Clear { sheet });
                }
            }
        }
        None
    }

    pub fn wire_valid(&self) -> bool {
        if self.label.len() > MAX_SHORT_TEXT
            || self.canvas_sheets.is_empty()
            || self.canvas_sheets.len() > MAX_CANVAS_SHEETS_PER_TX
            || !valid_sheet_name_table(&self.sheet_names)
        {
            return false;
        }
        let known_sheets: HashSet<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        let mut seen_sheets = HashSet::with_capacity(self.canvas_sheets.len());
        let mut before_parts = HashSet::<&str>::new();
        let mut after_parts = HashSet::<&str>::new();
        for sp in &self.canvas_sheets {
            if !sp.wire_valid() || !known_sheets.contains(&sp.sheet) || !seen_sheets.insert(sp.sheet)
            {
                return false;
            }
            if let Some(pd) = &sp.pictures {
                for p in &pd.before {
                    before_parts.insert(p.part.as_str());
                }
                for p in &pd.after {
                    after_parts.insert(p.part.as_str());
                }
            }
        }
        if let Some(embed) = &self.cell_embed
            && (!embed.wire_valid() || !seen_sheets.contains(&embed.sheet))
        {
            return false;
        }
        // Cells only give up pictures that the same patch puts on their sheet.
        if let Some(release) = &self.cell_release
            && (self.cell_embed.is_some()
                || !release.wire_valid()
                || !self.canvas_sheets.iter().any(|s| {
                    let added = |d: &CanvasPictureDiff| d.survivor_map.iter().filter(|b| b.is_none()).count();
                    s.sheet == release.sheet
                        && s.pictures.as_ref().is_some_and(|d| added(d) == release.cells.len())
                }))
        {
            return false;
        }
        // Validate picture_assets sizes, base64 encoding, and cumulative raw byte budget.
        let mut total_b64 = 0usize;
        let mut total_raw = self.cell_image_bytes();
        if total_raw > MAX_CANVAS_TX_PICTURE_BYTES {
            return false;
        }
        for (part, b64) in &self.picture_assets {
            if part.is_empty()
                || part.len() > MAX_SHORT_TEXT
                || (!before_parts.contains(part.as_str()) && !after_parts.contains(part.as_str()))
                || b64.is_empty()
                || b64.len() > MAX_PICTURE_B64_BYTES
            {
                return false;
            }
            total_b64 = total_b64.saturating_add(b64.len());
            if total_b64 > MAX_TX_PICTURE_B64_BYTES {
                return false;
            }
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) else {
                return false;
            };
            if raw.is_empty() || raw.len() > MAX_CANVAS_PICTURE_BYTES {
                return false;
            }
            total_raw = total_raw.saturating_add(raw.len());
            if total_raw > MAX_CANVAS_TX_PICTURE_BYTES {
                return false;
            }
        }
        // Every newly introduced picture part not already in `before` must carry bytes.
        for part in &after_parts {
            if !before_parts.contains(part) && !self.picture_assets.contains_key(*part) {
                return false;
            }
        }
        true
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && self
                .sheet_names
                .iter()
                .all(|(idx, name)| wb.sheets.get(*idx).is_some_and(|s| s.name == *name))
    }

    /// Host-side canonicalization before committing & broadcasting a forward request.
    ///
    /// 1. Validates `matches(wb, true)` (including protection + CAS + cell_embed guards).
    /// 2. Canonicalizes chart `(part, drawing)` and `deleted_after` against live host charts.
    /// 3. Hydrates deleted disk-backed picture bytes into `picture_assets` (within budget)
    ///    so blank invite guests can cleanly Undo picture deletion.
    /// 4. Recomputes `cell_embed.added_image` against live host `wb.cell_images`.
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.matches(wb, true) {
            return None;
        }
        let mut out = self.clone();
        let mut current_raw_bytes = out.cell_image_bytes();
        for b64 in out.picture_assets.values() {
            current_raw_bytes = current_raw_bytes
                .saturating_add(base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()).ok()?.len());
        }

        let mut zip_source: Option<Option<crate::pic::MediaZipSource>> = None;
        for sp in &mut out.canvas_sheets {
            let sh = wb.sheets.get(sp.sheet)?;
            if let Some(cd) = &mut sp.charts {
                *cd = cd.canonicalize_with_live(sh);
            }
            if let Some(pd) = &mut sp.pictures {
                // Canonicalize chart_part on depth changes too.
                for dep in &mut pd.chart_depths {
                    if let Some(ch) = sh.charts.get(dep.chart_index)
                        && !ch.part.is_empty()
                    {
                        dep.chart_part = ch.part.clone();
                    }
                }
                // Populate deleted picture bytes on host so invite guests can Undo deletion.
                // Pictures exceeding inline limits (>8 MiB or batch >24 MiB) record `(sha256, byte_len)`
                // so Undo restores from Host retained backup or pulls via Gen 9 `collab_media`.
                let surviving_parts: HashSet<String> =
                    pd.after.iter().map(|p| p.part.clone()).collect();
                for (bi, meta) in pd.before.iter_mut().enumerate() {
                    if surviving_parts.contains(&meta.part)
                        || out.picture_assets.contains_key(&meta.part)
                    {
                        continue;
                    }
                    let Some(live_pic) = sh.pictures.get(bi) else {
                        continue;
                    };
                    let raw = read_picture_bytes_cached(
                        wb,
                        live_pic,
                        &mut zip_source,
                        crate::sync::MAX_MEDIA_ASSET_BYTES as usize,
                    );
                    if let Some(raw) = raw
                        && !raw.is_empty()
                    {
                        if raw.len() <= MAX_CANVAS_PICTURE_BYTES
                            && current_raw_bytes.saturating_add(raw.len())
                                <= MAX_CANVAS_TX_PICTURE_BYTES
                        {
                            current_raw_bytes += raw.len();
                            out.picture_assets.insert(
                                meta.part.clone(),
                                base64::engine::general_purpose::STANDARD.encode(raw.as_ref()),
                            );
                            meta.sha256 = None;
                            meta.byte_len = None;
                        } else if raw.len() as u64 <= crate::sync::MAX_MEDIA_ASSET_BYTES {
                            let digest = crate::pic::MediaDigest::of_bytes(raw.as_ref());
                            meta.sha256 = Some(digest.sha256);
                            meta.byte_len = Some(digest.byte_len);
                        }
                    }
                }
            }
        }
        if let Some(embed) = &mut out.cell_embed {
            embed.added_image = !wb.cell_images.contains_key(&embed.image_id);
        }
        out.wire_valid().then_some(out)
    }

    /// Strict host CAS + permission match check.
    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        for sp in &self.canvas_sheets {
            let Some(sh) = wb.sheets.get(sp.sheet) else {
                return false;
            };
            if !sheet_allows_object_edit(sh) || !sp.matches(sh, forward) {
                return false;
            }
        }
        if let Some(embed) = &self.cell_embed {
            if !embed.matches_cell(wb, forward) {
                return false;
            }
        }
        if let Some(release) = &self.cell_release {
            // An undo brings back exactly what the cells showed.
            let same = |(id, image): (&String, &CellImage)| wb.cell_images.get(id) == Some(image);
            if !release.matches_cells(wb, forward) || (forward && !release.images.iter().all(same)) {
                return false;
            }
        }
        self.check_cells_writable(wb).is_ok()
    }

    /// Replica CAS match check when applying an already host-committed transaction.
    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        for sp in &self.canvas_sheets {
            let Some(sh) = wb.sheets.get(sp.sheet) else {
                return false;
            };
            if !sp.matches(sh, forward) {
                return false;
            }
        }
        if let Some(embed) = &self.cell_embed
            && !embed.matches_cell(wb, forward)
        {
            return false;
        }
        self.cell_release.as_ref().is_none_or(|release| release.matches_cells(wb, forward))
    }

    /// CAS-checked local apply (`matches` + `apply_committed`).
    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    /// Unconditionally apply a validated, host-committed `CanvasObjectsPatch` to `wb`.
    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        // Decode base64 picture payloads once upfront before mutating workbook state.
        let mut decoded_assets: BTreeMap<String, Arc<Vec<u8>>> = BTreeMap::new();
        for (part, b64) in &self.picture_assets {
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) else {
                return false;
            };
            decoded_assets.insert(part.clone(), Arc::new(raw));
        }
        if !forward {
            for meta in self
                .canvas_sheets
                .iter()
                .filter_map(|sp| sp.pictures.as_ref())
                .flat_map(|pd| &pd.before)
            {
                if let Some(data) = meta.sha256.and_then(|sha| self.deleted_media.get(&sha)) {
                    decoded_assets.entry(meta.part.clone()).or_insert(data);
                }
            }
        }

        for sp in &self.canvas_sheets {
            if let Some(td) = &sp.textboxes {
                td.apply_committed(&mut wb.sheets[sp.sheet], forward);
            }
            if let Some(cd) = &sp.charts {
                cd.apply_committed(wb, sp.sheet, forward);
            }
            if let Some(pd) = &sp.pictures {
                pd.apply_committed(wb, sp.sheet, &decoded_assets, forward);
            }
        }
        if let Some(embed) = &self.cell_embed {
            embed.apply_committed(wb, forward);
        }
        if let Some(release) = &self.cell_release {
            release.apply_committed(wb, forward);
        }
        wb.dirty = true;
        true
    }

    /// Return deduplicated `(part, sha256, byte_len)` entries for deleted pictures whose bytes
    /// were not inlined in `self.picture_assets` (e.g. >8 MiB single or >24 MiB batch), used
    /// on Undo to restore bytes from Host retained undo cache or trigger Gen 9 `collab_media` pull.
    pub fn deleted_unlined_picture_digests(&self) -> Vec<(String, [u8; 32], u64)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for sp in &self.canvas_sheets {
            let Some(pd) = &sp.pictures else { continue };
            for meta in &pd.before {
                if self.picture_assets.contains_key(&meta.part) {
                    continue;
                }
                if let (Some(sha256), Some(byte_len)) = (meta.sha256, meta.byte_len)
                    && seen.insert(meta.part.clone())
                {
                    out.push((meta.part.clone(), sha256, byte_len));
                }
            }
        }
        out
    }
}

/// Post-deletion canvas state for a mixed object deletion on one sheet, shared by the
/// offline transaction (`TxIntent::DeleteCanvasObjects`) and the room patch
/// ([`CanvasObjectsPatch::prepare_delete_objects`]) so both produce identical results.
///
/// Surviving charts have `picture_depth` lowered by the number of deleted pictures
/// beneath them; deleted file-backed charts are registered in `deleted_charts` so the
/// next save drops their package parts.
pub(crate) struct CanvasDeletePlan {
    pub charts_after: Vec<Chart>,
    pub deleted_charts_after: Vec<(String, String)>,
    pub pictures_after: Vec<Picture>,
    pub shapes_after: Vec<TextBox>,
    /// Some chart was removed or had its picture depth changed.
    pub charts_changed: bool,
}

impl CanvasDeletePlan {
    /// Returns `None` when an index is out of range.
    pub(crate) fn new(
        sh: &Sheet,
        charts: &[usize],
        pictures: &[usize],
        shapes: &[usize],
    ) -> Option<Self> {
        let sorted = |v: &[usize]| {
            let mut v = v.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        };
        let (charts, pictures, shapes) = (sorted(charts), sorted(pictures), sorted(shapes));
        if charts.last().is_some_and(|&i| i >= sh.charts.len())
            || pictures.last().is_some_and(|&i| i >= sh.pictures.len())
            || shapes.last().is_some_and(|&i| i >= sh.textboxes.len())
        {
            return None;
        }
        let mut deleted_charts_after = sh.deleted_charts.clone();
        let mut charts_after = Vec::with_capacity(sh.charts.len());
        let mut charts_changed = !charts.is_empty();
        for (i, ch) in sh.charts.iter().enumerate() {
            if charts.binary_search(&i).is_ok() {
                if !ch.part.is_empty() && !ch.drawing.is_empty() {
                    deleted_charts_after.push((ch.drawing.clone(), ch.part.clone()));
                }
                continue;
            }
            let mut ch = ch.clone();
            if ch.picture_depth != usize::MAX {
                let below = pictures.partition_point(|&p| p < ch.picture_depth);
                if below > 0 {
                    ch.picture_depth -= below;
                    charts_changed = true;
                }
            }
            charts_after.push(ch);
        }
        let keep = |idx: &[usize], i: usize| idx.binary_search(&i).is_err();
        Some(Self {
            charts_after,
            deleted_charts_after,
            pictures_after: sh
                .pictures
                .iter()
                .enumerate()
                .filter(|&(i, _)| keep(&pictures, i))
                .map(|(_, p)| p.clone())
                .collect(),
            shapes_after: sh
                .textboxes
                .iter()
                .enumerate()
                .filter(|&(i, _)| keep(&shapes, i))
                .map(|(_, t)| t.clone())
                .collect(),
            charts_changed,
        })
    }
}

#[inline]
fn sheet_allows_object_edit(sh: &Sheet) -> bool {
    sh.protection
        .as_ref()
        .is_none_or(|p| p.can(ProtOp::EditObjects))
}

fn sanitize_label(mut label: String, fallback: &'static str) -> String {
    if label.trim().is_empty() {
        return fallback.into();
    }
    if label.len() > MAX_SHORT_TEXT {
        let mut end = MAX_SHORT_TEXT;
        while end > 0 && !label.is_char_boundary(end) {
            end -= 1;
        }
        label.truncate(end);
    }
    label
}

fn read_picture_bytes_cached<'a>(
    wb: &Workbook,
    pic: &'a Picture,
    zip_source: &mut Option<Option<crate::pic::MediaZipSource>>,
    max_disk_bytes: usize,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    if let Some(data) = &pic.data {
        return Some(std::borrow::Cow::Borrowed(data.as_slice()));
    }
    let src_opt = zip_source.get_or_insert_with(|| wb.open_media_zip_source());
    src_opt
        .as_mut()
        .and_then(|src| src.read_part(&pic.part, max_disk_bytes))
        .map(std::borrow::Cow::Owned)
}

fn collect_picture_assets_for_diff(
    wb: &Workbook,
    before_pics: &[Picture],
    after_pics: &[Picture],
    diff: &mut CanvasPictureDiff,
    picture_assets: &mut BTreeMap<String, String>,
    total_raw_bytes: &mut usize,
) -> Result<(), CanvasPatchError> {
    let before_parts: HashSet<String> = diff.before.iter().map(|p| p.part.clone()).collect();
    let after_parts: HashSet<String> = diff.after.iter().map(|p| p.part.clone()).collect();
    let mut zip_source: Option<Option<crate::pic::MediaZipSource>> = None;

    // 1. Newly introduced picture parts (required for insert).
    for (j, meta) in diff.after.iter().enumerate() {
        if before_parts.contains(&meta.part) || picture_assets.contains_key(&meta.part) {
            continue;
        }
        let Some(pic) = after_pics.get(j) else {
            return Err(CanvasPatchError::InvalidPayload("缺少新增图片对象"));
        };
        let Some(raw) = read_picture_bytes_cached(
            wb,
            pic,
            &mut zip_source,
            crate::sync::MAX_MEDIA_ASSET_BYTES as usize,
        ) else {
            return Err(CanvasPatchError::InvalidPayload("无法读取新增图片数据"));
        };
        if raw.is_empty() {
            return Err(CanvasPatchError::InvalidPayload("图片数据为空"));
        }
        if raw.len() > MAX_CANVAS_PICTURE_BYTES {
            return Err(CanvasPatchError::PictureTooLarge {
                max_bytes: MAX_CANVAS_PICTURE_BYTES,
                actual_bytes: raw.len(),
            });
        }
        let next_total = total_raw_bytes.saturating_add(raw.len());
        if next_total > MAX_CANVAS_TX_PICTURE_BYTES {
            return Err(CanvasPatchError::BatchPicturesTooLarge {
                max_bytes: MAX_CANVAS_TX_PICTURE_BYTES,
                actual_bytes: next_total,
            });
        }
        *total_raw_bytes = next_total;
        picture_assets.insert(
            meta.part.clone(),
            base64::engine::general_purpose::STANDARD.encode(raw.as_ref()),
        );
    }

    // 2. Deleted picture parts (best-effort inline within 8/24 MiB budget; larger pictures
    //    record `(sha256, byte_len)` for Host undo cache / Gen 9 `collab_media` hydration).
    for (bi, meta) in diff.before.iter_mut().enumerate() {
        if after_parts.contains(&meta.part) || picture_assets.contains_key(&meta.part) {
            continue;
        }
        let Some(pic) = before_pics.get(bi) else {
            continue;
        };
        if let Some(raw) = read_picture_bytes_cached(
            wb,
            pic,
            &mut zip_source,
            crate::sync::MAX_MEDIA_ASSET_BYTES as usize,
        ) && !raw.is_empty()
        {
            if raw.len() <= MAX_CANVAS_PICTURE_BYTES
                && total_raw_bytes.saturating_add(raw.len()) <= MAX_CANVAS_TX_PICTURE_BYTES
            {
                *total_raw_bytes += raw.len();
                picture_assets.insert(
                    meta.part.clone(),
                    base64::engine::general_purpose::STANDARD.encode(raw.as_ref()),
                );
            } else if raw.len() as u64 <= crate::sync::MAX_MEDIA_ASSET_BYTES {
                let digest = crate::pic::MediaDigest::of_bytes(raw.as_ref());
                meta.sha256 = Some(digest.sha256);
                meta.byte_len = Some(digest.byte_len);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charts::Series;
    use crate::model::{Cell, Sheet, Value, Workbook};
    use crate::protection::{ProtectedRange, SheetProtection};
    use crate::room_tx::RoomTxPatch;
    use crate::sync::{OoxmlChartSaveReceipt, Peer};
    use crate::tx::{RecalcScope, TxDeliveryState, TxIntent, TxPatch, WorkbookTx};
    use crate::undo::UndoStack;

    /// Minimal valid 1x1 PNG image bytes.
    fn sample_png_bytes() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    fn make_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sheet1".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::text("Item"), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::text("Val"), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::text("Q1"), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::text("Q2"), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(25.0), formula: None });
        wb.dirty = false;
        wb
    }

    #[test]
    fn canvas_textbox_lifecycle_all_52_shapes_imported_guides_and_cas() {
        let mut host = make_wb();
        let mut guest = host.clone();

        // 1. Insert shapes across all 52 WPS ShapeKind variants + ImportedShapeGuides on star12.
        let mut after: Vec<TextBox> = Vec::new();
        for (idx, &kind) in ShapeKind::ALL.iter().enumerate() {
            let id = next_stable_textbox_id(&after);
            let mut tb = TextBox {
                id,
                name: format!("Shape {}", idx + 1),
                kind,
                from: (1, 0, idx as u32, 0),
                to: (3, 9525, idx as u32 + 2, 9525),
                text: format!("Label {idx}"),
                size: 12.0,
                bold: idx % 2 == 0,
                fill: Some([0x20, 0x40, 0x80]),
                fill_alpha: 200,
                line: Some([0x10, 0x10, 0x10]),
                line_width_pt: 1.5,
                line_dash: ShapeLineDash::Dash,
                head_arrow: ShapeArrowEnd::Oval,
                tail_arrow: ShapeArrowEnd::Triangle,
                rot_deg: -0.0, // must normalize to 0.0 for deterministic digest
                flip_h: idx % 3 == 0,
                flip_v: idx % 5 == 0,
                adj1: Some(0.25),
                adj2: Some(-0.0),
                align: 1,
                v_align: 1,
                shadow: true,
                lock_aspect: true,
                ..TextBox::default()
            };
            if kind == ShapeKind::Star8 {
                tb.imported_guides = ImportedShapeGuides::from_wire(
                    ShapeKind::Star8,
                    Some(0.25),
                    None,
                    "star12".into(),
                    "<a:avLst><a:gd name=\"adj\" fmla=\"val 25000\"/></a:avLst>".into(),
                )
                .map(Arc::new);
            }
            after.push(tb);
        }
        assert_eq!(after.len(), 52);

        let patch = CanvasObjectsPatch::prepare_textboxes(&guest, 0, &after, "插入 52 种形状").unwrap();
        assert!(patch.wire_valid());
        assert!(patch.picture_assets.is_empty());
        assert_eq!(patch.label(), "插入 52 种形状");

        // Untagged TxPatch and tagged RoomTxPatch roundtrip unambiguously with deterministic JSON.
        let tx_patch = TxPatch::from_canvas_objects(patch.clone());
        let tx_json = serde_json::to_string(&tx_patch).unwrap();
        let tx_decoded: TxPatch = serde_json::from_str(&tx_json).unwrap();
        assert_eq!(tx_decoded, tx_patch);

        let room_patch = RoomTxPatch::CanvasObjects(patch.clone());
        assert!(room_patch.needs_canvas_object_sync());
        let room_json = serde_json::to_string(&room_patch).unwrap();
        let room_decoded: RoomTxPatch = serde_json::from_str(&room_json).unwrap();
        assert_eq!(room_decoded, room_patch);

        // Apply forward on host and guest.
        let canonical = patch.canonical_forward(&host).unwrap();
        assert!(canonical.apply(&mut host, true));
        assert!(canonical.apply_committed(&mut guest, true));
        assert_eq!(host.sheets[0].textboxes.len(), 52);
        assert_eq!(guest.sheets[0].textboxes, host.sheets[0].textboxes);
        let star = host.sheets[0]
            .textboxes
            .iter()
            .find(|t| t.kind == ShapeKind::Star8)
            .unwrap();
        assert!(star.imported_guides.is_some());
        assert_eq!(star.imported_guides.as_ref().unwrap().preset(), "star12");

        // Stale CAS edit is rejected.
        assert!(!canonical.matches(&host, true));

        // Reorder + edit shape #0 preserves survivor_map & focus.
        let mut edited = host.sheets[0].textboxes.clone();
        edited[0].text = "Updated Line".into();
        edited.swap(0, 1);
        let edit_patch = CanvasObjectsPatch::prepare_textboxes(&host, 0, &edited, "编辑形状").unwrap();
        assert_eq!(edit_patch.remap_textbox_index(0, 0, true), Some(1));
        assert_eq!(edit_patch.remap_textbox_index(0, 1, false), Some(0));
        assert!(edit_patch.apply(&mut host, true));
        assert_eq!(host.sheets[0].textboxes[1].text, "Updated Line");

        // Undo -> Redo roundtrip.
        assert!(edit_patch.apply(&mut host, false));
        assert_eq!(host.sheets[0].textboxes[0].text, "Label 0");
        assert!(edit_patch.apply(&mut host, true));
        assert_eq!(host.sheets[0].textboxes[1].text, "Updated Line");

        // ProtOp::EditObjects enforcement.
        let mut prot = SheetProtection::default();
        prot.perms.edit_objects = false;
        host.sheets[0].protection = Some(prot.clone());
        assert_eq!(
            CanvasObjectsPatch::prepare_textboxes(&host, 0, &[], "删除形状").unwrap_err(),
            CanvasPatchError::ProtectedSheet
        );
        assert!(!edit_patch.matches(&host, false));
        prot.perms.edit_objects = true;
        host.sheets[0].protection = Some(prot);
        assert!(edit_patch.matches(&host, false));

        // Malformed / injected XML in ImportedShapeGuides is rejected by wire_valid.
        let mut injected = canonical.clone();
        injected.canvas_sheets[0].textboxes.as_mut().unwrap().after[0].imported_guides =
            Some(PortableImportedShapeGuides {
                kind: ShapeKind::Rect,
                adj1: None,
                adj2: None,
                preset: "rect".into(),
                av_lst: "<a:avLst><evil/></a:avLst>".into(),
            });
        assert!(!injected.wire_valid());
    }

    #[test]
    fn canvas_chart_lifecycle_uid_preservation_post_save_canonicalization_and_undo_redo_delete() {
        let mut host = make_wb();

        // Seed two charts: an existing persisted chartEx with ref_fixes, and a new unsaved regular chart.
        let mut chartex = Chart {
            kind: ChartKind::Waterfall,
            title: "ChartEx".into(),
            anchor: (0, 3, 10, 9),
            part: "xl/charts/chartEx1.xml".into(),
            drawing: "xl/drawings/drawing1.xml".into(),
            is_chartex: true,
            content_dirty: false,
            ref_fixes: vec![("Sheet1!$B$2:$B$3".into(), "Sheet1!$B$2:$B$4".into())],
            ..Chart::default()
        };
        chartex.series.push(Series {
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$3".into(),
            val_ref: "Sheet1!$B$2:$B$3".into(),
            ..Series::default()
        });
        let chartex_uid = chartex.uid.raw();

        let mut regular = Chart {
            kind: ChartKind::Column,
            title: "Sales".into(),
            anchor: (12, 3, 22, 9),
            part: String::new(),
            drawing: String::new(),
            content_dirty: true,
            ..Chart::default()
        };
        regular.series.push(Series {
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$3".into(),
            val_ref: "Sheet1!$B$2:$B$3".into(),
            ..Series::default()
        });
        let regular_uid = regular.uid.raw();

        host.sheets[0].charts = vec![chartex.clone(), regular.clone()].into();
        let mut guest = host.clone();

        // 1. Move chartEx only (anchor change): must keep `content_dirty == false`, `uid`, and `ref_fixes`.
        let mut moved_charts = host.sheets[0].charts.to_vec();
        moved_charts[0].anchor = (1, 4, 11, 10);
        let move_patch =
            CanvasObjectsPatch::prepare_charts(&guest, 0, &moved_charts, &[], "移动图表").unwrap();
        let commit = WorkbookTx::execute(
            &mut host,
            TxIntent::from_canvas_objects(Arc::new(move_patch.clone()), true),
            (0, 0, 0),
        )
        .unwrap();
        assert_eq!(commit.delivery, TxDeliveryState::RemoteApplied);
        assert_eq!(commit.effects.recalc, RecalcScope::None);
        assert_eq!(host.sheets[0].charts[0].uid.raw(), chartex_uid);
        assert!(!host.sheets[0].charts[0].content_dirty);
        assert_eq!(host.sheets[0].charts[0].ref_fixes.len(), 1);
        assert_eq!(host.sheets[0].charts[1].uid.raw(), regular_uid);
        assert!(move_patch.apply_committed(&mut guest, true));

        // 2. Host saves and persists `regular` as `xl/charts/chart2.xml`; guest has NOT yet received
        //    the save receipt and proposes a title edit with `part == ""`.
        host.sheets[0].charts[1].part = "xl/charts/chart2.xml".into();
        host.sheets[0].charts[1].drawing = "xl/drawings/drawing1.xml".into();
        host.sheets[0].charts[1].content_dirty = false;

        let mut guest_edited = guest.sheets[0].charts.to_vec();
        guest_edited[1].title = "Sales Updated".into();
        let edit_req =
            CanvasObjectsPatch::prepare_charts(&guest, 0, &guest_edited, &[], "修改图表标题").unwrap();
        assert_eq!(
            edit_req.canvas_sheets[0].charts.as_ref().unwrap().after[1].part,
            ""
        );
        // Host canonicalizes and stamps persisted `(part, drawing)` onto both before & after.
        let edit_canon = edit_req.canonical_forward(&host).unwrap();
        assert_eq!(
            edit_canon.canvas_sheets[0].charts.as_ref().unwrap().after[1].part,
            "xl/charts/chart2.xml"
        );
        assert!(edit_canon.apply(&mut host, true));
        assert_eq!(host.sheets[0].charts[1].part, "xl/charts/chart2.xml");
        assert!(host.sheets[0].charts[1].content_dirty);
        assert_eq!(host.sheets[0].charts[1].series[0].vals, vec![10.0, 25.0]);
        assert!(edit_canon.matches_replica(&guest, true));
        assert!(edit_canon.apply_committed(&mut guest, true));
        assert_eq!(guest.sheets[0].charts[1].part, "xl/charts/chart2.xml");

        // 3. Delete persisted chart2, then simulate save purging `deleted_charts`, then Undo -> Redo.
        let kept = vec![host.sheets[0].charts[0].clone()];
        let del_after = vec![("xl/drawings/drawing1.xml".into(), "xl/charts/chart2.xml".into())];
        let del_patch =
            CanvasObjectsPatch::prepare_charts(&host, 0, &kept, &del_after, "删除图表").unwrap();
        assert!(del_patch.apply(&mut host, true));
        assert_eq!(host.sheets[0].charts.len(), 1);
        assert_eq!(host.sheets[0].deleted_charts, del_after);

        // Delegated save purges `deleted_charts` via OoxmlChartSaveReceipt!
        let receipt = OoxmlChartSaveReceipt {
            assigned_parts: Vec::new(),
            cleared_deleted: vec![(
                "Sheet1".into(),
                "xl/drawings/drawing1.xml".into(),
                "xl/charts/chart2.xml".into(),
            )],
        };
        assert!(host.apply_ooxml_chart_save_receipt(&receipt, true));
        assert!(host.sheets[0].deleted_charts.is_empty());

        // Undo delete AFTER save purge: restored chart MUST clear `(part, drawing)` and set `content_dirty = true`!
        assert!(del_patch.apply(&mut host, false));
        assert_eq!(host.sheets[0].charts.len(), 2);
        assert!(host.sheets[0].charts[1].part.is_empty());
        assert!(host.sheets[0].charts[1].drawing.is_empty());
        assert!(host.sheets[0].charts[1].content_dirty);

        // Redo delete AFTER post-save Undo: live chart has `part == ""`, so `deleted_charts` MUST remain empty!
        assert!(del_patch.apply(&mut host, true));
        assert_eq!(host.sheets[0].charts.len(), 1);
        assert!(host.sheets[0].deleted_charts.is_empty());
    }

    #[test]
    fn canvas_picture_zero_byte_geometry_zorder_depth_coupling_and_size_caps() {
        let mut host = make_wb();
        host.sheets.push(Sheet::new("Sheet2"));
        let mut guest = host.clone();

        // Add a chart with picture_depth = 1 to test depth coupling.
        host.sheets[0].charts.push(Chart {
            picture_depth: 1,
            part: "xl/charts/chart1.xml".into(),
            ..Chart::default()
        });
        guest.sheets[0].charts = host.sheets[0].charts.clone();

        let png = Arc::new(sample_png_bytes());
        let pic1 = Picture {
            rect: (1, 1, 5, 5),
            off: [0; 4],
            part: "xl/media/sc1111.png".into(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "Pic 1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        };
        let pic2 = Picture {
            rect: (6, 1, 10, 5),
            off: [0; 4],
            part: "xl/media/sc2222.png".into(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "Pic 2".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        };

        // 1. Insert 2 pictures across Sheet1 and Sheet2 in one multi-sheet transaction.
        let ins_patch = CanvasObjectsPatch::prepare_multi_sheet_pictures(
            &guest,
            &[
                (0, vec![pic1.clone(), pic2.clone()], Vec::new()),
                (1, vec![pic1.clone()], Vec::new()),
            ],
            "插入图片",
        )
        .unwrap();
        assert_eq!(ins_patch.picture_assets.len(), 2);
        assert!(ins_patch.apply(&mut host, true));
        assert!(ins_patch.apply_committed(&mut guest, true));
        assert_eq!(host.sheets[0].pictures.len(), 2);
        assert_eq!(host.sheets[1].pictures.len(), 1);
        assert!(guest.sheets[0].pictures[0].data.is_some());

        // 2. Pure geometry + rotation + crop + z-order + chart_depth edit carries ZERO image bytes!
        let mut moved = host.sheets[0].pictures.clone();
        moved.swap(0, 1);
        moved[0].rect = (2, 2, 7, 7);
        moved[0].rot_deg = 45.0;
        moved[0].crop = [0.1, 0.0, 0.1, 0.0];
        let depth_changes = vec![ChartDepthChange {
            chart_index: 0,
            chart_part: "xl/charts/chart1.xml".into(),
            before_depth: Some(1),
            after_depth: Some(2),
        }];
        let geo_patch =
            CanvasObjectsPatch::prepare_pictures(&host, 0, &moved, depth_changes, "调整图片").unwrap();
        assert!(
            geo_patch.picture_assets.is_empty(),
            "geometry/z-order edit must not resend image bytes"
        );
        assert_eq!(geo_patch.remap_picture_index(0, 0, true), Some(1));
        assert_eq!(geo_patch.remap_picture_index(0, 1, true), Some(0));
        assert!(geo_patch.apply(&mut host, true));
        assert_eq!(host.sheets[0].charts[0].picture_depth, 2);
        assert_eq!(host.sheets[0].pictures[0].rot_deg, 45.0);
        // Undo restores depth and order cleanly.
        assert!(geo_patch.apply(&mut host, false));
        assert_eq!(host.sheets[0].charts[0].picture_depth, 1);
        assert_eq!(host.sheets[0].pictures[0].part, "xl/media/sc1111.png");

        // 3. Combined Picture + TextBox atomic delete & Undo.
        host.sheets[0].textboxes.push(TextBox {
            id: 5,
            text: "Combo".into(),
            ..TextBox::default()
        });
        let combo_patch = CanvasObjectsPatch::prepare_pictures_and_textboxes(
            &host,
            0,
            &[host.sheets[0].pictures[1].clone()],
            vec![ChartDepthChange {
                chart_index: 0,
                chart_part: "xl/charts/chart1.xml".into(),
                before_depth: Some(1),
                after_depth: Some(0),
            }],
            &[],
            "删除选中对象",
        )
        .unwrap();
        assert!(combo_patch.affects_pictures(0) && combo_patch.affects_textboxes(0) && combo_patch.affects_charts(0));
        assert!(combo_patch.apply(&mut host, true));
        assert_eq!(host.sheets[0].pictures.len(), 1);
        assert!(host.sheets[0].textboxes.is_empty());
        assert_eq!(host.sheets[0].charts[0].picture_depth, 0);
        assert!(combo_patch.apply(&mut host, false));
        assert_eq!(host.sheets[0].pictures.len(), 2);
        assert_eq!(host.sheets[0].textboxes.len(), 1);
        assert_eq!(host.sheets[0].charts[0].picture_depth, 1);

        // 4. Size cap enforcement (>8 MiB single picture, >24 MiB batch).
        let huge = Picture {
            part: "xl/media/huge.png".into(),
            data: Some(Arc::new(vec![0xAA; MAX_CANVAS_PICTURE_BYTES + 1])),
            ..pic1.clone()
        };
        assert!(matches!(
            CanvasObjectsPatch::prepare_pictures(&host, 0, &[huge], Vec::new(), "超大图片"),
            Err(CanvasPatchError::PictureTooLarge { .. })
        ));

        let big_pics: Vec<Picture> = (0..4)
            .map(|k| Picture {
                part: format!("xl/media/big{k}.png"),
                data: Some(Arc::new(vec![k as u8 + 1; 7 * 1024 * 1024])),
                ..pic1.clone()
            })
            .collect();
        assert!(matches!(
            CanvasObjectsPatch::prepare_pictures(&host, 0, &big_pics, Vec::new(), "批量大图"),
            Err(CanvasPatchError::BatchPicturesTooLarge { .. })
        ));
    }

    #[test]
    fn canvas_cell_embed_atomic_forward_undo_redo_protection_and_shared_image_refcount() {
        let mut host = make_wb();
        let png = Arc::new(sample_png_bytes());
        host.sheets[0].pictures.push(Picture {
            rect: (3, 2, 6, 5),
            off: [0; 4],
            part: "xl/media/sc_embed.png".into(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "Logo".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        host.sheets[0].charts.push(Chart {
            picture_depth: 1,
            part: "xl/charts/chart1.xml".into(),
            ..Chart::default()
        });
        host.sheets[0].set(3, 2, Cell { value: Value::text("OldText"), formula: None });
        host.sheets[0]
            .rich
            .insert((3, 2), vec![RichRun::plain("OldText")]);

        let asset = CellImage {
            data: png,
            ext: "png".into(),
            alt: "Logo".into(),
            width: 1,
            height: 1,
        };

        // 1. Blocked on merge non-anchor, spill, array, and locked protected cell.
        host.sheets[0].merges = crate::merges::Merges::from(vec![(3, 1, 4, 3)]);
        assert!(matches!(
            CanvasObjectsPatch::prepare_embed_picture_to_cell(
                &host,
                0,
                0,
                (3, 2),
                "ID_LOGO".into(),
                asset.clone(),
                "图片嵌入单元格",
            ),
            Err(CanvasPatchError::CellWriteBlocked(_))
        ));
        host.sheets[0].merges = crate::merges::Merges::default();

        let mut prot = SheetProtection::default();
        prot.perms.edit_objects = true; // objects editable, but locked cell (3,2) must STILL block embed!
        host.sheets[0].protection = Some(prot.clone());
        assert!(matches!(
            CanvasObjectsPatch::prepare_embed_picture_to_cell(
                &host,
                0,
                0,
                (3, 2),
                "ID_LOGO".into(),
                asset.clone(),
                "图片嵌入单元格",
            ),
            Err(CanvasPatchError::CellWriteBlocked(_))
        ));
        // Passwordless ProtectedRange unlocks (3, 2) even under sheet protection.
        host.sheets[0].protected_ranges.push(ProtectedRange {
            title: "Unlocked".into(),
            sqref: vec![(3, 2, 3, 2)],
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
            security_descriptor: String::new(),
        });

        let patch = CanvasObjectsPatch::prepare_embed_picture_to_cell(
            &host,
            0,
            0,
            (3, 2),
            "ID_LOGO".into(),
            asset,
            "图片嵌入单元格",
        )
        .unwrap();
        assert_eq!(patch.cell_op_count_for_phase(true), 1);
        assert_eq!(patch.cell_coords(), [(0, 3, 2)]);
        assert_eq!(
            patch.post_commit_focus(true),
            Some(CanvasPostCommitFocus::GridCell {
                sheet: 0,
                row: 3,
                col: 2
            })
        );
        assert_eq!(
            patch.post_commit_focus(false),
            Some(CanvasPostCommitFocus::Picture { sheet: 0, index: 0 })
        );
        let op = &patch.cell_ops(true, 2, 55)[0];
        assert_eq!((op.sheet, op.row, op.col, op.site, op.ts), (0, 3, 2, 2, 55));

        // Execute through WorkbookTx and verify recalc scope & state.
        let commit = WorkbookTx::execute(
            &mut host,
            TxIntent::from_canvas_objects(Arc::new(patch.clone()), true),
            (0, 0, 0),
        )
        .unwrap();
        assert_eq!(commit.effects.recalc, RecalcScope::Cells(vec![(0, 3, 2)]));
        assert!(commit.effects.invalidate_deps);
        assert!(host.sheets[0].pictures.is_empty());
        assert_eq!(host.sheets[0].charts[0].picture_depth, 0);
        assert!(host.cell_images.contains_key("ID_LOGO"));
        assert!(host.sheets[0].rich.get(&(3, 2)).is_none());
        assert_eq!(
            host.sheets[0].get(3, 2).and_then(|c| c.formula.clone()).as_deref(),
            Some("_xlfn.DISPIMG(\"ID_LOGO\",1)")
        );

        // UndoStack ownership tracking on embedded cell coordinate.
        let mut undo = UndoStack::new();
        undo.push_room_tx_patch(7, Arc::new(TxPatch::from_canvas_objects(patch.clone())), &host);
        assert!(undo.room_shift_history_matches(&host, false, true));
        let mut peer = Peer::new(1);
        peer.cells.insert(
            (0, 3, 2),
            Arc::new(Op {
                sheet: 0,
                row: 3,
                col: 2,
                value: ValueWire::Empty,
                formula: None,
                ts: 99,
                site: 9, // another peer overwrote (3, 2)
            }),
        );
        undo.preserve_room_shift_ownership(&peer);
        assert!(
            !undo.room_shift_history_matches(&host, false, true),
            "offline undo must block when another peer took ownership of the embedded cell"
        );

        // Undo when another cell ALSO references ID_LOGO must keep the shared image asset!
        host.sheets[0].set(
            5,
            5,
            Cell {
                value: Value::Empty,
                formula: Some("_xlfn.DISPIMG(\"ID_LOGO\",1)".into()),
            },
        );
        assert!(patch.apply(&mut host, false));
        assert!(
            host.cell_images.contains_key("ID_LOGO"),
            "shared cell image referenced by another cell must not be pruned on undo"
        );
        assert_eq!(host.sheets[0].pictures.len(), 1);
        assert_eq!(host.sheets[0].charts[0].picture_depth, 1);
        assert_eq!(host.sheets[0].value(3, 2), Value::text("OldText"));
        assert!(host.sheets[0].rich.contains_key(&(3, 2)));

        // Re-apply, clear the second reference, then Undo -> ID_LOGO is pruned & retired!
        assert!(patch.apply(&mut host, true));
        host.sheets[0].set(5, 5, Cell::default());
        assert!(patch.apply(&mut host, false));
        assert!(!host.cell_images.contains_key("ID_LOGO"));
        assert!(host.retired_cell_images.contains("ID_LOGO"));
    }

    #[test]
    fn cell_pictures_float_and_leave_their_cells_in_one_step() {
        let image = |tag: u8| {
            let mut png = sample_png_bytes();
            png.push(tag);
            CellImage { data: Arc::new(png), ext: "png".into(), alt: format!("图{tag}"), width: 1, height: 1 }
        };
        let floating = |row: u32, image: &CellImage| Picture {
            rect: (row, 1, row + 1, 2),
            part: crate::pic_write::memory_part(&image.data, "png"),
            data: Some(image.data.clone()),
            ext: "png".into(),
            name: image.alt.clone(),
            rot_deg: 30.0,
            ..Picture::default()
        };
        let mut host = Workbook::new_blank();
        let (a, b) = (image(1), image(2));
        host.cell_images.insert("ID_A".into(), a.clone());
        host.cell_images.insert("ID_B".into(), b.clone());
        // Two cells show the same picture, and the last cell stays as it is.
        for (row, id) in [(1, "ID_A"), (2, "ID_A"), (3, "ID_B"), (4, "ID_B")] {
            let formula = Some(format!("=_xlfn.DISPIMG(\"{id}\",1)").into());
            host.sheets[0].set(row, 1, Cell { value: Value::Empty, formula });
        }
        host.sheets[0].set(5, 1, Cell { value: Value::Empty, formula: Some("=IF(TRUE,B2)".into()) });
        let coords = [(1, 1), (2, 1), (3, 1)];
        let added = vec![floating(1, &a), floating(2, &a), floating(3, &b)];
        let prepare = |wb: &Workbook, coords: &[(u32, u32)], added: &[Picture]| {
            CanvasObjectsPatch::prepare_float_cell_pictures(wb, 0, coords, added.to_vec(), "")
        };
        let patch = prepare(&host, &coords, &added).unwrap();
        assert_eq!(patch.label(), "单元格图片转为浮动图片");
        assert!(RoomTxPatch::CanvasObjects(patch.clone()).needs_cell_float());

        // Nothing is prepared for cells without a picture of their own, or for protected ones.
        for coord in [(5, 1), (9, 9)] {
            assert!(matches!(
                prepare(&host, &[coord], &added[..1]),
                Err(CanvasPatchError::InvalidPayload(_))
            ));
        }
        let mut locked = host.clone();
        let mut prot = SheetProtection::default();
        prot.perms.edit_objects = true;
        locked.sheets[0].protection = Some(prot.clone());
        assert!(matches!(prepare(&locked, &coords, &added), Err(CanvasPatchError::CellWriteBlocked(_))));
        assert!(!patch.matches(&locked, true));
        prot.perms.edit_objects = false;
        locked.sheets[0].protection = Some(prot);
        assert!(matches!(prepare(&locked, &coords, &added), Err(CanvasPatchError::ProtectedSheet)));

        // A request that does not hold together is refused as a whole.
        let broken = |change: fn(&mut CanvasObjectsPatch)| {
            let mut patch = patch.clone();
            change(&mut patch);
            assert!(!patch.wire_valid() && !patch.clone().apply(&mut host.clone(), true));
        };
        broken(|p| p.cell_release.as_mut().unwrap().cells[1].row = 1);
        broken(|p| p.cell_release.as_mut().unwrap().cells.truncate(1));
        broken(|p| drop(p.cell_release.as_mut().unwrap().images.remove("ID_B")));
        broken(|p| p.cell_release.as_mut().unwrap().cells[0].before.formula = Some("=SUM(1)".into()));
        broken(|p| p.cell_release.as_mut().unwrap().sheet = 1);
        broken(|p| {
            let big = Arc::new(vec![0; MAX_CANVAS_PICTURE_BYTES + 1]);
            p.cell_release.as_mut().unwrap().images.get_mut("ID_A").unwrap().data = big;
        });

        // The wire keeps everything, and every peer ends up the same.
        let wire: CanvasObjectsPatch = serde_json::from_str(&serde_json::to_string(&patch).unwrap()).unwrap();
        assert_eq!(wire, patch);
        assert_eq!(wire.canonical_forward(&host).unwrap(), patch);
        let before = host.clone();
        let mut guest = host.clone();
        // As a guest has it who opened the file after the host inserted the picture.
        let formula = Some("_xlfn.DISPIMG(\"ID_A\",1)".into());
        guest.sheets[0].set(1, 1, Cell { value: Value::Empty, formula });
        assert!(wire.matches_replica(&guest, true) && wire.apply_committed(&mut guest, true));
        let commit = WorkbookTx::execute(
            &mut host,
            TxIntent::from_canvas_objects(Arc::new(patch.clone()), true),
            (0, 0, 0),
        )
        .unwrap();
        let written: Vec<_> = coords.iter().map(|&(r, c)| (0, r, c)).collect();
        assert_eq!(commit.effects.recalc, RecalcScope::Cells(written.clone()));
        assert!(commit.effects.invalidate_deps);
        for wb in [&host, &guest] {
            let sh = &wb.sheets[0];
            assert_eq!(sh.pictures.len(), 3);
            assert!(sh.pictures.iter().all(|p| p.rot_deg == 30.0 && p.data.is_some()));
            assert!(coords.iter().all(|&(r, c)| sh.get(r, c).is_none_or(|cell| cell.formula.is_none())));
            assert!(sh.formula_of(4, 1).is_some());
            assert_eq!(wb.cell_images.keys().collect::<Vec<_>>(), ["ID_B"], "still shown by the last cell");
            assert!(wb.retired_cell_images.contains("ID_A"));
        }

        // One write per cell for last-writer-wins, in both directions.
        assert_eq!(patch.cell_op_count_for_phase(true), 3);
        let ops = patch.cell_ops(true, 2, 55);
        assert!(ops.iter().all(|op| op.formula.is_none() && op.value == ValueWire::Empty && op.site == 2));
        assert_eq!(ops.iter().map(|op| (op.sheet, op.row, op.col)).collect::<Vec<_>>(), written);
        let undo_ops = patch.cell_ops(false, 2, 70);
        assert_eq!(undo_ops.iter().map(|op| op.ts).collect::<Vec<_>>(), [70, 71, 72]);
        assert!(undo_ops.iter().all(|op| op.formula.as_deref().unwrap().contains("DISPIMG")));
        assert_eq!(patch.post_commit_focus(true), Some(CanvasPostCommitFocus::Clear { sheet: 0 }));
        let cell = CanvasPostCommitFocus::GridCell { sheet: 0, row: 1, col: 1 };
        assert_eq!(patch.post_commit_focus(false), Some(cell));
        let one = prepare(&before, &coords[..1], &added[..1]).unwrap();
        let picture = CanvasPostCommitFocus::Picture { sheet: 0, index: 0 };
        assert_eq!(one.post_commit_focus(true), Some(picture));

        // No undo over what somebody has written since, nor over a cell that was never emptied.
        host.sheets[0].set(2, 1, Cell { value: Value::text("新内容"), formula: None });
        assert!(!patch.apply(&mut host, false) && !patch.apply(&mut host, true));
        assert_eq!((host.sheets[0].pictures.len(), host.sheets[0].value(2, 1)), (3, Value::text("新内容")));
        let mut undo = UndoStack::new();
        undo.push_room_tx_patch(7, Arc::new(TxPatch::from_canvas_objects(patch.clone())), &guest);
        assert!(undo.room_shift_history_matches(&guest, false, true));
        let mut peer = Peer::new(1);
        peer.cells.insert((0, 3, 1), Arc::new(Op { site: 9, ..patch.cell_ops(true, 2, 99)[2].clone() }));
        undo.preserve_room_shift_ownership(&peer);
        assert!(!undo.room_shift_history_matches(&guest, false, true));

        assert!(patch.apply(&mut guest, false));
        assert_eq!(guest.cell_images, before.cell_images);
        assert!(guest.sheets[0].pictures.is_empty() && guest.retired_cell_images.is_empty());
        for row in 1..=4u32 {
            assert_eq!(guest.sheets[0].formula_of(row, 1), before.sheets[0].formula_of(row, 1));
        }
        assert!(patch.apply(&mut guest, true));
        assert_eq!(guest.sheets[0].pictures.len(), 3);
        // A picture replaced in the gallery meanwhile is not the one that was asked for.
        let mut replaced = before.clone();
        replaced.cell_images.insert("ID_A".into(), b);
        assert!(!patch.matches(&replaced, true));
    }

    #[test]
    fn ooxml_chart_save_receipt_and_xlsx_roundtrip_of_guest_created_canvas_objects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collab_canvas_roundtrip.xlsx");

        let mut host = make_wb();
        crate::xlsx::save_atomic(&path, &host).unwrap();
        host = crate::xlsx::load(&path).unwrap();
        let mut guest = host.clone();

        // Guest creates a Shape + Regular Chart + Floating Picture via CanvasObjectsPatch.
        let tb = TextBox {
            id: next_stable_textbox_id(&guest.sheets[0].textboxes),
            name: "GuestBox".into(),
            kind: ShapeKind::RoundedRect,
            from: (0, 0, 5, 0),
            to: (2, 0, 7, 0),
            text: "协同形状".into(),
            fill: Some([0xEE, 0xF4, 0xFF]),
            ..TextBox::default()
        };
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "协同图表".into(),
            anchor: (0, 4, 10, 10),
            content_dirty: true,
            ..Chart::default()
        };
        ch.series.push(Series {
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$3".into(),
            val_ref: "Sheet1!$B$2:$B$3".into(),
            ..Series::default()
        });
        let png = sample_png_bytes();
        let pic = Picture {
            rect: (12, 0, 16, 3),
            off: [0; 4],
            part: crate::pic_write::memory_part(&png, "png"),
            data: Some(Arc::new(png)),
            ext: "png".into(),
            name: "GuestPic".into(),
            rot_deg: 15.0,
            crop: [0.0; 4],
            ..Default::default()
        };

        let p_tb = CanvasObjectsPatch::prepare_textboxes(&guest, 0, &[tb], "插入形状").unwrap();
        assert!(p_tb.canonical_forward(&host).unwrap().apply(&mut host, true));
        assert!(p_tb.apply_committed(&mut guest, true));

        let p_ch = CanvasObjectsPatch::prepare_charts(&guest, 0, &[ch], &[], "插入图表").unwrap();
        assert!(p_ch.canonical_forward(&host).unwrap().apply(&mut host, true));
        assert!(p_ch.apply_committed(&mut guest, true));

        let p_pic =
            CanvasObjectsPatch::prepare_pictures(&guest, 0, &[pic], Vec::new(), "插入图片").unwrap();
        assert!(p_pic.canonical_forward(&host).unwrap().apply(&mut host, true));
        assert!(p_pic.apply_committed(&mut guest, true));

        // Host saves to `.xlsx` and extracts OoxmlChartSaveReceipt.
        let save_receipt = crate::xlsx::save_atomic_with_receipt(&path, &host).unwrap();
        save_receipt.adopt_document(&mut host, &path, true);
        let chart_receipt = save_receipt
            .ooxml_chart_save_receipt(&host)
            .expect("newly created chart must emit OoxmlChartSaveReceipt");
        assert_eq!(chart_receipt.assigned_parts.len(), 1);
        assert_eq!(chart_receipt.assigned_parts[0].0, "Sheet1");
        assert!(!chart_receipt.assigned_parts[0].2.is_empty());
        assert!(!host.sheets[0].charts[0].part.is_empty());

        // Apply receipt to guest: adopts `(part, drawing)` cleanly and is idempotent.
        assert!(guest.sheets[0].charts[0].part.is_empty());
        assert!(guest.apply_ooxml_chart_save_receipt(&chart_receipt, true));
        assert_eq!(guest.sheets[0].charts[0].part, host.sheets[0].charts[0].part);
        assert_eq!(guest.sheets[0].charts[0].drawing, host.sheets[0].charts[0].drawing);
        assert!(!guest.sheets[0].charts[0].content_dirty);
        assert!(!guest.apply_ooxml_chart_save_receipt(&chart_receipt, true));

        // Reload saved `.xlsx` from disk and verify all 3 guest-created objects persisted!
        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.sheets[0].textboxes.len(), 1);
        assert_eq!(reloaded.sheets[0].textboxes[0].text, "协同形状");
        assert_eq!(reloaded.sheets[0].textboxes[0].kind, ShapeKind::RoundedRect);
        assert_eq!(reloaded.sheets[0].charts.len(), 1);
        assert_eq!(reloaded.sheets[0].charts[0].title, "协同图表");
        assert_eq!(reloaded.sheets[0].pictures.len(), 1);
        assert_eq!(reloaded.sheets[0].pictures[0].rect, (12, 0, 16, 3));
        assert!((reloaded.sheets[0].pictures[0].rot_deg - 15.0).abs() < 0.01);
        assert_eq!(
            reloaded.read_picture_bytes(&reloaded.sheets[0].pictures[0]),
            Some(sample_png_bytes())
        );
    }

    #[test]
    fn ooxml_chart_save_receipt_stale_watermark_preserves_content_dirty_for_failover_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale_receipt_failover.xlsx");

        let mut host = make_wb();
        crate::xlsx::save_atomic(&path, &host).unwrap();
        host = crate::xlsx::load(&path).unwrap();
        let mut guest = host.clone();

        // Guest inserts a new chart (`part == ""`), committed on both host and guest.
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "InitialTitle".into(),
            anchor: (0, 4, 10, 10),
            content_dirty: true,
            ..Chart::default()
        };
        ch.series.push(Series {
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$3".into(),
            val_ref: "Sheet1!$B$2:$B$3".into(),
            ..Series::default()
        });
        let ins = CanvasObjectsPatch::prepare_charts(&guest, 0, &[ch], &[], "插入图表").unwrap();
        assert!(ins.canonical_forward(&host).unwrap().apply(&mut host, true));
        assert!(ins.apply_committed(&mut guest, true));

        // Host saves the initial snapshot to disk.
        let save_receipt = crate::xlsx::save_atomic_with_receipt(&path, &host).unwrap();
        save_receipt.adopt_document(&mut host, &path, true);
        let chart_receipt = save_receipt.ooxml_chart_save_receipt(&host).unwrap();

        // Meanwhile, before guest observes `Msg::Saved`, a concurrent edit updates the chart's title.
        let mut edited = guest.sheets[0].charts.to_vec();
        edited[0].title = "ConcurrentPostSaveTitle".into();
        let edit = CanvasObjectsPatch::prepare_charts(&guest, 0, &edited, &[], "修改图表标题").unwrap();
        assert!(edit.apply_committed(&mut guest, true));
        assert!(guest.sheets[0].charts[0].part.is_empty());
        assert!(guest.sheets[0].charts[0].content_dirty);

        // Stale-watermark `Msg::Saved` applies receipt with `clear_content_dirty = false`:
        // MUST backfill `(part, drawing)` AND keep `content_dirty == true`!
        assert!(guest.apply_ooxml_chart_save_receipt(&chart_receipt, false));
        assert_eq!(guest.sheets[0].charts[0].part, host.sheets[0].charts[0].part);
        assert_eq!(guest.sheets[0].charts[0].drawing, host.sheets[0].charts[0].drawing);
        assert!(
            guest.sheets[0].charts[0].content_dirty,
            "stale watermark receipt must preserve content_dirty for concurrent post-save chart edit"
        );

        // Failover save from guest (after refreshing shared-file disk revision on `Msg::Saved`)
        // must rewrite `chart1.xml` with `"ConcurrentPostSaveTitle"`.
        // Also test Save As copy BEFORE refreshing disk revision (guest still holds T0 base zip
        // with 0 charts while `ch.part == "xl/charts/chart1.xml"`): copy MUST attach the chart!
        let copy_path = dir.path().join("t0_base_save_as_copy.xlsx");
        crate::xlsx::save_atomic(&copy_path, &guest).unwrap();
        crate::xlsx::verify_saved_package(&copy_path).unwrap();
        let reloaded_copy = crate::xlsx::load(&copy_path).unwrap();
        assert_eq!(
            reloaded_copy.sheets[0].charts.len(),
            1,
            "Save As from T0 disk-backed guest after OoxmlChartSaveReceipt must attach missing chart part"
        );
        assert_eq!(reloaded_copy.sheets[0].charts[0].title, "ConcurrentPostSaveTitle");

        guest.path = Some(path.clone());
        guest
            .package_revision
            .set(host.package_revision.snapshot(Some(&path)));
        guest.sheets[0].charts_dirty = true;
        crate::xlsx::save_atomic(&path, &guest).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();
        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.sheets[0].charts.len(), 1);
        assert_eq!(reloaded.sheets[0].charts[0].title, "ConcurrentPostSaveTitle");
    }

    #[test]
    fn chart_edit_delete_undo_before_save_preserves_edited_title_on_xlsx_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit_delete_undo_save.xlsx");

        // 1. Seed a saved `.xlsx` containing a persisted native chart (`title = "Old"`).
        let mut wb = make_wb();
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "Old".into(),
            anchor: (0, 4, 10, 10),
            content_dirty: true,
            ..Chart::default()
        };
        ch.series.push(Series {
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$3".into(),
            val_ref: "Sheet1!$B$2:$B$3".into(),
            ..Series::default()
        });
        wb.sheets[0].charts.push(ch);
        wb.sheets[0].charts_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let mut live = crate::xlsx::load(&path).unwrap();
        assert_eq!(live.sheets[0].charts.len(), 1);
        assert_eq!(live.sheets[0].charts[0].title, "Old");
        assert!(!live.sheets[0].charts[0].part.is_empty());
        assert!(!live.sheets[0].charts[0].content_dirty);

        // 2. Edit chart title to `"Edited"` (unsaved -> `content_dirty = true`).
        let mut after_edit = live.sheets[0].charts.to_vec();
        after_edit[0].title = "Edited".into();
        let edit_patch =
            CanvasObjectsPatch::prepare_charts(&live, 0, &after_edit, &[], "修改图表标题").unwrap();
        assert!(edit_patch.apply(&mut live, true));
        assert!(live.sheets[0].charts[0].content_dirty);

        // 3. Delete chart, then immediately Undo delete BEFORE saving.
        let del_after = vec![(
            live.sheets[0].charts[0].drawing.clone(),
            live.sheets[0].charts[0].part.clone(),
        )];
        let del_patch =
            CanvasObjectsPatch::prepare_charts(&live, 0, &[], &del_after, "删除图表").unwrap();
        assert!(del_patch.apply(&mut live, true));
        assert!(live.sheets[0].charts.is_empty());
        assert_eq!(live.sheets[0].deleted_charts, del_after);

        assert!(del_patch.apply(&mut live, false));
        assert_eq!(live.sheets[0].charts.len(), 1);
        assert!(live.sheets[0].deleted_charts.is_empty());
        assert!(
            live.sheets[0].charts[0].content_dirty,
            "restored native chart must keep content_dirty=true so unsaved pre-delete edit persists"
        );

        // 4. Save `.xlsx` and reload: disk MUST contain `"Edited"` (NOT `"Old"`).
        crate::xlsx::save_atomic(&path, &live).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();
        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.sheets[0].charts.len(), 1);
        assert_eq!(reloaded.sheets[0].charts[0].title, "Edited");

        // 5. External `is_chartex` chart delete + undo before save still keeps `content_dirty == false`.
        let mut ex_wb = make_wb();
        ex_wb.sheets[0].charts.push(Chart {
            kind: ChartKind::Waterfall,
            title: "ExternalEx".into(),
            part: "xl/charts/chartEx1.xml".into(),
            drawing: "xl/drawings/drawing1.xml".into(),
            is_chartex: true,
            content_dirty: false,
            ..Chart::default()
        });
        let ex_del_after = vec![("xl/drawings/drawing1.xml".into(), "xl/charts/chartEx1.xml".into())];
        let ex_del =
            CanvasObjectsPatch::prepare_charts(&ex_wb, 0, &[], &ex_del_after, "删除图表").unwrap();
        assert!(ex_del.apply(&mut ex_wb, true));
        assert!(ex_del.apply(&mut ex_wb, false));
        assert!(!ex_wb.sheets[0].charts[0].content_dirty);
    }

    #[test]
    fn portable_chart_series_omits_cached_arrays_when_refs_present_and_move_preserves_cache() {
        let mut wb = make_wb();
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "Big".into(),
            anchor: (0, 2, 10, 8),
            ..Chart::default()
        };
        ch.series.push(Series {
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$3".into(),
            val_ref: "Sheet1!$B$2:$B$3".into(),
            cats: (0..2_000).map(|i| format!("c{i}")).collect(),
            vals: (0..2_000).map(|i| i as f64).collect(),
            ..Series::default()
        });
        ch.series.push(Series {
            name: "Inline".into(),
            cats: vec!["A".into(), "B".into()],
            vals: vec![1.0, 2.0],
            ..Series::default()
        });
        wb.sheets[0].charts.push(ch);
        let mut moved = wb.sheets[0].charts.to_vec();
        moved[0].anchor = (2, 4, 12, 10);
        let patch = CanvasObjectsPatch::prepare_charts(&wb, 0, &moved, &[], "移动图表").unwrap();
        let cd = patch.canvas_sheets[0].charts.as_ref().unwrap();
        // Referenced series omits bulky cached arrays on wire; inline series keeps literals.
        assert!(cd.after[0].series[0].cats.is_empty() && cd.after[0].series[0].vals.is_empty());
        assert_eq!(cd.after[0].series[1].vals, vec![Some(1.0), Some(2.0)]);
        let mut replica = wb.clone();
        assert!(patch.apply(&mut replica, true));
        // Position-only move preserves existing cached vals without forcing full recalc.
        assert_eq!(replica.sheets[0].charts[0].series[0].vals.len(), 2_000);
        assert_eq!(replica.sheets[0].charts[0].anchor, (2, 4, 12, 10));
    }

    #[test]
    fn canvas_chart_filter_wire_roundtrip_validation_and_cas() {
        let mut wb = make_wb();
        let ch = Chart {
            kind: ChartKind::Line,
            title: "FX".into(),
            anchor: (0, 2, 10, 8),
            series: vec![Series {
                name: "汇率".into(),
                cats: vec!["1月".into(), "2月".into(), "3月".into(), "4月".into()],
                vals: vec![1.1, 1.2, 1.3, 1.4],
                ..Series::default()
            }],
            ..Chart::default()
        };
        wb.sheets[0].charts.push(ch);

        // Unfiltered PortableChart omits new optional fields for backward wire compatibility.
        let plain = PortableChart::from_chart(&wb.sheets[0].charts[0]);
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert!(!plain_json.contains("hidden_categories"));
        assert!(!plain_json.contains("series_name_mode"));
        assert!(!plain_json.contains("cat_name_mode"));
        assert!(plain.valid());

        // Filtered chart round-trips cleanly through CanvasObjectsPatch + JSON.
        let mut after = wb.sheets[0].charts.to_vec();
        after[0].hidden_categories = vec![3, 1];
        after[0].series_name_mode = ChartNameSource::None;
        after[0].cat_name_mode = ChartNameSource::None;
        let patch =
            CanvasObjectsPatch::prepare_charts(&wb, 0, &after, &[], "筛选图表数据").unwrap();
        assert!(patch.wire_valid());
        let wire = serde_json::to_string(&patch).unwrap();
        let decoded: CanvasObjectsPatch = serde_json::from_str(&wire).unwrap();
        assert!(decoded.wire_valid());

        let mut peer = wb.clone();
        assert!(decoded.apply(&mut peer, true));
        assert_eq!(peer.sheets[0].charts[0].hidden_categories, vec![1, 3]);
        assert_eq!(peer.sheets[0].charts[0].series_name_mode, ChartNameSource::None);
        assert_eq!(peer.sheets[0].charts[0].cat_name_mode, ChartNameSource::None);
        assert!(decoded.apply(&mut peer, false));
        assert!(peer.sheets[0].charts[0].hidden_categories.is_empty());
        assert_eq!(peer.sheets[0].charts[0].series_name_mode, ChartNameSource::Auto);
        assert_eq!(peer.sheets[0].charts[0].cat_name_mode, ChartNameSource::Auto);

        // Reject unsorted, duplicate, or out-of-range hidden_categories on wire.
        let mut bad_unsorted = plain.clone();
        bad_unsorted.hidden_categories = vec![3, 1];
        assert!(!bad_unsorted.valid());
        let mut bad_dup = plain.clone();
        bad_dup.hidden_categories = vec![2, 2];
        assert!(!bad_dup.valid());
        let mut bad_oob = plain;
        bad_oob.hidden_categories = vec![1_048_576];
        assert!(!bad_oob.valid());
    }

    #[test]
    fn canvas_chart_free_size_wire_roundtrip_validation_and_cas() {
        use crate::charts::ChartPlacement;

        let mut wb = Workbook::new_blank();
        let ch = Chart {
            kind: ChartKind::Column,
            title: "比例图表".into(),
            anchor: (1, 2, 16, 10),
            placement: ChartPlacement::CellFit,
            lock_aspect: false,
            ..Chart::default()
        };
        wb.sheets[0].charts.push(ch);

        // Default CellFit + unlocked omits optional fields on the wire for backward compatibility.
        let plain = PortableChart::from_chart(&wb.sheets[0].charts[0]);
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert!(!plain_json.contains("placement"));
        assert!(!plain_json.contains("lock_aspect"));
        assert!(plain.valid());

        // Switching to FreeSize + lock_aspect round-trips cleanly and keeps content_dirty untouched.
        let mut after = wb.sheets[0].charts.to_vec();
        let free = ChartPlacement::FreeSize {
            col_off: 142_875,
            row_off: 76_200,
            width_emu: ChartPlacement::cm_to_emu(14.0),
            height_emu: ChartPlacement::cm_to_emu(10.5),
        };
        after[0].placement = free;
        after[0].lock_aspect = true;
        let patch = CanvasObjectsPatch::prepare_charts(&wb, 0, &after, &[], "切换自由尺寸").unwrap();
        assert!(patch.wire_valid());
        let wire = serde_json::to_string(&patch).unwrap();
        let decoded: CanvasObjectsPatch = serde_json::from_str(&wire).unwrap();
        assert!(decoded.wire_valid());

        let mut peer = wb.clone();
        assert!(decoded.apply(&mut peer, true));
        assert_eq!(peer.sheets[0].charts[0].placement, free);
        assert!(peer.sheets[0].charts[0].lock_aspect);
        assert!(
            !peer.sheets[0].charts[0].content_dirty,
            "layout-only placement/lock_aspect patch must not mark chart XML content_dirty"
        );
        // CAS mismatch when live placement differs.
        assert!(!plain.matches_live(&peer.sheets[0].charts[0]));
        assert!(decoded.apply(&mut peer, false));
        assert_eq!(peer.sheets[0].charts[0].placement, ChartPlacement::CellFit);
        assert!(!peer.sheets[0].charts[0].lock_aspect);

        // Reject malformed/out-of-range FreeSize payloads on the wire.
        let mut bad_neg = plain.clone();
        bad_neg.placement = ChartPlacement::FreeSize {
            col_off: -1,
            row_off: 0,
            width_emu: ChartPlacement::px_to_emu(400.0),
            height_emu: ChartPlacement::px_to_emu(300.0),
        };
        assert!(!bad_neg.valid());

        let mut bad_tiny = plain.clone();
        bad_tiny.placement = ChartPlacement::FreeSize {
            col_off: 0,
            row_off: 0,
            width_emu: 100,
            height_emu: ChartPlacement::px_to_emu(300.0),
        };
        assert!(!bad_tiny.valid());

        let mut bad_huge = plain;
        bad_huge.placement = ChartPlacement::FreeSize {
            col_off: 0,
            row_off: 0,
            width_emu: i64::MAX / 2,
            height_emu: ChartPlacement::px_to_emu(300.0),
        };
        assert!(!bad_huge.valid());
    }

    #[test]
    fn canvas_chart_style_surface_and_atomic_cross_sheet_move_patch_roundtrip() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Dashboard"));
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("指标".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(120.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(240.0), formula: None });
        }
        let mut ch = Chart {
            title: "跨表看板".into(),
            source_range: "$A$1:$B$3".into(),
            placement: ChartPlacement::default_free(),
            lock_aspect: true,
            ..Chart::default()
        };
        ch.series.push(crate::charts::Series {
            name: "金额".into(),
            name_ref: "$B$1".into(),
            cat_ref: "$A$2:$A$3".into(),
            val_ref: "$B$2:$B$3".into(),
            cats: vec!["A".into(), "B".into()],
            vals: vec![120.0, 240.0],
            ..Default::default()
        });
        ch.sync_free_anchor_span_on_sheet(wb.sheet(0));
        wb.sheets[0].charts.push(ch);

        // 1) Default surface fields omitted on wire; custom bg/border/font_scale round-trip and validate.
        let plain = PortableChart::from_chart(&wb.sheets[0].charts[0]);
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert!(!plain_json.contains("bg_color"));
        assert!(!plain_json.contains("border_color"));
        assert!(!plain_json.contains("no_border"));
        assert!(!plain_json.contains("border_width_pt"));
        assert!(!plain_json.contains("font_scale_pct"));

        let mut styled = wb.sheets[0].charts[0].clone();
        styled.style.bg_color = Some([240, 247, 255]);
        styled.style.border_color = Some([37, 99, 235]);
        styled.style.border_width_pt = 1.5;
        styled.style.font_scale_pct = 115;
        let styled_port = PortableChart::from_chart(&styled);
        assert!(styled_port.valid());
        assert!(!styled_port.same_chart_content(&plain));
        let mut bad_style = styled_port.clone();
        bad_style.style.font_scale_pct = 999;
        assert!(!bad_style.valid());
        let mut bad_bw = styled_port;
        bad_bw.style.border_width_pt = f32::NAN;
        assert!(!bad_bw.valid());

        // 2) Protection guards: moving from or into a protected sheet must be rejected.
        wb.sheets[1].protection = Some(crate::protection::SheetProtection::default());
        assert!(matches!(
            CanvasObjectsPatch::prepare_move_chart(&wb, 0, 0, 1, "移动图表"),
            Err(CanvasPatchError::ProtectedSheet)
        ));
        wb.sheets[1].protection = None;

        // ChartEx / Unknown must be rejected cleanly to prevent losing chartEx XML.
        wb.sheets[0].charts[0].is_chartex = true;
        assert!(matches!(
            CanvasObjectsPatch::prepare_move_chart(&wb, 0, 0, 1, "移动图表"),
            Err(CanvasPatchError::InvalidPayload(_))
        ));
        wb.sheets[0].charts[0].is_chartex = false;

        // 3) Atomic 2-sheet move patch: qualifies refs, preserves FreeSize, reverses cleanly on undo.
        let move_patch = CanvasObjectsPatch::prepare_move_chart(&wb, 0, 0, 1, "移动图表").unwrap();
        assert!(move_patch.wire_valid());
        let wire = serde_json::to_string(&move_patch).unwrap();
        let decoded: CanvasObjectsPatch = serde_json::from_str(&wire).unwrap();
        let mut peer = wb.clone();
        assert!(decoded.apply(&mut peer, true));
        assert!(peer.sheets[0].charts.is_empty());
        assert_eq!(peer.sheets[1].charts.len(), 1);
        let moved = &peer.sheets[1].charts[0];
        assert_eq!(moved.source_range, "'Sheet1'!$A$1:$B$3");
        assert_eq!(moved.series[0].val_ref, "'Sheet1'!$B$2:$B$3");
        assert_eq!(moved.placement, ChartPlacement::default_free());
        assert!(moved.lock_aspect);

        assert!(decoded.apply(&mut peer, false));
        assert_eq!(peer.sheets[0].charts.len(), 1);
        assert!(peer.sheets[1].charts.is_empty());
    }
}
