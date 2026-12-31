//! 图片（drawing 里的 `<xdr:pic>`）：找出工作表上的图，给出位置与部件路径。
//!
//! 结构：sheet → `<drawing r:id>` → drawingN.xml → 每个 anchor 里的 `<xdr:pic>` →
//! `<a:blip r:embed="rIdN"/>` → drawing rels → `../media/imageN.png`

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use crate::layout::{Axis, DEFAULT_COL_W, DEFAULT_ROW_H, HiddenIndices};
use crate::pic_look::PicLook;
use crate::textbox::AnchorEditAs;

/// 1 像素 = 9525 EMU（96 DPI）。
pub const EMU_PER_PX: f64 = 9525.0;
/// 最小图片物理尺寸（1 px = 9525 EMU）。
pub const MIN_PICTURE_EMU: i64 = 9525;
/// 协作载荷允许的最大图片物理宽高（100,000 px）。
pub const MAX_PICTURE_DIM_EMU: i64 = 100_000 * 9525;
/// 协作载荷允许的最大绝对锚点坐标（100,000,000 px，覆盖百万行高表）。
pub const MAX_PICTURE_POS_EMU: i64 = 100_000_000 * 9525;

const MAX_ROW_IDX: u32 = crate::sync::MAX_ROWS - 1;
const MAX_COL_IDX: u32 = crate::sync::MAX_COLS - 1;

#[inline]
pub fn emu_to_px(emu: i64) -> f32 {
    (emu as f64 / EMU_PER_PX) as f32
}

#[inline]
pub fn px_to_emu(px: f32) -> i64 {
    if !px.is_finite() {
        return 0;
    }
    (f64::from(px) * EMU_PER_PX).round() as i64
}

/// 将单元格内 EMU 偏移换算为缩放后像素，并夹紧到不超过 `cell_size_scaled_px.max(0.0)`。
/// 隐藏行/列（尺寸为 0）时自动归零，行高缩小后也不会溢出单元格边界。
/// 负偏移原样保留：横过来的图片，旋转前的外框可以伸出表格左边或上边（见 `Picture::swap_box`）。
#[inline]
pub fn clamp_cell_offset_scaled_px(off_emu: i64, cell_size_scaled_px: f32, scale: f32) -> f32 {
    let max_px = if cell_size_scaled_px.is_finite() {
        cell_size_scaled_px.max(0.0)
    } else {
        0.0
    };
    if !scale.is_finite() || scale <= 0.0 {
        return 0.0;
    }
    ((off_emu as f64 / EMU_PER_PX) * f64::from(scale)).min(f64::from(max_px)) as f32
}

/// 将单元格内 EMU 偏移换算为未缩放像素，并夹紧到不超过 `cell_size_px.max(0.0)`。
#[inline]
pub fn clamp_cell_offset_px(off_emu: i64, cell_size_px: f32) -> f32 {
    clamp_cell_offset_scaled_px(off_emu, cell_size_px, 1.0)
}

#[inline]
fn f32_eq(a: f32, b: f32) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

/// 浮动图片的 OOXML 锚点定位与尺寸模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PicturePlacement {
    /// `<xdr:twoCellAnchor editAs="...">`：由起止单元格与格内 EMU 偏移共同定位。
    TwoCell {
        #[serde(default)]
        edit_as: AnchorEditAs,
    },
    /// `<xdr:oneCellAnchor>`：由左上角单元格 `(rect.0, rect.1)` + 格内偏移 `(off[0], off[1])`
    /// 与独立固定物理尺寸 `(width_emu, height_emu)` 定位。
    OneCell {
        width_emu: i64,
        height_emu: i64,
    },
    /// `<xdr:absoluteAnchor>`：由相对工作表原点的绝对 EMU 坐标 `(x_emu, y_emu)` 与
    /// 独立固定物理尺寸 `(width_emu, height_emu)` 定位。
    Absolute {
        x_emu: i64,
        y_emu: i64,
        width_emu: i64,
        height_emu: i64,
    },
}

impl Default for PicturePlacement {
    #[inline]
    fn default() -> Self {
        Self::TwoCell {
            edit_as: AnchorEditAs::TwoCell,
        }
    }
}

impl PicturePlacement {
    #[inline]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    #[inline]
    pub fn is_valid_wire(&self) -> bool {
        match *self {
            Self::TwoCell { .. } => true,
            Self::OneCell {
                width_emu,
                height_emu,
            } => {
                (0..=MAX_PICTURE_DIM_EMU).contains(&width_emu)
                    && (0..=MAX_PICTURE_DIM_EMU).contains(&height_emu)
            }
            Self::Absolute {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
            } => {
                (0..=MAX_PICTURE_POS_EMU).contains(&x_emu)
                    && (0..=MAX_PICTURE_POS_EMU).contains(&y_emu)
                    && (0..=MAX_PICTURE_DIM_EMU).contains(&width_emu)
                    && (0..=MAX_PICTURE_DIM_EMU).contains(&height_emu)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Picture {
    /// 落在哪几张格上 (r1, c1, r2, c2)
    pub rect: (u32, u32, u32, u32),
    /// from/to 的 EMU 偏移（dx1, dy1, dx2, dy2）；新插入/拖动后为 0
    pub off: [i64; 4],
    /// 锚点定位模式（TwoCell / OneCell 固定 EMU 尺寸 / Absolute 绝对 EMU 位置与尺寸）
    pub placement: PicturePlacement,
    /// zip 里的部件名，例如 xl/media/image1.jpeg；新插入的图在保存前就有稳定名字
    pub part: String,
    /// 内存里的原始字节（新插入的图；从文件读出来的图这里为空，按 part 读）。
    /// 使用 `Arc` 引用计数共享，避免每帧绘制、`wb.clone()` 与撤销快照重复拷贝数 MB 图片字节。
    pub data: Option<std::sync::Arc<Vec<u8>>>,
    /// png / jpeg / gif / bmp
    pub ext: String,
    /// 可读名字（“图片 1”），写进 cNvPr
    pub name: String,
    /// 顺时针旋转角度（度，对应 OOXML `<a:xfrm rot="..."/>`，1 度 = 60000 单位）
    pub rot_deg: f32,
    /// 水平翻转（对应 OOXML `<a:xfrm flipH="1"/>`）
    pub flip_h: bool,
    /// 垂直翻转（对应 OOXML `<a:xfrm flipV="1"/>`）
    pub flip_v: bool,
    /// 裁剪比例 `[left, top, right, bottom]`（0.0..0.9，对应 OOXML `<a:srcRect l/t/r/b/>`）
    pub crop: [f32; 4],
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            rect,
            off,
            placement,
            part,
            data,
            ext,
            name,
            rot_deg,
            flip_h,
            flip_v,
            crop,
        } = self;
        *rect == other.rect
            && *off == other.off
            && *placement == other.placement
            && *part == other.part
            && *data == other.data
            && *ext == other.ext
            && *name == other.name
            && f32_eq(*rot_deg, other.rot_deg)
            && *flip_h == other.flip_h
            && *flip_v == other.flip_v
            && crop.iter().zip(other.crop.iter()).all(|(&a, &b)| f32_eq(a, b))
    }
}

pub(crate) fn visible_axis_cow<'a>(
    axis: &'a Axis,
    h1: &HiddenIndices,
    h2: Option<&HiddenIndices>,
) -> Cow<'a, Axis> {
    let need_h1 = !h1.is_empty();
    let need_h2 = h2.is_some_and(|h| !h.is_empty());
    if !need_h1 && !need_h2 {
        return Cow::Borrowed(axis);
    }
    let mut vis = axis.clone();
    if need_h1 {
        vis.hide_hidden(h1);
    }
    if let Some(h2) = h2
        && need_h2
    {
        vis.hide_hidden(h2);
    }
    Cow::Owned(vis)
}

/// 按工作表真实可见列宽/行高统一校准表内所有 `OneCell` / `Absolute` 图片的衍生 `rect`/`off` 缓存，
/// 不修改 `placement` 中保存的精确 EMU 尺寸与坐标。
pub fn reconcile_sheet_pictures(sheet: &mut crate::model::Sheet) {
    if !sheet
        .pictures
        .iter()
        .any(|p| !matches!(p.placement, PicturePlacement::TwoCell { .. }))
    {
        return;
    }
    let vis_cols = visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
    let vis_rows = visible_axis_cow(
        &sheet.rows,
        &sheet.hidden_rows,
        Some(&sheet.hidden_rows_user),
    );
    for pic in &mut sheet.pictures {
        pic.reconcile_rect(&vis_cols, &vis_rows);
    }
}

impl Picture {
    /// Cells under the anchor of this picture, see [`crate::textbox::covered_cells`].
    pub fn covered_cells(&self) -> (u32, u32, u32, u32) {
        let (r1, c1, r2, c2) = self.rect;
        let [x1, y1, x2, y2] = self.off;
        crate::textbox::covered_cells((c1, x1, r1, y1), (c2, x2, r2, y2))
    }

    /// Cached SHA-256 digest of in-memory `data` (`None` for lazy disk-backed pictures).
    #[inline]
    pub fn media_digest(&self) -> Option<MediaDigest> {
        self.data.as_ref().map(MediaDigest::of_arc)
    }

    /// 计算图片在给定可见 `cols` / `rows` 轴上的未缩放逻辑像素矩形 `(x0, y0, x1, y1)`。
    pub fn bounds_px(&self, cols: &Axis, rows: &Axis) -> (f32, f32, f32, f32) {
        match self.placement {
            PicturePlacement::TwoCell { .. } => {
                let (r1, c1, r2, c2) = self.rect;
                let x0 = cols.pos(c1) + clamp_cell_offset_px(self.off[0], cols.size(c1));
                let y0 = rows.pos(r1) + clamp_cell_offset_px(self.off[1], rows.size(r1));
                let x1 = cols.pos(c2) + clamp_cell_offset_px(self.off[2], cols.size(c2));
                let y1 = rows.pos(r2) + clamp_cell_offset_px(self.off[3], rows.size(r2));
                (x0, y0, x1.max(x0), y1.max(y0))
            }
            PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => {
                let (r1, c1, _, _) = self.rect;
                let x0 = cols.pos(c1) + clamp_cell_offset_px(self.off[0], cols.size(c1));
                let y0 = rows.pos(r1) + clamp_cell_offset_px(self.off[1], rows.size(r1));
                let w = emu_to_px(width_emu.max(MIN_PICTURE_EMU));
                let h = emu_to_px(height_emu.max(MIN_PICTURE_EMU));
                (x0, y0, x0 + w, y0 + h)
            }
            PicturePlacement::Absolute {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
            } => {
                let x0 = emu_to_px(x_emu.max(0));
                let y0 = emu_to_px(y_emu.max(0));
                let w = emu_to_px(width_emu.max(MIN_PICTURE_EMU));
                let h = emu_to_px(height_emu.max(MIN_PICTURE_EMU));
                (x0, y0, x0 + w, y0 + h)
            }
        }
    }

    /// 针对 `OneCell` 与 `Absolute` 图片，按实际可见列宽/行高同步衍生单元格跨度 `rect`
    /// （以及 `OneCell` 的 `off[2..4]` / `Absolute` 的 `off[0..4]`），同时完整保留 `placement` 精确 EMU。
    pub fn reconcile_rect(&mut self, cols: &Axis, rows: &Axis) {
        match self.placement {
            PicturePlacement::TwoCell { .. } => {}
            PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => {
                let r1 = self.rect.0.min(MAX_ROW_IDX);
                let c1 = self.rect.1.min(MAX_COL_IDX);
                let x0 = cols.pos(c1) + clamp_cell_offset_px(self.off[0], cols.size(c1));
                let y0 = rows.pos(r1) + clamp_cell_offset_px(self.off[1], rows.size(r1));
                let x1 = x0 + emu_to_px(width_emu.max(MIN_PICTURE_EMU));
                let y1 = y0 + emu_to_px(height_emu.max(MIN_PICTURE_EMU));
                let c2 = cols.index_at(x1).clamp(c1, MAX_COL_IDX);
                let r2 = rows.index_at(y1).clamp(r1, MAX_ROW_IDX);
                let dx2 = px_to_emu((x1 - cols.pos(c2)).clamp(0.0, cols.size(c2).max(0.0)));
                let dy2 = px_to_emu((y1 - rows.pos(r2)).clamp(0.0, rows.size(r2).max(0.0)));
                self.rect = (r1, c1, r2, c2);
                self.off[2] = dx2;
                self.off[3] = dy2;
            }
            PicturePlacement::Absolute {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
            } => {
                let x0 = emu_to_px(x_emu.max(0));
                let y0 = emu_to_px(y_emu.max(0));
                let x1 = x0 + emu_to_px(width_emu.max(MIN_PICTURE_EMU));
                let y1 = y0 + emu_to_px(height_emu.max(MIN_PICTURE_EMU));
                let c1 = cols.index_at(x0).min(MAX_COL_IDX);
                let r1 = rows.index_at(y0).min(MAX_ROW_IDX);
                let c2 = cols.index_at(x1).clamp(c1, MAX_COL_IDX);
                let r2 = rows.index_at(y1).clamp(r1, MAX_ROW_IDX);
                let dx1 = px_to_emu((x0 - cols.pos(c1)).clamp(0.0, cols.size(c1).max(0.0)));
                let dy1 = px_to_emu((y0 - rows.pos(r1)).clamp(0.0, rows.size(r1).max(0.0)));
                let dx2 = px_to_emu((x1 - cols.pos(c2)).clamp(0.0, cols.size(c2).max(0.0)));
                let dy2 = px_to_emu((y1 - rows.pos(r2)).clamp(0.0, rows.size(r2).max(0.0)));
                self.rect = (r1, c1, r2, c2);
                self.off = [dx1, dy1, dx2, dy2];
            }
        }
    }

    /// 使用工作表的可见列宽/行高（计入隐藏行列）同步衍生 `rect`/`off`。
    pub fn reconcile_rect_for_sheet(&mut self, sheet: &crate::model::Sheet) {
        if matches!(self.placement, PicturePlacement::TwoCell { .. }) {
            return;
        }
        let vis_cols = visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
        let vis_rows = visible_axis_cow(
            &sheet.rows,
            &sheet.hidden_rows,
            Some(&sheet.hidden_rows_user),
        );
        self.reconcile_rect(&vis_cols, &vis_rows);
    }

    /// Whether the picture is turned so far that it covers its frame turned by a quarter.
    pub fn lies_across(&self) -> bool {
        crate::pic_look::lies_across(self.rot_deg)
    }

    /// The picture in the box that a file gives it, or, from the file, back in its frame.
    ///
    /// The workbook keeps the frame from before the rotation. Files keep the box that a picture
    /// lying across takes up, so for those the sides swap around the middle. Measured as if nothing
    /// were hidden: hidden rows would squash the box, and it could not be swapped back once they
    /// are shown again.
    pub(crate) fn swap_box(&self, cols: &Axis, rows: &Axis, into_file: bool) -> Self {
        let mut pic = self.clone();
        let start = |axis: &Axis, i: u32, off: i64| {
            axis.start_position(i) + (off as f64 / EMU_PER_PX).min(f64::from(axis.size(i)).max(0.0))
        };
        let emu = |v: f64| (v * EMU_PER_PX).round() as i64;
        // A file has no places left of or above the sheet. The frame of a picture at the edge
        // does start there, except with an absolute anchor, which cannot say so.
        let place = |axis: &Axis, at: f64, last: u32| {
            if at < 0.0 { (0, emu(at)) } else { crate::picture_origin::locate(axis, at, last) }
        };
        match &mut pic.placement {
            PicturePlacement::Absolute { x_emu, y_emu, width_emu, height_emu } => {
                *x_emu = x_emu.saturating_add((*width_emu - *height_emu) / 2).max(0);
                *y_emu = y_emu.saturating_add((*height_emu - *width_emu) / 2).max(0);
                std::mem::swap(width_emu, height_emu);
            }
            placement => {
                let (r1, c1, r2, c2) = self.rect;
                let (x, y) = (start(cols, c1, self.off[0]), start(rows, r1, self.off[1]));
                let (w, h) = match placement {
                    PicturePlacement::OneCell { width_emu, height_emu } => {
                        std::mem::swap(width_emu, height_emu);
                        (*height_emu as f64 / EMU_PER_PX, *width_emu as f64 / EMU_PER_PX)
                    }
                    _ => (
                        (start(cols, c2, self.off[2]) - x).max(0.0),
                        (start(rows, r2, self.off[3]) - y).max(0.0),
                    ),
                };
                let (mut x, mut y) = (x + (w - h) / 2.0, y + (h - w) / 2.0);
                if into_file {
                    (x, y) = (x.max(0.0), y.max(0.0));
                }
                let (c1, dx1) = place(cols, x, MAX_COL_IDX);
                let (r1, dy1) = place(rows, y, MAX_ROW_IDX);
                let (c2, dx2) = place(cols, x + h, MAX_COL_IDX);
                let (r2, dy2) = place(rows, y + w, MAX_ROW_IDX);
                pic.rect = (r1, c1, r2, c2);
                pic.off = [dx1, dy1, dx2, dy2];
            }
        }
        pic
    }

    /// The cells under the picture as it lies on the sheet. Unlike `rect`, those of a picture that
    /// lies across are not the ones under its frame.
    pub fn shown_cells(&self, sheet: &crate::model::Sheet) -> (u32, u32, u32, u32) {
        if self.lies_across() { self.bounding_cells_on_sheet(sheet) } else { self.rect }
    }

    /// 返回图片在当前工作表上覆盖的实时单元格外接矩形 `(r1, c1, r2, c2)`（用于分页、溢出与可见导出）。
    /// 横过来的图片按转后的外框计算。
    pub fn bounding_cells_on_sheet(&self, sheet: &crate::model::Sheet) -> (u32, u32, u32, u32) {
        if self.lies_across() {
            let cols = visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
            let rows = visible_axis_cow(
                &sheet.rows,
                &sheet.hidden_rows,
                Some(&sheet.hidden_rows_user),
            );
            let (x0, y0, x1, y1) = self.bounds_px(&cols, &rows);
            let by = ((x1 - x0) - (y1 - y0)) / 2.0;
            let r1 = rows.index_at((y0 - by).max(0.0)).min(MAX_ROW_IDX);
            let c1 = cols.index_at((x0 + by).max(0.0)).min(MAX_COL_IDX);
            let r2 = rows.index_at(y1 + by).clamp(r1, MAX_ROW_IDX);
            let c2 = cols.index_at(x1 - by).clamp(c1, MAX_COL_IDX);
            return (r1, c1, r2, c2);
        }
        match self.placement {
            PicturePlacement::TwoCell { .. } => {
                let (r1, c1, r2, c2) = self.rect;
                (
                    r1.min(r2).min(MAX_ROW_IDX),
                    c1.min(c2).min(MAX_COL_IDX),
                    r1.max(r2).min(MAX_ROW_IDX),
                    c1.max(c2).min(MAX_COL_IDX),
                )
            }
            PicturePlacement::OneCell { .. } => {
                let vis_cols = visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
                let vis_rows = visible_axis_cow(
                    &sheet.rows,
                    &sheet.hidden_rows,
                    Some(&sheet.hidden_rows_user),
                );
                let (_, _, x1, y1) = self.bounds_px(&vis_cols, &vis_rows);
                let r1 = self.rect.0.min(MAX_ROW_IDX);
                let c1 = self.rect.1.min(MAX_COL_IDX);
                let r2 = vis_rows.index_at(y1).clamp(r1, MAX_ROW_IDX);
                let c2 = vis_cols.index_at(x1).clamp(c1, MAX_COL_IDX);
                (r1, c1, r2, c2)
            }
            PicturePlacement::Absolute { .. } => {
                let vis_cols = visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
                let vis_rows = visible_axis_cow(
                    &sheet.rows,
                    &sheet.hidden_rows,
                    Some(&sheet.hidden_rows_user),
                );
                let (x0, y0, x1, y1) = self.bounds_px(&vis_cols, &vis_rows);
                let r1 = vis_rows.index_at(y0).min(MAX_ROW_IDX);
                let c1 = vis_cols.index_at(x0).min(MAX_COL_IDX);
                let r2 = vis_rows.index_at(y1).clamp(r1, MAX_ROW_IDX);
                let c2 = vis_cols.index_at(x1).clamp(c1, MAX_COL_IDX);
                (r1, c1, r2, c2)
            }
        }
    }

    /// 按新的未缩放逻辑像素矩形 `(x0, y0, x1, y1)` 更新图片位置与尺寸，并保留原有 `placement` 变体。
    pub fn set_bounds_px(&mut self, cols: &Axis, rows: &Axis, x0: f32, y0: f32, x1: f32, y1: f32) {
        let x0 = if x0.is_finite() { x0.max(0.0) } else { 0.0 };
        let y0 = if y0.is_finite() { y0.max(0.0) } else { 0.0 };
        let x1 = if x1.is_finite() {
            x1.max(x0 + 1.0)
        } else {
            x0 + 1.0
        };
        let y1 = if y1.is_finite() {
            y1.max(y0 + 1.0)
        } else {
            y0 + 1.0
        };
        match self.placement {
            PicturePlacement::TwoCell { .. } => {
                let c1 = cols.index_at(x0).min(MAX_COL_IDX);
                let r1 = rows.index_at(y0).min(MAX_ROW_IDX);
                let c2 = cols.index_at(x1).clamp(c1, MAX_COL_IDX);
                let r2 = rows.index_at(y1).clamp(r1, MAX_ROW_IDX);
                let dx1 = px_to_emu((x0 - cols.pos(c1)).clamp(0.0, cols.size(c1).max(0.0)));
                let dy1 = px_to_emu((y0 - rows.pos(r1)).clamp(0.0, rows.size(r1).max(0.0)));
                let dx2 = px_to_emu((x1 - cols.pos(c2)).clamp(0.0, cols.size(c2).max(0.0)));
                let dy2 = px_to_emu((y1 - rows.pos(r2)).clamp(0.0, rows.size(r2).max(0.0)));
                self.rect = (r1, c1, r2, c2);
                self.off = [dx1, dy1, dx2, dy2];
            }
            PicturePlacement::OneCell { .. } => {
                let c1 = cols.index_at(x0).min(MAX_COL_IDX);
                let r1 = rows.index_at(y0).min(MAX_ROW_IDX);
                let dx1 = px_to_emu((x0 - cols.pos(c1)).clamp(0.0, cols.size(c1).max(0.0)));
                let dy1 = px_to_emu((y0 - rows.pos(r1)).clamp(0.0, rows.size(r1).max(0.0)));
                self.rect.0 = r1;
                self.rect.1 = c1;
                self.off[0] = dx1;
                self.off[1] = dy1;
                self.placement = PicturePlacement::OneCell {
                    width_emu: px_to_emu(x1 - x0).max(MIN_PICTURE_EMU),
                    height_emu: px_to_emu(y1 - y0).max(MIN_PICTURE_EMU),
                };
                self.reconcile_rect(cols, rows);
            }
            PicturePlacement::Absolute { .. } => {
                self.placement = PicturePlacement::Absolute {
                    x_emu: px_to_emu(x0).max(0),
                    y_emu: px_to_emu(y0).max(0),
                    width_emu: px_to_emu(x1 - x0).max(MIN_PICTURE_EMU),
                    height_emu: px_to_emu(y1 - y0).max(MIN_PICTURE_EMU),
                };
                self.reconcile_rect(cols, rows);
            }
        }
    }

    /// 按图片当前显示宽高将锚点重新定位到目标单元格 `target = (row, col)`，
    /// 保持原锚点类型（`TwoCell` / `OneCell` / `Absolute`）并确保起止边界与尺寸严格落在工作表有效范围内。
    pub fn reposition_to_cell(&mut self, sheet: &crate::model::Sheet, target: (u32, u32)) {
        let tr = target.0.min(MAX_ROW_IDX);
        let tc = target.1.min(MAX_COL_IDX);
        let emu = |px: f64| (px * EMU_PER_PX).round() as i64;
        let px = |e: i64| e as f64 / EMU_PER_PX;

        let (width_emu, height_emu) = match self.placement {
            PicturePlacement::TwoCell { .. } => {
                let (r1, c1, r2, c2) = self.rect;
                let r1 = r1.min(MAX_ROW_IDX);
                let c1 = c1.min(MAX_COL_IDX);
                let r2 = r2.min(MAX_ROW_IDX);
                let c2 = c2.min(MAX_COL_IDX);
                let x0 = sheet.cols.start_position(c1)
                    + f64::from(clamp_cell_offset_px(self.off[0], sheet.cols.size(c1)));
                let y0 = sheet.rows.start_position(r1)
                    + f64::from(clamp_cell_offset_px(self.off[1], sheet.rows.size(r1)));
                let x1 = sheet.cols.start_position(c2)
                    + f64::from(clamp_cell_offset_px(self.off[2], sheet.cols.size(c2)));
                let y1 = sheet.rows.start_position(r2)
                    + f64::from(clamp_cell_offset_px(self.off[3], sheet.rows.size(r2)));
                (
                    emu((x1 - x0).max(0.0)).clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
                    emu((y1 - y0).max(0.0)).clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
                )
            }
            PicturePlacement::OneCell {
                width_emu,
                height_emu,
            }
            | PicturePlacement::Absolute {
                width_emu,
                height_emu,
                ..
            } => (
                width_emu.clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
                height_emu.clamp(MIN_PICTURE_EMU, MAX_PICTURE_DIM_EMU),
            ),
        };
        let w_px = px(width_emu);
        let h_px = px(height_emu);

        match self.placement {
            PicturePlacement::TwoCell { .. } => {
                let sheet_right = sheet.cols.start_position(MAX_COL_IDX)
                    + f64::from(sheet.cols.size(MAX_COL_IDX).max(0.0));
                let sheet_bottom = sheet.rows.start_position(MAX_ROW_IDX)
                    + f64::from(sheet.rows.size(MAX_ROW_IDX).max(0.0));
                let max_x0 = (sheet_right - w_px).max(0.0);
                let max_y0 = (sheet_bottom - h_px).max(0.0);
                let x0 = sheet.cols.start_position(tc).min(max_x0).max(0.0);
                let y0 = sheet.rows.start_position(tr).min(max_y0).max(0.0);
                let x1 = (x0 + w_px).min(sheet_right);
                let y1 = (y0 + h_px).min(sheet_bottom);
                let (c1, dx1) = crate::picture_origin::locate(&sheet.cols, x0, MAX_COL_IDX);
                let (r1, dy1) = crate::picture_origin::locate(&sheet.rows, y0, MAX_ROW_IDX);
                let (c2, dx2) = crate::picture_origin::locate(&sheet.cols, x1, MAX_COL_IDX);
                let (r2, dy2) = crate::picture_origin::locate(&sheet.rows, y1, MAX_ROW_IDX);
                self.rect = (r1, c1, r2.max(r1), c2.max(c1));
                self.off = [dx1, dy1, dx2, dy2];
            }
            PicturePlacement::OneCell { .. } => {
                let sheet_right = sheet.cols.start_position(MAX_COL_IDX)
                    + f64::from(sheet.cols.size(MAX_COL_IDX).max(0.0));
                let sheet_bottom = sheet.rows.start_position(MAX_ROW_IDX)
                    + f64::from(sheet.rows.size(MAX_ROW_IDX).max(0.0));
                let max_x0 = (sheet_right - w_px).max(0.0);
                let max_y0 = (sheet_bottom - h_px).max(0.0);
                let x0 = sheet.cols.start_position(tc).min(max_x0).max(0.0);
                let y0 = sheet.rows.start_position(tr).min(max_y0).max(0.0);
                let x1 = (x0 + w_px).min(sheet_right);
                let y1 = (y0 + h_px).min(sheet_bottom);
                let (c1, dx1) = crate::picture_origin::locate(&sheet.cols, x0, MAX_COL_IDX);
                let (r1, dy1) = crate::picture_origin::locate(&sheet.rows, y0, MAX_ROW_IDX);
                let (c2, dx2) = crate::picture_origin::locate(&sheet.cols, x1, MAX_COL_IDX);
                let (r2, dy2) = crate::picture_origin::locate(&sheet.rows, y1, MAX_ROW_IDX);
                self.placement = PicturePlacement::OneCell {
                    width_emu,
                    height_emu,
                };
                self.rect = (r1, c1, r2.max(r1), c2.max(c1));
                self.off = [dx1, dy1, dx2, dy2];
            }
            PicturePlacement::Absolute { .. } => {
                let vis_cols = visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
                let vis_rows = visible_axis_cow(
                    &sheet.rows,
                    &sheet.hidden_rows,
                    Some(&sheet.hidden_rows_user),
                );
                let sheet_right = vis_cols.start_position(MAX_COL_IDX)
                    + f64::from(vis_cols.size(MAX_COL_IDX).max(0.0));
                let sheet_bottom = vis_rows.start_position(MAX_ROW_IDX)
                    + f64::from(vis_rows.size(MAX_ROW_IDX).max(0.0));
                let max_x0 = (sheet_right - w_px).max(0.0);
                let max_y0 = (sheet_bottom - h_px).max(0.0);
                let x0 = vis_cols.start_position(tc).min(max_x0).max(0.0);
                let y0 = vis_rows.start_position(tr).min(max_y0).max(0.0);
                let x_emu = emu(x0).clamp(0, MAX_PICTURE_POS_EMU);
                let y_emu = emu(y0).clamp(0, MAX_PICTURE_POS_EMU);
                self.placement = PicturePlacement::Absolute {
                    x_emu,
                    y_emu,
                    width_emu,
                    height_emu,
                };
                let ax0 = px(x_emu);
                let ay0 = px(y_emu);
                let ax1 = (ax0 + w_px).min(sheet_right);
                let ay1 = (ay0 + h_px).min(sheet_bottom);
                let (c1, dx1) = crate::picture_origin::locate(&vis_cols, ax0, MAX_COL_IDX);
                let (r1, dy1) = crate::picture_origin::locate(&vis_rows, ay0, MAX_ROW_IDX);
                let (c2, dx2) = crate::picture_origin::locate(&vis_cols, ax1, MAX_COL_IDX);
                let (r2, dy2) = crate::picture_origin::locate(&vis_rows, ay1, MAX_ROW_IDX);
                self.rect = (r1, c1, r2.max(r1), c2.max(c1));
                self.off = [dx1, dy1, dx2, dy2];
            }
        }
    }
}

impl Default for Picture {
    fn default() -> Self {
        Self {
            rect: (0, 0, 1, 1),
            off: [0; 4],
            placement: PicturePlacement::default(),
            part: String::new(),
            data: None,
            ext: "png".into(),
            name: String::new(),
            rot_deg: 0.0,
            flip_h: false,
            flip_v: false,
            crop: [0.0; 4],
        }
    }
}

// ---------------------------------------------------------------------------
// Prefix-agnostic, quote/comment-aware lightweight XML scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum XmlToken<'a> {
    Open {
        start: usize,
        end: usize,
        qname: &'a str,
        local: &'a str,
        self_closing: bool,
    },
    Close {
        end: usize,
        local: &'a str,
    },
}

#[inline]
fn split_qname(qname: &str) -> (&str, &str) {
    match qname.rsplit_once(':') {
        Some((p, l)) => (p, l),
        None => ("", qname),
    }
}

#[inline]
fn is_xml_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

#[inline]
fn is_xml_tag_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || b == b'/' || b == b'>'
}

fn scan_tag_gt(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

fn next_xml_token(xml: &str, mut cur: usize) -> Option<XmlToken<'_>> {
    let bytes = xml.as_bytes();
    while cur < bytes.len() {
        let rel = xml[cur..].find('<')?;
        let lt = cur + rel;
        let rest = &xml[lt..];
        if rest.starts_with("<!--") {
            cur = rest
                .find("-->")
                .map_or(bytes.len(), |e| lt + e + 3);
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            cur = rest
                .find("]]>")
                .map_or(bytes.len(), |e| lt + e + 3);
            continue;
        }
        if rest.starts_with("<?") {
            cur = rest
                .find("?>")
                .map_or(bytes.len(), |e| lt + e + 2);
            continue;
        }
        if rest.starts_with("<!") {
            cur = scan_tag_gt(bytes, lt + 2).map_or(bytes.len(), |gt| gt + 1);
            continue;
        }
        if rest.starts_with("</") {
            let mut qstart = lt + 2;
            while qstart < bytes.len() && bytes[qstart].is_ascii_whitespace() {
                qstart += 1;
            }
            let mut qend = qstart;
            while qend < bytes.len() && !is_xml_tag_stop(bytes[qend]) {
                qend += 1;
            }
            let gt = scan_tag_gt(bytes, qend)?;
            let qname = &xml[qstart..qend];
            let (_, local) = split_qname(qname);
            return Some(XmlToken::Close {
                end: gt + 1,
                local,
            });
        }
        let Some(&first) = bytes.get(lt + 1) else {
            return None;
        };
        if !is_xml_name_start(first) {
            cur = lt + 1;
            continue;
        }
        let qstart = lt + 1;
        let mut qend = qstart + 1;
        while qend < bytes.len() && !is_xml_tag_stop(bytes[qend]) {
            qend += 1;
        }
        let gt = scan_tag_gt(bytes, qend)?;
        let mut back = gt;
        while back > qend && bytes[back - 1].is_ascii_whitespace() {
            back -= 1;
        }
        let self_closing = back > qend && bytes[back - 1] == b'/';
        let qname = &xml[qstart..qend];
        let (_, local) = split_qname(qname);
        return Some(XmlToken::Open {
            start: lt,
            end: gt + 1,
            qname,
            local,
            self_closing,
        });
    }
    None
}

/// Skip balanced nested elements sharing `local` name starting right after the opening tag.
fn balanced_element_end(xml: &str, open_end: usize, local: &str) -> usize {
    let mut depth = 1usize;
    let mut cur = open_end;
    while let Some(tok) = next_xml_token(xml, cur) {
        match tok {
            XmlToken::Open {
                end,
                local: l,
                self_closing,
                ..
            } => {
                if !self_closing && l == local {
                    depth += 1;
                }
                cur = end;
            }
            XmlToken::Close { end, local: l, .. } => {
                cur = end;
                if l == local {
                    depth -= 1;
                    if depth == 0 {
                        return end;
                    }
                }
            }
        }
    }
    xml.len()
}

/// Iterate `(attr_name, val_start, val_end)` byte ranges inside a single opening XML tag `<...>`.
fn for_each_attr_span<'a>(tag: &'a str, mut f: impl FnMut(&'a str, usize, usize) -> bool) {
    let bytes = tag.as_bytes();
    if bytes.first() != Some(&b'<') {
        return;
    }
    let mut i = 1usize;
    while i < bytes.len() && !is_xml_tag_stop(bytes[i]) {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name_end = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&quote) = bytes.get(i).filter(|&&b| b == b'"' || b == b'\'') else {
            break;
        };
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val_end = i;
        i += 1;
        if name_end > name_start && f(&tag[name_start..name_end], val_start, val_end) {
            break;
        }
    }
}

fn attr(tag: &str, key: &str) -> Option<String> {
    let mut found = None;
    for_each_attr_span(tag, |name, vs, ve| {
        if name == key {
            found = Some(crate::model::xml_unescape(&tag[vs..ve]));
            true
        } else {
            false
        }
    });
    found
}

/// Match attribute by exact `r:{local}`, any `{prefix}:{local}`, or unprefixed `{local}`.
fn attr_local(tag: &str, local: &str) -> Option<String> {
    let mut exact_r: Option<String> = None;
    let mut fallback: Option<String> = None;
    for_each_attr_span(tag, |name, vs, ve| {
        let (p, l) = split_qname(name);
        if p != "xmlns" && l == local {
            let v = crate::model::xml_unescape(&tag[vs..ve]);
            if p == "r" {
                exact_r = Some(v);
                return true;
            }
            if fallback.is_none() {
                fallback = Some(v);
            }
        }
        false
    });
    exact_r.or(fallback)
}

#[inline]
fn parse_xml_bool(v: &str) -> bool {
    matches!(v.trim(), "1" | "true" | "True" | "TRUE")
}

/// Find the first direct child (`depth == 1` inside the root element of `chunk`) matching `target_local`.
/// Returns `(elem_start, open_end, close_start, elem_end, prefix)` where `prefix` includes trailing `:` if non-empty.
fn direct_child_span<'a>(
    chunk: &'a str,
    target_local: &str,
) -> Option<(usize, usize, usize, usize, &'a str)> {
    let root = next_xml_token(chunk, 0)?;
    let XmlToken::Open {
        end: mut cur,
        self_closing: root_sc,
        ..
    } = root
    else {
        return None;
    };
    if root_sc {
        return None;
    }
    let mut depth = 1usize;
    while let Some(tok) = next_xml_token(chunk, cur) {
        match tok {
            XmlToken::Open {
                start,
                end,
                qname,
                local,
                self_closing,
            } => {
                if depth == 1 && local == target_local {
                    let prefix = match qname.rsplit_once(':') {
                        Some((p, _)) => &qname[..=p.len()],
                        None => "",
                    };
                    if self_closing {
                        return Some((start, end, end, end, prefix));
                    }
                    let elem_end = balanced_element_end(chunk, end, local);
                    let close_start = chunk[end..elem_end]
                        .rfind("</")
                        .map_or(elem_end, |r| end + r);
                    return Some((start, end, close_start, elem_end, prefix));
                }
                if !self_closing {
                    depth += 1;
                }
                cur = end;
            }
            XmlToken::Close { end, .. } => {
                if depth <= 1 {
                    break;
                }
                depth -= 1;
                cur = end;
            }
        }
    }
    None
}

/// Find the first descendant opening tag with local name `target_local`, returning `(start, end)`.
fn find_open_tag_local(xml: &str, target_local: &str) -> Option<(usize, usize)> {
    let mut cur = 0usize;
    while let Some(tok) = next_xml_token(xml, cur) {
        match tok {
            XmlToken::Open {
                start, end, local, ..
            } => {
                if local == target_local {
                    return Some((start, end));
                }
                cur = end;
            }
            XmlToken::Close { end, .. } => cur = end,
        }
    }
    None
}

/// 判断单个锚点块是否为独立的浮动图片锚点（前缀无关）：
/// 排除组合图形（`grpSp`）、图表/SmartArt（`graphicFrame`）、连接线（`cxnSp`）、
/// 独立形状（`sp`）以及在对象层级包裹的非纯图片 `AlternateContent`。
pub(crate) fn is_standalone_pic_anchor(chunk: &str) -> bool {
    let mut pic_pos: Option<usize> = None;
    let mut first_alt: Option<usize> = None;
    let mut cur = 0usize;
    while let Some(tok) = next_xml_token(chunk, cur) {
        match tok {
            XmlToken::Open {
                start, end, local, ..
            } => {
                match local {
                    "grpSp" | "graphicFrame" | "cxnSp" | "sp" => return false,
                    "pic" if pic_pos.is_none() => pic_pos = Some(start),
                    "AlternateContent" if first_alt.is_none() => first_alt = Some(start),
                    _ => {}
                }
                cur = end;
            }
            XmlToken::Close { end, .. } => cur = end,
        }
    }
    let Some(ppos) = pic_pos else {
        return false;
    };
    if let Some(apos) = first_alt
        && apos < ppos
    {
        return false;
    }
    true
}

/// 提取单个图片锚点中 `cNvPr/@name`（前缀无关）。
fn parse_pic_name(chunk: &str) -> String {
    let scope = match direct_child_span(chunk, "pic") {
        Some((s, _, _, e, _)) => &chunk[s..e],
        None => match find_open_tag_local(chunk, "pic") {
            Some((s, _)) => &chunk[s..],
            None => chunk,
        },
    };
    let Some((s, e)) = find_open_tag_local(scope, "cNvPr") else {
        return String::new();
    };
    attr(&scope[s..e], "name").unwrap_or_default()
}

/// 提取图片 `<*:blip>`（或兜底整个锚点块）的 `*:embed` / `embed` 关系 ID（前缀无关）。
fn parse_pic_embed_rid(chunk: &str) -> Option<String> {
    let scope = match direct_child_span(chunk, "pic") {
        Some((s, _, _, e, _)) => &chunk[s..e],
        None => chunk,
    };
    if let Some((s, e)) = find_open_tag_local(scope, "blip")
        && let Some(rid) = attr_local(&scope[s..e], "embed")
    {
        return Some(rid);
    }
    let mut cur = 0usize;
    while let Some(tok) = next_xml_token(scope, cur) {
        match tok {
            XmlToken::Open { start, end, .. } => {
                if let Some(rid) = attr_local(&scope[start..end], "embed") {
                    return Some(rid);
                }
                cur = end;
            }
            XmlToken::Close { end, .. } => cur = end,
        }
    }
    None
}

/// 替换图片锚点块内主 `<*:blip>` 的 `*:embed="..."` / `embed="..."` 属性值（前缀无关）。
pub(crate) fn rebind_blip_embed_rid(block: &str, new_rid: &str) -> String {
    let (scope_off, scope) = match direct_child_span(block, "pic") {
        Some((s, _, _, e, _)) => (s, &block[s..e]),
        None => (0, block),
    };
    if let Some((bs, be)) = find_open_tag_local(scope, "blip") {
        let tag = &scope[bs..be];
        let mut r_span: Option<(usize, usize)> = None;
        let mut fb_span: Option<(usize, usize)> = None;
        for_each_attr_span(tag, |name, vs, ve| {
            let (p, l) = split_qname(name);
            if p != "xmlns" && l == "embed" {
                if p == "r" {
                    r_span = Some((vs, ve));
                    return true;
                }
                if fb_span.is_none() {
                    fb_span = Some((vs, ve));
                }
            }
            false
        });
        if let Some((vs, ve)) = r_span.or(fb_span) {
            let mut out = block.to_string();
            let abs = scope_off + bs;
            out.replace_range(abs + vs..abs + ve, new_rid);
            return out;
        }
    }
    block.to_string()
}

/// 只改原生锚点坐标中的数字，避免整段重建时丢失局部 xmlns、扩展与注释。
/// 节点来自完整 drawing，不能在剥离祖先后重新推断命名空间。
pub(crate) fn edit_point(
    xml: &str,
    anchor: roxmltree::Node<'_, '_>,
    which: &str,
    pt: (u32, i64, u32, i64),
    edits: &mut Vec<crate::xml_scope::Edit>,
) -> anyhow::Result<()> {
    use crate::xml_scope::{child, collect_text_token_edits, tag_prefix};
    let marker = child(anchor, which).ok_or_else(|| anyhow::anyhow!("绘图锚点缺少 {which}"))?;
    for (name, value) in [
        ("col", i64::from(pt.0)), ("colOff", pt.1),
        ("row", i64::from(pt.2)), ("rowOff", pt.3),
    ] {
        if let Some(cell) = child(marker, name) {
            anyhow::ensure!(cell.text().is_some() && !cell.children().any(|n| n.is_element()),
                "绘图锚点 {which}/{name} 不是坐标");
            if cell.text().and_then(|s| s.trim().parse::<i64>().ok()) != Some(value)
                || cell.children().filter(|n| n.is_text()).count() > 1
            {
                collect_text_token_edits(xml, cell, &value.to_string(), edits)?;
            }
        } else {
            // 部分写入器省略零偏移，移动到非零偏移时才需补全。
            anyhow::ensure!(name.ends_with("Off"), "绘图锚点 {which} 缺少 {name}");
            if value == 0 {
                continue;
            }
            let raw = &xml[marker.range()];
            let p = tag_prefix(raw);
            let at = if name == "colOff" {
                child(marker, "row").ok_or_else(|| anyhow::anyhow!("绘图锚点缺少 row"))?.range().start
            } else {
                marker.range().start + raw.rfind("</").ok_or_else(|| anyhow::anyhow!("绘图锚点未闭合"))?
            };
            edits.push((at..at, format!("<{p}{name}>{value}</{p}{name}>")));
        }
    }
    Ok(())
}

/// 仅处理锚点直接子元素 pos 或 ext，不能命中 spPr/xfrm/ext。
pub(crate) fn edit_pair(
    xml: &str,
    anchor: roxmltree::Node<'_, '_>,
    local: &str,
    first: (&str, i64),
    second: (&str, i64),
    edits: &mut Vec<crate::xml_scope::Edit>,
) -> anyhow::Result<()> {
    let node = crate::xml_scope::child(anchor, local)
        .ok_or_else(|| anyhow::anyhow!("绘图锚点缺少 {local}"))?;
    for (name, value) in [first, second] {
        crate::xml_scope::set_number(xml, node, name, value, edits)?;
    }
    Ok(())
}

fn child_text_i64(inner: &str, target_local: &str) -> Option<i64> {
    let mut cur = 0usize;
    let mut depth = 0usize;
    while let Some(tok) = next_xml_token(inner, cur) {
        match tok {
            XmlToken::Open {
                end,
                local,
                self_closing,
                ..
            } => {
                if depth == 0 && local == target_local {
                    if self_closing {
                        return None;
                    }
                    let elem_end = balanced_element_end(inner, end, local);
                    let close_start = inner[end..elem_end]
                        .rfind("</")
                        .map_or(elem_end, |r| end + r);
                    return inner[end..close_start].trim().parse::<i64>().ok();
                }
                if !self_closing {
                    depth += 1;
                }
                cur = end;
            }
            XmlToken::Close { end, .. } => {
                depth = depth.saturating_sub(1);
                cur = end;
            }
        }
    }
    None
}

/// 每个 anchor 里的直接子元素 `from` / `to` 格坐标（前缀无关）。
fn cell_of(chunk: &str, which: &str) -> Option<(u32, u32)> {
    let (_, open_end, close_start, _, _) = direct_child_span(chunk, which)?;
    let body = &chunk[open_end..close_start];
    let c = u32::try_from(child_text_i64(body, "col")?).ok()?;
    let r = u32::try_from(child_text_i64(body, "row")?).ok()?;
    Some((r, c))
}

/// anchor 里直接子元素 `from` / `to` 的 `colOff` / `rowOff`（EMU，前缀无关）。
fn off_of(chunk: &str, which: &str) -> (i64, i64) {
    let Some((_, open_end, close_start, _, _)) = direct_child_span(chunk, which) else {
        return (0, 0);
    };
    let body = &chunk[open_end..close_start];
    let cx = child_text_i64(body, "colOff").unwrap_or(0);
    let cy = child_text_i64(body, "rowOff").unwrap_or(0);
    (cx, cy)
}

/// 仅读取锚点直接子元素 `<*:pos x="..." y="..."/>` 或 `<*:ext cx="..." cy="..."/>`（EMU），
/// 避免把 `spPr/xfrm` 内部的 `<a:ext cx="0" cy="0"/>` 误读为锚点尺寸。
fn tag_pair_i64(chunk: &str, tag_local: &str, k1: &str, k2: &str) -> Option<(i64, i64)> {
    let (start, open_end, _, _, _) = direct_child_span(chunk, tag_local)?;
    let tag = &chunk[start..open_end];
    let v1 = attr(tag, k1)?.trim().parse::<i64>().ok()?;
    let v2 = attr(tag, k2)?.trim().parse::<i64>().ok()?;
    Some((v1, v2))
}

/// 仅在锚点缺少直接子元素 `<ext>` 时，兜底读取 `<xfrm><ext>` 内的正尺寸。
fn fallback_xfrm_ext_i64(chunk: &str) -> Option<(i64, i64)> {
    xfrm_pair_i64(chunk, "ext", "cx", "cy").filter(|&(cx, cy)| cx > 0 && cy > 0)
}

/// `<xfrm>` 内 `<off x y/>` 或 `<ext cx cy/>` 的数值。
fn xfrm_pair_i64(chunk: &str, tag_local: &str, k1: &str, k2: &str) -> Option<(i64, i64)> {
    let scope = match direct_child_span(chunk, "pic") {
        Some((s, _, _, e, _)) => &chunk[s..e],
        None => chunk,
    };
    let (xs, xe) = find_open_tag_local(scope, "xfrm")?;
    let xend = balanced_element_end(scope, xe, "xfrm");
    let xfrm_chunk = &scope[xs..xend];
    let (es, ee) = find_open_tag_local(xfrm_chunk, tag_local)?;
    let tag = &xfrm_chunk[es..ee];
    let v1 = attr(tag, k1)?.trim().parse::<i64>().ok()?;
    let v2 = attr(tag, k2)?.trim().parse::<i64>().ok()?;
    Some((v1, v2))
}

/// Whether the picture has a `rot` attribute, even one of zero.
fn xfrm_has_rot(chunk: &str) -> bool {
    let scope = match direct_child_span(chunk, "pic") {
        Some((s, _, _, e, _)) => &chunk[s..e],
        None => chunk,
    };
    find_open_tag_local(scope, "xfrm").is_some_and(|(s, e)| attr(&scope[s..e], "rot").is_some())
}

/// 解析图片块中的旋转角度（`xfrm/@rot`）、水平/垂直翻转（`xfrm/@flipH`, `xfrm/@flipV`）
/// 以及裁剪比例（`srcRect l/t/r/b`），兼容任意 XML 命名空间前缀。
pub fn parse_pic_transform_full(chunk: &str) -> (f32, bool, bool, [f32; 4]) {
    let scope = match direct_child_span(chunk, "pic") {
        Some((s, _, _, e, _)) => &chunk[s..e],
        None => chunk,
    };
    let mut rot_deg = 0.0f32;
    let mut flip_h = false;
    let mut flip_v = false;
    if let Some((s, e)) = find_open_tag_local(scope, "xfrm") {
        let tag = &scope[s..e];
        if let Some(rv) = attr(tag, "rot").and_then(|v| v.trim().parse::<f64>().ok()) {
            rot_deg = ((rv / 60_000.0) % 360.0) as f32;
            if rot_deg < 0.0 {
                rot_deg += 360.0;
            }
        }
        if let Some(v) = attr(tag, "flipH") {
            flip_h = parse_xml_bool(&v);
        }
        if let Some(v) = attr(tag, "flipV") {
            flip_v = parse_xml_bool(&v);
        }
    }
    let mut crop = [0.0f32; 4];
    if let Some((s, e)) = find_open_tag_local(scope, "srcRect") {
        let tag = &scope[s..e];
        let parse_c = |k: &str| -> f32 {
            attr(tag, k)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .map(|v| (v / 100_000.0).clamp(0.0, 0.9) as f32)
                .unwrap_or(0.0)
        };
        crop = [parse_c("l"), parse_c("t"), parse_c("r"), parse_c("b")];
    }
    (rot_deg, flip_h, flip_v, crop)
}

/// 解析图片块中的旋转角度（`xfrm rot="..."`）和裁剪比例（`srcRect l/t/r/b`）。
pub fn parse_pic_transform(chunk: &str) -> (f32, [f32; 4]) {
    let (rot_deg, _, _, crop) = parse_pic_transform_full(chunk);
    (rot_deg, crop)
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedDrawingPic {
    pub(crate) rect: (u32, u32, u32, u32),
    pub(crate) off: [i64; 4],
    pub(crate) placement: PicturePlacement,
    pub(crate) rid: String,
    pub(crate) rot_deg: f32,
    pub(crate) flip_h: bool,
    pub(crate) flip_v: bool,
    pub(crate) crop: [f32; 4],
    pub(crate) name: String,
    /// Whether the file has a rotation, even one of zero.
    has_rot: bool,
    /// Written by a CELLAN that saved the look of the upright photo, which other programs show
    /// lying down, and the frame from before the rotation as the anchor box. It left out the frame
    /// in the picture itself, or gave it the size of the anchor.
    pub(crate) upright_in_file: bool,
}

impl ParsedDrawingPic {
    /// How the picture looks in the workbook. `orientation` gives the EXIF orientation of its file
    /// and is only asked for when it matters.
    pub(crate) fn look(&self, orientation: impl FnOnce() -> u8) -> PicLook {
        let file = PicLook {
            rot_deg: self.rot_deg,
            flip_h: self.flip_h,
            flip_v: self.flip_v,
            crop: self.crop,
        };
        if self.upright_in_file || !(self.has_rot || self.flip_h || self.flip_v) {
            // Most programs that write no rotation did not look at the orientation either.
            // Such photos have always been shown upright here.
            return file;
        }
        let orientation = orientation();
        if !self.has_rot && crate::pic_look::is_turned(orientation) {
            return file;
        }
        file.of_upright(orientation)
    }

    /// Whether the anchor has the box of the picture as it lies on the sheet with this look.
    pub(crate) fn swapped(&self, look: PicLook) -> bool {
        !self.upright_in_file && crate::pic_look::lies_across(look.rot_deg)
    }
}

fn parse_edit_as_attr(open_tag: &str) -> AnchorEditAs {
    match attr(open_tag, "editAs").as_deref().map(str::trim) {
        Some("oneCell") => AnchorEditAs::OneCell,
        Some("absolute") => AnchorEditAs::Absolute,
        _ => AnchorEditAs::TwoCell,
    }
}

pub(crate) type MarkerPoint = ((u32, u32), (i64, i64));
const MARKER_FIELDS: [&str; 4] = ["row", "col", "colOff", "rowOff"];

fn marker_point([row, col, x, y]: [Option<i64>; 4]) -> Option<MarkerPoint> {
    Some(((u32::try_from(row?).ok()?, u32::try_from(col?).ok()?), (x.unwrap_or(0), y.unwrap_or(0))))
}

// 流式读入时沿用原绘图游标，直接子节点的局部声明和祖先绑定都还有效。
fn read_drawing_point(
    reader: &mut quick_xml::NsReader<&[u8]>, xdr: &str,
) -> anyhow::Result<Option<MarkerPoint>> {
    use quick_xml::{events::Event, name::ResolveResult};
    let mut values = [None; 4];
    loop {
        let (ns, event) = reader.read_resolved_event()?;
        match event {
            Event::Start(tag) => {
                if matches!(ns, ResolveResult::Bound(uri) if uri.0 == xdr)
                    && let Some(i) = MARKER_FIELDS.iter().position(|&s| s == tag.local_name().as_ref())
                {
                    let text = crate::xml_scope::simple_text(|| reader.read_event())?;
                    values[i] = text.trim().parse().ok();
                } else {
                    reader.read_to_end(tag.name())?;
                }
            }
            Event::End(_) => return Ok(marker_point(values)),
            Event::Eof => anyhow::bail!("图片锚点坐标未闭合"),
            _ => {}
        }
    }
}

// 写回匹配原锚点时，只使用已有的绘图 DOM，查找路径与 edit_point 相同。
pub(crate) fn parse_picture_node(
    xml: &str, anchor: roxmltree::Node<'_, '_>,
) -> Option<ParsedDrawingPic> {
    use crate::xml_scope::child;
    parse_picture_with_points(&xml[anchor.range()], |which| {
        let marker = child(anchor, which)?;
        marker_point(MARKER_FIELDS.map(|key| {
            let field = child(marker, key)?;
            let mut pieces = field.children().filter(|n| n.is_text()).filter_map(|n| n.text());
            let mut text = std::borrow::Cow::Borrowed(pieces.next()?);
            for piece in pieces {
                text.to_mut().push_str(piece);
            }
            text.trim().parse().ok()
        }))
    })
}

// 兼容旧的独立锚点片段。整幅绘图走带作用域的读入和写回路径。
pub(crate) fn parse_pic_anchor_entry(chunk: &str) -> Option<ParsedDrawingPic> {
    parse_picture_with_points(chunk, |which| Some((cell_of(chunk, which)?, off_of(chunk, which))))
}

fn parse_picture_with_points(
    chunk: &str, point: impl Fn(&str) -> Option<MarkerPoint>,
) -> Option<ParsedDrawingPic> {
    if !is_standalone_pic_anchor(chunk) {
        return None;
    }
    let root = next_xml_token(chunk, 0)?;
    let XmlToken::Open {
        start: rstart,
        end: rend,
        local: root_local,
        ..
    } = root
    else {
        return None;
    };
    let root_tag = &chunk[rstart..rend];
    let rid = parse_pic_embed_rid(chunk)?;
    let (rot_deg, flip_h, flip_v, crop) = parse_pic_transform_full(chunk);
    let name = parse_pic_name(chunk);

    let (rect, off, placement) = match root_local {
        "absoluteAnchor" => {
            let (x, y) = tag_pair_i64(chunk, "pos", "x", "y").unwrap_or((0, 0));
            let (cx, cy) = tag_pair_i64(chunk, "ext", "cx", "cy")
                .or_else(|| fallback_xfrm_ext_i64(chunk))
                .unwrap_or((1_900_000, 1_000_000));
            let placement = PicturePlacement::Absolute {
                x_emu: x.max(0),
                y_emu: y.max(0),
                width_emu: cx.max(MIN_PICTURE_EMU),
                height_emu: cy.max(MIN_PICTURE_EMU),
            };
            let mut provisional = Picture {
                placement,
                ..Picture::default()
            };
            provisional.reconcile_rect(&Axis::new(DEFAULT_COL_W), &Axis::new(DEFAULT_ROW_H));
            (provisional.rect, provisional.off, placement)
        }
        "oneCellAnchor" => {
            let ((fr, fc), (fx, fy)) = point("from")?;
            let (cx, cy) = tag_pair_i64(chunk, "ext", "cx", "cy")
                .or_else(|| fallback_xfrm_ext_i64(chunk))
                .unwrap_or((1_900_000, 1_000_000));
            let placement = PicturePlacement::OneCell {
                width_emu: cx.max(MIN_PICTURE_EMU),
                height_emu: cy.max(MIN_PICTURE_EMU),
            };
            let mut provisional = Picture {
                rect: (fr.min(MAX_ROW_IDX), fc.min(MAX_COL_IDX), fr.min(MAX_ROW_IDX), fc.min(MAX_COL_IDX)),
                off: [fx.max(0), fy.max(0), 0, 0],
                placement,
                ..Picture::default()
            };
            provisional.reconcile_rect(&Axis::new(DEFAULT_COL_W), &Axis::new(DEFAULT_ROW_H));
            (provisional.rect, provisional.off, placement)
        }
        _ => {
            let edit_as = parse_edit_as_attr(root_tag);
            let ((fr, fc), (fx, fy)) = point("from")?;
            let (fx, fy) = (fx.max(0), fy.max(0));
            let ((tr, tc), (tx, ty)) = if let Some(end) = point("to") {
                end
            } else {
                let (cx, cy) = tag_pair_i64(chunk, "ext", "cx", "cy")
                    .or_else(|| fallback_xfrm_ext_i64(chunk))
                    .unwrap_or((1_900_000, 1_000_000));
                let mut provisional = Picture {
                    rect: (fr.min(MAX_ROW_IDX), fc.min(MAX_COL_IDX), fr.min(MAX_ROW_IDX), fc.min(MAX_COL_IDX)),
                    off: [fx.max(0), fy.max(0), 0, 0],
                    placement: PicturePlacement::OneCell {
                        width_emu: cx.max(MIN_PICTURE_EMU),
                        height_emu: cy.max(MIN_PICTURE_EMU),
                    },
                    ..Picture::default()
                };
                provisional.reconcile_rect(&Axis::new(DEFAULT_COL_W), &Axis::new(DEFAULT_ROW_H));
                ((provisional.rect.2, provisional.rect.3), (provisional.off[2], provisional.off[3]))
            };
            let r2 = tr.max(if ty > fy { fr } else { fr.saturating_add(1) }).min(MAX_ROW_IDX);
            let c2 = tc.max(if tx > fx { fc } else { fc.saturating_add(1) }).min(MAX_COL_IDX);
            (
                (fr.min(MAX_ROW_IDX), fc.min(MAX_COL_IDX), r2, c2),
                [fx, fy, tx.max(0), ty.max(0)],
                PicturePlacement::TwoCell { edit_as },
            )
        }
    };

    let frame = xfrm_pair_i64(chunk, "ext", "cx", "cy").filter(|&(cx, cy)| cx > 0 && cy > 0);
    let upright_in_file = match placement {
        PicturePlacement::TwoCell { .. } => frame.is_none(),
        PicturePlacement::OneCell { width_emu, height_emu }
        | PicturePlacement::Absolute { width_emu, height_emu, .. } => {
            frame == Some((width_emu, height_emu))
                && width_emu != height_emu
                && crate::pic_look::lies_across(rot_deg)
                && xfrm_pair_i64(chunk, "off", "x", "y") == Some((0, 0))
        }
    };

    Some(ParsedDrawingPic {
        rect,
        off,
        placement,
        rid,
        rot_deg,
        flip_h,
        flip_v,
        crop,
        name,
        has_rot: xfrm_has_rot(chunk),
        upright_in_file,
    })
}

/// 与写回一致，只接管 wsDr → 直接锚点 → 直接 pic。跳过整个扩展子树，
/// 不为加载再建一棵绘图 DOM。公开的片段解析接口也接受独立锚点。
fn parse_drawing_entries(xml: &str, in_package: bool) -> Vec<ParsedDrawingPic> {
    let mut out = Vec::new();
    visit_drawing_objects(xml, in_package, "pic", |range, points| {
        let chunk = &xml[range];
        if let Some(points) = points {
            out.extend(parse_picture_with_points(chunk, |which| points[usize::from(which == "to")]));
        } else {
            out.extend(parse_pic_anchor_entry(chunk));
        }
    });
    out
}

/// 图片与独立形状共用直接子节点和坐标的判定。整体跳过兼容分支、组合与
/// 未知子树。返回原文范围供局部写回，未声明命名空间的旧片段没有坐标凭据。
pub(crate) fn visit_drawing_objects(
    xml: &str,
    in_package: bool,
    kind: &str,
    mut visit: impl FnMut(std::ops::Range<usize>, Option<[Option<MarkerPoint>; 2]>),
) {
    use quick_xml::{NsReader, events::Event, name::ResolveResult};
    if !xml.contains(kind) {
        return;
    }
    let raw = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bom = xml.len() - raw.len();
    let mut reader = NsReader::from_str(raw);
    let mut xdr = None;
    let mut anchor = None;
    let mut has_object = false;
    let mut points = [None; 2];
    loop {
        let start = reader.buffer_position() as usize;
        let Ok((ns, event)) = reader.read_resolved_event() else { break };
        let uri = match ns {
            ResolveResult::Bound(n) => n.0,
            _ => "",
        };
        let paired = matches!(event, Event::Start(_));
        match event {
            Event::Start(tag) | Event::Empty(tag) => {
                let local = tag.local_name();
                let is_anchor = matches!(local.as_ref(), "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor");
                let Some(root_uri) = &xdr else {
                    if paired && local.as_ref() == "wsDr"
                        && (!in_package || crate::xml_scope::drawing_main(uri).is_some())
                    {
                        xdr = Some(uri.to_owned());
                        continue;
                    }
                    if !in_package && is_anchor && paired && reader.read_to_end(tag.name()).is_ok() {
                        visit(bom + start..bom + reader.buffer_position() as usize, None);
                        continue;
                    }
                    break;
                };
                if anchor.is_none() && paired && is_anchor && root_uri == uri {
                    anchor = Some(start);
                    has_object = false;
                    points = [None; 2];
                    continue;
                }
                if anchor.is_some() && paired && root_uri == uri
                    && matches!(local.as_ref(), "from" | "to")
                    && crate::xml_scope::drawing_main(root_uri).is_some()
                {
                    let Ok(point) = read_drawing_point(&mut reader, root_uri) else { break };
                    points[usize::from(local.as_ref() == "to")] = point;
                    continue;
                }
                has_object |= anchor.is_some() && root_uri == uri && local.as_ref() == kind;
                if paired && reader.read_to_end(tag.name()).is_err() {
                    break;
                }
            }
            Event::End(_) => {
                let Some(start) = anchor.take() else { break };
                if has_object {
                    let scoped = xdr.as_deref().and_then(crate::xml_scope::drawing_main).is_some();
                    visit(bom + start..bom + reader.buffer_position() as usize, scoped.then_some(points));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
}

/// 从 drawing XML 里挑出图片（不含图表与组合形状），带旋转与裁剪元数据。
pub fn parse_drawing_full(xml: &str) -> Vec<(u32, u32, u32, u32, [i64; 4], String, f32, [f32; 4])> {
    parse_drawing_entries(xml, false)
        .into_iter()
        .map(|p| (p.rect.0, p.rect.1, p.rect.2, p.rect.3, p.off, p.rid, p.rot_deg, p.crop))
        .collect()
}

/// 从 drawing XML 里挑出图片（不含图表与组合形状）
pub fn parse_drawing(xml: &str) -> Vec<(u32, u32, u32, u32, [i64; 4], String)> {
    parse_drawing_entries(xml, false)
        .into_iter()
        .map(|p| (p.rect.0, p.rect.1, p.rect.2, p.rect.3, p.off, p.rid))
        .collect()
}


/// A picture as its file places it, and whether that is the swapped box ([`Picture::swap_box`]).
pub(crate) type LoadedPicture = (Picture, bool);

/// Puts pictures that came with a swapped box back in their frames, once the sheet has its column
/// widths and row heights.
pub(crate) fn restore_frames(sheet: &mut crate::model::Sheet, loaded: &[LoadedPicture]) {
    for (pic, _) in sheet.pictures.iter_mut().zip(loaded).filter(|(_, (_, swapped))| *swapped) {
        *pic = pic.swap_box(&sheet.cols, &sheet.rows, false);
    }
}

/// 读整本文件：表名 → 图片列表
pub(crate) fn load(path: &Path) -> HashMap<String, Vec<LoadedPicture>> {
    let Ok(targets) = crate::patch::sheet_targets(path) else {
        return HashMap::new();
    };
    let Ok(file) = std::fs::File::open(path) else {
        return HashMap::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return HashMap::new();
    };
    load_from_zip(&mut zip, &targets, None)
}

pub(crate) fn load_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
) -> HashMap<String, Vec<LoadedPicture>> {
    let mut out: HashMap<String, Vec<LoadedPicture>> = HashMap::new();
    let mut orientations: HashMap<String, u8> = HashMap::new();

    for (sheet_name, part) in targets.iter() {
        let rels_path = crate::package_rels::part_for(part);
        let Ok(rels_xml) = crate::xlsx::read_zip_text(zip, &rels_path) else { continue };
        // 找 drawing 关系
        // 相对路径要按 rels 所在目录解析（表可能不在 xl/worksheets/）
        let drawing_part = crate::package_rels::list(&rels_xml)
            .iter()
            .rfind(|rel| rel.is("drawing"))
            .and_then(|rel| rel.part(&rels_path));
        let Some(drawing) = drawing_part else { continue };
        let drawing_xml: std::sync::Arc<str> = match drawing_cache {
            Some(cache) => {
                let Some(xml) = cache.get_or_read(zip, &drawing) else { continue };
                xml
            }
            None => {
                let Ok(xml) = crate::xlsx::read_zip_text(zip, &drawing) else { continue };
                xml.into()
            }
        };
        let parsed = parse_drawing_entries(&drawing_xml, true);
        if parsed.is_empty() {
            continue;
        }
        let drawing_rels_path = crate::package_rels::part_for(&drawing);
        let Ok(draw_rels) = crate::xlsx::read_zip_text(zip, &drawing_rels_path)
            .map(|xml| crate::pic_write::image_parts(&xml, &drawing))
        else { continue };
        let list: Vec<LoadedPicture> = parsed
            .into_iter()
            .filter_map(|entry| {
                let p = draw_rels.get(&entry.rid)?;
                let look = entry.look(|| {
                    *orientations.entry(p.clone()).or_insert_with(|| {
                        crate::fixups::read_zip_head(zip, p, crate::image_embed::EXIF_HEAD_BYTES)
                            .map_or(1, |head| crate::image_embed::exif_orientation(&head))
                    })
                });
                let swapped = entry.swapped(look);
                let pic = Picture {
                    rect: entry.rect,
                    off: entry.off,
                    placement: entry.placement,
                    part: p.clone(),
                    data: None,
                    ext: p
                        .rsplit_once('.')
                        .map(|(_, e)| e.to_ascii_lowercase())
                        .unwrap_or_else(|| "png".into()),
                    name: entry.name,
                    rot_deg: look.rot_deg,
                    flip_h: look.flip_h,
                    flip_v: look.flip_v,
                    crop: look.crop,
                };
                Some((pic, swapped))
            })
            .collect();
        if !list.is_empty() {
            out.insert(sheet_name.clone(), list);
        }
    }
    out
}

/// 读出一个部件的原始字节（给解码器用）
pub fn read_part(path: &Path, part: &str) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    crate::fixups::read_zip_part_limited(&mut zip, part, crate::fixups::MAX_META_PART_BYTES)
}

/// Content-addressed SHA-256 digest and exact uncompressed byte length of a media asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MediaDigest {
    pub sha256: [u8; 32],
    pub byte_len: u64,
}

impl MediaDigest {
    /// Compute the SHA-256 digest and byte length of an in-memory byte slice.
    pub fn of_bytes(bytes: &[u8]) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            sha256: Sha256::digest(bytes).into(),
            byte_len: bytes.len() as u64,
        }
    }

    /// Compute or return the cached SHA-256 digest of an immutable `Arc<Vec<u8>>`.
    ///
    /// Keyed by `(Arc::as_ptr, Weak)` so each unique in-memory image allocation is hashed at most
    /// once across repeated overlay captures, host media registrations, and joiner checks without
    /// ABA pointer-reuse risk or unbounded memory growth.
    pub fn of_arc(bytes: &std::sync::Arc<Vec<u8>>) -> Self {
        use std::sync::{Arc, OnceLock, RwLock, Weak};

        const PRUNE_THRESHOLD: usize = 512;
        const MAX_ENTRIES: usize = 4_096;

        static CACHE: OnceLock<RwLock<HashMap<usize, (Weak<Vec<u8>>, MediaDigest)>>> =
            OnceLock::new();
        let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
        let ptr = Arc::as_ptr(bytes) as usize;
        let len = bytes.len() as u64;

        if let Ok(guard) = cache.read()
            && let Some((weak, digest)) = guard.get(&ptr)
            && weak.strong_count() > 0
            && weak.as_ptr() as usize == ptr
            && digest.byte_len == len
        {
            return *digest;
        }

        let digest = Self::of_bytes(bytes.as_slice());
        if let Ok(mut guard) = cache.write() {
            if guard.len() >= PRUNE_THRESHOLD {
                guard.retain(|_, (w, _)| w.strong_count() > 0);
                if guard.len() >= MAX_ENTRIES {
                    // Evict an arbitrary half of entries if live distinct blobs exceed cap.
                    let drop_n = guard.len() / 2;
                    let victims: Vec<usize> = guard.keys().take(drop_n).copied().collect();
                    for k in victims {
                        guard.remove(&k);
                    }
                }
            }
            guard.insert(ptr, (Arc::downgrade(bytes), digest));
        }
        digest
    }
}

/// Validate that a ZIP media part name is bounded, relative, and free of path traversal or control bytes.
pub fn valid_media_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= crate::sync::MAX_SHORT_TEXT
        && !part.starts_with('/')
        && !part.starts_with('\\')
        && !part.contains('\\')
        && !part.bytes().any(|b| b < 0x20 || b == 0x7f)
        && part
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Reusable single-open OOXML ZIP archive for batch-indexing or batch-reading media parts
/// across plain `.xlsx`/`.xlsm` files, decrypted temp files, and once-decrypted encrypted OLE workbooks.
pub enum MediaZipSource {
    File(zip::ZipArchive<std::fs::File>),
    Memory(zip::ZipArchive<std::io::Cursor<Vec<u8>>>),
}

fn index_zip_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    part: &str,
    max_bytes: u64,
    scratch: &mut [u8],
) -> Option<MediaDigest> {
    use sha2::{Digest, Sha256};
    let entry = zip.by_name(part).ok()?;
    if entry.size() == 0 || entry.size() > max_bytes {
        return None;
    }
    let mut limited = entry.take(max_bytes.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let n = limited.read(scratch).ok()?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return None;
        }
        hasher.update(&scratch[..n]);
    }
    if total == 0 {
        return None;
    }
    Some(MediaDigest {
        sha256: hasher.finalize().into(),
        byte_len: total,
    })
}

fn read_zip_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    part: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let max_u64 = max_bytes as u64;
    let entry = zip.by_name(part).ok()?;
    if entry.size() == 0 || entry.size() > max_u64 {
        return None;
    }
    let mut buf = Vec::with_capacity((entry.size() as usize).min(256 * 1024));
    entry.take(max_u64.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

impl MediaZipSource {
    /// Open a plain OOXML `.xlsx`/`.xlsm` ZIP archive once.
    pub fn open_file(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let zip = zip::ZipArchive::new(file).ok()?;
        Some(Self::File(zip))
    }

    /// Decrypt a password-protected OLE OOXML workbook once into memory for batch media reads.
    pub fn open_encrypted_ole(path: &Path, password: &str) -> Option<Self> {
        let decrypted = crate::crypto::decrypt(path, password).ok()?;
        let zip = zip::ZipArchive::new(std::io::Cursor::new(decrypted)).ok()?;
        Some(Self::Memory(zip))
    }

    /// Open a plain ZIP archive at `path`, falling back once to OLE decryption if `password` is provided.
    pub fn open_path_with_optional_password(path: &Path, password: Option<&str>) -> Option<Self> {
        if let Some(plain) = Self::open_file(path) {
            return Some(plain);
        }
        let pw = password?;
        Self::open_encrypted_ole(path, pw)
    }

    /// Collect all entry names present in this archive's central directory without decompressing payloads.
    pub fn part_names(&self) -> std::collections::HashSet<String> {
        match self {
            Self::File(z) => z.file_names().flatten().map(|n| n.into_owned()).collect(),
            Self::Memory(z) => z.file_names().flatten().map(|n| n.into_owned()).collect(),
        }
    }

    /// Check whether `part` exists in this archive.
    pub fn has_part(&mut self, part: &str) -> bool {
        match self {
            Self::File(z) => z.by_name(part).is_ok(),
            Self::Memory(z) => z.by_name(part).is_ok(),
        }
    }

    /// Stream-hash a single media part in O(1) RAM (zip-bomb bounded by `max_bytes`).
    pub fn index_part(&mut self, part: &str, max_bytes: u64) -> Option<MediaDigest> {
        let mut scratch = vec![0u8; 64 * 1024];
        match self {
            Self::File(z) => index_zip_entry(z, part, max_bytes, &mut scratch),
            Self::Memory(z) => index_zip_entry(z, part, max_bytes, &mut scratch),
        }
    }

    /// Batch-index multiple media parts in a single open archive with one reused 64 KiB streaming buffer.
    pub fn index_parts<I, S>(
        &mut self,
        parts: I,
        max_bytes: u64,
    ) -> std::collections::BTreeMap<String, MediaDigest>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = std::collections::BTreeMap::new();
        let mut scratch = vec![0u8; 64 * 1024];
        for p in parts {
            let key = p.as_ref();
            if out.contains_key(key) {
                continue;
            }
            let digest = match self {
                Self::File(z) => index_zip_entry(z, key, max_bytes, &mut scratch),
                Self::Memory(z) => index_zip_entry(z, key, max_bytes, &mut scratch),
            };
            if let Some(d) = digest {
                out.insert(key.to_owned(), d);
            }
        }
        out
    }

    /// Read one media part bounded by `max_bytes` from this already-open archive.
    pub fn read_part(&mut self, part: &str, max_bytes: usize) -> Option<Vec<u8>> {
        match self {
            Self::File(z) => read_zip_entry(z, part, max_bytes),
            Self::Memory(z) => read_zip_entry(z, part, max_bytes),
        }
    }

    /// Read a batch of unique media parts bounded by `max_bytes` each from this already-open archive.
    pub fn read_parts_batch<I, S>(
        &mut self,
        parts: I,
        max_bytes: usize,
    ) -> std::collections::BTreeMap<String, Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = std::collections::BTreeMap::new();
        for p in parts {
            let key = p.as_ref();
            if out.contains_key(key) {
                continue;
            }
            if let Some(bytes) = self.read_part(key, max_bytes) {
                out.insert(key.to_owned(), bytes);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_picture_anchor() {
        let xml = r#"<xdr:wsDr xmlns:xdr="x"><xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row></xdr:from><xdr:to><xdr:col>4</xdr:col><xdr:row>9</xdr:row></xdr:to><xdr:pic><xdr:blipFill><a:blip r:embed="rId1"/></xdr:blipFill></xdr:pic></xdr:twoCellAnchor></xdr:wsDr>"#;
        let v = parse_drawing(xml);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].0, v[0].1, v[0].2, v[0].3), (2, 1, 9, 4));
        assert_eq!(v[0].4, [0, 0, 0, 0]);
        assert_eq!(v[0].5, "rId1");

        // from/to 的 EMU 偏移要带出来：打印/屏幕靠它把图片放到 Excel 同一位置
        let xml = r#"<xdr:wsDr xmlns:xdr="x"><xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:colOff>152400</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>127000</xdr:rowOff></xdr:from><xdr:to><xdr:col>4</xdr:col><xdr:colOff>609600</xdr:colOff><xdr:row>9</xdr:row><xdr:rowOff>133350</xdr:rowOff></xdr:to><xdr:pic><xdr:blipFill><a:blip r:embed="rId2"/></xdr:blipFill></xdr:pic></xdr:twoCellAnchor></xdr:wsDr>"#;
        let v = parse_drawing(xml);
        assert_eq!(v[0].4, [152400, 127000, 609600, 133350]);
        assert_eq!(v[0].5, "rId2");
    }

    #[test]
    fn ignores_charts() {
        let xml = r#"<xdr:wsDr><xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:row>0</xdr:row></xdr:from><xdr:graphicFrame><c:chart r:id="rId9"/></xdr:graphicFrame></xdr:twoCellAnchor></xdr:wsDr>"#;
        assert!(parse_drawing(xml).is_empty());
    }

    #[test]
    fn valid_media_part_rejects_traversal_and_control_chars() {
        assert!(valid_media_part("xl/media/image1.png"));
        assert!(valid_media_part("xl/media/sc0123456789abcdef.jpeg"));
        assert!(!valid_media_part(""));
        assert!(!valid_media_part("/xl/media/image1.png"));
        assert!(!valid_media_part("xl/../etc/passwd"));
        assert!(!valid_media_part("xl/./media/image1.png"));
        assert!(!valid_media_part("xl\\media\\image1.png"));
        assert!(!valid_media_part("xl/media/\0evil.png"));
        assert!(!valid_media_part(&"a".repeat(crate::sync::MAX_SHORT_TEXT + 1)));
    }

    #[test]
    fn media_zip_source_batches_plain_and_encrypted_ole_with_bounds() {
        let sample_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut second_png = sample_png.clone();
        second_png.extend_from_slice(b"extra");

        let dir = tempfile::tempdir().unwrap();
        let plain_path = dir.path().join("plain_batch.xlsx");
        let enc_path = dir.path().join("enc_batch.xlsx");

        let mut wb = crate::model::Workbook::new_blank();
        let part1 = crate::pic_write::memory_part(&sample_png, "png");
        let part2 = crate::pic_write::memory_part(&second_png, "png");
        wb.sheets[0].pictures.push(Picture {
            rect: (0, 0, 2, 2),
            part: part1.clone(),
            data: Some(std::sync::Arc::new(sample_png.clone())),
            ..Picture::default()
        });
        wb.sheets[0].pictures.push(Picture {
            rect: (3, 0, 5, 2),
            part: part2.clone(),
            data: Some(std::sync::Arc::new(second_png.clone())),
            ..Picture::default()
        });
        wb.sheets[0].pictures_dirty = true;
        crate::xlsx::save_atomic(&plain_path, &wb).unwrap();

        let loaded_plain = crate::xlsx::load(&plain_path).unwrap();
        assert!(loaded_plain.sheets[0].pictures.iter().all(|p| p.data.is_none()));
        let mut src = loaded_plain.open_media_zip_source().expect("plain zip source");
        let indexed = src.index_parts([&part1, &part2, &part1], crate::sync::MAX_MEDIA_ASSET_BYTES);
        assert_eq!(indexed.len(), 2);
        assert_eq!(indexed[&part1], MediaDigest::of_bytes(&sample_png));
        assert_eq!(indexed[&part2], MediaDigest::of_bytes(&second_png));
        // Bounds check: max_bytes smaller than image size omits entry
        assert!(src.index_part(&part1, 10).is_none());
        assert!(src.read_part(&part1, 10).is_none());
        let batch = src.read_parts_batch([&part1, &part2], crate::sync::MAX_MEDIA_ASSET_BYTES as usize);
        assert_eq!(batch[&part1], sample_png);
        assert_eq!(batch[&part2], second_png);

        // Encrypted OLE workbook: single-decrypt batch indexing & reading
        wb.encryption = Some(crate::crypto::EncryptionSettings::new("secret-pw"));
        crate::xlsx::save_atomic(&enc_path, &wb).unwrap();
        let loaded_enc = crate::xlsx::load_with_password(&enc_path, "secret-pw").unwrap();
        assert!(loaded_enc.sheets[0].pictures.iter().all(|p| p.data.is_none()));
        let enc_digests = loaded_enc.index_picture_media_digests();
        assert_eq!(enc_digests.len(), 2);
        assert_eq!(enc_digests[&part1], MediaDigest::of_bytes(&sample_png));
        assert_eq!(enc_digests[&part2], MediaDigest::of_bytes(&second_png));
        assert_eq!(
            loaded_enc.read_picture_bytes(&loaded_enc.sheets[0].pictures[0]),
            Some(sample_png)
        );
    }

    #[test]
    fn media_digest_of_arc_caches_by_allocation_and_matches_bytes() {
        let payload = std::sync::Arc::new(vec![0x42u8; 4096]);
        let d1 = MediaDigest::of_arc(&payload);
        let d2 = MediaDigest::of_arc(&payload);
        assert_eq!(d1, d2);
        assert_eq!(d1, MediaDigest::of_bytes(&payload));
        let pic = Picture {
            data: Some(std::sync::Arc::clone(&payload)),
            ..Picture::default()
        };
        assert_eq!(pic.media_digest(), Some(d1));
        let other = std::sync::Arc::new(vec![0x99u8; 4096]);
        assert_ne!(MediaDigest::of_arc(&other), d1);
    }
}
