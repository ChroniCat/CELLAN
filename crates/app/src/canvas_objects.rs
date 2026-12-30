//! Canvas pictures and text boxes: object edits, drag gestures and undo.

use super::*;

/// Captured only when consent is required. Picture bytes remain Arc-backed.
pub(crate) struct EmbedPrompt {
    doc: u64,
    epoch: u64,
    generation: u64,
    sheet: u64,
    index: usize,
    picture: sheetcore::pic::Picture,
    anchor: (u32, u32),
    old: Option<Cell>,
    kind: sheetcore::model::InputOrigin,
    dynamic: bool,
    native: Option<u32>,
    label: String,
}

impl EmbedPrompt {
    fn live(&self, app: &SheetApp) -> bool {
        if (self.doc, self.epoch, self.generation)
            != (app.doc_uid, app.workspace.wb_epoch, app.doc_gen)
        {
            return false;
        }
        let Some(sh) = app.wb.sheets.get(app.sheet_idx) else {
            return false;
        };
        if sh.identity != self.sheet || sh.pictures.get(self.index) != Some(&self.picture) {
            return false;
        }
        let (r, c, _, _) = self.picture.shown_cells(sh);
        if app.merge_anchor_at(r, c) != self.anchor {
            return false;
        }
        let (r, c) = self.anchor;
        let state = sh.input_state(r, c);
        self.kind == state.origin
            && self.dynamic == state.declared_dynamic
            && self.old.as_ref() == state.input.as_deref()
            && self.native
                == sh
                    .rich_vm
                    .get(&sheetcore::model::CellRef::new(r, c))
                    .copied()
    }
}

pub(crate) const SUPPORTED_IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "webp", "tif", "tiff", "ico",
];

const MAX_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 16_384;
const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_DROP_DISPLAY_W_PX: f32 = 320.0;
const MAX_DROP_DISPLAY_H_PX: f32 = 240.0;
const PHOTO_SLOT_MIN_W_PX: f32 = 72.0;
const PHOTO_SLOT_MIN_H_PX: f32 = 48.0;
const MULTI_DROP_STACK_GAP_PX: f32 = 6.0;
const EMU_PER_PX_F64: f64 = 9525.0;
const SHEET_MAX_ROW: u32 = 1_048_575;
const SHEET_MAX_COL: u32 = 16_383;

/// 仅检查路径扩展名（零磁盘/网络盘 I/O，可安全在拖放悬停时每帧调用）。
pub(crate) fn is_supported_image_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            SUPPORTED_IMAGE_EXTS
                .iter()
                .any(|kind| ext.eq_ignore_ascii_case(kind))
        })
}

struct LoadedFloatingImage {
    bytes: Vec<u8>,
    ext: String,
    width: u32,
    height: u32,
    name: String,
}

/// 仅在裁剪窗口打开期间保留一份草稿，原图字节由 Picture 的 Arc 共享。
#[derive(Clone, Default)]
struct PictureCropDraft {
    target: (u64, u64, usize, u64, usize),
    original: sheetcore::pic::Picture,
    session: u64,
    crop: [f32; 4],
    rotation: f32,
}

fn sanitize_image_name(path: &std::path::Path) -> String {
    let raw = path
        .file_stem()
        .or_else(|| path.file_name())
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    clean.trim().to_string()
}

fn load_floating_image_payload(p: &std::path::Path) -> Result<LoadedFloatingImage, String> {
    let meta = std::fs::metadata(p).map_err(|e| format!("读图片失败：{e}"))?;
    if meta.len() > MAX_IMAGE_FILE_BYTES {
        return Err("图片大于 32 MiB，已拒绝插入".into());
    }
    let bytes = std::fs::read(p).map_err(|e| format!("读图片失败：{e}"))?;
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return Err("图片大于 32 MiB，已拒绝插入".into());
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|_| "这张图无法解码（文件可能损坏）".to_string())?;
    let format = reader
        .format()
        .ok_or_else(|| "不支持的图片格式或文件已损坏".to_string())?;
    let (w, h) = crate::image_cache::oriented_dimensions(&bytes)
        .ok_or_else(|| "这张图无法解码（文件可能损坏）".to_string())?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIM
        || h > MAX_IMAGE_DIM
        || u64::from(w).saturating_mul(u64::from(h)) > MAX_IMAGE_PIXELS
    {
        return Err(format!("图片尺寸超出安全上限（{w}×{h}），已拒绝插入"));
    }
    let (final_bytes, ext) = match format {
        image::ImageFormat::Png => (bytes, "png".to_string()),
        image::ImageFormat::Jpeg => (bytes, "jpeg".to_string()),
        image::ImageFormat::Gif => (bytes, "gif".to_string()),
        image::ImageFormat::Bmp => (bytes, "bmp".to_string()),
        // Excel 旧版 drawing 对 WebP/TIFF/ICO 支持不稳定，转为 PNG 以保证跨 Excel/WPS 100% 兼容
        image::ImageFormat::WebP | image::ImageFormat::Tiff | image::ImageFormat::Ico => {
            let decoded = crate::cell_images::decode_image_for_transcode(&bytes, Some(format))
                .map_err(|_| "这张图无法解码（文件可能损坏）".to_string())?;
            let mut png = std::io::Cursor::new(Vec::new());
            decoded
                .write_to(&mut png, image::ImageFormat::Png)
                .map_err(|e| format!("图片转码失败：{e}"))?;
            (png.into_inner(), "png".to_string())
        }
        _ => return Err("不支持的图片格式".into()),
    };
    Ok(LoadedFloatingImage {
        bytes: final_bytes,
        ext,
        width: w,
        height: h,
        name: sanitize_image_name(p),
    })
}

/// 将未缩放工作表像素矩形 `(x0, y0, x1, y1)` 精确换算为 OOXML `twoCellAnchor`（格坐标 + EMU 偏移），
/// 保证图片在任意列宽、行高、隐藏行列及缩放比例下都严格保持原始纵横比。
pub(crate) fn picture_anchor_for_px(
    cols: &sheetcore::layout::Axis,
    rows: &sheetcore::layout::Axis,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> ((u32, u32, u32, u32), [i64; 4]) {
    let max_x = (cols.pos(SHEET_MAX_COL) + cols.size(SHEET_MAX_COL).max(1.0)).max(2.0);
    let max_y = (rows.pos(SHEET_MAX_ROW) + rows.size(SHEET_MAX_ROW).max(1.0)).max(2.0);
    let x0 = x0.clamp(0.0, (max_x - 1.0).max(0.0));
    let y0 = y0.clamp(0.0, (max_y - 1.0).max(0.0));
    let x1 = x1.max(x0 + 1.0).min(max_x);
    let y1 = y1.max(y0 + 1.0).min(max_y);

    let c1 = cols.index_at(x0).min(SHEET_MAX_COL);
    let r1 = rows.index_at(y0).min(SHEET_MAX_ROW);
    let dx1 = ((f64::from(x0) - f64::from(cols.pos(c1))).max(0.0) * EMU_PER_PX_F64).round() as i64;
    let dy1 = ((f64::from(y0) - f64::from(rows.pos(r1))).max(0.0) * EMU_PER_PX_F64).round() as i64;

    let c2 = cols.index_at(x1).min(SHEET_MAX_COL);
    let r2 = rows.index_at(y1).min(SHEET_MAX_ROW);
    let dx2 = ((f64::from(x1) - f64::from(cols.pos(c2))).max(0.0) * EMU_PER_PX_F64).round() as i64;
    let dy2 = ((f64::from(y1) - f64::from(rows.pos(r2))).max(0.0) * EMU_PER_PX_F64).round() as i64;

    ((r1, c1, r2, c2), [dx1, dy1, dx2, dy2])
}

/// 将图片等比居中贴合到指定像素槽位 `(slot_x0, slot_y0, slot_x1, slot_y1)` 内（四周留安全边距）。
fn contain_box_in_slot(
    slot_x0: f32,
    slot_y0: f32,
    slot_x1: f32,
    slot_y1: f32,
    img_w: u32,
    img_h: u32,
) -> (f32, f32, f32, f32) {
    let slot_w = (slot_x1 - slot_x0).max(1.0);
    let slot_h = (slot_y1 - slot_y0).max(1.0);
    let pad_x = if slot_w >= 12.0 { 2.0 } else if slot_w >= 4.0 { 1.0 } else { 0.0 };
    let pad_y = if slot_h >= 12.0 { 2.0 } else if slot_h >= 4.0 { 1.0 } else { 0.0 };
    let avail_w = (slot_w - 2.0 * pad_x).max(1.0);
    let avail_h = (slot_h - 2.0 * pad_y).max(1.0);
    let iw = (img_w.max(1)) as f32;
    let ih = (img_h.max(1)) as f32;
    let scale = (avail_w / iw).min(avail_h / ih);
    let draw_w = (iw * scale).min(avail_w).max(1.0);
    let draw_h = (ih * scale).min(avail_h).max(1.0);
    let x0 = slot_x0 + ((slot_w - draw_w) * 0.5).max(0.0);
    let y0 = slot_y0 + ((slot_h - draw_h) * 0.5).max(0.0);
    (x0, y0, x0 + draw_w, y0 + draw_h)
}

/// 计算单张浮动图片在目标单元格（或合并区）内的显示像素盒：
/// - 若目标单元格已手动拉大为“图片槽位”（宽≥72px 且高≥48px），则等比居中贴合该格内部；
/// - 否则按原始纵横比缩放到舒适可读尺寸（最大 320×240px，不放大原图），左上角贴齐目标格。
fn compute_floating_image_box_px(
    cols: &sheetcore::layout::Axis,
    rows: &sheetcore::layout::Axis,
    slot: (u32, u32, u32, u32),
    img_w: u32,
    img_h: u32,
) -> ((f32, f32, f32, f32), bool) {
    let (mr1, mc1, mr2, mc2) = slot;
    let slot_x0 = cols.pos(mc1);
    let slot_y0 = rows.pos(mr1);
    let slot_x1 = cols.pos(mc2) + cols.size(mc2).max(0.0);
    let slot_y1 = rows.pos(mr2) + rows.size(mr2).max(0.0);
    let slot_w = (slot_x1 - slot_x0).max(0.0);
    let slot_h = (slot_y1 - slot_y0).max(0.0);
    if slot_w >= PHOTO_SLOT_MIN_W_PX && slot_h >= PHOTO_SLOT_MIN_H_PX {
        return (
            contain_box_in_slot(slot_x0, slot_y0, slot_x1, slot_y1, img_w, img_h),
            true,
        );
    }
    let iw = (img_w.max(1)) as f32;
    let ih = (img_h.max(1)) as f32;
    let scale = (MAX_DROP_DISPLAY_W_PX / iw)
        .min(MAX_DROP_DISPLAY_H_PX / ih)
        .min(1.0);
    let draw_w = (iw * scale).max(1.0);
    let draw_h = (ih * scale).max(1.0);
    ((slot_x0, slot_y0, slot_x0 + draw_w, slot_y0 + draw_h), false)
}

/// 兼容弹窗只拥有用户改过的属性。对象重排只改 index，不推进编辑基准。
#[derive(Debug, Clone)]
pub(crate) struct ObjectDraft<T> {
    pub(crate) index: usize,
    pub(crate) value: T,
    pub(crate) baseline: Box<T>,
}

impl<T: Clone> ObjectDraft<T> {
    pub(crate) fn new(index: usize, value: T) -> Self {
        Self { index, baseline: Box::new(value.clone()), value }
    }
}

impl ObjectDraft<sheetcore::textbox::TextBox> {
    fn merged(&self, live: &sheetcore::textbox::TextBox) -> Option<sheetcore::textbox::TextBox> {
        let base = self.baseline.as_ref();
        let draft = &self.value;
        if draft == base {
            return Some(live.clone());
        }
        // 更改形状时填充、箭头、调整点等派生默认值也会变化，不与并行改形状合并。
        if live.id != base.id || live.kind != base.kind {
            return None;
        }
        let mut next = live.clone();
        macro_rules! fields {
            ($($field:ident),+) => {
                $(if !crate::confirmation::merge_draft_field(&base.$field, &draft.$field, &mut next.$field) {
                    return None;
                })+
            };
        }
        // Typed text takes the place of the link that supplied the text.
        if draft.text != base.text && (live.textlink != base.textlink || !live.textlink.is_empty()) {
            if live.textlink != base.textlink {
                return None;
            }
            next.text = draft.text.clone();
            next.textlink.clear();
        } else if live.textlink.is_empty() {
            fields!(text);
        }
        fields!(size, bold, italic, underline, wrap, align, v_align, fill, line);
        if base.kind != draft.kind {
            fields!(kind, adj1, adj2, head_arrow, tail_arrow, rot_deg, imported_guides);
        }
        Some(next)
    }
}

/// Snapshot of focused canvas object & open modal identities captured BEFORE
/// applying a remote/committed `CanvasObjectsPatch` or `CellShiftOverlay`.
pub(crate) struct CanvasUiRemoteGuard {
    active: bool,
    sheet_idx: usize,
    affected_shapes: bool,
    affected_charts: bool,
    affected_pics: bool,
    ambiguous_pics: std::collections::HashSet<usize>,
    focus_before: GuardFocusBefore,
    inline_edit_before: Option<(usize, u32, String)>,
    tb_dlg_before: Option<(usize, u32)>,
    pic_crop_before: Option<(usize, String, String)>,
    image_viewer_pic_before: Option<(usize, String, String)>,
    chart_title_before: Option<(usize, u64)>,
    chart_popover_before: Option<(usize, u64)>,
}

enum GuardFocusBefore {
    None,
    Chart {
        idx: usize,
        uid: u64,
    },
    Picture {
        idx: usize,
        part: String,
        name: String,
    },
    Shape {
        primary_idx: usize,
        primary_id: u32,
        selected: Vec<(usize, u32)>,
    },
    Objects {
        charts: Vec<(usize, u64)>,
        pictures: Vec<(usize, String, String)>,
        shapes: Vec<(usize, u32)>,
    },
}

impl CanvasUiRemoteGuard {
    fn inactive() -> Self {
        Self {
            active: false,
            sheet_idx: 0,
            affected_shapes: false,
            affected_charts: false,
            affected_pics: false,
            ambiguous_pics: Default::default(),
            focus_before: GuardFocusBefore::None,
            inline_edit_before: None,
            tb_dlg_before: None,
            pic_crop_before: None,
            image_viewer_pic_before: None,
            chart_title_before: None,
            chart_popover_before: None,
        }
    }
}

impl SheetApp {
    /// Capture canvas focus/modal identities and revert any conflicting transient
    /// drags/slider previews (WITHOUT flushing stale drafts) before a remote or
    /// host-committed canvas object update mutates `self.wb`.
    pub(crate) fn capture_canvas_ui_before_remote_mutation(
        &mut self,
        sheets: &[usize],
        shapes: bool,
        charts: bool,
        pics: bool,
    ) -> CanvasUiRemoteGuard {
        if self.workspace.polling_parked_collab {
            return CanvasUiRemoteGuard::inactive();
        }
        let touches = |si: usize| sheets.is_empty() || sheets.contains(&si);
        if shapes
            && let Some((si, _, _)) = self.dialogs.collab_chart_app.shape_studio_pending_undo.as_ref()
            && touches(*si)
            && let Some((si, _, before)) = self.dialogs.collab_chart_app.shape_studio_pending_undo.take()
        {
            self.wb.preview_sheet_textboxes_transient(si, before);
        }
        if charts
            && let Some((si, _, _)) = self.chart_studio.pending_undo.as_ref()
            && touches(*si)
            && let Some((si, _, before)) = self.chart_studio.pending_undo.take()
        {
            self.wb.preview_sheet_charts(si, before);
        }
        let cur_si = self.sheet_idx;
        if !touches(cur_si) {
            return CanvasUiRemoteGuard::inactive();
        }
        if shapes {
            if let Some(d) = self.interaction.tb_drag.take() {
                self.wb.preview_sheet_textboxes_transient(cur_si, d.before);
                self.interaction.tb_align_guides.clear();
                self.interaction.layout_drag_target = None;
            }
            self.interaction.tb_ctx_menu = None;
            self.interaction.tb_change_picker = None;
        }
        if charts {
            if self.interaction.chart_drag.take().is_some() {
                self.interaction.layout_drag_target = None;
            }
            self.interaction.chart_ctx_menu = None;
        }
        if pics {
            if self.interaction.pic_drag.take().is_some() {
                self.interaction.layout_drag_target = None;
            }
            self.interaction.pic_ctx_menu = None;
        }
        self.snapshot_canvas_ui(shapes, charts, pics)
    }

    pub(crate) fn snapshot_canvas_ui(
        &self,
        shapes: bool,
        charts: bool,
        pics: bool,
    ) -> CanvasUiRemoteGuard {
        let cur_si = self.sheet_idx;
        let Some(sh) = self.wb.sheets.get(cur_si) else {
            return CanvasUiRemoteGuard::inactive();
        };
        let focus_before = match self.interaction.canvas_focus() {
            crate::app_state::CanvasFocus::Grid => GuardFocusBefore::None,
            crate::app_state::CanvasFocus::Chart(ci) => GuardFocusBefore::Chart {
                idx: *ci,
                uid: sh.charts.get(*ci).map_or(0, |c| c.uid.raw()),
            },
            crate::app_state::CanvasFocus::Picture(pi) => {
                let (part, name) = sh
                    .pictures
                    .get(*pi)
                    .map(|p| (p.part.clone(), p.name.clone()))
                    .unwrap_or_default();
                GuardFocusBefore::Picture {
                    idx: *pi,
                    part,
                    name,
                }
            }
            crate::app_state::CanvasFocus::Shape { primary, selected } => GuardFocusBefore::Shape {
                primary_idx: *primary,
                primary_id: sh.textboxes.get(*primary).map_or(0, |t| t.id),
                selected: selected
                    .iter()
                    .map(|&i| (i, sh.textboxes.get(i).map_or(0, |t| t.id)))
                    .collect(),
            },
            crate::app_state::CanvasFocus::Objects {
                charts,
                pictures,
                shapes,
            } => GuardFocusBefore::Objects {
                charts: charts
                    .iter()
                    .map(|&i| (i, sh.charts.get(i).map_or(0, |c| c.uid.raw())))
                    .collect(),
                pictures: pictures
                    .iter()
                    .map(|&i| {
                        let (part, name) = sh
                            .pictures
                            .get(i)
                            .map(|p| (p.part.clone(), p.name.clone()))
                            .unwrap_or_default();
                        (i, part, name)
                    })
                    .collect(),
                shapes: shapes
                    .iter()
                    .map(|&i| (i, sh.textboxes.get(i).map_or(0, |t| t.id)))
                    .collect(),
            },
        };
        let inline_edit_before = if shapes {
            self.interaction.tb_inline_edit.as_ref().map(|(i, _, _)| {
                let (id, txt) = sh
                    .textboxes
                    .get(*i)
                    .map(|t| (t.id, t.text.clone()))
                    .unwrap_or_default();
                (*i, id, txt)
            })
        } else {
            None
        };
        let tb_dlg_before = if shapes {
            self.dialogs
                .collab_chart_app
                .tb_dlg
                .as_ref()
                .map(|d| (d.index, sh.textboxes.get(d.index).map_or(0, |t| t.id)))
        } else {
            None
        };
        let pic_crop_before = if pics {
            self.dialogs.collab_chart_app.pic_crop_dlg.map(|i| {
                let (part, name) = sh
                    .pictures
                    .get(i)
                    .map(|p| (p.part.clone(), p.name.clone()))
                    .unwrap_or_default();
                (i, part, name)
            })
        } else {
            None
        };
        let image_viewer_pic_before = if pics {
            self.dialogs.data.image_viewer.as_ref().and_then(|v| {
                if let crate::cell_images::viewer::ImageViewerTarget::Floating {
                    sheet,
                    index,
                    part,
                    name,
                } = &v.target
                    && *sheet == cur_si
                {
                    let (p, n) = sh
                        .pictures
                        .get(*index)
                        .map(|pic| (pic.part.clone(), pic.name.clone()))
                        .unwrap_or_else(|| (part.clone(), name.clone()));
                    Some((*index, p, n))
                } else {
                    None
                }
            })
        } else {
            None
        };
        let chart_title_before = if charts {
            self.chart_studio
                .inline_title_modal
                .as_ref()
                .map(|d| (d.index, sh.charts.get(d.index).map_or(0, |c| c.uid.raw())))
        } else {
            None
        };
        let chart_popover_before = if charts {
            self.chart_studio
                .active_popover
                .as_ref()
                .map(|p| (p.chart_idx, sh.charts.get(p.chart_idx).map_or(p.chart_uid, |c| c.uid.raw())))
        } else {
            None
        };
        // Full snapshots carry no per-picture mapping. In addition to matching the
        // resulting sheet, require uniqueness before the change (one copy can disappear).
        let mut ambiguous_pics = std::collections::HashSet::new();
        if pics && (image_viewer_pic_before.is_some() || pic_crop_before.is_some()
            || matches!(focus_before, GuardFocusBefore::Picture { .. } | GuardFocusBefore::Objects { .. }))
        {
            let mut first = std::collections::HashMap::new();
            for (i, p) in sh.pictures.iter().enumerate() {
                if let Some(previous) = first.insert((&p.part, &p.name), i) {
                    ambiguous_pics.insert(previous);
                    ambiguous_pics.insert(i);
                }
            }
        }
        CanvasUiRemoteGuard {
            active: true,
            ambiguous_pics,
            sheet_idx: cur_si,
            affected_shapes: shapes,
            affected_charts: charts,
            affected_pics: pics,
            focus_before,
            inline_edit_before,
            tb_dlg_before,
            pic_crop_before,
            image_viewer_pic_before,
            chart_title_before,
            chart_popover_before,
        }
    }

    /// Reconcile canvas focus, sidebars, inline editors, and dialogs AFTER a
    /// remote/committed `CanvasObjectsPatch` or `CellShiftOverlay` mutates `self.wb`.
    pub(crate) fn reconcile_canvas_ui_after_remote_mutation(
        &mut self,
        guard: CanvasUiRemoteGuard,
        patch: Option<&sheetcore::tx::CanvasObjectsPatch>,
        forward: bool,
        local_author: bool,
    ) {
        if !guard.active || self.workspace.polling_parked_collab {
            return;
        }
        let si = self.sheet_idx;
        if si != guard.sheet_idx || si >= self.wb.sheets.len() {
            self.interaction.tb_inline_edit = None;
            self.dialogs.collab_chart_app.tb_dlg = None;
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
            self.dialogs.data.image_viewer = None;
            self.interaction.pic_ctx_menu = None;
            self.chart_studio.inline_title_modal = None;
            self.chart_studio.template_save_modal = None;
            self.chart_studio.active_popover = None;
            self.interaction.chart_ctx_menu = None;
            self.clear_canvas_focus();
            return;
        }

        let remap_shape = |wb: &sheetcore::Workbook, old_idx: usize, old_id: u32| -> Option<usize> {
            let tbs = &wb.sheet(si).textboxes;
            if let Some(p) = patch {
                p.remap_textbox_index(si, old_idx, forward)
                    .filter(|&ni| ni < tbs.len())
            } else if !guard.affected_shapes {
                (old_idx < tbs.len()).then_some(old_idx)
            } else {
                let mut found = tbs.iter().enumerate().filter(|(_, t)| t.id == old_id);
                let (index, _) = found.next()?;
                (old_id != 0 && found.next().is_none()).then_some(index)
            }
        };
        let remap_chart = |wb: &sheetcore::Workbook, old_idx: usize, old_uid: u64| -> Option<usize> {
            let charts = &wb.sheet(si).charts;
            if let Some(p) = patch {
                p.remap_chart_index(si, old_idx, forward)
                    .filter(|&ni| ni < charts.len())
            } else if old_uid != 0 {
                charts.iter().position(|c| c.uid.raw() == old_uid)
            } else {
                (old_idx < charts.len()).then_some(old_idx)
            }
        };
        let remap_pic = |wb: &sheetcore::Workbook, old_idx: usize, part: &str, name: &str| -> Option<usize> {
            let pics = &wb.sheet(si).pictures;
            if let Some(p) = patch {
                p.remap_picture_index(si, old_idx, forward)
                    .filter(|&ni| ni < pics.len())
            } else if !guard.affected_pics {
                (old_idx < pics.len()).then_some(old_idx)
            } else if guard.ambiguous_pics.contains(&old_idx) {
                None
            } else {
                let mut found = pics.iter().enumerate().filter(|(_, p)| p.part == part && p.name == name);
                let (index, _) = found.next()?;
                found.next().is_none().then_some(index)
            }
        };

        // A) Reconcile inline shape editor & dialogs before touching focus (prevents stale flushes).
        if let Some((old_idx, old_id, orig_text)) = guard.inline_edit_before {
            let survived = remap_shape(&self.wb, old_idx, old_id).filter(|&ni| {
                self.wb
                    .sheet(si)
                    .textboxes
                    .get(ni)
                    .is_some_and(|t| t.text == orig_text)
            });
            if let Some(ni) = survived {
                if let Some((edit_idx, _, before_snap)) = self.interaction.tb_inline_edit.as_mut() {
                    let opened = before_snap.get(*edit_idx).map(|t| t.text.clone());
                    *edit_idx = ni;
                    *before_snap = self.wb.sheet(si).textboxes.clone();
                    if let (Some(text), Some(t)) = (opened, before_snap.get_mut(ni)) {
                        t.text = text;
                    }
                }
            } else {
                self.interaction.tb_inline_edit = None;
            }
        }
        if let Some((old_idx, old_id)) = guard.tb_dlg_before {
            if let Some(ni) = remap_shape(&self.wb, old_idx, old_id) {
                if let Some(d) = self.dialogs.collab_chart_app.tb_dlg.as_mut() {
                    d.index = ni;
                }
            } else {
                self.dialogs.collab_chart_app.tb_dlg = None;
            }
        }
        if let Some((old_idx, part, name)) = guard.pic_crop_before {
            self.dialogs.collab_chart_app.pic_crop_dlg = remap_pic(&self.wb, old_idx, &part, &name);
        }
        if let Some((old_idx, part, name)) = guard.image_viewer_pic_before {
            if let Some(ni) = remap_pic(&self.wb, old_idx, &part, &name) {
                if let Some(v) = self.dialogs.data.image_viewer.as_mut()
                    && let crate::cell_images::viewer::ImageViewerTarget::Floating {
                        index,
                        part: vp,
                        name: vn,
                        ..
                    } = &mut v.target
                {
                    *index = ni;
                    if let Some(pic) = self.wb.sheet(si).pictures.get(ni) {
                        *vp = pic.part.clone();
                        *vn = pic.name.clone();
                    }
                }
            } else {
                self.dialogs.data.image_viewer = None;
            }
        }
        if let Some((old_idx, old_uid)) = guard.chart_title_before {
            if let Some(ni) = remap_chart(&self.wb, old_idx, old_uid) {
                if let Some(d) = self.chart_studio.inline_title_modal.as_mut() {
                    d.index = ni;
                }
            } else {
                self.chart_studio.inline_title_modal = None;
            }
        }
        if let Some((old_idx, old_uid)) = guard.chart_popover_before {
            if let Some(ni) = remap_chart(&self.wb, old_idx, old_uid) {
                if let Some(pop) = self.chart_studio.active_popover.as_mut() {
                    pop.chart_idx = ni;
                    if let Some(ch) = self.wb.sheet(si).charts.get(ni) {
                        pop.chart_uid = ch.uid.raw();
                        if let crate::chart_ui::ChartPopoverBody::Filter(draft) = &mut pop.body {
                            let tab = draft.tab;
                            *draft = crate::chart_ui::ChartFilterDraft::from_chart(ch);
                            draft.tab = tab;
                        }
                    }
                }
            } else {
                self.chart_studio.active_popover = None;
            }
        }

        // B) Reconcile CanvasFocus & contextual sidebars.
        let mut applied_local_focus = false;
        if local_author
            && let Some(p) = patch
            && let Some(post) = p.post_commit_focus(forward)
        {
            match post {
                sheetcore::canvas_sync::CanvasPostCommitFocus::Shape { sheet, index, .. }
                    if sheet == si && index < self.wb.sheet(si).textboxes.len() =>
                {
                    let keep_multi = if forward
                        && let GuardFocusBefore::Shape {
                            primary_idx,
                            primary_id,
                            ref selected,
                        } = guard.focus_before
                        && selected.len() > 1
                        && p.canvas_sheets
                            .iter()
                            .find(|s| s.sheet == si)
                            .and_then(|s| s.textboxes.as_ref())
                            .is_some_and(|td| td.after.len() == td.before.len())
                    {
                        let remapped: Vec<usize> = selected
                            .iter()
                            .filter_map(|&(oi, oid)| remap_shape(&self.wb, oi, oid))
                            .collect();
                        if remapped.len() > 1 {
                            let new_primary = remap_shape(&self.wb, primary_idx, primary_id)
                                .or_else(|| remapped.last().copied());
                            self.focus_shape_multi(new_primary, remapped);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !keep_multi {
                        self.tb_select_single(Some(index));
                    }
                    applied_local_focus = true;
                }
                sheetcore::canvas_sync::CanvasPostCommitFocus::Chart { sheet, index }
                    if sheet == si && index < self.wb.sheet(si).charts.len() =>
                {
                    let inserted_new_chart = forward
                        && p.canvas_sheets
                            .iter()
                            .find(|s| s.sheet == si)
                            .and_then(|s| s.charts.as_ref())
                            .is_some_and(|cd| cd.after.len() > cd.before.len());
                    self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(index));
                    if inserted_new_chart {
                        self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
                        self.chart_studio.selected_series = 0;
                        self.chrome.ribbon_tab = 101;
                    }
                    applied_local_focus = true;
                }
                sheetcore::canvas_sync::CanvasPostCommitFocus::Picture { sheet, index }
                    if sheet == si && index < self.wb.sheet(si).pictures.len() =>
                {
                    self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(index));
                    applied_local_focus = true;
                }
                sheetcore::canvas_sync::CanvasPostCommitFocus::GridCell { sheet, row, col }
                    if sheet == si =>
                {
                    self.clear_canvas_focus();
                    self.sel = (row, col);
                    self.sel_end = (row, col);
                    self.doc.view.extra_sel.clear();
                    applied_local_focus = true;
                }
                sheetcore::canvas_sync::CanvasPostCommitFocus::Clear { sheet } if sheet == si => {
                    self.clear_canvas_focus();
                    applied_local_focus = true;
                }
                _ => {}
            }
        }
        if !applied_local_focus {
            match guard.focus_before {
                GuardFocusBefore::None => {}
                GuardFocusBefore::Chart { idx, uid } if guard.affected_charts => {
                    if let Some(ni) = remap_chart(&self.wb, idx, uid) {
                        if ni != idx {
                            self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ni));
                        }
                    } else {
                        self.clear_canvas_focus();
                    }
                }
                GuardFocusBefore::Picture { idx, part, name } if guard.affected_pics => {
                    if let Some(ni) = remap_pic(&self.wb, idx, &part, &name) {
                        if ni != idx {
                            self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(ni));
                        }
                    } else {
                        self.clear_canvas_focus();
                        if patch.is_none() {
                            self.set_status_warn(crate::i18n::pick(
                                "无法确认原图片，请重新选择",
                                "The original picture could not be identified. Please select it again.",
                            ));
                        }
                    }
                }
                GuardFocusBefore::Shape {
                    primary_idx,
                    primary_id,
                    selected,
                } if guard.affected_shapes => {
                    let remapped: Vec<usize> = selected
                        .iter()
                        .filter_map(|&(oi, oid)| remap_shape(&self.wb, oi, oid))
                        .collect();
                    let new_primary = remap_shape(&self.wb, primary_idx, primary_id);
                    if remapped.is_empty() {
                        self.clear_canvas_focus();
                    } else {
                        let next_focus =
                            crate::app_state::CanvasFocus::from_shape_selection(new_primary, remapped);
                        if self.interaction.canvas_focus() != &next_focus {
                            self.set_canvas_focus(next_focus);
                        }
                    }
                }
                GuardFocusBefore::Objects {
                    charts,
                    pictures,
                    shapes,
                } if guard.affected_charts || guard.affected_pics || guard.affected_shapes => {
                    let next_focus = crate::app_state::CanvasFocus::from_objects(
                        charts
                            .iter()
                            .filter_map(|&(oi, uid)| remap_chart(&self.wb, oi, uid))
                            .collect(),
                        pictures
                            .iter()
                            .filter_map(|(oi, part, name)| remap_pic(&self.wb, *oi, part, name))
                            .collect(),
                        shapes
                            .iter()
                            .filter_map(|&(oi, oid)| remap_shape(&self.wb, oi, oid))
                            .collect(),
                    );
                    if self.interaction.canvas_focus() != &next_focus {
                        self.set_canvas_focus(next_focus);
                    }
                }
                _ => {}
            }
        }

        // C) Clamp series selector & run final focus sanitizer.
        if let Some(ci) = self.interaction.selected_chart()
            && let Some(ch) = self.wb.sheets.get(si).and_then(|s| s.charts.get(ci))
            && self.chart_studio.selected_series >= ch.series.len()
        {
            self.chart_studio.selected_series = ch.series.len().saturating_sub(1);
        }
        self.sanitize_canvas_focus();
    }

    /// Submit a floating-picture diff via Gen 5 `CanvasObjectsPatch` in collaboration mode.
    pub(crate) fn submit_pictures_patch_in_room(
        &mut self,
        label: &str,
        after: Vec<sheetcore::pic::Picture>,
        chart_depths: Vec<sheetcore::canvas_sync::ChartDepthChange>,
    ) -> bool {
        match sheetcore::canvas_sync::CanvasObjectsPatch::prepare_pictures(
            &self.wb,
            self.sheet_idx,
            &after,
            chart_depths,
            label,
        ) {
            Ok(patch) => match self.submit_canvas_objects_in_room(patch) {
                Ok(_) => true,
                Err(err) => {
                    self.set_status_warn(err);
                    false
                }
            },
            Err(sheetcore::canvas_sync::CanvasPatchError::NoChange) => false,
            Err(err) => {
                self.set_status_warn(err.message());
                false
            }
        }
    }

    /// 记录一次图片改动（插入/移动/缩放/删除）到撤销栈
    pub(crate) fn pic_commit(&mut self, label: &str, before: Vec<sheetcore::pic::Picture>) {
        self.pic_commit_layers(label,before,vec![]);
    }

    pub(crate) fn pic_commit_layers(&mut self,label:&str,before:Vec<sheetcore::pic::Picture>,chart_depths:Vec<(u64,usize,usize)>) {
        let after = self.wb.sheet(self.sheet_idx).pictures.clone();
        if before == after && chart_depths.is_empty() {
            return;
        }
        self.wb.sheet_mut(self.sheet_idx).pictures_dirty = true;
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: label.into(),
                merges: None,
                deltas: Vec::new(),
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: Some(sheetcore::undo::PictureEdit {
                    sheet: self.sheet_idx,
                    before,
                    after, chart_depths,
                }),
                shapes: None,
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
    }

    /// 从文件读一张图，放进内存模型（不写盘；保存时才写回）
    pub(crate) fn insert_picture_file(&mut self, p: &std::path::Path) {
        self.insert_picture_files_at(&[p.to_path_buf()], self.sel);
    }

    /// 批量从本地图片文件插入浮动图片到指定单元格（单步可撤销，严格保持纵横比）。返回成功插入数。
    pub(crate) fn insert_picture_files_at(
        &mut self,
        paths: &[std::path::PathBuf],
        anchor: (u32, u32),
    ) -> usize {
        if paths.is_empty() {
            return 0;
        }
        if !self.object_edit_allowed("插入图片") {
            return 0;
        }
        let mut loaded = Vec::with_capacity(paths.len());
        let mut first_err: Option<String> = None;
        for path in paths {
            match load_floating_image_payload(path) {
                Ok(img) => loaded.push(img),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if loaded.is_empty() {
            if let Some(err) = first_err {
                self.status = err;
            }
            return 0;
        }

        let start_slot = self
            .merge_rect_at(anchor.0.min(SHEET_MAX_ROW), anchor.1.min(SHEET_MAX_COL))
            .unwrap_or((
                anchor.0.min(SHEET_MAX_ROW),
                anchor.1.min(SHEET_MAX_COL),
                anchor.0.min(SHEET_MAX_ROW),
                anchor.1.min(SHEET_MAX_COL),
            ));
        let first_anchor = (start_slot.0, start_slot.1);
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        let base_num = before.len();
        let mut cur_row = start_slot.0;
        let anchor_col = start_slot.1;
        let mut stack_y: Option<f32> = None;
        let mut new_pics = Vec::with_capacity(loaded.len());

        for (idx, img) in loaded.into_iter().enumerate() {
            let slot = self
                .merge_rect_at(cur_row, anchor_col)
                .unwrap_or((cur_row, anchor_col, cur_row, anchor_col));
            let ((x0, y0, x1, y1), in_slot) = {
                let sh = self.wb.sheet(self.sheet_idx);
                if let Some(prev_y) = stack_y {
                    let iw = (img.width.max(1)) as f32;
                    let ih = (img.height.max(1)) as f32;
                    let scale = (MAX_DROP_DISPLAY_W_PX / iw)
                        .min(MAX_DROP_DISPLAY_H_PX / ih)
                        .min(1.0);
                    let draw_w = (iw * scale).max(1.0);
                    let draw_h = (ih * scale).max(1.0);
                    let x0 = sh.cols.pos(anchor_col);
                    ((x0, prev_y, x0 + draw_w, prev_y + draw_h), false)
                } else {
                    compute_floating_image_box_px(&sh.cols, &sh.rows, slot, img.width, img.height)
                }
            };
            let (rect, off) = {
                let sh = self.wb.sheet(self.sheet_idx);
                picture_anchor_for_px(&sh.cols, &sh.rows, x0, y0, x1, y1)
            };
            let name = if img.name.is_empty() {
                format!("图片 {}", base_num + idx + 1)
            } else {
                img.name
            };
            let part = sheetcore::pic_write::memory_part(&img.bytes, &img.ext);
            new_pics.push(sheetcore::pic::Picture {
                rect,
                off,
                part,
                data: Some(std::sync::Arc::new(img.bytes)),
                ext: img.ext,
                name,
                ..Default::default()
            });

            if in_slot {
                let next_start = slot.2.saturating_add(1);
                if next_start <= SHEET_MAX_ROW {
                    if let Some(nr) = self.wb.sheet(self.sheet_idx).rows.next_visible(next_start) {
                        cur_row = nr.min(SHEET_MAX_ROW);
                    } else {
                        stack_y = Some(y1 + MULTI_DROP_STACK_GAP_PX);
                    }
                } else {
                    stack_y = Some(y1 + MULTI_DROP_STACK_GAP_PX);
                }
            } else {
                stack_y = Some(y1 + MULTI_DROP_STACK_GAP_PX);
            }
        }

        let inserted = new_pics.len();
        let label = if inserted == 1 {
            "插入图片".to_string()
        } else {
            format!("插入 {inserted} 张图片")
        };
        let failed = paths.len().saturating_sub(inserted);
        let cell_lbl = cell_name(first_anchor.0, first_anchor.1);
        let ok_status = if inserted == 1 && failed == 0 {
            format!("已插入图片到 {cell_lbl}（可拖动缩放，或点上方「嵌入单元格」）")
        } else if failed == 0 {
            format!("已从 {cell_lbl} 起插入 {inserted} 张图片（可撤销）")
        } else {
            format!("已从 {cell_lbl} 起插入 {inserted} 张图片（{failed} 张失败，可撤销）")
        };
        if self.net.is_some() {
            let mut after = before;
            after.extend(new_pics);
            if self.submit_pictures_patch_in_room(&label, after, Vec::new()) {
                self.sel = first_anchor;
                self.sel_end = first_anchor;
                self.doc.view.extra_sel.clear();
                return inserted;
            }
            return 0;
        }
        let mut after = before.clone();
        after.extend(new_pics);
        let last_idx = after.len() - 1;
        self.wb.preview_sheet_pictures(self.sheet_idx, after);
        self.sel = first_anchor;
        self.sel_end = first_anchor;
        self.doc.view.extra_sel.clear();
        self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(last_idx));
        self.pic_commit(&label, before);

        self.status = ok_status;
        inserted
    }

    /// 读取工作表上某张浮动图片的原始字节（兼容未保存的内存图与已保存的工作簿包内图）。
    fn read_picture_bytes(&self, pic: &sheetcore::pic::Picture) -> Option<Vec<u8>> {
        self.wb.read_picture_bytes(pic)
    }

    /// 将选中的浮动图片等比居中贴合到其左上角锚点所在单元格（或合并单元格）内（可撤销）。
    pub(crate) fn pic_fit_to_cell(&mut self, i: usize) {
        if !self.object_edit_allowed("图片贴合单元格") {
            return;
        }
        let Some(pic) = self.wb.sheet(self.sheet_idx).pictures.get(i).cloned() else {
            return;
        };
        let Some(raw) = self.read_picture_bytes(&pic) else {
            self.status = "无法读取原图片数据".into();
            return;
        };
        let Some((w, h)) = crate::image_cache::oriented_dimensions(&raw)
            .filter(|&(w, h)| w > 0 && h > 0)
        else {
            self.status = "无法解析图片尺寸".into();
            return;
        };
        // The cell the turned picture is seen in, as for embedding.
        let (ar, ac, _, _) = pic.shown_cells(self.wb.sheet(self.sheet_idx));
        let slot = self.merge_rect_at(ar, ac).unwrap_or((ar, ac, ar, ac));
        let fitted = {
            let sh = self.wb.sheet(self.sheet_idx);
            let mut cols = sh.cols.clone();
            cols.hide_hidden(&sh.hidden_cols);
            let mut rows = sh.rows.clone();
            rows.hide_hidden(&sh.hidden_rows);
            rows.hide_hidden(&sh.hidden_rows_user);
            let slot_x0 = cols.pos(slot.1);
            let slot_y0 = rows.pos(slot.0);
            let slot_x1 = cols.pos(slot.3) + cols.size(slot.3).max(1.0);
            let slot_y1 = rows.pos(slot.2) + rows.size(slot.2).max(1.0);
            let [left, top, right, bottom] = pic.crop;
            let w = (w as f32 * (1.0 - left - right)).max(1.0);
            let h = (h as f32 * (1.0 - top - bottom)).max(1.0);
            let (sin, cos) = pic.rot_deg.to_radians().sin_cos();
            let (sin, cos) = (sin.abs(), cos.abs());
            // The turned box has to fit, while the stored frame is the box before the turn.
            let (turned_w, turned_h) = (w * cos + h * sin, w * sin + h * cos);
            let (x0, y0, x1, y1) = contain_box_in_slot(
                slot_x0, slot_y0, slot_x1, slot_y1,
                turned_w.round() as u32, turned_h.round() as u32,
            );
            let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
            // No frame starts before the first row or column. Moving it there would take the
            // picture out of its cell, so it gets smaller instead.
            let scale = ((x1 - x0) / turned_w).min(2.0 * cx / w).min(2.0 * cy / h);
            let (half_w, half_h) = (w * scale * 0.5, h * scale * 0.5);
            let mut next = pic.clone();
            next.set_bounds_px(&cols, &rows, cx - half_w, cy - half_h, cx + half_w, cy + half_h);
            next
        };
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if self.net.is_some() {
            let mut after = before;
            if let Some(p) = after.get_mut(i) {
                *p = fitted;
            }
            self.submit_pictures_patch_in_room(
                "图片贴合单元格",
                after,
                Vec::new(),
            );
            return;
        }
        if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(i) {
            *p = fitted;
        }
        self.pic_commit("图片贴合单元格", before);
        self.status = format!(
            "已将图片等比贴合到单元格 {}（可撤销）",
            cell_name(slot.0, slot.1)
        );
    }

    pub(crate) fn request_pic_embed(&mut self, i: usize) {
        if self.dialogs.collab_chart_app.embed_prompt.is_some()
            || !self.object_edit_allowed("图片嵌入单元格")
        {
            return;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let Some(picture) = sh.pictures.get(i).cloned() else {
            return;
        };
        let (row, col, _, _) = picture.shown_cells(sh);
        let anchor = self.merge_anchor_at(row, col);
        if !self.write_preflight(&[anchor], "图片嵌入单元格") {
            return;
        }
        let (r, c) = anchor;
        let sh = self.wb.sheet(self.sheet_idx);
        // Reuse the occupied destination check from the summary commands.
        if !sh.occupied_for_summary(r, c) {
            self.pic_embed_in_cell(i);
            return;
        }
        let state = sh.input_state(r, c);
        let native = sh
            .rich_vm
            .get(&sheetcore::model::CellRef::new(r, c))
            .copied();
        let old = state.input.map(|v| v.into_owned());
        let sample = match old
            .as_ref()
            .filter(|_| !self.wb.is_formula_hidden(self.sheet_idx, r, c))
            .and_then(|v| v.formula.as_deref())
        {
            Some(f) => format!("={}", f.trim_start_matches('=')),
            None if native.is_some() => crate::i18n::pick("单元格图片", "Cell picture").to_owned(),
            _ => self.wb.display_cell(self.sheet_idx, r, c),
        };
        let mut preview: String = sample.chars().take(160).collect();
        if sample.len() > preview.len() {
            preview.push('…');
        }
        self.dialogs.collab_chart_app.embed_prompt = Some(Box::new(EmbedPrompt {
            doc: self.doc_uid,
            epoch: self.workspace.wb_epoch,
            generation: self.doc_gen,
            sheet: sh.identity,
            index: i,
            picture,
            anchor,
            old,
            kind: state.origin,
            dynamic: state.declared_dynamic,
            native,
            label: format!("{}!{}  {}", sh.name, cell_name(r, c), preview),
        }));
    }

    pub(crate) fn embed_prompt_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = self.dialogs.collab_chart_app.embed_prompt.take() else {
            return;
        };
        self.chrome.dialog_modal = true;
        if !p.live(self) {
            self.set_status_warn(crate::i18n::pick(
                "图片或目标已变化，请重新选择",
                "Picture or target changed. Select again.",
            ));
            return;
        }
        match crate::small_dialogs::workspace_info::embed_confirm_window(ctx, &p.label) {
            Some(true) => self.pic_embed_in_cell(p.index),
            Some(false) => {}
            None => self.dialogs.collab_chart_app.embed_prompt = Some(p),
        }
    }

    /// 将选中的浮动图片转为嵌入单元格图片（`DISPIMG`），单步可同时撤销单元格与浮动图。
    pub(crate) fn pic_embed_in_cell(&mut self, i: usize) {
        if !self.object_edit_allowed("图片嵌入单元格") {
            return;
        }
        let Some(pic) = self.wb.sheet(self.sheet_idx).pictures.get(i).cloned() else {
            return;
        };
        let (row, col, _, _) = pic.shown_cells(self.wb.sheet(self.sheet_idx));
        let anchor = self.merge_anchor_at(row, col);
        if !self.write_preflight(&[anchor], "图片嵌入单元格") {
            return;
        }
        let Some(raw) = self.read_picture_bytes(&pic) else {
            self.status = "无法读取原工作簿中的图片数据".into();
            return;
        };
        let undo_raw = pic.data.is_none().then(|| raw.clone());
        let alt = if pic.name.trim().is_empty() {
            format!("图片 {}", i + 1)
        } else {
            pic.name.clone()
        };
        let origin = sheetcore::picture_origin::PictureOrigin::of(self.wb.sheet(self.sheet_idx), &pic, anchor);
        let (asset, original_lost) =
            match crate::cell_images::embed_floating(&raw, &origin, alt, self.net.is_some()) {
                Ok(embedded) => embedded,
                Err(e) => {
                    self.status = format!("{e:#}");
                    return;
                }
            };

        if self.net.is_some() {
            let id = crate::cell_images::allocate_cell_image_id(&self.wb, &asset);
            match sheetcore::canvas_sync::CanvasObjectsPatch::prepare_embed_picture_to_cell(
                &self.wb,
                self.sheet_idx,
                i,
                anchor,
                id,
                asset,
                "图片嵌入单元格",
            ) {
                Ok(patch) => {
                    if let Err(err) = self.submit_canvas_objects_in_room(patch) {
                        self.set_status_warn(err);
                    } else if original_lost {
                        self.set_status_warn(crate::cell_images::ORIGINAL_NOT_KEPT);
                    }
                }
                Err(err) => self.set_status_warn(err.message()),
            }
            return;
        }

        let id = crate::cell_images::allocate_cell_image_id(&self.wb, &asset);
        let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
        let new_cell = sheetcore::model::Cell {
            formula: Some(formula.into()),
            value: sheetcore::model::Value::Text(asset.alt.clone().into()),
        };

        let si = self.sheet_idx;
        let targets = [anchor];
        let prior_text = crate::fill_ops::capture_rich_before_coords(self.wb.sheet(si), &targets);
        let (before_pics, after_pics, depths, before_cell, before_style, before_dynamic) = {
            let sh = self.wb.sheet_mut(si);
            let mut before_pics = sh.pictures.clone();
            if let Some(raw_bytes) = undo_raw
                && let Some(slot) = before_pics.get_mut(i)
                && slot.data.is_none()
            {
                slot.data = Some(std::sync::Arc::new(raw_bytes));
            }
            let before_cell = sh
                .get(anchor.0, anchor.1)
                .map(|c| c.as_ref().clone())
                .unwrap_or_default();
            let before_style = sh.style_of(anchor.0, anchor.1);
            let before_dynamic = sh.is_declared_dynamic_formula(anchor.0, anchor.1);

            sh.pictures.remove(i);
            let mut depths = Vec::new();
            for chart in &mut sh.charts {
                let old = chart.picture_depth;
                if old != usize::MAX && i < old {
                    chart.picture_depth -= 1;
                    depths.push((chart.uid.raw(), old, chart.picture_depth));
                }
            }
            sh.pictures_dirty = true;
            sh.charts_dirty |= !depths.is_empty();
            sh.set_with_dynamic_declaration(anchor.0, anchor.1, new_cell.clone(), false);
            let after_pics = sh.pictures.clone();
            (
                before_pics,
                after_pics,
                depths,
                before_cell,
                before_style,
                before_dynamic,
            )
        };

        self.wb.cell_images.insert(id.clone(), asset.clone());
        self.wb.retired_cell_images.remove(&id);
        self.clear_canvas_focus();
        if self.dialogs.collab_chart_app.pic_crop_dlg == Some(i) {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
        }
        self.interaction.pic_ctx_menu = None;
        if self.dialogs.data.image_viewer.as_ref().is_some_and(|v| {
            matches!(
                v.target,
                crate::cell_images::viewer::ImageViewerTarget::Floating { sheet, index, .. }
                    if sheet == si && index == i
            )
        }) {
            self.dialogs.data.image_viewer = None;
        }
        self.sel = anchor;
        self.sel_end = anchor;
        self.doc.view.extra_sel.clear();

        let delta = sheetcore::undo::CellDelta {
            dynamic: before_dynamic.then_some((true, false)),
            sheet: si,
            row: anchor.0,
            col: anchor.1,
            before: before_cell,
            after: new_cell,
            before_style,
            after_style: before_style,
        };
        let notes = crate::fill_ops::finish_rich_note_edit(si, self.wb.sheet(si), prior_text);
        let entry_id = self.commit_fill_notes_tx(
            sheetcore::undo::Action {
                label: "图片嵌入单元格".into(),
                merges: None,
                deltas: vec![delta],
                focus: (si, anchor.0, anchor.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: Some(sheetcore::undo::PictureEdit {
                    sheet: si,
                    before: before_pics,
                    after: after_pics,
                    chart_depths: depths,
                }),
                shapes: None,
                refresh_sizes: None,
            },
            notes,
            true,
            sheetcore::tx::RecalcScope::Cells(vec![(si, anchor.0, anchor.1)]),
            true,
            &[],
            false,
        );
        if self.wb.cell_image_catalog.insert(id.clone())
            && let Some(eid) = entry_id
        {
            self.undo.attach_added_image(eid, id, asset);
        }
        self.status = format!(
            "已将图片嵌入单元格 {}（双击查看大图，右键可转为浮动图片）",
            cell_name(anchor.0, anchor.1)
        );
        if original_lost {
            self.status = format!("{}；{}", self.status, crate::cell_images::ORIGINAL_NOT_KEPT);
        }
    }

    /// 复制指定索引的浮动图片到内部对象剪贴板（保留旋转与裁剪，且同时写入系统图片剪贴板）。
    pub(crate) fn copy_picture_at(&mut self, pi: usize) -> bool {
        let Some(mut pic) = self.wb.sheet(self.sheet_idx).pictures.get(pi).cloned() else {
            return false;
        };
        if pic.data.is_none()
            && let Some(bytes) = self.wb.read_picture_bytes(&pic)
        {
            pic.data = Some(std::sync::Arc::new(bytes));
        }
        #[cfg(not(test))]
        if let Some(bytes) = pic.data.as_deref()
            && let Ok(decoded) = crate::cell_images::decode_image_for_transcode(bytes, None)
        {
            let rgba = decoded.to_rgba8();
            let (w, h) = rgba.dimensions();
            let raw = rgba.into_raw();
            let img = arboard::ImageData {
                width: w as usize,
                height: h as usize,
                bytes: std::borrow::Cow::Borrowed(&raw),
            };
            if let Ok(mut cb) = arboard::Clipboard::new() {
                let _ = cb.set_image(img);
            }
        }
        self.start_canvas_object_clip();
        self.clipboard.pic_clip_obj = Some(pic);
        self.status = "已复制图片（Ctrl+V 可粘贴到当前单元格）".into();
        true
    }

    /// Delete 命中选中的图片：删除并进撤销栈
    pub(crate) fn pic_delete(&mut self, i: usize) {
        if !self.object_edit_allowed("删除图片") {
            return;
        }
        let mut before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        if self.net.is_some() {
            let mut after = before;
            after.remove(i);
            let mut after_charts = self.wb.sheet(self.sheet_idx).charts.to_vec();
            for chart in &mut after_charts {
                if chart.picture_depth != usize::MAX && i < chart.picture_depth {
                    chart.picture_depth -= 1;
                }
            }
            let depths = sheetcore::canvas_sync::compute_chart_depth_changes(
                self.wb.sheet(self.sheet_idx).charts.as_slice(),
                &after_charts,
            );
            self.submit_pictures_patch_in_room(
                "删除图片",
                after,
                depths,
            );
            return;
        }
        // 离线删除前补水延迟加载图片字节，确保 删除 -> 瘦身/保存 -> 撤销 -> 再保存 不丢失图片数据。
        if before[i].data.is_none()
            && !before[i].part.is_empty()
            && let Some(raw) = self.read_picture_bytes(&before[i])
        {
            before[i].data = Some(std::sync::Arc::new(raw));
        }
        let depths = {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.pictures.remove(i);
            let mut depths = Vec::new();
            for chart in &mut sh.charts {
                let old = chart.picture_depth;
                if old != usize::MAX && i < old {
                    chart.picture_depth -= 1;
                    depths.push((chart.uid.raw(), old, chart.picture_depth));
                }
            }
            sh.charts_dirty |= !depths.is_empty();
            depths
        };
        self.clear_canvas_focus();
        if self.dialogs.collab_chart_app.pic_crop_dlg == Some(i) {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
        }
        self.interaction.pic_ctx_menu = None;
        if self.dialogs.data.image_viewer.as_ref().is_some_and(|v| {
            matches!(
                v.target,
                crate::cell_images::viewer::ImageViewerTarget::Floating { sheet, index, .. }
                    if sheet == self.sheet_idx && index == i
            )
        }) {
            self.dialogs.data.image_viewer = None;
        }
        self.pic_commit_layers("删除图片", before, depths);
        self.status = "已删除图片（可撤销）".into();
    }

    /// 顺时针旋转选中图片 90°（可撤销，OOXML `<a:xfrm rot="..."/>` 持久化）
    pub(crate) fn pic_rotate_90(&mut self, i: usize) {
        if !self.object_edit_allowed("旋转图片")
        {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        if self.net.is_some() {
            let mut after = before;
            after[i].rot_deg = (after[i].rot_deg + 90.0).rem_euclid(360.0);
            self.submit_pictures_patch_in_room(
                "旋转图片",
                after,
                Vec::new(),
            );
            return;
        }
        let next_deg = {
            let pic = &mut self.wb.sheet_mut(self.sheet_idx).pictures[i];
            pic.rot_deg = (pic.rot_deg + 90.0).rem_euclid(360.0);
            pic.rot_deg
        };
        self.pic_commit("旋转图片", before);
        self.status = format!("已旋转图片至 {:.0}°（可撤销）", next_deg);
    }

    /// 调整图片叠放次序（置顶/置底，可撤销）
    pub(crate) fn pic_zorder(&mut self, i: usize, to_front: bool) {
        if !self.object_edit_allowed("调整图片层级")
        {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        let target = if to_front { before.len() - 1 } else { 0 };
        let count = before.len();
        if self.net.is_some() {
            let mut after_charts = self.wb.sheet(self.sheet_idx).charts.to_vec();
            for chart in &mut after_charts {
                let depth = chart.picture_depth.min(count);
                let next = depth - usize::from(i < depth) + usize::from(!to_front);
                if next != depth {
                    chart.picture_depth = next;
                }
            }
            let depths = sheetcore::canvas_sync::compute_chart_depth_changes(
                self.wb.sheet(self.sheet_idx).charts.as_slice(),
                &after_charts,
            );
            if i == target && depths.is_empty() {
                return;
            }
            let mut after = before;
            let pic = after.remove(i);
            after.insert(target, pic);
            self.submit_pictures_patch_in_room(
                if to_front { "图片置顶" } else { "图片置底" },
                after,
                depths,
            );
            return;
        }
        let mut chart_depths = Vec::new();
        for chart in &mut self.wb.sheet_mut(self.sheet_idx).charts {
            let old = chart.picture_depth;
            let depth = old.min(count);
            let next = depth - usize::from(i < depth) + usize::from(!to_front);
            if next != depth { chart.picture_depth = next; chart_depths.push((chart.uid.raw(),old,next)); }
        }
        if i == target && chart_depths.is_empty() { return; }
        if !chart_depths.is_empty() { self.wb.sheet_mut(self.sheet_idx).charts_dirty = true; }
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            let pic = sh.pictures.remove(i);
            sh.pictures.insert(target, pic);
        }
        self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(target));
        if self.dialogs.collab_chart_app.pic_crop_dlg == Some(i) {
            self.dialogs.collab_chart_app.pic_crop_dlg = Some(target);
        }
        self.pic_commit_layers(if to_front { "图片置顶" } else { "图片置底" }, before,chart_depths);
        self.status = if to_front { "已将图片置于顶层" } else { "已将图片置于底层" }.into();
    }

    /// 复制一份图片副本并偏移 1 行 1 列（保留旋转与裁剪，可撤销）
    pub(crate) fn pic_duplicate(&mut self, i: usize) {
        if !self.object_edit_allowed("复制图片")
        {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        let Some(mut dup) = before.get(i).cloned() else { return };
        {
            let sh = self.wb.sheet(self.sheet_idx);
            match dup.placement {
                sheetcore::pic::PicturePlacement::TwoCell { .. } => {
                    dup.rect = (
                        dup.rect.0.saturating_add(1).min(SHEET_MAX_ROW),
                        dup.rect.1.saturating_add(1).min(SHEET_MAX_COL),
                        dup.rect.2.saturating_add(1).min(SHEET_MAX_ROW),
                        dup.rect.3.saturating_add(1).min(SHEET_MAX_COL),
                    );
                }
                sheetcore::pic::PicturePlacement::OneCell { .. } => {
                    dup.rect.0 = dup.rect.0.saturating_add(1).min(SHEET_MAX_ROW);
                    dup.rect.1 = dup.rect.1.saturating_add(1).min(SHEET_MAX_COL);
                    dup.reconcile_rect_for_sheet(sh);
                }
                sheetcore::pic::PicturePlacement::Absolute {
                    x_emu,
                    y_emu,
                    width_emu,
                    height_emu,
                } => {
                    let (r1, c1, _, _) = dup.bounding_cells_on_sheet(sh);
                    let step_x = sheetcore::pic::px_to_emu(sh.cols.size(c1).max(20.0));
                    let step_y = sheetcore::pic::px_to_emu(sh.rows.size(r1).max(20.0));
                    dup.placement = sheetcore::pic::PicturePlacement::Absolute {
                        x_emu: x_emu.saturating_add(step_x),
                        y_emu: y_emu.saturating_add(step_y),
                        width_emu,
                        height_emu,
                    };
                    dup.reconcile_rect_for_sheet(sh);
                }
            }
        }
        dup.name = format!("{} 副本", dup.name);
        if self.net.is_some() {
            let mut after = before;
            after.push(dup);
            self.submit_pictures_patch_in_room(
                "复制图片",
                after,
                Vec::new(),
            );
            return;
        }
        let new_idx = {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.pictures.push(dup);
            sh.pictures.len() - 1
        };
        self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(new_idx));
        self.pic_commit("复制图片", before);
        self.status = "已复制图片副本（可撤销）".into();
    }

    /// 设置图片四边裁剪比例 `[left, top, right, bottom]`（0.0..0.45，可撤销）
    pub(crate) fn pic_set_crop(&mut self, i: usize, mut crop: [f32; 4]) {
        if !self.object_edit_allowed("裁剪图片")
        {
            return;
        }
        for v in &mut crop {
            *v = v.clamp(0.0, 0.45);
        }
        if crop[0] + crop[2] > 0.9 {
            crop[2] = (0.9 - crop[0]).max(0.0);
        }
        if crop[1] + crop[3] > 0.9 {
            crop[3] = (0.9 - crop[1]).max(0.0);
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        if self.net.is_some() {
            let mut after = before;
            after[i].crop = crop;
            self.submit_pictures_patch_in_room(
                "裁剪图片",
                after,
                Vec::new(),
            );
            return;
        }
        self.wb.sheet_mut(self.sheet_idx).pictures[i].crop = crop;
        self.pic_commit("裁剪图片", before);
        self.status = "已更新图片裁剪比例（可撤销）".into();
    }

    /// 图片裁剪与旋转设置对话框
    pub(crate) fn pic_crop_dialog(&mut self, ctx: &egui::Context) {
        // 先取走旧草稿，只在同一张原图继续编辑时放回。外部关闭、删除或重排图片也不会串用。
        let key = egui::Id::new("picture_crop_draft");
        let previous = ctx.data_mut(|data| data.remove_temp::<PictureCropDraft>(key));
        let Some(idx) = self.dialogs.collab_chart_app.pic_crop_dlg else { return };
        let sheet = self.wb.sheet(self.sheet_idx);
        let Some(picture) = sheet.pictures.get(idx) else {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
            return;
        };
        let target = (self.doc_uid, self.workspace.wb_epoch, self.sheet_idx, sheet.identity, idx);
        let draft = previous
            .filter(|d| d.target == target && d.original == *picture)
            .unwrap_or_else(|| PictureCropDraft {
                target,
                original: picture.clone(),
                session: ctx.cumulative_pass_nr(),
                crop: picture.crop,
                rotation: picture.rot_deg,
            });
        let mut crop = draft.crop;
        let mut rot = draft.rotation;
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut apply = false;
        let mut reset = false;
        ui_kit::window(
            ctx,
            if en { "Crop & Rotate Picture" } else { "图片裁剪与旋转" },
            340.0,
        )
        .open(&mut open)
        .resizable(false)
        .show(ctx, |ui| ui.push_id(draft.session, |ui| {
            let rotation_label = if en { "Rotation" } else { "旋转角度" };
            dlg_section(ui, rotation_label);
            ui.horizontal(|ui| {
                ui.add(
                    ui_kit::VectorSlider::new(&mut rot, 0.0..=359.0)
                        .a11y_label(rotation_label)
                        .suffix("°")
                        .fixed_decimals(0),
                );
                if ui_kit::secondary_button(ui, "+90°").clicked() {
                    rot = (rot + 90.0).rem_euclid(360.0);
                }
            });
            dlg_section(ui, if en { "Crop Margins" } else { "四边裁剪比例" });
            let crop_rows = [
                if en { "Left" } else { "左裁剪" },
                if en { "Top" } else { "上裁剪" },
                if en { "Right" } else { "右裁剪" },
                if en { "Bottom" } else { "下裁剪" },
            ];
            for (side, label) in crop_rows.into_iter().enumerate() {
                // 导入图片可能单边已裁掉超过 45%。只限制用户调整的一边，每轴保留至少 10%。
                let opposite = (side + 2) % 4;
                let max_pct = (90.0 - crop[opposite] * 100.0).clamp(0.0, 45.0);
                let mut pct = crop[side] * 100.0;
                ui_kit::field(ui, label, |ui| {
                    if ui
                        .add(
                            ui_kit::VectorSlider::new(&mut pct, 0.0..=max_pct)
                                .a11y_label(label)
                                .suffix("%")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        crop[side] = pct / 100.0;
                    }
                });
            }
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, if en { "Reset" } else { "还原" }).clicked() {
                    reset = true;
                }
                if ui_kit::primary_button(ui, if en { "Apply" } else { "应用" }).clicked() {
                    apply = true;
                }
            });
        }));
        if !open {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
            return;
        }
        if !reset && !apply {
            ctx.data_mut(|data| {
                data.insert_temp(key, PictureCropDraft { crop, rotation: rot, ..draft });
            });
            return;
        }
        if reset {
            if self.object_edit_allowed("还原图片变换") {
                let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                if self.net.is_some() {
                    let mut after = before;
                    if let Some(p) = after.get_mut(idx) {
                        p.crop = [0.0; 4];
                        p.rot_deg = 0.0;
                    }
                    self.submit_pictures_patch_in_room(
                        "还原图片变换",
                        after,
                        Vec::new(),
                    );
                } else {
                if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(idx) {
                    p.crop = [0.0; 4];
                    p.rot_deg = 0.0;
                }
                self.pic_commit("还原图片变换", before);
                self.status = "已还原图片裁剪与旋转".into();
                }
            }
        } else if apply {
            if self.object_edit_allowed("调整图片裁剪与旋转") {
                let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                let next_rot = rot.rem_euclid(360.0);
                let next_crop = [
                    crop[0].clamp(0.0, 0.9),
                    crop[1].clamp(0.0, 0.9),
                    crop[2].clamp(0.0, 0.9),
                    crop[3].clamp(0.0, 0.9),
                ];
                let mut changed = false;
                if self.net.is_some() {
                    let mut after = before;
                    if let Some(p) = after.get_mut(idx) {
                        if (p.rot_deg - next_rot).abs() > 0.01 {
                            p.rot_deg = next_rot;
                            changed = true;
                        }
                        if p.crop != next_crop {
                            p.crop = next_crop;
                            changed = true;
                        }
                    }
                    if changed {
                        self.submit_pictures_patch_in_room(
                            "裁剪与旋转图片",
                            after,
                            Vec::new(),
                        );
                    }
                } else {
                if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(idx) {
                    if (p.rot_deg - next_rot).abs() > 0.01 {
                        p.rot_deg = next_rot;
                        changed = true;
                    }
                    if p.crop != next_crop {
                        p.crop = next_crop;
                        changed = true;
                    }
                }
                if changed {
                    self.pic_commit("裁剪与旋转图片", before);
                    self.status = "已应用图片裁剪与旋转".into();
                }
                }
            }
            open = false;
        }
        if !open {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
        }
    }

    /// 本表文本框的屏幕矩形（相对表格原点；调用方自己加 gx(0)/gy(0)）
    #[allow(dead_code)]
    pub(crate) fn tb_rect_px(&self, tb: &sheetcore::textbox::TextBox) -> (f32, f32, f32, f32) {
        let (cols, rows) = self.view_axes();
        tb.rect_px(&cols, &rows)
    }

    /// 构造默认样式的新建 WPS 矢量形状/文本框。
    pub(crate) fn tb_build_default_shape(
        kind: sheetcore::textbox::ShapeKind,
        id: u32,
        seq_no: usize,
    ) -> sheetcore::textbox::TextBox {
        let (head_arrow, tail_arrow) = kind.default_arrows();
        let (adj1, adj2) = kind.default_adjs();
        let (fill, line, line_width_pt, color, align, v_align) = if kind == sheetcore::textbox::ShapeKind::TextBox {
            (
                Some([0xFF, 0xFF, 0xFF]),
                Some([0x7F, 0x7F, 0x7F]),
                1.0,
                [0x00, 0x00, 0x00],
                0u8,
                0u8,
            )
        } else if kind.is_open_stroke() {
            (
                None,
                Some([0x2F, 0x55, 0x97]),
                1.75,
                [0x1F, 0x38, 0x64],
                1u8,
                1u8,
            )
        } else {
            (
                Some([0xDE, 0xEB, 0xF7]),
                Some([0x2F, 0x55, 0x97]),
                1.25,
                [0x1F, 0x38, 0x64],
                1u8,
                1u8,
            )
        };
        sheetcore::textbox::TextBox {
            id,
            name: format!("{} {}", kind.label(), seq_no),
            kind,
            text: String::new(),
            color,
            fill,
            line,
            line_width_pt,
            head_arrow,
            tail_arrow,
            adj1,
            adj2,
            align,
            v_align,
            ..Default::default()
        }
    }

    /// 记录最近使用的形状到形状库顶部（最多 12 项）。
    pub(crate) fn tb_record_recent(&mut self, kind: sheetcore::textbox::ShapeKind) {
        self.interaction.tb_recent_shapes.retain(|&k| k != kind);
        self.interaction.tb_recent_shapes.insert(0, kind);
        self.interaction.tb_recent_shapes.truncate(12);
    }

    /// 返回当前全部有效选中的形状索引（有序去重）。
    pub(crate) fn tb_selected_indices(&self) -> Vec<usize> {
        let len = self.wb.sheet(self.sheet_idx).textboxes.len();
        self.interaction
            .selected_shapes()
            .iter()
            .copied()
            .filter(|&i| i < len)
            .collect()
    }

    /// 混选时优先展示主对象的值，主对象不支持该属性时改用首个支持的对象。
    pub(crate) fn tb_selected_supporting(
        &self,
        supports: impl Fn(sheetcore::textbox::ShapeCapabilities) -> bool,
    ) -> Option<&sheetcore::textbox::TextBox> {
        let primary = self.shape_at_sel()?;
        if supports(primary.capabilities()) {
            return Some(primary);
        }
        let shapes = &self.wb.sheet(self.sheet_idx).textboxes;
        self.interaction.selected_shapes().iter()
            .filter_map(|&i| shapes.get(i))
            .find(|tb| supports(tb.capabilities()))
    }

    /// 单选/取消选中形状，并经由单一画布焦点入口清理冲突对象与浮层。
    pub(crate) fn tb_select_single(&mut self, idx: Option<usize>) {
        match idx {
            Some(i) => self.set_canvas_focus(crate::app_state::CanvasFocus::shape_single(i)),
            None => self.clear_canvas_focus(),
        }
        self.interaction.tb_ctx_menu = None;
        self.interaction.tb_change_picker = None;
    }

    /// Shift/Ctrl 多选切换某个形状。
    pub(crate) fn tb_toggle_multi_select(&mut self, idx: usize) {
        if self.interaction.tb_inline_edit.is_some() {
            self.tb_commit_inline_edit();
        }
        let mut cur = self.tb_selected_indices();
        if let Some(pos) = cur.iter().position(|&k| k == idx) {
            if cur.len() > 1 {
                cur.remove(pos);
                let next_primary = cur.last().copied();
                self.focus_shape_multi(next_primary, cur);
            }
        } else {
            cur.push(idx);
            self.focus_shape_multi(Some(idx), cur);
        }
        self.interaction.tb_ctx_menu = None;
        self.interaction.tb_change_picker = None;
    }

    /// 进入 WPS 风格十字拖拽绘制模式（按住左键拖出任意大小与方向，单击使用默认尺寸，Esc 取消）。
    pub(crate) fn tb_start_draw_mode(&mut self, kind: sheetcore::textbox::ShapeKind) {
        if !self.object_edit_allowed("插入形状") {
            return;
        }
        if self.interaction.tb_inline_edit.is_some() {
            self.tb_commit_inline_edit();
        }
        self.tb_record_recent(kind);
        self.interaction.tb_insert = true;
        self.interaction.tb_insert_kind = Some(kind);
        self.interaction.tb_ctx_menu = None;
        self.interaction.tb_change_picker = None;
        let lock_hint = if self.interaction.tb_lock_draw_mode {
            "（已锁定连续绘制，按 Esc 退出）"
        } else {
            "（Shift 等比/15°，Alt 吸附网格，单击用默认大小，Esc 取消）"
        };
        self.status = format!("绘制「{}」：在表格上拖出形状{}", kind.label(), lock_hint);
    }

    /// 退出十字绘制模式。
    pub(crate) fn tb_cancel_draw_mode(&mut self) {
        self.interaction.tb_insert = false;
        self.interaction.tb_insert_kind = None;
        self.interaction.tb_lock_draw_mode = false;
    }

    /// 统一提交形状列表变更到事务撤销栈（无变化时自动跳过，不留空历史）。
    pub(crate) fn tb_commit_shapes_vec(
        &mut self,
        label: &str,
        before: Vec<sheetcore::textbox::TextBox>,
        after: Vec<sheetcore::textbox::TextBox>,
        status_msg: Option<String>,
    ) -> bool {
        if before == after {
            return false;
        }
        if self.net.is_some() {
            // Revert any transient drag/slider preview back to the last host-confirmed state
            // before preparing CAS diff so host arbitration & replica echo match cleanly.
            self.wb
                .preview_sheet_textboxes_transient(self.sheet_idx, before);
            self.sanitize_canvas_focus();
            return match sheetcore::canvas_sync::CanvasObjectsPatch::prepare_textboxes(
                &self.wb,
                self.sheet_idx,
                &after,
                label,
            ) {
                Ok(patch) => match self.submit_canvas_objects_in_room(patch) {
                    Ok(_) => true,
                    Err(err) => {
                        self.set_status_warn(err);
                        false
                    }
                },
                Err(sheetcore::canvas_sync::CanvasPatchError::NoChange) => false,
                Err(err) => {
                    self.set_status_warn(err.message());
                    false
                }
            };
        }
        // 拖动和侧栏预览已经把终态放进模型。先回到改动前再写入，保存时才认得出这次变化。
        self.wb.preview_sheet_textboxes_transient(self.sheet_idx, before.clone());
        self.wb.preview_sheet_textboxes(self.sheet_idx, after.clone());
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: label.into(),
                merges: None,
                deltas: Vec::new(),
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: Some(sheetcore::undo::ShapeEdit {
                    sheet: self.sheet_idx,
                    before,
                    after,
                }),
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
        self.status = status_msg.unwrap_or_else(|| label.to_string());
        true
    }

    /// 对所有选中形状原子执行同一属性变换（单步可撤销）。
    pub(crate) fn tb_mutate_selected<F>(&mut self, label: &str, mut f: F) -> bool
    where
        F: FnMut(&mut sheetcore::textbox::TextBox),
    {
        if !self.object_edit_allowed(label) {
            return false;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return false;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        for idx in selected {
            if let Some(tb) = after.get_mut(idx) {
                f(tb);
            }
        }
        self.tb_commit_shapes_vec(label, before, after, None)
    }

    /// 新建文本框（像素矩形，相对表格原点）：写模型 + 记撤销
    pub(crate) fn tb_create(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.tb_create_kind(x, y, w, h, sheetcore::textbox::ShapeKind::TextBox);
    }

    /// 为新建/复制/粘贴形状分配不与当前表已有形状重名的唯一名称。
    fn next_unique_shape_name(
        tbs: &[sheetcore::textbox::TextBox],
        kind: sheetcore::textbox::ShapeKind,
    ) -> String {
        let label = kind.label();
        let mut seq = tbs.len().saturating_add(1).max(1);
        let mut candidate = format!("{label} {seq}");
        while tbs.iter().any(|t| t.name == candidate) {
            seq = seq.saturating_add(1);
            candidate = format!("{label} {seq}");
        }
        candidate
    }

    /// 新建指定几何类型的矢量形状或文本框（全部 52 种 WPS 形状，可撤销）
    pub(crate) fn tb_create_kind(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        kind: sheetcore::textbox::ShapeKind,
    ) {
        if !self.object_edit_allowed("插入形状") {
            return;
        }
        self.tb_record_recent(kind);
        let (cols, rows) = self.view_axes();
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let next_id = sheetcore::canvas_sync::next_stable_textbox_id(&before);
        let mut tb = Self::tb_build_default_shape(kind, next_id, before.len() + 1);
        tb.name = Self::next_unique_shape_name(&before, kind);
        let (dw, dh) = if kind.is_line_like() {
            (w.max(0.0), h.max(0.0))
        } else {
            (w.max(60.0), h.max(24.0))
        };
        tb.set_rect_px(&cols, &rows, x.max(0.0), y.max(0.0), dw, dh);
        let mut after = before.clone();
        after.push(tb);
        let idx = after.len() - 1;
        let label = format!("插入{}", kind.label());
        let hint = if kind.capabilities().uses_line_endpoints {
            "拖动端点调整方向和长度，在「绘图工具」中设置线型和箭头"
        } else {
            "拖拽手柄变形、顶部圆柄旋转、双击直接输入文字，顶栏已激活「绘图工具」"
        };
        let ok = self.tb_commit_shapes_vec(
            &label, before, after, Some(format!("已插入{}（{hint}）", kind.label())),
        );
        if self.net.is_none() {
            self.tb_select_single(Some(idx));
        } else if ok && self.interaction.selected_shape().is_some() {
            // Avoid InsertTextBox opening inline edit on an unrelated previous shape before RoomTx commits.
            self.tb_select_single(None);
        }
    }

    pub(crate) fn tb_mutate_selected_text(
        &mut self,
        label: &str,
        mut edit: impl FnMut(&mut sheetcore::textbox::TextBox),
    ) {
        self.tb_mutate_selected(label, |tb| {
            if tb.capabilities().supports_text {
                edit(tb);
            }
        });
    }

    /// 开启画布原地文字编辑（双击形状或按 F2/Enter 触发，零模态阻断）。
    pub(crate) fn tb_begin_inline_edit(&mut self, idx: usize) {
        if !self.object_edit_allowed("编辑形状文字") {
            return;
        }
        let mut tbs = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let Some(tb) = tbs.get_mut(idx) else {
            return;
        };
        if !tb.capabilities().supports_text {
            self.status = "线条对象不支持文字，可点击「设置格式」调整线型与箭头".into();
            return;
        }
        // A linked shape is edited from what it shows. The snapshot keeps that text, so the
        // commit can tell whether anything was typed.
        tb.text = tb.shown_text(&self.wb, self.sheet_idx).into_owned();
        let text = tb.text.clone();
        self.tb_select_single(Some(idx));
        self.interaction.tb_inline_edit = Some((idx, text, tbs));
    }

    /// 提交原地文字编辑并入撤销栈。
    pub(crate) fn tb_commit_inline_edit(&mut self) {
        let typed = self.has_shape_text_draft();
        let Some((idx, draft, _)) = self.interaction.tb_inline_edit.take() else {
            return;
        };
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        if let Some(tb) = after.get_mut(idx) {
            if !typed && !tb.textlink.is_empty() {
                return;
            }
            tb.text = draft;
            tb.textlink.clear();
        }
        self.tb_commit_shapes_vec("编辑形状文字", before, after, Some("已更新形状文字".into()));
    }

    /// Shape text typed on the canvas but not applied yet. The workbook, its dirty flag and
    /// its version do not show it, so anything that would drop the editor must ask here.
    pub(crate) fn has_shape_text_draft(&self) -> bool {
        self.interaction.tb_inline_edit.as_ref().is_some_and(|(idx, draft, opened)| {
            let live = self.wb.sheet(self.sheet_idx).textboxes.get(*idx);
            let linked = live.is_some_and(|tb| !tb.textlink.is_empty());
            let base = if linked { opened.get(*idx) } else { live };
            base.is_none_or(|tb| tb.text != *draft)
        })
    }

    /// 取消原地文字编辑（原地编辑不直接修改工作簿，无需回滚快照）。
    pub(crate) fn tb_cancel_inline_edit(&mut self) {
        self.interaction.tb_inline_edit = None;
    }

    /// 选中的文本框进编辑（兼容旧调用：优先校验权限并打开兼容编辑对话框）。
    pub(crate) fn tb_open_edit(&mut self, idx: usize) {
        if !self.object_edit_allowed("编辑文本框") {
            return;
        }
        if let Some(tb) = self.wb.sheet(self.sheet_idx).textboxes.get(idx)
            && tb.capabilities().supports_text
        {
            let mut draft = tb.clone();
            draft.text = tb.shown_text(&self.wb, self.sheet_idx).into_owned();
            self.dialogs.collab_chart_app.tb_dlg = Some(ObjectDraft::new(idx, draft));
        }
    }

    /// 收口右侧「设置对象格式」连续滑块修改的待提交撤销快照。
    pub(crate) fn flush_shape_studio_pending_undo(&mut self) {
        if let Some((si, lbl, before)) = self
            .dialogs
            .collab_chart_app
            .shape_studio_pending_undo
            .take()
            && si == self.sheet_idx
        {
            let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
            self.tb_commit_shapes_vec(&lbl, before, after, None);
        }
    }

    /// 切换右侧「设置对象格式」设计侧边栏。
    pub(crate) fn tb_toggle_shape_studio(&mut self) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if self.shape_at_sel().is_none() {
            self.close_non_ai_sidebar(RightSidebarSlot::ShapeStudio, CloseReason::Preempted);
            self.status = "请先选中一个形状或文本框".into();
            return;
        }
        if self.is_non_ai_sidebar_open(RightSidebarSlot::ShapeStudio) {
            self.close_non_ai_sidebar(RightSidebarSlot::ShapeStudio, CloseReason::UserDismiss);
        } else {
            self.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
        }
    }

    /// 对话框「确定」：整组前后进撤销栈
    pub(crate) fn tb_commit(&mut self, idx: usize, draft: sheetcore::textbox::TextBox) {
        if !self.object_edit_allowed("修改文本框") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        let Some(tb) = after.get_mut(idx) else {
            return;
        };
        if *tb == draft {
            return;
        }
        *tb = draft;
        self.tb_commit_shapes_vec("修改文本框", before, after, Some("文本框已更新".into()));
    }

    /// 功能区和兼容格式窗口使用相同的几何默认值，开放描边必须保留可见的轮廓。
    fn tb_change_kind(tb: &mut sheetcore::textbox::TextBox, kind: sheetcore::textbox::ShapeKind) {
        if tb.kind == kind {
            return;
        }
        let old = tb.capabilities();
        let caps = kind.capabilities();
        tb.imported_guides = None;
        tb.kind = kind;
        (tb.adj1, tb.adj2) = kind.default_adjs();
        (tb.head_arrow, tb.tail_arrow) = kind.default_arrows();
        if !caps.supports_rotation {
            tb.rot_deg = 0.0;
        }
        if !caps.supports_fill {
            tb.fill = None;
        } else if !old.supports_fill && tb.fill.is_none() {
            tb.fill = Some([0xDE, 0xEB, 0xF7]);
        }
        if !caps.supports_no_outline && tb.line.is_none() {
            tb.line = Some([0x2F, 0x55, 0x97]);
        }
    }

    /// 统一分发 WPS 形状快捷工具条 / 右键菜单 / 绘图工具页签 / 格式面板命令。
    pub(crate) fn tb_apply_quick_action(&mut self, act: crate::shape_ui::ShapeQuickAction) {
        use crate::shape_ui::ShapeQuickAction;
        match act {
            ShapeQuickAction::EditText => {
                if let Some(i) = self.interaction.selected_shape() {
                    self.tb_begin_inline_edit(i);
                }
            }
            ShapeQuickAction::OpenChangeShapePicker(pos) => {
                if let Some(i) = self.interaction.selected_shape() {
                    self.interaction.tb_change_picker = Some((i, pos));
                }
            }
            ShapeQuickAction::ChangeKind(kind) => {
                self.tb_record_recent(kind);
                self.tb_mutate_selected(&format!("更改形状为{}", kind.label()), |tb| {
                    Self::tb_change_kind(tb, kind);
                });
                self.interaction.tb_change_picker = None;
            }
            ShapeQuickAction::ApplyPreset(pidx) => {
                if let Some(p) = crate::shape_ui::WPS_SHAPE_PRESETS.get(pidx) {
                    let label = format!("套用样式「{}」", p.label_zh);
                    self.tb_mutate_selected(&label, |tb| {
                        let caps = tb.capabilities();
                        if caps.supports_fill {
                            tb.fill = p.fill;
                            tb.fill_alpha = p.fill_alpha;
                        }
                        if p.line.is_some() || caps.supports_no_outline {
                            tb.line = p.line;
                        }
                        tb.line_width_pt = p.line_width_pt;
                        if caps.supports_text {
                            tb.color = p.text_color;
                        }
                        tb.shadow = p.shadow;
                    });
                }
            }
            ShapeQuickAction::SetFill(fill) => {
                self.tb_mutate_selected("设置形状填充", |tb| {
                    if tb.capabilities().supports_fill {
                        tb.fill = fill;
                    }
                });
            }
            ShapeQuickAction::SetLine(line) => {
                self.tb_mutate_selected("设置形状轮廓", |tb| {
                    if line.is_some() || tb.capabilities().supports_no_outline {
                        tb.line = line;
                    }
                });
            }
            ShapeQuickAction::SetLineWidth(w) => {
                let w = w.clamp(0.25, 16.0);
                self.tb_mutate_selected("设置轮廓粗细", |tb| {
                    tb.line_width_pt = w;
                    if tb.line.is_none() {
                        tb.line = Some([0x2F, 0x55, 0x97]);
                    }
                });
            }
            ShapeQuickAction::SetLineDash(dash) => {
                self.tb_mutate_selected("设置轮廓虚线", |tb| {
                    tb.line_dash = dash;
                    if tb.line.is_none() {
                        tb.line = Some([0x2F, 0x55, 0x97]);
                    }
                });
            }
            ShapeQuickAction::SetArrows(head, tail) => {
                self.tb_mutate_selected("设置线条箭头", |tb| {
                    if tb.capabilities().supports_arrows {
                        tb.head_arrow = head;
                        tb.tail_arrow = tail;
                    }
                });
            }
            ShapeQuickAction::ToggleShadow => {
                self.tb_mutate_selected("切换形状阴影", |tb| {
                    tb.shadow = !tb.shadow;
                });
            }
            ShapeQuickAction::Rotate90Cw => {
                self.tb_mutate_selected("向右旋转 90°", |tb| {
                    if tb.capabilities().supports_rotation {
                        tb.rot_deg = (tb.rot_deg + 90.0).rem_euclid(360.0);
                    }
                });
            }
            ShapeQuickAction::Rotate90Ccw => {
                self.tb_mutate_selected("向左旋转 90°", |tb| {
                    if tb.capabilities().supports_rotation {
                        tb.rot_deg = (tb.rot_deg - 90.0).rem_euclid(360.0);
                    }
                });
            }
            ShapeQuickAction::FlipH => {
                self.tb_mutate_selected("水平翻转形状", |tb| {
                    tb.flip_h = !tb.flip_h;
                });
            }
            ShapeQuickAction::FlipV => {
                self.tb_mutate_selected("垂直翻转形状", |tb| {
                    tb.flip_v = !tb.flip_v;
                });
            }
            ShapeQuickAction::ResetRotation => {
                self.tb_mutate_selected("重置形状旋转", |tb| {
                    if tb.capabilities().supports_rotation {
                        tb.rot_deg = 0.0;
                        tb.flip_h = false;
                        tb.flip_v = false;
                    }
                });
            }
            ShapeQuickAction::ResetAdj => {
                self.tb_mutate_selected("恢复形状默认形态", |tb| {
                    let caps = tb.capabilities();
                    let (a1, a2) = tb.kind.default_adjs();
                    if caps.supports_adj1 {
                        tb.adj1 = a1;
                    }
                    if caps.supports_adj2 {
                        tb.adj2 = a2;
                    }
                });
            }
            ShapeQuickAction::BringToFront => self.tb_reorder_selected(0),
            ShapeQuickAction::BringForward => self.tb_reorder_selected(1),
            ShapeQuickAction::SendBackward => self.tb_reorder_selected(2),
            ShapeQuickAction::SendToBack => self.tb_reorder_selected(3),
            ShapeQuickAction::SnapToGrid => self.tb_snap_selected_to_grid(),
            ShapeQuickAction::Cut => {
                self.tb_copy_selected(true);
            }
            ShapeQuickAction::Copy => {
                self.tb_copy_selected(false);
            }
            ShapeQuickAction::Duplicate => {
                self.tb_duplicate_selected();
            }
            ShapeQuickAction::Delete => {
                self.tb_delete_selected();
            }
            ShapeQuickAction::ToggleStudio => {
                self.tb_toggle_shape_studio();
            }
            ShapeQuickAction::ResizePx(w, h) => {
                if let Some(i) = self.interaction.selected_shape() {
                    if !self.object_edit_allowed("调整形状大小") {
                        return;
                    }
                    let (cols, rows) = {
                        let sh = self.wb.sheet(self.sheet_idx);
                        (sh.cols.clone(), sh.rows.clone())
                    };
                    let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
                    let mut after = before.clone();
                    if let Some(tb) = after.get_mut(i) {
                        let (x, y, _, _) = tb.rect_px(&cols, &rows);
                        tb.set_rect_px(&cols, &rows, x, y, w, h);
                    }
                    self.tb_commit_shapes_vec("调整形状大小", before, after, None);
                }
            }
        }
    }

    /// 调整选中形状的叠放次序：`0=顶层, 1=上移一层, 2=下移一层, 3=底层`。
    pub(crate) fn tb_reorder_selected(&mut self, mode: u8) {
        let label = match mode {
            0 => "置于顶层",
            1 => "上移一层",
            2 => "下移一层",
            _ => "置于底层",
        };
        if !self.object_edit_allowed(label) {
            return;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let len = before.len();
        if len < 2 {
            return;
        }
        let mut order: Vec<(usize, sheetcore::textbox::TextBox)> =
            before.iter().cloned().enumerate().collect();
        let is_sel = |orig: usize| selected.contains(&orig);
        match mode {
            0 => {
                let mut rest = Vec::with_capacity(len);
                let mut picked = Vec::with_capacity(selected.len());
                for item in order {
                    if is_sel(item.0) {
                        picked.push(item);
                    } else {
                        rest.push(item);
                    }
                }
                rest.extend(picked);
                order = rest;
            }
            3 => {
                let mut picked = Vec::with_capacity(selected.len());
                let mut rest = Vec::with_capacity(len);
                for item in order {
                    if is_sel(item.0) {
                        picked.push(item);
                    } else {
                        rest.push(item);
                    }
                }
                picked.extend(rest);
                order = picked;
            }
            1 => {
                for i in (0..len - 1).rev() {
                    if is_sel(order[i].0) && !is_sel(order[i + 1].0) {
                        order.swap(i, i + 1);
                    }
                }
            }
            _ => {
                for i in 1..len {
                    if is_sel(order[i].0) && !is_sel(order[i - 1].0) {
                        order.swap(i, i - 1);
                    }
                }
            }
        }
        let primary_orig = self.interaction.selected_shape();
        let mut new_multi = Vec::new();
        let mut new_primary = None;
        let mut after = Vec::with_capacity(len);
        for (new_idx, (orig_idx, tb)) in order.into_iter().enumerate() {
            if is_sel(orig_idx) {
                new_multi.push(new_idx);
            }
            if primary_orig == Some(orig_idx) {
                new_primary = Some(new_idx);
            }
            after.push(tb);
        }
        if self.tb_commit_shapes_vec(label, before, after, Some(format!("已{label}")))
            && self.net.is_none()
        {
            let next_primary = new_primary.or_else(|| new_multi.last().copied());
            self.focus_shape_multi(next_primary, new_multi);
        }
    }

    /// 将选中形状的四边精确吸附到单元格网格线（与 WPS `Alt` 吸附一致）。
    pub(crate) fn tb_snap_selected_to_grid(&mut self) {
        if !self.object_edit_allowed("吸附到单元格网格") {
            return;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return;
        }
        let (cols, rows) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.cols.clone(), sh.rows.clone())
        };
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        let snap_axis = |axis: &sheetcore::layout::Axis, idx: u32, off_emu: i64, limit: u32| -> (u32, i64) {
            let off_px = sheetcore::textbox::emu_to_px(off_emu);
            let sz = axis.size(idx).max(1.0);
            if off_px >= sz * 0.5 && idx < limit {
                (idx + 1, 0)
            } else {
                (idx, 0)
            }
        };
        for idx in selected {
            if let Some(tb) = after.get_mut(idx) {
                let (fc, fdx) = snap_axis(&cols, tb.from.0, tb.from.1, 16_383);
                let (fr, fdy) = snap_axis(&rows, tb.from.2, tb.from.3, 1_048_575);
                let (mut tc, tdx) = snap_axis(&cols, tb.to.0, tb.to.1, 16_383);
                let (mut tr, tdy) = snap_axis(&rows, tb.to.2, tb.to.3, 1_048_575);
                if !tb.kind.is_line_like() {
                    if tc <= fc {
                        tc = (fc + 1).min(16_383);
                    }
                    if tr <= fr {
                        tr = (fr + 1).min(1_048_575);
                    }
                }
                tb.from = (fc, fdx, fr, fdy);
                tb.to = (tc, tdx, tr, tdy);
            }
        }
        self.tb_commit_shapes_vec("吸附到单元格网格", before, after, Some("已将形状边缘吸附到单元格网格".into()));
    }

    /// 键盘方向键微调选中形状位置（单位：未缩放表格像素）。
    pub(crate) fn tb_nudge_selected(&mut self, dx_px: f32, dy_px: f32) -> bool {
        if !self.object_edit_allowed("移动形状") {
            return false;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return false;
        }
        let (cols, rows) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.cols.clone(), sh.rows.clone())
        };
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        for idx in selected {
            if let Some(tb) = after.get_mut(idx) {
                let (x, y, w, h) = tb.rect_px(&cols, &rows);
                tb.set_rect_px(&cols, &rows, (x + dx_px).max(0.0), (y + dy_px).max(0.0), w, h);
            }
        }
        self.tb_commit_shapes_vec("微调形状位置", before, after, None)
    }

    /// WPS 多选形状对齐与均匀分布（支持 Left/Center/Right/Top/Middle/Bottom/DistH/DistV）。
    pub(crate) fn tb_align_selected(&mut self, mode: &str) {
        if !self.object_edit_allowed("对齐形状") {
            return;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return;
        }
        let (cols, rows) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.cols.clone(), sh.rows.clone())
        };
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        if selected.len() == 1 {
            // 单选时对齐到当前选中单元格区域
            let (r1, c1, r2, c2) = self.sel_rect();
            let ax0 = cols.pos(c1);
            let ay0 = rows.pos(r1);
            let ax1 = cols.pos(c2) + cols.size(c2);
            let ay1 = rows.pos(r2) + rows.size(r2);
            if let Some(tb) = after.get_mut(selected[0]) {
                let (mut x, mut y, w, h) = tb.rect_px(&cols, &rows);
                match mode {
                    "Left" => x = ax0,
                    "Center" => x = (ax0 + ax1 - w) * 0.5,
                    "Right" => x = ax1 - w,
                    "Top" => y = ay0,
                    "Middle" => y = (ay0 + ay1 - h) * 0.5,
                    "Bottom" => y = ay1 - h,
                    _ => {}
                }
                tb.set_rect_px(&cols, &rows, x.max(0.0), y.max(0.0), w, h);
            }
            self.tb_commit_shapes_vec("对齐形状", before, after, Some("已对齐形状到当前选区".into()));
            return;
        }
        let mut rects: Vec<(usize, f32, f32, f32, f32)> = selected
            .iter()
            .filter_map(|&i| after.get(i).map(|tb| {
                let (x, y, w, h) = tb.rect_px(&cols, &rows);
                (i, x, y, w, h)
            }))
            .collect();
        if rects.len() < 2 {
            return;
        }
        match mode {
            "Left" => {
                let min_x = rects.iter().map(|r| r.1).fold(f32::INFINITY, f32::min);
                for (i, _, y, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, min_x, y, w, h);
                }
            }
            "Right" => {
                let max_x = rects.iter().map(|r| r.1 + r.3).fold(f32::NEG_INFINITY, f32::max);
                for (i, _, y, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, (max_x - w).max(0.0), y, w, h);
                }
            }
            "Center" => {
                let min_x = rects.iter().map(|r| r.1).fold(f32::INFINITY, f32::min);
                let max_x = rects.iter().map(|r| r.1 + r.3).fold(f32::NEG_INFINITY, f32::max);
                let cx = (min_x + max_x) * 0.5;
                for (i, _, y, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, (cx - w * 0.5).max(0.0), y, w, h);
                }
            }
            "Top" => {
                let min_y = rects.iter().map(|r| r.2).fold(f32::INFINITY, f32::min);
                for (i, x, _, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, x, min_y, w, h);
                }
            }
            "Bottom" => {
                let max_y = rects.iter().map(|r| r.2 + r.4).fold(f32::NEG_INFINITY, f32::max);
                for (i, x, _, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, x, (max_y - h).max(0.0), w, h);
                }
            }
            "Middle" => {
                let min_y = rects.iter().map(|r| r.2).fold(f32::INFINITY, f32::min);
                let max_y = rects.iter().map(|r| r.2 + r.4).fold(f32::NEG_INFINITY, f32::max);
                let cy = (min_y + max_y) * 0.5;
                for (i, x, _, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, x, (cy - h * 0.5).max(0.0), w, h);
                }
            }
            "DistH" if rects.len() >= 3 => {
                rects.sort_by(|a, b| a.1.total_cmp(&b.1));
                let first_x = rects[0].1;
                let last_right = rects.last().map(|r| r.1 + r.3).unwrap_or(first_x);
                let sum_w: f32 = rects.iter().map(|r| r.3).sum();
                let gap = (last_right - first_x - sum_w) / (rects.len() - 1) as f32;
                let mut cur_x = first_x;
                for (i, _, y, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, cur_x.max(0.0), y, w, h);
                    cur_x += w + gap;
                }
            }
            "DistV" if rects.len() >= 3 => {
                rects.sort_by(|a, b| a.2.total_cmp(&b.2));
                let first_y = rects[0].2;
                let last_bot = rects.last().map(|r| r.2 + r.4).unwrap_or(first_y);
                let sum_h: f32 = rects.iter().map(|r| r.4).sum();
                let gap = (last_bot - first_y - sum_h) / (rects.len() - 1) as f32;
                let mut cur_y = first_y;
                for (i, x, _, w, h) in rects {
                    after[i].set_rect_px(&cols, &rows, x, cur_y.max(0.0), w, h);
                    cur_y += h + gap;
                }
            }
            _ => return,
        }
        self.tb_commit_shapes_vec("对齐与分布形状", before, after, Some("已完成形状对齐/分布".into()));
    }

    /// 克隆一份当前选中的形状（Ctrl+D / 悬浮条「复制」）。
    pub(crate) fn tb_duplicate_selected(&mut self) {
        if !self.object_edit_allowed("复制形状") {
            return;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return;
        }
        let (cols, rows) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.cols.clone(), sh.rows.clone())
        };
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        let mut next_id = sheetcore::canvas_sync::next_stable_textbox_id(&before);
        let mut new_indices = Vec::with_capacity(selected.len());
        for idx in selected {
            if let Some(orig) = before.get(idx) {
                let mut dup = orig.clone();
                dup.id = next_id;
                next_id += 1;
                dup.name = Self::next_unique_shape_name(&after, dup.kind);
                let (x, y, w, h) = dup.rect_px(&cols, &rows);
                dup.set_rect_px(&cols, &rows, x + 18.0, y + 18.0, w, h);
                after.push(dup);
                new_indices.push(after.len() - 1);
            }
        }
        if self.tb_commit_shapes_vec("复制形状", before, after, Some("已复制选中形状".into()))
            && self.net.is_none()
        {
            let primary = new_indices.last().copied();
            self.focus_shape_multi(primary, new_indices);
        }
    }

    /// 复制/剪切选中形状到对象剪贴板（支持跨表 Ctrl+C / Ctrl+X / Ctrl+V）。
    pub(crate) fn tb_copy_selected(&mut self, cut: bool) -> bool {
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return false;
        }
        let objs: Vec<sheetcore::textbox::TextBox> = {
            let tbs = &self.wb.sheet(self.sheet_idx).textboxes;
            selected.iter().filter_map(|&i| tbs.get(i).cloned()).collect()
        };
        if objs.is_empty() {
            return false;
        }
        if cut && !self.tb_delete_selected() {
            return false;
        }
        self.start_canvas_object_clip();
        self.clipboard.tb_clip_objs = objs;
        if cut {
            if self.net.is_none() {
                self.status = crate::i18n::pick("已剪切形状（Ctrl+V 可粘贴到任意工作表）", "Shape cut. Paste with Ctrl+V.").into();
            }
        } else {
            self.status = "已复制形状（Ctrl+V 可粘贴到任意工作表）".into();
        }
        true
    }

    /// A copied picture, shape or chart replaces whatever was copied inside the app before.
    pub(crate) fn start_canvas_object_clip(&mut self) {
        self.clipboard.pic_clip_obj = None;
        self.clipboard.tb_clip_objs.clear();
        self.clipboard.chart_clip_obj = None;
        self.clipboard.clip_pic = None;
        self.clear_internal_clip();
        self.clipboard.clip_seq = crate::current_os_clipboard_seq();
        self.clipboard.clip_seq_pending_sync = false;
    }

    /// Whether the last thing copied is a picture, shape or chart of this app. Shapes and charts
    /// are not on the system clipboard, which may still hold the text of an earlier copy.
    pub(crate) fn has_canvas_object_clip(&self) -> bool {
        // Handing out cells copied earlier moves the sequence number as well.
        let still_owner = self.clipboard.clipboard_owner.as_ref().is_some_and(|owner| owner.is_current());
        self.clipboard.clip.is_none()
            && (self.clipboard.chart_clip_obj.is_some()
                || !self.clipboard.tb_clip_objs.is_empty()
                || self.clipboard.pic_clip_obj.is_some())
            && (still_owner || !self.clipboard_seq_changed_now(crate::current_os_clipboard_seq()))
    }

    /// The paste command of every key, menu and button.
    pub(crate) fn paste_clipboard(&mut self, values_only: bool, text: Option<String>) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if values_only || !self.has_canvas_object_clip() || !self.paste_canvas_object() {
            self.clip_paste(values_only, text);
        }
    }

    fn paste_canvas_object(&mut self) -> bool {
        if self.paste_chart_clipboard() || self.tb_paste_clipboard() {
            return true;
        }
        let Some(mut pic) = self.clipboard.pic_clip_obj.clone() else {
            return false;
        };
        if self.object_edit_allowed("粘贴图片") {
            let dr = pic.rect.2.saturating_sub(pic.rect.0).max(2);
            let dc = pic.rect.3.saturating_sub(pic.rect.1).max(2);
            let (r, c) = self.sel;
            pic.rect = (r, c, r.saturating_add(dr), c.saturating_add(dc));
            let before = self.wb.sheet(self.sheet_idx).pictures.clone();
            pic.name = format!("图片 {}", before.len() + 1);
            let mut after = before.clone();
            after.push(pic);
            if self.net.is_some() {
                self.submit_pictures_patch_in_room("粘贴图片", after, Vec::new());
                return true;
            }
            let new_idx = after.len() - 1;
            self.wb.preview_sheet_pictures(self.sheet_idx, after);
            self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(new_idx));
            self.pic_commit("粘贴图片", before);
            self.status = "已粘贴图片（可撤销）".into();
        }
        true
    }

    /// 粘贴对象剪贴板中的形状到当前工作表（相对偏移 +18px 防完全重叠）。
    pub(crate) fn tb_paste_clipboard(&mut self) -> bool {
        if self.clipboard.tb_clip_objs.is_empty() {
            return false;
        }
        if !self.object_edit_allowed("粘贴形状") {
            return true;
        }
        let (cols, rows) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.cols.clone(), sh.rows.clone())
        };
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        let mut next_id = sheetcore::canvas_sync::next_stable_textbox_id(&before);
        let mut pasted_indices = Vec::new();
        for mut tb in self.clipboard.tb_clip_objs.clone() {
            tb.id = next_id;
            next_id += 1;
            tb.name = Self::next_unique_shape_name(&after, tb.kind);
            let (x, y, w, h) = tb.rect_px(&cols, &rows);
            tb.set_rect_px(&cols, &rows, x + 18.0, y + 18.0, w, h);
            after.push(tb);
            pasted_indices.push(after.len() - 1);
        }
        if self.tb_commit_shapes_vec("粘贴形状", before, after, Some("已粘贴形状（可撤销）".into()))
            && self.net.is_none()
        {
            let primary = pasted_indices.last().copied();
            self.focus_shape_multi(primary, pasted_indices);
        }
        true
    }

    /// 文本框拖动开始（保留表格坐标接口兼容既有无头探针与单测）。
    pub(crate) fn tb_drag_begin(
        &mut self,
        pos: egui::Pos2,
        rects: &[(usize, (f32, f32, f32, f32))],
        tbs: &[sheetcore::textbox::TextBox],
    ) -> Option<TbDrag> {
        let mk = |idx: usize, mode: u8, rect: (f32, f32, f32, f32), tb: Option<&sheetcore::textbox::TextBox>| TbDrag {
            idx,
            mode,
            start: pos,
            rect,
            before: tbs.to_vec(),
            multi_rects: Vec::new(),
            orig_rot_deg: tb.map_or(0.0, |t| t.rot_deg),
            orig_flip_h: tb.is_some_and(|t| t.flip_h),
            orig_flip_v: tb.is_some_and(|t| t.flip_v),
            ctrl_copy_idx: None,
            draw_kind: None,
            hud_text: String::new(),
            screen_space: false,
        };
        if let Some(i) = self.interaction.selected_shape() {
            if let Some((_, (x, y, w, h))) = rects.iter().find(|(k, _)| *k == i) {
                let r = Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h));
                if let Some(mode) = chart_handle_at(r, pos) {
                    if !self.object_edit_allowed("调整文本框") {
                        return None;
                    }
                    return Some(mk(i, mode, (*x, *y, x + w, y + h), tbs.get(i)));
                }
            }
        }
        if self.interaction.tb_insert {
            if !self.object_edit_allowed("插入文本框") {
                self.interaction.tb_insert = false;
                self.interaction.tb_insert_kind = None;
                return None;
            }
            let mut d = mk(usize::MAX, 5, (pos.x, pos.y, pos.x, pos.y), None);
            d.draw_kind = self.interaction.tb_insert_kind;
            return Some(d);
        }
        for (i, (x, y, w, h)) in rects.iter().rev() {
            let r = Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h));
            if r.contains(pos) {
                if !self.object_edit_allowed("移动文本框") {
                    return None;
                }
                self.tb_select_single(Some(*i));
                return Some(mk(*i, 0, (*x, *y, x + w, y + h), tbs.get(*i)));
            }
        }
        None
    }

    /// 拖动中（表格坐标兼容路径，供无头探针使用）。
    pub(crate) fn tb_drag_update(&mut self, d: &mut TbDrag, pos: egui::Pos2) {
        let dx = pos.x - d.start.x;
        let dy = pos.y - d.start.y;
        let (x0, y0, x1, y1) = if d.idx == usize::MAX || (self.interaction.tb_insert && d.mode == 5) {
            (
                d.start.x.min(pos.x),
                d.start.y.min(pos.y),
                d.start.x.max(pos.x),
                d.start.y.max(pos.y),
            )
        } else {
            let (mut x0, mut y0, mut x1, mut y1) = d.rect;
            match d.mode {
                0 => {
                    x0 += dx;
                    x1 += dx;
                    y0 += dy;
                    y1 += dy;
                }
                1 => {
                    x0 += dx;
                    y0 += dy;
                }
                2 => y0 += dy,
                3 => {
                    x1 += dx;
                    y0 += dy;
                }
                4 => x1 += dx,
                5 => {
                    x1 += dx;
                    y1 += dy;
                }
                6 => y1 += dy,
                7 => {
                    x0 += dx;
                    y1 += dy;
                }
                _ => x0 += dx,
            }
            (x0, y0, x1, y1)
        };
        if x1 - x0 < 24.0 || y1 - y0 < 16.0 {
            return;
        }
        let (cols, rows) = self.view_axes();
        let mut next = self.wb.sheet(self.sheet_idx).textboxes.clone();
        if d.idx == usize::MAX {
            let kind = d.draw_kind.unwrap_or(sheetcore::textbox::ShapeKind::TextBox);
            let next_id = sheetcore::canvas_sync::next_stable_textbox_id(&next);
            let mut tb = Self::tb_build_default_shape(kind, next_id, next.len() + 1);
            tb.name = Self::next_unique_shape_name(&next, kind);
            tb.set_rect_px(&cols, &rows, x0, y0, x1 - x0, y1 - y0);
            next.push(tb);
            let new_idx = next.len() - 1;
            d.idx = new_idx;
            self.wb.preview_sheet_textboxes_transient(self.sheet_idx, next);
            self.tb_select_single(Some(new_idx));
        } else if let Some(tb) = next.get_mut(d.idx) {
            tb.set_rect_px(&cols, &rows, x0, y0, x1 - x0, y1 - y0);
            self.wb.preview_sheet_textboxes_transient(self.sheet_idx, next);
        }
    }

    /// 松手：变化进撤销栈；清理对齐辅助线；若未开启锁定绘图模式则自动退出绘制态。
    pub(crate) fn tb_drag_end(&mut self, mut d: TbDrag) {
        self.interaction.tb_align_guides.clear();
        if d.screen_space && !self.finish_on_drag_sheet() {
            return;
        }
        if d.idx == usize::MAX {
            if let Some(last) = self.wb.sheet(self.sheet_idx).textboxes.len().checked_sub(1) {
                d.idx = last;
                if self.net.is_none() {
                    self.tb_select_single(Some(last));
                }
            }
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let was_draw_mode = d.mode == 20 || (self.interaction.tb_insert && !d.screen_space);
        if after != d.before {
            let label = match d.mode {
                0 if d.ctrl_copy_idx.is_some() => "拖动复制形状",
                0 => "移动形状",
                10 => "旋转形状",
                11 | 12 => "调整形状变形",
                13 | 14 => "调整线条端点",
                20 => "绘制形状",
                _ => "调整形状大小",
            };
            self.tb_commit_shapes_vec(
                label,
                d.before,
                after,
                Some(format!("{label}（保存后写回 Excel）")),
            );
            if self.net.is_none()
                && let Some(copy_i) = d.ctrl_copy_idx
            {
                self.tb_select_single(Some(copy_i));
            }
        }
        if was_draw_mode && !self.interaction.tb_lock_draw_mode {
            self.interaction.tb_insert = false;
            self.interaction.tb_insert_kind = None;
            if self.net.is_none()
                && !d.screen_space
                && d.idx < self.wb.sheet(self.sheet_idx).textboxes.len()
            {
                self.tb_open_edit(d.idx);
            }
        }
    }

    /// 删除指定单个文本框（兼容既有接口）。
    pub(crate) fn tb_delete(&mut self, idx: usize) {
        if !self.object_edit_allowed("删除文本框") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        if idx >= before.len() {
            return;
        }
        let mut after = before.clone();
        after.remove(idx);
        self.tb_commit_shapes_vec("删除文本框", before, after, Some("已删除文本框".into()));
        if self.net.is_none() {
            self.tb_select_single(None);
        }
    }

    /// 删除全部选中形状（支持多选批量一步撤销）。
    pub(crate) fn tb_delete_selected(&mut self) -> bool {
        if !self.object_edit_allowed("删除形状") {
            return false;
        }
        let selected = self.tb_selected_indices();
        if selected.is_empty() {
            return false;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut after = before.clone();
        for &idx in selected.iter().rev() {
            if idx < after.len() {
                after.remove(idx);
            }
        }
        let label = if selected.len() == 1 {
            "删除形状"
        } else {
            "批量删除形状"
        };
        let changed = self.tb_commit_shapes_vec(label, before, after, Some(format!("已{label}")));
        if changed && self.net.is_none() {
            self.tb_select_single(None);
        }
        changed
    }

    /// 删除「定位 → 对象」混选的全部图表、图片与形状。单机走 `TxIntent::DeleteCanvasObjects`，
    /// 协作房间提交一笔组合 `CanvasObjectsPatch`；两种方式都只占一个撤销步骤。
    pub(crate) fn delete_selected_canvas_objects(&mut self) {
        let Some((charts, pictures, shapes)) = self
            .interaction
            .canvas_focus()
            .objects()
            .map(|(c, p, s)| (c.to_vec(), p.to_vec(), s.to_vec()))
        else {
            return;
        };
        let label = crate::i18n::pick("删除对象", "Delete objects");
        if !self.object_edit_allowed(label) {
            return;
        }
        let si = self.sheet_idx;
        if self.net.is_some() {
            let prepared = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_delete_objects(
                &self.wb, si, &charts, &pictures, &shapes, label,
            );
            match prepared {
                Ok(patch) => {
                    if let Err(err) = self.submit_canvas_objects_in_room(patch) {
                        self.set_status_warn(err);
                    }
                }
                Err(err) => self.set_status_warn(err.message()),
            }
            return;
        }
        let (nc, np, ns) = (charts.len(), pictures.len(), shapes.len());
        let focus = (si, self.sel.0, self.sel.1);
        let intent = sheetcore::tx::TxIntent::DeleteCanvasObjects {
            sheet: si,
            charts,
            pictures,
            shapes,
        };
        match self.execute_local_tx(intent, Some(label.to_owned()), focus) {
            Ok(_) => {
                self.clear_canvas_focus();
                self.dialogs.collab_chart_app.pic_crop_dlg = None;
                self.dialogs.data.image_viewer = None;
                self.interaction.pic_ctx_menu = None;
                self.dialogs.collab_chart_app.tb_dlg = None;
                self.chart_studio.inline_title_modal = None;
                self.sanitize_canvas_focus();
                self.set_status_info(if crate::i18n::is_en() {
                    format!(
                        "Deleted {} object(s): {nc} chart(s), {np} picture(s), {ns} shape(s) (Ctrl+Z to restore)",
                        nc + np + ns
                    )
                } else {
                    format!(
                        "已删除 {} 个对象：图表 {nc}、图片 {np}、形状 {ns}（Ctrl+Z 可恢复）",
                        nc + np + ns
                    )
                });
            }
            Err(err) => self.set_status_warn(err.message()),
        }
    }

    /// 右侧停靠「设置对象格式」实时面板（对标 WPS 右侧对象属性面板，滑块拖动自动合并为单条撤销）。
    pub(crate) fn draw_shape_studio_sidebar(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::ShapeStudio) {
            return;
        }
        let Some(idx) = self.interaction.selected_shape() else {
            self.close_non_ai_sidebar(RightSidebarSlot::ShapeStudio, CloseReason::Preempted);
            return;
        };
        let Some(mut tb_draft) = self.wb.sheet(self.sheet_idx).textboxes.get(idx).cloned() else {
            self.close_non_ai_sidebar(RightSidebarSlot::ShapeStudio, CloseReason::Preempted);
            return;
        };
        let size_px = {
            let sh = self.wb.sheet(self.sheet_idx);
            let (_, _, w, h) = tb_draft.rect_px(&sh.cols, &sh.rows);
            (w, h)
        };
        let multi_count = self.tb_selected_indices().len();
        let shown = tb_draft.shown_text(&self.wb, self.sheet_idx).into_owned();
        let stored = std::mem::replace(&mut tb_draft.text, shown.clone());
        let out = crate::shape_ui::draw_shape_studio_panel(
            ctx,
            &mut tb_draft,
            size_px,
            &mut self.dialogs.collab_chart_app.shape_studio_tab,
            multi_count,
        );
        if tb_draft.text == shown {
            tb_draft.text = stored;
        } else {
            tb_draft.textlink.clear();
        }
        if out.close_requested {
            self.close_non_ai_sidebar(RightSidebarSlot::ShapeStudio, CloseReason::UserDismiss);
            return;
        }
        if out.changed {
            if self.object_edit_allowed("设置对象格式") {
                if self.dialogs.collab_chart_app.shape_studio_pending_undo.is_none() {
                    let snap = self.wb.sheet(self.sheet_idx).textboxes.clone();
                    self.dialogs.collab_chart_app.shape_studio_pending_undo =
                        Some((self.sheet_idx, "设置对象格式".into(), snap));
                }
                let selected = self.tb_selected_indices();
                let orig = self.wb.sheet(self.sheet_idx).textboxes.get(idx).cloned();
                let mut next = self.wb.sheet(self.sheet_idx).textboxes.clone();
                if selected.len() <= 1 {
                    if let Some(slot) = next.get_mut(idx) {
                        *slot = tb_draft;
                    }
                } else if let Some(ref o) = orig {
                    for sidx in selected {
                        if let Some(slot) = next.get_mut(sidx) {
                            if sidx == idx {
                                *slot = tb_draft.clone();
                            } else {
                                let caps = slot.capabilities();
                                if caps.supports_fill && (out.chose_fill || o.fill != tb_draft.fill)
                                {
                                    slot.fill = tb_draft.fill;
                                }
                                if caps.supports_fill && o.fill_alpha != tb_draft.fill_alpha {
                                    slot.fill_alpha = tb_draft.fill_alpha;
                                }
                                if (out.chose_line || o.line != tb_draft.line)
                                    && (tb_draft.line.is_some() || caps.supports_no_outline)
                                {
                                    slot.line = tb_draft.line;
                                }
                                if (o.line_width_pt - tb_draft.line_width_pt).abs() > 0.001 {
                                    slot.line_width_pt = tb_draft.line_width_pt;
                                }
                                if o.line_dash != tb_draft.line_dash {
                                    slot.line_dash = tb_draft.line_dash;
                                }
                                if caps.supports_arrows && o.head_arrow != tb_draft.head_arrow {
                                    slot.head_arrow = tb_draft.head_arrow;
                                }
                                if caps.supports_arrows && o.tail_arrow != tb_draft.tail_arrow {
                                    slot.tail_arrow = tb_draft.tail_arrow;
                                }
                                if o.shadow != tb_draft.shadow {
                                    slot.shadow = tb_draft.shadow;
                                }
                                if caps.supports_rotation && (o.rot_deg - tb_draft.rot_deg).abs() > 0.01 {
                                    slot.rot_deg = tb_draft.rot_deg;
                                }
                                if !caps.supports_text {
                                    continue;
                                }
                                if out.chose_text_color || o.color != tb_draft.color {
                                    slot.color = tb_draft.color;
                                }
                                if (o.size - tb_draft.size).abs() > 0.01 {
                                    slot.size = tb_draft.size;
                                }
                                if o.bold != tb_draft.bold {
                                    slot.bold = tb_draft.bold;
                                }
                                if o.italic != tb_draft.italic {
                                    slot.italic = tb_draft.italic;
                                }
                                if o.underline != tb_draft.underline {
                                    slot.underline = tb_draft.underline;
                                }
                                if o.align != tb_draft.align {
                                    slot.align = tb_draft.align;
                                }
                                if o.v_align != tb_draft.v_align {
                                    slot.v_align = tb_draft.v_align;
                                }
                                if o.wrap != tb_draft.wrap {
                                    slot.wrap = tb_draft.wrap;
                                }
                            }
                        }
                    }
                }
                self.wb.preview_sheet_textboxes_transient(self.sheet_idx, next);
            }
        }
        if out.commit_now {
            self.flush_shape_studio_pending_undo();
        }
        if let Some(act) = out.action {
            self.flush_shape_studio_pending_undo();
            self.tb_apply_quick_action(act);
        }
    }

    /// 兼容旧「设置形状与文本框」模态对话框（完整支持 52 种形状与快捷入口，可一键展开右侧格式面板）。
    pub(crate) fn tb_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialogs.collab_chart_app.tb_dlg.take() else {
            return;
        };
        let idx = dialog.index;
        let d = &mut dialog.value;
        if idx >= self.wb.sheet(self.sheet_idx).textboxes.len() {
            return;
        }
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut ok = false;
        let mut del = false;
        let mut open_studio = false;
        ui_kit::window(
            ctx,
            if en {
                "Format Shape & Text Box"
            } else {
                "设置形状与文本框"
            },
            if en { 480.0_f32 } else { 460.0_f32 },
        )
        .open(&mut open)
        .resizable(false)
        .show(ctx, |ui| {
            ui_kit::field(ui, if en { "Shape" } else { "形状" }, |ui| {
                let options = sheetcore::textbox::ShapeKind::ALL.map(|k| {
                    (k, if en { k.label_en() } else { k.label() })
                });
                let mut kind = d.kind;
                if ui_kit::combo_box(ui, "tb_dlg_shape_kind", &mut kind, &options, 220.0) {
                    Self::tb_change_kind(d, kind);
                }
            });
            let caps = d.capabilities();
            if caps.supports_text {
                ui_kit::field(ui, if en { "Text" } else { "文字" }, |ui| {
                    ui_kit::multiline_input(
                        ui, &mut d.text, 320.0, 3,
                        if en { "Multiple lines supported" } else { "可以分多行" },
                    );
                });
                ui.horizontal(|ui| {
                    ui_kit::field(ui, if en { "Size" } else { "字号" }, |ui| {
                        let mut v = d.size as f64;
                        if ui_kit::spin(ui, &mut v, 6.0, 409.0, 1.0, 64.0) {
                            d.size = v as f32;
                        }
                    });
                    ui.checkbox(&mut d.bold, if en { "Bold" } else { "粗体" });
                    ui.checkbox(&mut d.italic, if en { "Italic" } else { "斜体" });
                    ui.checkbox(&mut d.underline, if en { "Underline" } else { "下划线" });
                    ui.checkbox(&mut d.wrap, if en { "Wrap Text" } else { "自动换行" });
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(if en { "Align" } else { "水平" }).size(12.0).weak());
                    for (v, name) in if en {
                        [(0u8, "Left"), (1, "Center"), (2, "Right")]
                    } else {
                        [(0u8, "左"), (1, "中"), (2, "右")]
                    } {
                        if ui.radio(d.align == v, name).clicked() {
                            d.align = v;
                        }
                    }
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new(if en { "V-Align" } else { "垂直" }).size(12.0).weak());
                    for (v, name) in if en {
                        [(0u8, "Top"), (1, "Mid"), (2, "Bot")]
                    } else {
                        [(0u8, "顶"), (1, "中"), (2, "底")]
                    } {
                        if ui.radio(d.v_align == v, name).clicked() {
                            d.v_align = v;
                        }
                    }
                });
            }
            ui.add_space(2.0);
            let swatch_row = |ui: &mut egui::Ui, title: &str, cur: &mut Option<[u8; 3]>, allow_none: bool| {
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(if en { 84.0_f32 } else { 64.0_f32 }, 20.0),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.label(egui::RichText::new(title).size(12.0).weak());
                        },
                    );
                    if allow_none && ui.radio(cur.is_none(), if en { "None" } else { "无" }).clicked() {
                        *cur = None;
                    }
                    for c in [
                        [0x00, 0x00, 0x00],
                        [0xFF, 0xFF, 0xFF],
                        [0xFF, 0xF2, 0xCC],
                        [0xDE, 0xEB, 0xF7],
                        [0x44, 0x72, 0xC4],
                        [0x70, 0xAD, 0x47],
                        [0xED, 0x7D, 0x31],
                        [0xC0, 0x00, 0x00],
                    ] {
                        let (r, resp) = ui
                            .allocate_exact_size(egui::Vec2::splat(18.0), egui::Sense::click());
                        ui.painter().rect_filled(
                            r.shrink(1.0),
                            2.0,
                            egui::Color32::from_rgb(c[0], c[1], c[2]),
                        );
                        ui.painter().rect_stroke(
                            r,
                            2.0,
                            egui::Stroke::new(1.0_f32, theme::palette().card_border),
                            egui::StrokeKind::Inside,
                        );
                        if *cur == Some(c) {
                            ui.painter().rect_stroke(
                                r.expand(1.0),
                                2.0,
                                egui::Stroke::new(2.0_f32, theme::palette().accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if resp.clicked() {
                            *cur = Some(c);
                        }
                    }
                });
            };
            if caps.supports_fill {
                swatch_row(ui, if en { "Fill" } else { "填充" }, &mut d.fill, true);
            }
            swatch_row(ui, if en { "Border" } else { "边框" }, &mut d.line, caps.supports_no_outline);
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(
                    ui,
                    if en { "Advanced Panel…" } else { "更多格式面板…" },
                )
                .clicked()
                {
                    open_studio = true;
                }
                if ui_kit::secondary_button(ui, if en { "Delete" } else { "删除" }).clicked() {
                    del = true;
                }
                if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" }).clicked() {
                    open = false;
                }
                if ui_kit::primary_button(ui, if en { "OK" } else { "确定" }).clicked() {
                    ok = true;
                }
            });
        });
        if del {
            self.tb_delete(idx);
            self.dialogs.collab_chart_app.tb_dlg = None;
            return;
        }
        if open_studio || ok {
            let live = &self.wb.sheet(self.sheet_idx).textboxes[idx];
            let Some(next) = dialog.merged(live) else {
                self.set_status_warn(crate::i18n::pick(
                    "该形状的同一属性已变更，已保留草稿。请取消后重开并核对。",
                    "This shape changed. Your draft was kept. Cancel and reopen to review.",
                ));
                self.dialogs.collab_chart_app.tb_dlg = Some(dialog);
                return;
            };
            if &next != live {
                self.tb_commit(idx, next);
            }
            if open_studio {
                self.tb_select_single(Some(idx));
                self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ShapeStudio);
            }
        } else if open {
            self.dialogs.collab_chart_app.tb_dlg = Some(dialog);
        }
    }
}

#[cfg(test)]
mod drag_drop_image_tests {
    use super::*;

    fn write_test_image(
        path: &std::path::Path,
        w: u32,
        h: u32,
        rgb: [u8; 3],
        format: image::ImageFormat,
    ) {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            w,
            h,
            image::Rgb(rgb),
        ));
        let mut cur = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cur, format).unwrap();
        std::fs::write(path, cur.into_inner()).unwrap();
    }

    fn picture_px_bounds(sh: &sheetcore::Sheet, pic: &sheetcore::pic::Picture) -> (f32, f32, f32, f32) {
        let (r1, c1, r2, c2) = pic.rect;
        let x0 = sh.cols.pos(c1) + pic.off[0] as f32 / 9525.0;
        let y0 = sh.rows.pos(r1) + pic.off[1] as f32 / 9525.0;
        let x1 = sh.cols.pos(c2) + pic.off[2] as f32 / 9525.0;
        let y1 = sh.rows.pos(r2) + pic.off[3] as f32 / 9525.0;
        (x0, y0, x1, y1)
    }

    fn run_app_frame(
        app: &mut SheetApp,
        ctx: &egui::Context,
        mut raw: egui::RawInput,
    ) -> egui::FullOutput {
        if raw.screen_rect.is_none() {
            raw.screen_rect = Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            ));
        }
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
    }

    fn cell_center_in_hit(app: &SheetApp, r: u32, c: u32) -> egui::Pos2 {
        let snap = app.interaction.last_grid_hit.as_ref().expect("grid hit snapshot should exist");
        let sh = app.wb.sheet(app.sheet_idx);
        let x = snap.body.x + (sh.cols.pos(c) + sh.cols.size(c) * 0.5) * snap.zoom - snap.scroll.x;
        let y = snap.body.y + (sh.rows.pos(r) + sh.rows.size(r) * 0.5) * snap.zoom - snap.scroll.y;
        egui::pos2(x, y)
    }

    fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                _ => {}
            }
        }
    }

    fn crop_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0))),
                events,
                ..Default::default()
            },
            |ctx| app.pic_crop_dialog(ctx),
        )
    }

    fn crop_control(
        app: &mut SheetApp, ctx: &egui::Context, role: egui::accesskit::Role, label: &str,
    ) -> (egui::Pos2, Option<f64>) {
        let _ = crop_frame(app, ctx, vec![]);
        let out = crop_frame(app, ctx, vec![]);
        let tree = out.platform_output.accesskit_update.unwrap();
        let node = tree.nodes.iter().map(|(_, n)| n)
            .find(|n| n.role() == role && n.label() == Some(label))
            .unwrap_or_else(|| panic!("裁剪窗口中未找到 {role:?} {label}"));
        let b = node.bounds().unwrap();
        let pos = egui::pos2((b.x0 + b.x1) as f32 * 0.5, (b.y0 + b.y1) as f32 * 0.5);
        (pos, node.numeric_value())
    }

    fn click_crop_control(
        app: &mut SheetApp, ctx: &egui::Context, role: egui::accesskit::Role, label: &str,
    ) {
        let (pos, _) = crop_control(app, ctx, role, label);
        for pressed in [true, false] {
            let _ = crop_frame(app, ctx, vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        let _ = crop_frame(app, ctx, vec![]);
    }

    #[test]
    fn picture_crop_dialog_keeps_slider_and_rotation_until_apply_and_undo() {
        use egui::accesskit::Role;
        let env = crate::test_env::TestEnv::new("picture-crop-apply");
        let path = env.path("sample.png");
        write_test_image(&path, 36, 24, [20, 50, 130], image::ImageFormat::Png);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        ctx.enable_accesskit();
        app.insert_picture_file(&path);
        let original = app.wb.sheet(0).pictures[0].clone();
        let history = app.undo.depth();
        let tr = crate::i18n::pick;
        app.dialogs.collab_chart_app.pic_crop_dlg = Some(0);
        click_crop_control(&mut app, &ctx, Role::Slider, tr("左裁剪", "Left"));
        click_crop_control(&mut app, &ctx, Role::Button, "+90°");
        let (_, percent) = crop_control(&mut app, &ctx, Role::Slider, tr("左裁剪", "Left"));
        let percent = percent.unwrap() as f32;
        assert!((22.0..=23.0).contains(&percent), "轨道中点应接近 22.5%，实际 {percent}");
        assert_eq!(app.wb.sheet(0).pictures[0], original);
        assert_eq!(app.undo.depth(), history, "未应用时不创建撤销记录");
        click_crop_control(&mut app, &ctx, Role::Button, tr("应用", "Apply"));
        assert!(app.dialogs.collab_chart_app.pic_crop_dlg.is_none());
        let result = app.wb.sheet(0).pictures[0].clone();
        assert_eq!(result.rot_deg, 90.0);
        assert_eq!(result.crop, [percent / 100.0, 0.0, 0.0, 0.0]);
        assert_eq!(app.undo.depth(), (history.0 + 1, 0));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).pictures[0], original);
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.sheet(0).pictures[0], result);
    }

    #[test]
    fn picture_crop_dialog_preserves_imported_edges_and_limits_opposite_edits() {
        use egui::accesskit::Role;
        let _env = crate::test_env::TestEnv::new("picture-crop-imported");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        ctx.enable_accesskit();
        let (_, original) = sheetcore::pic::parse_pic_transform(r#"<a:srcRect l="70000" t="75000"/>"#);
        app.wb.preview_sheet_pictures(0, vec![sheetcore::pic::Picture {
            crop: original,
            ..Default::default()
        }]);
        let tr = crate::i18n::pick;
        app.dialogs.collab_chart_app.pic_crop_dlg = Some(0);
        click_crop_control(&mut app, &ctx, Role::Button, "+90°");
        click_crop_control(&mut app, &ctx, Role::Button, tr("应用", "Apply"));
        let rotated = app.wb.sheet(0).pictures[0].clone();
        assert_eq!(rotated.crop, original);
        assert_eq!(rotated.rot_deg, 90.0);

        app.dialogs.collab_chart_app.pic_crop_dlg = Some(0);
        click_crop_control(&mut app, &ctx, Role::Slider, tr("右裁剪", "Right"));
        click_crop_control(&mut app, &ctx, Role::Slider, tr("下裁剪", "Bottom"));
        click_crop_control(&mut app, &ctx, Role::Button, tr("应用", "Apply"));
        let crop = app.wb.sheet(0).pictures[0].crop;
        assert_eq!(&crop[..2], &original[..2]);
        for axis in 0..2 {
            assert!(crop[axis + 2] > 0.0);
            assert!(crop[axis] + crop[axis + 2] <= 0.900001);
        }
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).pictures[0], rotated);
    }

    #[test]
    fn picture_crop_dialog_discards_cancelled_reset_and_stale_target_drafts() {
        use egui::accesskit::Role;
        let _env = crate::test_env::TestEnv::new("picture-crop-lifetime");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        ctx.enable_accesskit();
        let picture = sheetcore::pic::Picture::default();
        app.wb.preview_sheet_pictures(0, vec![picture.clone(), picture.clone()]);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        let other = app.wb.sheets.len() - 1;
        app.wb.preview_sheet_pictures(other, vec![picture.clone()]);
        let history = app.undo.depth();
        let tr = crate::i18n::pick;
        let rotate = |app: &mut SheetApp| click_crop_control(app, &ctx, Role::Button, "+90°");
        let angle = |app: &mut SheetApp| {
            crop_control(app, &ctx, Role::Slider, tr("旋转角度", "Rotation")).1.unwrap()
        };

        app.dialogs.collab_chart_app.pic_crop_dlg = Some(0);
        rotate(&mut app);
        assert_eq!(angle(&mut app), 90.0);
        click_crop_control(&mut app, &ctx, Role::Button, tr("关闭", "Close"));
        assert!(app.dialogs.collab_chart_app.pic_crop_dlg.is_none());
        app.dialogs.collab_chart_app.pic_crop_dlg = Some(0);
        assert_eq!(angle(&mut app), 0.0);
        rotate(&mut app);
        click_crop_control(&mut app, &ctx, Role::Button, tr("还原", "Reset"));
        assert_eq!(angle(&mut app), 0.0, "原图本来就是零值也要清掉草稿");

        rotate(&mut app);
        app.dialogs.collab_chart_app.pic_crop_dlg = Some(1);
        assert_eq!(angle(&mut app), 0.0, "外观相同的另一张图不能复用草稿");
        rotate(&mut app);
        app.doc_uid += 1;
        assert_eq!(angle(&mut app), 0.0);
        rotate(&mut app);
        app.workspace.wb_epoch += 1;
        assert_eq!(angle(&mut app), 0.0);
        app.dialogs.collab_chart_app.pic_crop_dlg = Some(0);
        rotate(&mut app);
        app.sheet_idx = other;
        assert_eq!(angle(&mut app), 0.0);
        rotate(&mut app);
        app.wb.preview_sheet_pictures(other, vec![sheetcore::pic::Picture { rot_deg: 30.0, ..picture }]);
        assert_eq!(angle(&mut app), 30.0, "协作更新同一张图后要显示新原值");
        rotate(&mut app);
        app.doc.collab.room_lost = true;
        click_crop_control(&mut app, &ctx, Role::Button, tr("应用", "Apply"));
        assert_eq!(app.wb.sheet(other).pictures[0].rot_deg, 30.0);
        assert_eq!(app.undo.depth(), history, "取消、无变化、切换和拒写不得创建撤销记录");
    }

    #[test]
    fn drag_drop_single_image_hits_exact_cell_preserves_aspect_and_roundtrips_xlsx() {
        let env = crate::test_env::TestEnv::new("drop-img-single");
        let img_path = env.path("VLY224115A.jpg");
        write_test_image(&img_path, 1200, 600, [40, 120, 200], image::ImageFormat::Jpeg);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (0, 0);
        app.sel_end = (0, 0);

        // Prime last_grid_hit via a normal frame
        let _ = run_app_frame(&mut app, &ctx, egui::RawInput::default());
        let drop_pt = cell_center_in_hit(&app, 3, 2); // C4

        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::PointerMoved(drop_pt));
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(img_path.clone()),
            ..Default::default()
        });
        let _ = run_app_frame(&mut app, &ctx, raw);

        assert!(!app.status.contains("无法作为工作簿打开"), "{}", app.status);
        assert_eq!(app.sel, (3, 2), "drop should focus target cell C4");
        assert_eq!(app.interaction.selected_picture(), Some(0));
        let sh = app.wb.sheet(0);
        assert_eq!(sh.pictures.len(), 1);
        let pic = &sh.pictures[0];
        assert_eq!(pic.name, "VLY224115A");
        assert_eq!((pic.rect.0, pic.rect.1), (3, 2));
        let (x0, y0, x1, y1) = picture_px_bounds(sh, pic);
        let w = x1 - x0;
        let h = y1 - y0;
        assert!((w - 320.0).abs() <= 1.0, "expected bounded width ~320, got {w}");
        assert!((h - 160.0).abs() <= 1.0, "expected 2:1 height ~160, got {h}");

        // Save and reload XLSX roundtrip
        let xlsx = env.path("with_dropped_photo.xlsx");
        sheetcore::xlsx::save_atomic(&xlsx, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&xlsx).unwrap();
        assert_eq!(reloaded.sheet(0).pictures.len(), 1);
        let rpic = &reloaded.sheet(0).pictures[0];
        assert_eq!((rpic.rect.0, rpic.rect.1), (3, 2));

        // Undo & Redo
        app.do_undo(false);
        assert!(app.wb.sheet(0).pictures.is_empty());
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    }

    #[test]
    fn drag_drop_image_into_enlarged_photo_slot_fits_proportionally_inside_cell() {
        let env = crate::test_env::TestEnv::new("drop-img-slot");
        let img_path = env.path("fabric.png");
        write_test_image(&img_path, 800, 400, [210, 80, 60], image::ImageFormat::Png);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheet_mut(0).cols.set(1, 160.0);
        app.wb.sheet_mut(0).rows.set(1, 120.0);
        app.sel = (1, 1);

        let mut raw = egui::RawInput::default();
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(img_path),
            ..Default::default()
        });
        let _ = ctx.run(raw, |ctx| app.open_dropped_workbooks(ctx));

        let sh = app.wb.sheet(0);
        assert_eq!(sh.pictures.len(), 1);
        let pic = &sh.pictures[0];
        assert_eq!(pic.rect, (1, 1, 1, 1), "enlarged slot picture should stay inside B2");
        let (x0, y0, x1, y1) = picture_px_bounds(sh, pic);
        let slot_x0 = sh.cols.pos(1);
        let slot_y0 = sh.rows.pos(1);
        assert!(x0 >= slot_x0 && x1 <= slot_x0 + 160.0);
        assert!(y0 >= slot_y0 && y1 <= slot_y0 + 120.0);
        let w = x1 - x0;
        let h = y1 - y0;
        assert!((w - 156.0).abs() <= 1.0, "expected ~156px width, got {w}");
        assert!((h - 78.0).abs() <= 1.0, "expected ~78px height (2:1), got {h}");
    }

    #[test]
    fn drag_drop_webp_and_misnamed_webp_as_jpg_transcode_to_valid_png() {
        let env = crate::test_env::TestEnv::new("drop-img-webp");
        let webp_path = env.path("real.webp");
        let fake_jpg = env.path("from_wechat.jpg");
        write_test_image(&webp_path, 200, 100, [10, 180, 90], image::ImageFormat::WebP);
        write_test_image(&fake_jpg, 100, 200, [180, 10, 90], image::ImageFormat::WebP);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (1, 0);

        let mut raw = egui::RawInput::default();
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(webp_path),
            ..Default::default()
        });
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(fake_jpg),
            ..Default::default()
        });
        let _ = ctx.run(raw, |ctx| app.open_dropped_workbooks(ctx));

        let sh = app.wb.sheet(0);
        assert_eq!(sh.pictures.len(), 2, "status={}", app.status);
        for pic in &sh.pictures {
            assert_eq!(pic.ext, "png");
            let bytes = pic.data.as_ref().expect("in-memory transcoded PNG bytes");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        }
    }

    #[test]
    fn drag_drop_multiple_images_stack_cleanly_in_single_undo_step() {
        let env = crate::test_env::TestEnv::new("drop-img-multi");
        let p1 = env.path("p1.png");
        let p2 = env.path("p2.png");
        let p3 = env.path("p3.png");
        write_test_image(&p1, 160, 80, [255, 0, 0], image::ImageFormat::Png);
        write_test_image(&p2, 160, 80, [0, 255, 0], image::ImageFormat::Png);
        write_test_image(&p3, 160, 80, [0, 0, 255], image::ImageFormat::Png);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (1, 1);

        let mut raw = egui::RawInput::default();
        for p in [&p1, &p2, &p3] {
            raw.dropped_files.push(egui::DroppedFile {
                path: Some(p.clone()),
                ..Default::default()
            });
        }
        let _ = ctx.run(raw, |ctx| app.open_dropped_workbooks(ctx));

        let sh = app.wb.sheet(0);
        assert_eq!(sh.pictures.len(), 3);
        let b0 = picture_px_bounds(sh, &sh.pictures[0]);
        let b1 = picture_px_bounds(sh, &sh.pictures[1]);
        let b2 = picture_px_bounds(sh, &sh.pictures[2]);
        assert!(b1.1 > b0.3, "second image must start below first: {b0:?} vs {b1:?}");
        assert!(b2.1 > b1.3, "third image must start below second: {b1:?} vs {b2:?}");

        // Single undo removes all 3; single redo restores all 3
        app.do_undo(false);
        assert!(app.wb.sheet(0).pictures.is_empty());
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).pictures.len(), 3);

        // Multi-drop onto enlarged photo slots skips hidden rows cleanly
        let mut app2 = SheetApp::new_with_context(&ctx, None);
        app2.workspace.show_start = false;
        app2.workspace.has_open_workbook = true;
        app2.wb.sheet_mut(0).cols.set(0, 120.0);
        app2.wb.sheet_mut(0).rows.set(1, 90.0);
        app2.wb.sheet_mut(0).rows.set(2, 0.0); // hidden row 3
        app2.wb.sheet_mut(0).rows.set(3, 90.0);
        app2.sel = (1, 0);
        let mut raw2 = egui::RawInput::default();
        for p in [&p1, &p2] {
            raw2.dropped_files.push(egui::DroppedFile {
                path: Some(p.clone()),
                ..Default::default()
            });
        }
        let _ = ctx.run(raw2, |ctx| app2.open_dropped_workbooks(ctx));
        assert_eq!(app2.wb.sheet(0).pictures.len(), 2);
        assert_eq!(app2.wb.sheet(0).pictures[0].rect, (1, 0, 1, 0));
        assert_eq!(app2.wb.sheet(0).pictures[1].rect, (3, 0, 3, 0));
    }

    #[test]
    fn drag_drop_with_shift_embeds_dispimg_cell_images_and_undoes_cleanly() {
        let env = crate::test_env::TestEnv::new("drop-img-shift-embed");
        let p1 = env.path("a.png");
        let p2 = env.path("b.jpg");
        write_test_image(&p1, 40, 30, [200, 40, 40], image::ImageFormat::Png);
        write_test_image(&p2, 30, 40, [40, 200, 40], image::ImageFormat::Jpeg);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (1, 1); // B2

        let mut raw = egui::RawInput::default();
        raw.modifiers.shift = true;
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(p1),
            ..Default::default()
        });
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(p2),
            ..Default::default()
        });
        let _ = ctx.run(raw, |ctx| app.open_dropped_workbooks(ctx));

        assert!(app.wb.sheet(0).pictures.is_empty());
        assert_eq!(app.wb.cell_images.len(), 2);
        assert!(
            app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref().unwrap().contains("DISPIMG")
        );
        assert!(
            app.wb.sheet(0).get(2, 1).unwrap().formula.as_deref().unwrap().contains("DISPIMG")
        );

        app.do_undo(false);
        app.do_undo(false);
        assert!(app.wb.sheet(0).get(1, 1).is_none());
        assert!(app.wb.sheet(0).get(2, 1).is_none());
        assert!(app.wb.cell_images.is_empty());
    }

    #[test]
    fn floating_picture_embed_in_cell_and_fit_to_cell_single_undo_and_disk_backed() {
        let env = crate::test_env::TestEnv::new("pic-embed-fit");
        let p1 = env.path("swatch.png");
        write_test_image(&p1, 400, 200, [50, 90, 220], image::ImageFormat::Png);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (1, 1); // B2
        app.insert_picture_file(&p1);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);

        // Save and reload so picture is disk-backed (pic.data == None)
        let saved = env.path("disk_backed.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&saved).unwrap();
        app.wb.path = Some(saved.clone());
        assert!(app.wb.sheet(0).pictures[0].data.is_none());

        // Resize B2 and fit-to-cell
        app.wb.sheet_mut(0).cols.set(1, 150.0);
        app.wb.sheet_mut(0).rows.set(1, 100.0);
        app.pic_fit_to_cell(0);
        assert_eq!(app.wb.sheet(0).pictures[0].rect, (1, 1, 1, 1));
        app.do_undo(false);
        assert_ne!(app.wb.sheet(0).pictures[0].rect, (1, 1, 1, 1));

        // Convert disk-backed floating picture into embedded DISPIMG cell image in one undo step
        app.pic_embed_in_cell(0);
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert_eq!(app.wb.cell_images.len(), 1);
        assert!(
            app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref().unwrap().contains("DISPIMG")
        );

        // Single undo restores floating picture AND clears cell + cell_images asset
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        assert!(app.wb.sheet(0).get(1, 1).is_none());
        assert!(app.wb.cell_images.is_empty());

        // Single redo re-embeds it cleanly
        app.do_undo(true);
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert_eq!(app.wb.cell_images.len(), 1);
        assert!(
            app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref().unwrap().contains("DISPIMG")
        );
    }

    #[test]
    fn drag_drop_image_on_start_screen_opens_blank_workbook_and_inserts() {
        let env = crate::test_env::TestEnv::new("drop-img-start");
        let p1 = env.path("start.jpg");
        write_test_image(&p1, 200, 150, [100, 150, 50], image::ImageFormat::Jpeg);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = true;
        app.workspace.has_open_workbook = false;

        let mut raw = egui::RawInput::default();
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(p1),
            ..Default::default()
        });
        let _ = ctx.run(raw, |ctx| app.open_dropped_workbooks(ctx));

        assert!(app.workspace.has_open_workbook);
        assert!(!app.workspace.show_start);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        assert_eq!((app.wb.sheet(0).pictures[0].rect.0, app.wb.sheet(0).pictures[0].rect.1), (0, 0));
    }

    #[test]
    fn drag_drop_image_hover_overlay_renders_target_cell_and_shift_hint() {
        let env = crate::test_env::TestEnv::new("drop-img-hover");
        let p1 = env.path("hover.jpg");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // First frame initializes last_grid_hit
        let _ = run_app_frame(&mut app, &ctx, egui::RawInput::default());
        let b2_pt = cell_center_in_hit(&app, 1, 1);

        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::PointerMoved(b2_pt));
        raw.hovered_files.push(egui::HoveredFile {
            path: Some(p1.clone()),
            mime: String::new(),
        });
        let out = run_app_frame(&mut app, &ctx, raw);
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("松手插入图片到 B2"), "{joined}");
        assert!(joined.contains("按住 Shift 嵌入单元格"), "{joined}");

        // Now with Shift held
        let mut raw_shift = egui::RawInput::default();
        raw_shift.modifiers.shift = true;
        raw_shift.events.push(egui::Event::PointerMoved(b2_pt));
        raw_shift.hovered_files.push(egui::HoveredFile {
            path: Some(p1),
            mime: String::new(),
        });
        let out_shift = run_app_frame(&mut app, &ctx, raw_shift);
        let mut shift_texts = Vec::new();
        for cs in &out_shift.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut shift_texts);
        }
        let joined_shift = shift_texts.join("\n");
        assert!(joined_shift.contains("松手将图片嵌入单元格 B2"), "{joined_shift}");
        assert!(joined_shift.contains("松开 Shift 改为浮动图片"), "{joined_shift}");
    }

    #[test]
    fn drag_drop_image_preserves_batch_while_invalid_dv_draft_active() {
        let env = crate::test_env::TestEnv::new("drop-img-dv-guard");
        let p1 = env.path("waiting.png");
        write_test_image(&p1, 100, 100, [80, 80, 200], image::ImageFormat::Png);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: sheetcore::dv::DvKind::Whole,
            f1: "1".into(),
            f2: "10".into(),
            ..Default::default()
        });
        app.sel = (0, 0);
        app.begin_edit(Some("abc".into()));

        let mut raw = egui::RawInput::default();
        raw.dropped_files.push(egui::DroppedFile {
            path: Some(p1),
            ..Default::default()
        });
        let _ = ctx.run(raw, |ctx| app.open_dropped_workbooks(ctx));
        assert!(app.workspace.drop_waits_for_edit);
        assert_eq!(app.workspace.dropped_images.len(), 1);
        assert!(app.wb.sheet(0).pictures.is_empty());

        app.editing.as_mut().unwrap().buf = "5".into();
        assert!(app.commit_edit(None));
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.open_dropped_workbooks(ctx));
        assert!(app.workspace.dropped_images.is_empty());
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    }

    #[test]
    fn drag_drop_corrupt_image_and_non_image_report_clear_errors() {
        let env = crate::test_env::TestEnv::new("drop-img-errors");
        let bad_jpg = env.path("broken.jpg");
        let txt = env.path("readme.txt");
        std::fs::write(&bad_jpg, b"not a real jpeg").unwrap();
        std::fs::write(&txt, b"hello").unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        let mut raw_bad = egui::RawInput::default();
        raw_bad.dropped_files.push(egui::DroppedFile {
            path: Some(bad_jpg),
            ..Default::default()
        });
        let _ = ctx.run(raw_bad, |ctx| app.open_dropped_workbooks(ctx));
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert!(!app.status.contains("无法作为工作簿打开"), "{}", app.status);

        let mut raw_txt = egui::RawInput::default();
        raw_txt.dropped_files.push(egui::DroppedFile {
            path: Some(txt),
            ..Default::default()
        });
        let _ = ctx.run(raw_txt, |ctx| app.open_dropped_workbooks(ctx));
        assert!(app.status.contains("无法作为工作簿打开"), "{}", app.status);
    }

    #[test]
    fn shape_ribbon_capabilities_gate_all_variants_and_mixed_selection() {
        use sheetcore::textbox::{ShapeArrowEnd, ShapeKind};

        let _env = crate::test_env::TestEnv::new("shape-ribbon-capabilities");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // 对照 XML 控件 ID 核对全部变体，含大括号、折线等能力组合。
        for kind in ShapeKind::ALL {
            app.ribbon_action(&format!("InsertShape:{}", kind.tag()), &ctx);
            let caps = kind.capabilities();
            for (id, expected) in [
                ("DrawShapeFillMenu", caps.supports_fill),
                ("DrawEditText", caps.supports_text),
                ("EditTextBox", caps.supports_text),
                ("DrawTextColorMenu", caps.supports_text),
                ("DrawTextBold", caps.supports_text),
                ("DrawTextItalic", caps.supports_text),
                ("DrawTextUnderline", caps.supports_text),
                ("DrawTextWrap", caps.supports_text),
                ("DrawTextSizeUp", caps.supports_text),
                ("DrawTextSizeDown", caps.supports_text),
                ("DrawAlignHMenu", caps.supports_text),
                ("DrawAlignVMenu", caps.supports_text),
                ("DrawRotCw", caps.supports_rotation),
                ("DrawRotCcw", caps.supports_rotation),
                ("DrawRotReset", caps.supports_rotation),
                ("DrawRotFlipH", true),
                ("DrawRotFlipV", true),
                ("DrawArrowBoth", caps.supports_arrows),
                ("DrawArrowNone", caps.supports_arrows),
                ("DrawResetAdj", caps.supports_adj1 || caps.supports_adj2),
                ("DrawShapeOutlineMenu", true),
            ] {
                assert_eq!(app.ctl_state(id).enabled, expected, "{kind:?}: {id}");
            }
        }

        let index = |kind| ShapeKind::ALL.iter().position(|&k| k == kind).unwrap();
        let line = index(ShapeKind::ArrowLine);
        let rect = index(ShapeKind::Rect);
        app.tb_select_single(Some(line));
        app.ribbon_action("DrawFlipH", &ctx);
        assert!(app.wb.sheet(0).textboxes[line].flip_h);
        let before = app.wb.sheet(0).textboxes.clone();
        let undo = app.undo.top_undo_id();
        for action in [
            "ShapeOutline:None", "ShapeFill:112233", "DrawRotateCw", "DrawRotateCcw",
            "DrawResetRot", "DrawEditText", "EditTextBox", "DrawTextBold", "DrawTextItalic",
            "DrawTextUnderline", "DrawTextWrap", "DrawTextSizeUp", "DrawTextSizeDown",
            "ShapeTextColor:ABCDEF", "DrawTextAlign:2", "DrawTextVAlign:2",
        ] {
            app.ribbon_action(action, &ctx);
            assert_eq!(app.undo.top_undo_id(), undo, "{action}");
        }
        assert!(app.interaction.tb_inline_edit.is_none());
        assert!(app.dialogs.collab_chart_app.tb_dlg.is_none());
        app.tb_select_single(Some(rect));
        app.ribbon_action("ShapeArrows:oval:triangle", &ctx);
        assert_eq!(app.undo.top_undo_id(), undo);
        assert_eq!(app.wb.sheet(0).textboxes, before);

        // 主选为线条时，批量样式仍能处理矩形，且不能给线条写入隐藏属性。
        app.focus_shape_multi(Some(line), vec![line, rect]);
        assert!(!app.ctl_state("DrawEditText").enabled);
        for id in ["DrawShapeFillMenu", "DrawTextBold", "DrawRotCw", "DrawArrowBoth"] {
            assert!(app.ctl_state(id).enabled, "{id}");
        }
        for action in ["ShapeFill:112233", "ShapeOutline:None", "DrawTextBold", "DrawRotateCw"] {
            app.ribbon_action(action, &ctx);
        }
        let shapes = &app.wb.sheet(0).textboxes;
        assert_eq!(shapes[line], before[line]);
        assert_eq!(shapes[rect].fill, Some([0x11, 0x22, 0x33]));
        assert_eq!(shapes[rect].line, None);
        assert!(shapes[rect].bold);
        assert_eq!(shapes[rect].rot_deg, 90.0);
        let before_arrows = shapes.clone();
        app.focus_shape_multi(Some(rect), vec![line, rect]);
        assert!(app.ctl_state("DrawArrowBoth").enabled);
        app.ribbon_action("ShapeArrows:oval:triangle", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes[line].head_arrow, ShapeArrowEnd::Oval);
        assert_eq!(app.wb.sheet(0).textboxes[rect], before_arrows[rect]);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).textboxes, before_arrows);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).textboxes[line].head_arrow, ShapeArrowEnd::Oval);

        // 旧格式窗口和功能区共用的类型变更不能在换回原类型时复活导入参数。
        let brace = SheetApp::tb_build_default_shape(ShapeKind::LeftBrace, 2, 1);
        let xml = sheetcore::textbox::new_drawing_xml(&[brace]).replace(
            "<a:avLst/>",
            r#"<a:avLst><a:gd name="adj3" fmla="val 12500"/></a:avLst>"#,
        );
        let mut draft = sheetcore::textbox::parse_drawing(&xml).remove(0);
        assert!(draft.imported_guides.is_some());
        SheetApp::tb_change_kind(&mut draft, ShapeKind::LeftBrace);
        assert!(draft.imported_guides.is_some());
        SheetApp::tb_change_kind(&mut draft, ShapeKind::Rect);
        draft.line = None;
        SheetApp::tb_change_kind(&mut draft, ShapeKind::LeftBrace);
        assert!(draft.imported_guides.is_none());
        assert!(draft.fill.is_none() && draft.line.is_some());
        draft.rot_deg = 90.0;
        SheetApp::tb_change_kind(&mut draft, ShapeKind::ArrowLine);
        assert_eq!(draft.rot_deg, 0.0);
        assert_eq!(draft.tail_arrow, ShapeArrowEnd::Triangle);
        SheetApp::tb_change_kind(&mut draft, ShapeKind::Rect);
        assert_eq!((draft.head_arrow, draft.tail_arrow), (ShapeArrowEnd::None, ShapeArrowEnd::None));
    }

    #[test]
    fn wps_shapes_all_52_insert_change_style_undo_redo_and_xlsx_roundtrip() {
        use sheetcore::textbox::{ShapeArrowEnd, ShapeCategory, ShapeKind, ShapeLineDash};

        let env = crate::test_env::TestEnv::new("wps-shapes-52-rt");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // 1) 校验 7 大分类完整覆盖全部 52 种形状，且可通过 InsertShape:<tag> 全部插入
        assert_eq!(ShapeKind::ALL.len(), 52);
        let cat_total: usize = ShapeCategory::ALL
            .iter()
            .map(|&c| ShapeKind::by_category(c).len())
            .sum();
        assert_eq!(cat_total, 52);

        for (i, &kind) in ShapeKind::ALL.iter().enumerate() {
            app.sel = ((i as u32 / 8) * 3, (i as u32 % 8) * 2);
            app.sel_end = app.sel;
            app.ribbon_action(&format!("InsertShape:{}", kind.tag()), &ctx);
            assert_eq!(app.wb.sheet(0).textboxes.len(), i + 1);
            assert_eq!(app.wb.sheet(0).textboxes[i].kind, kind);
        }
        assert_eq!(app.interaction.tb_recent_shapes.len(), 12);

        // 2) 对最后一个形状测试 ChangeShape、样式预设、填充/轮廓/线宽/虚线/箭头/旋转/翻转/阴影/文字选项与撤销/重做
        let last_idx = ShapeKind::ALL.len() - 1;
        app.tb_select_single(Some(last_idx));
        app.tb_begin_inline_edit(last_idx);
        if let Some((_, ref mut draft, _)) = app.interaction.tb_inline_edit {
            *draft = "WPS 图形标注".into();
        }
        app.tb_commit_inline_edit();
        assert_eq!(app.wb.sheet(0).textboxes[last_idx].text, "WPS 图形标注");

        app.ribbon_action("ChangeShape:Star5", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes[last_idx].kind, ShapeKind::Star5);
        assert_eq!(app.wb.sheet(0).textboxes[last_idx].text, "WPS 图形标注");

        app.ribbon_action("ShapePreset:4", &ctx); // 柔光黄（含阴影）
        assert!(app.wb.sheet(0).textboxes[last_idx].shadow);
        app.ribbon_action("ShapeFill:4472C4", &ctx);
        app.ribbon_action("ShapeOutline:C00000", &ctx);
        app.ribbon_action("ShapeLineWidth:2.25", &ctx);
        app.ribbon_action("ShapeLineDash:dashDot", &ctx);
        app.ribbon_action("DrawRotateCw", &ctx);
        app.ribbon_action("DrawFlipH", &ctx);
        app.ribbon_action("DrawFlipV", &ctx);
        app.ribbon_action("DrawTextAlign:2", &ctx);
        app.ribbon_action("DrawTextVAlign:2", &ctx);
        app.ribbon_action("ShapeTextColor:1F3864", &ctx);
        app.ribbon_action("DrawTextBold", &ctx);
        app.ribbon_action("DrawTextItalic", &ctx);
        app.ribbon_action("DrawTextUnderline", &ctx);

        let tb = &app.wb.sheet(0).textboxes[last_idx];
        assert_eq!(tb.fill, Some([0x44, 0x72, 0xC4]));
        assert_eq!(tb.line, Some([0xC0, 0x00, 0x00]));
        assert!((tb.line_width_pt - 2.25).abs() < 0.01);
        assert_eq!(tb.line_dash, ShapeLineDash::DashDot);
        assert!((tb.rot_deg - 90.0).abs() < 0.01);
        assert!(tb.flip_h && tb.flip_v);
        assert_eq!(tb.align, 2);
        assert_eq!(tb.v_align, 2);
        assert_eq!(tb.color, [0x1F, 0x38, 0x64]);
        assert!(tb.bold && tb.italic && tb.underline);

        // 撤销下划线与重做恢复
        app.do_undo(false);
        assert!(!app.wb.sheet(0).textboxes[last_idx].underline);
        app.do_undo(true);
        assert!(app.wb.sheet(0).textboxes[last_idx].underline);

        // 选中第 0 个线条形状并设置自定义起止箭头
        app.tb_select_single(Some(0));
        app.ribbon_action("ShapeArrows:oval:diamond", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes[0].head_arrow, ShapeArrowEnd::Oval);
        assert_eq!(app.wb.sheet(0).textboxes[0].tail_arrow, ShapeArrowEnd::Diamond);

        // 3) 保存为 .xlsx 再重新读取，验证 52 种形状与富属性全部无损往返
        let xlsx_path = env.path("wps_52_shapes.xlsx");
        sheetcore::xlsx::save(&xlsx_path, &app.wb).expect("save xlsx with 52 shapes");
        let reloaded = sheetcore::xlsx::load(&xlsx_path).expect("reload xlsx with 52 shapes");
        assert_eq!(reloaded.sheet(0).textboxes.len(), 52);
        let rt_last = &reloaded.sheet(0).textboxes[last_idx];
        assert_eq!(rt_last.kind, ShapeKind::Star5);
        assert_eq!(rt_last.text, "WPS 图形标注");
        assert_eq!(rt_last.fill, Some([0x44, 0x72, 0xC4]));
        assert_eq!(rt_last.line, Some([0xC0, 0x00, 0x00]));
        assert!((rt_last.line_width_pt - 2.25).abs() < 0.05);
        assert_eq!(rt_last.line_dash, ShapeLineDash::DashDot);
        assert!((rt_last.rot_deg - 90.0).abs() < 0.2);
        assert!(rt_last.flip_h && rt_last.flip_v);
        assert!(rt_last.shadow);
        assert_eq!(rt_last.align, 2);
        assert_eq!(rt_last.v_align, 2);
        assert!(rt_last.bold && rt_last.italic && rt_last.underline);
        assert_eq!(reloaded.sheet(0).textboxes[0].head_arrow, ShapeArrowEnd::Oval);
        assert_eq!(reloaded.sheet(0).textboxes[0].tail_arrow, ShapeArrowEnd::Diamond);

        // 4) 打印/PDF 渲染管线在包含全量 52 种形状（含箭头/翻转/阴影/下划线）时无 panic 且输出有效矢量指令
        let setup = sheetcore::print::effective_page_setup(&reloaded, 0);
        let layout = sheetcore::print::paginate(reloaded.sheet(0), &setup);
        let ops = sheetcore::print::page_ops(&reloaded, 0, &layout, 0);
        assert!(
            !ops.lines.is_empty() && !ops.rects.is_empty(),
            "打印渲染应输出形状矢量指令"
        );
    }

    #[test]
    fn wps_shapes_zoom_frozen_coords_draw_mode_and_esc_cancel() {
        use sheetcore::textbox::ShapeKind;

        let _env = crate::test_env::TestEnv::new("wps-shapes-coords");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // 开启 150% 缩放 + 冻结前 2 行 2 列，验证整帧渲染与形状插入/缩放无偏移、无 panic
        app.doc.view.zoom = 1.5;
        app.wb.sheet_mut(0).freeze = Some((2, 2));
        let _ = run_app_frame(&mut app, &ctx, egui::RawInput::default());

        app.ribbon_action("InsertShape:RoundRect", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 1);
        let _ = run_app_frame(&mut app, &ctx, egui::RawInput::default());

        // 2) DrawShape 进入绘制模式 + ToggleLockDrawMode + Esc 退出
        app.ribbon_action("DrawShape:Diamond", &ctx);
        assert!(app.interaction.tb_insert);
        assert_eq!(app.interaction.tb_insert_kind, Some(ShapeKind::Diamond));
        app.ribbon_action("DrawLockMode", &ctx);
        assert!(app.interaction.tb_lock_draw_mode);

        // Esc 退出绘制模式
        let mut raw_esc = egui::RawInput::default();
        raw_esc.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_app_frame(&mut app, &ctx, raw_esc);
        assert!(!app.interaction.tb_insert);
        assert!(!app.interaction.tb_lock_draw_mode);

        // 3) 拖拽中途按 Esc 取消应精确恢复 d.before 且不污染撤销栈
        let before = app.wb.sheet(0).textboxes.clone();
        let undo_before = app.undo.depth();
        let mut preview = before.clone();
        preview[0].rot_deg = 123.0;
        app.wb.preview_sheet_textboxes(0, preview);
        app.interaction.tb_drag = Some(TbDrag {
            idx: 0,
            mode: 10,
            start: egui::pos2(100.0, 100.0),
            rect: (50.0, 50.0, 150.0, 120.0),
            before: before.clone(),
            multi_rects: Vec::new(),
            orig_rot_deg: 0.0,
            orig_flip_h: false,
            orig_flip_v: false,
            ctrl_copy_idx: None,
            draw_kind: None,
            hud_text: "旋转 123°".into(),
            screen_space: true,
        });
        let mut raw_cancel = egui::RawInput::default();
        raw_cancel.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_app_frame(&mut app, &ctx, raw_cancel);
        assert!(app.interaction.tb_drag.is_none());
        assert_eq!(app.wb.sheet(0).textboxes, before);
        assert_eq!(app.undo.depth(), undo_before);

        // 4) 吸附单元格网格后锚点偏移（from.1 / from.3 / to.1 / to.3）归零
        app.tb_select_single(Some(0));
        app.tb_snap_selected_to_grid();
        let snapped = &app.wb.sheet(0).textboxes[0];
        assert_eq!(snapped.from.1, 0);
        assert_eq!(snapped.from.3, 0);
        assert_eq!(snapped.to.1, 0);
        assert_eq!(snapped.to.3, 0);
    }

    #[test]
    fn wps_shapes_multiselect_align_zorder_clipboard_nudge_inline_edit_and_studio() {
        let _env = crate::test_env::TestEnv::new("wps-shapes-studio");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // 插入 3 个不同位置的形状
        app.sel = (1, 1);
        app.sel_end = app.sel;
        app.ribbon_action("InsertShape:Rect", &ctx);
        app.sel = (4, 3);
        app.sel_end = app.sel;
        app.ribbon_action("InsertShape:Oval", &ctx);
        app.sel = (8, 6);
        app.sel_end = app.sel;
        app.ribbon_action("InsertShape:Pentagon", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 3);

        // 多选全部 3 个形状并做左对齐 + 水平均匀分布，校验单步 Undo 全部恢复
        app.tb_select_single(Some(0));
        app.tb_toggle_multi_select(1);
        app.tb_toggle_multi_select(2);
        assert_eq!(app.tb_selected_indices(), vec![0, 1, 2]);
        let before_align = app.wb.sheet(0).textboxes.clone();
        app.ribbon_action("DrawAlign:Left", &ctx);
        let (cols, rows) = app.view_axes();
        let x0 = app.wb.sheet(0).textboxes[0].rect_px(&cols, &rows).0;
        let x1 = app.wb.sheet(0).textboxes[1].rect_px(&cols, &rows).0;
        let x2 = app.wb.sheet(0).textboxes[2].rect_px(&cols, &rows).0;
        assert!((x0 - x1).abs() < 1.5 && (x1 - x2).abs() < 1.5);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).textboxes, before_align);

        // 水平均匀分布
        app.tb_select_single(Some(0));
        app.tb_toggle_multi_select(1);
        app.tb_toggle_multi_select(2);
        app.ribbon_action("DrawAlign:DistH", &ctx);
        app.ribbon_action("DrawAlign:DistV", &ctx);

        // 叠放次序：置于顶层 / 置于底层
        let id0 = app.wb.sheet(0).textboxes[0].id;
        app.tb_select_single(Some(0));
        app.ribbon_action("DrawBringFront", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes.last().unwrap().id, id0);
        app.ribbon_action("DrawSendBack", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes[0].id, id0);

        // 方向键微调（1px / 4px / 16px）
        let (bx, by, _, _) = app.tb_rect_px(&app.wb.sheet(0).textboxes[0]);
        app.tb_nudge_selected(16.0, 4.0);
        let (ax, ay, _, _) = app.tb_rect_px(&app.wb.sheet(0).textboxes[0]);
        assert!((ax - (bx + 16.0)).abs() < 1.5 && (ay - (by + 4.0)).abs() < 1.5);

        // 快捷复制一份（Ctrl+D）
        app.ribbon_action("DrawDuplicate", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 4);

        // 复制并粘贴到第二张工作表（跨表粘贴应分配唯一 ID）
        assert!(app.tb_copy_selected(false));
        app.add_sheet();
        assert_eq!(app.sheet_idx, 1);
        assert!(app.tb_paste_clipboard());
        assert_eq!(app.wb.sheet(1).textboxes.len(), 1);

        // 原地文本编辑取消不修改，提交写入撤销栈
        app.tb_select_single(Some(0));
        app.tb_begin_inline_edit(0);
        if let Some((_, ref mut draft, _)) = app.interaction.tb_inline_edit {
            *draft = "临时放弃".into();
        }
        app.tb_cancel_inline_edit();
        assert_ne!(app.wb.sheet(1).textboxes[0].text, "临时放弃");

        // 右侧「设置对象格式」侧边栏与上下文页签状态
        app.ribbon_action("DrawFormatPanel", &ctx);
        assert!(app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ShapeStudio));
        assert_eq!(
            app.active_non_ai_sidebar(),
            Some(crate::app_state::RightSidebarSlot::ShapeStudio)
        );
        let _ = run_app_frame(&mut app, &ctx, egui::RawInput::default());
        let st = app.ctl_state("DrawFormatPanel");
        assert!(st.enabled && st.checked);

        // 切回 Sheet1 并一次性删除多选的 2 个形状（单步撤销恢复）
        app.sheet_idx = 0;
        app.tb_select_single(Some(0));
        app.tb_toggle_multi_select(1);
        app.ribbon_action("DrawDelete", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 2);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 4);
    }

    #[test]
    fn wps_shapes_protection_denial_and_allow_objects_leave_zero_residue() {
        let _env = crate::test_env::TestEnv::new("wps-shapes-prot");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // 先插入一个初始形状，随后清空 dirty/undo 基线
        app.ribbon_action("InsertShape:Rect", &ctx);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 1);
        app.tb_select_single(Some(0));
        app.wb.dirty = false;
        app.undo.clear();

        // 开启工作表保护（objects = true 表示锁定对象，禁止一切形状编辑）
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            objects: true,
            ..Default::default()
        });
        let snap_before = app.wb.sheet(0).textboxes.clone();
        let gen_before = app.doc_gen;

        for act in [
            "InsertShape:Star5",
            "DrawShape:Oval",
            "ChangeShape:Diamond",
            "ShapePreset:0",
            "ShapeFill:FF0000",
            "ShapeOutline:00FF00",
            "ShapeLineWidth:3.0",
            "ShapeLineDash:dash",
            "ShapeArrows:triangle:triangle",
            "DrawRotateCw",
            "DrawFlipH",
            "DrawAlign:Left",
            "DrawBringFront",
            "DrawDuplicate",
            "DrawDelete",
        ] {
            app.ribbon_action(act, &ctx);
        }
        app.tb_nudge_selected(10.0, 10.0);
        app.tb_snap_selected_to_grid();
        assert!(!app.interaction.tb_insert);
        assert_eq!(app.wb.sheet(0).textboxes, snap_before);
        assert!(!app.wb.dirty);
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.doc_gen, gen_before);

        // 若工作表保护允许编辑对象（objects = false 且 perms.edit_objects = true），则形状编辑正常生效
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            objects: false,
            perms: sheetcore::protection::ProtPerms {
                edit_objects: true,
                ..Default::default()
            },
            ..Default::default()
        });
        app.ribbon_action("ChangeShape:Star5", &ctx);
        assert_eq!(
            app.wb.sheet(0).textboxes[0].kind,
            sheetcore::textbox::ShapeKind::Star5
        );
        assert!(app.wb.dirty);
        assert_eq!(app.undo.depth().0, 1);
    }
}

#[cfg(test)]
mod collab_canvas_ui_tests {
    use super::*;
    use crate::app_state::{CanvasFocus, RightSidebarSlot};
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use crate::test_env::TestEnv;

    fn sample_png_2x2() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 2, image::Rgba([30, 120, 210, 255]))
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    #[test]
    fn textbox_dialog_merges_disjoint_edits_and_refuses_a_conflicting_text_change() {
        let _env = TestEnv::new("canvas-draft-owner");
        let mut live = sheetcore::textbox::TextBox::default();
        live.id = 42;
        live.text = "100".into();
        let mut draft = ObjectDraft::new(0, live.clone());
        draft.value.text = "120".into();
        live.rot_deg = 15.;
        let merged = draft.merged(&live).unwrap();
        assert_eq!(merged.text, "120");
        assert_eq!(merged.rot_deg, 15.);
        live.text = "200".into();
        assert!(draft.merged(&live).is_none());
        assert_eq!(draft.value.text, "120");
        assert_eq!(live.text, "200");
        live.text = "120".into();
        assert_eq!(draft.merged(&live), Some(live));
    }

    #[test]
    fn remote_mutation_guard_remaps_and_preempts_canvas_focus_and_dialogs() {
        let _env = TestEnv::new("canvas-remote-ui-guard");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 1) Shapes: reorder remaps focus/inline-edit/dialog; remote delete preempts ShapeStudio
        //    and drops transient slider/drag previews WITHOUT flushing or setting wb.dirty.
        let mut tb1 = SheetApp::tb_build_default_shape(sheetcore::textbox::ShapeKind::Rect, 10, 1);
        tb1.text = "ShapeA".into();
        let mut tb2 = SheetApp::tb_build_default_shape(sheetcore::textbox::ShapeKind::Star5, 20, 2);
        tb2.text = "ShapeB".into();
        app.wb.preview_sheet_textboxes_transient(0, vec![tb1.clone(), tb2.clone()]);
        app.wb.dirty = false;
        app.set_canvas_focus(CanvasFocus::Shape {
            primary: 1,
            selected: vec![1],
        });
        app.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
        app.interaction.tb_inline_edit = Some((1, "DraftEdit".into(), vec![tb1.clone(), tb2.clone()]));
        app.dialogs.collab_chart_app.tb_dlg = Some(ObjectDraft::new(1, tb2.clone()));

        // Simulate active ShapeStudio slider + TbDrag transient preview (wb.dirty must stay false).
        let mut preview_tbs = vec![tb1.clone(), tb2.clone()];
        preview_tbs[1].rot_deg = 45.0;
        app.dialogs.collab_chart_app.shape_studio_pending_undo = Some((0, "旋转形状".into(), vec![tb1.clone(), tb2.clone()]));
        app.wb.preview_sheet_textboxes_transient(0, preview_tbs);
        app.interaction.tb_drag = Some(crate::TbDrag {
            idx: 1,
            mode: 0,
            start: egui::Pos2::ZERO,
            rect: (10.0, 10.0, 80.0, 40.0),
            before: vec![tb1.clone(), tb2.clone()],
            multi_rects: Vec::new(),
            orig_rot_deg: 0.0,
            orig_flip_h: false,
            orig_flip_v: false,
            ctrl_copy_idx: None,
            draw_kind: None,
            hud_text: String::new(),
            screen_space: false,
        });
        assert!(!app.wb.dirty, "transient shape preview must not set wb.dirty");

        // Remote reorder swaps [tb1(10), tb2(20)] -> [tb2(20), tb1(10)]
        let guard = app.capture_canvas_ui_before_remote_mutation(&[0], true, false, false);
        assert!(app.interaction.tb_drag.is_none());
        assert!(app.dialogs.collab_chart_app.shape_studio_pending_undo.is_none());
        assert_eq!(app.wb.sheet(0).textboxes[1].rot_deg, 0.0);
        assert!(!app.wb.dirty);
        let reordered = vec![tb2.clone(), tb1.clone()];
        let patch_reorder =
            sheetcore::canvas_sync::CanvasObjectsPatch::prepare_textboxes(&app.wb, 0, &reordered, "重排形状")
                .unwrap();
        app.wb.preview_sheet_textboxes_transient(0, reordered.clone());
        app.reconcile_canvas_ui_after_remote_mutation(guard, Some(&patch_reorder), true, false);
        assert_eq!(
            app.interaction.canvas_focus(),
            &CanvasFocus::Shape {
                primary: 0,
                selected: vec![0],
            }
        );
        assert_eq!(app.interaction.tb_inline_edit.as_ref().map(|(i, _, _)| *i), Some(0));
        assert_eq!(app.dialogs.collab_chart_app.tb_dlg.as_ref().map(|d| d.index), Some(0));
        assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::ShapeStudio));

        // Remote delete removes tb2 (at index 0) while ShapeStudio + pending slider are active
        let mut stale_preview = reordered.clone();
        stale_preview[0].rot_deg = 90.0;
        app.dialogs.collab_chart_app.shape_studio_pending_undo = Some((0, "旋转形状".into(), reordered.clone()));
        app.wb.preview_sheet_textboxes_transient(0, stale_preview);
        let guard_del = app.capture_canvas_ui_before_remote_mutation(&[0], true, false, false);
        let after_del = vec![tb1.clone()];
        let patch_del =
            sheetcore::canvas_sync::CanvasObjectsPatch::prepare_textboxes(&app.wb, 0, &after_del, "删除形状")
                .unwrap();
        app.wb.preview_sheet_textboxes_transient(0, after_del);
        app.reconcile_canvas_ui_after_remote_mutation(guard_del, Some(&patch_del), true, false);
        assert_eq!(app.interaction.canvas_focus(), &CanvasFocus::Grid);
        assert!(app.active_non_ai_sidebar().is_none(), "ShapeStudio must close when focused shape is deleted");
        assert!(app.interaction.tb_inline_edit.is_none());
        assert!(app.dialogs.collab_chart_app.tb_dlg.is_none());
        assert!(app.dialogs.collab_chart_app.shape_studio_pending_undo.is_none());
        assert!(!app.wb.dirty);

        // 2) Charts: reorder remaps ChartFocus & inline_title_modal, clamps selected_series;
        //    delete clears ChartFocus, closes ChartStudio, and discards pending_undo.
        let mut ch1 = sheetcore::charts::Chart::default();
        ch1.title = "C1".into();
        let mut ch2 = sheetcore::charts::Chart::default();
        ch2.title = "C2".into();
        ch2.series = vec![
            sheetcore::charts::Series::default(),
            sheetcore::charts::Series::default(),
            sheetcore::charts::Series::default(),
        ];
        let charts_init: sheetcore::model::SharedList<sheetcore::charts::Chart> =
            vec![ch1.clone(), ch2.clone()].into();
        app.wb.preview_sheet_charts(0, charts_init.clone());
        app.wb.dirty = false;
        app.set_canvas_focus(CanvasFocus::Chart(1));
        app.open_non_ai_sidebar(RightSidebarSlot::ChartStudio);
        app.chart_studio.selected_series = 2;
        app.chart_studio.inline_title_modal = Some(ObjectDraft::new(1, ("DraftTitle".into(), String::new())));
        app.chart_studio.pending_undo = Some((
            0,
            "调图".into(),
            charts_init,
        ));
        let mut ch2_shrunk = ch2.clone();
        ch2_shrunk.series.truncate(1);
        let guard_ch_reorder = app.capture_canvas_ui_before_remote_mutation(&[0], false, true, false);
        let after_ch_reorder = vec![ch2_shrunk.clone(), ch1.clone()];
        let patch_ch_reorder = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_charts(
            &app.wb,
            0,
            &after_ch_reorder,
            &[],
            "重排图表",
        )
        .unwrap();
        app.wb.preview_sheet_charts(0, after_ch_reorder.into());
        app.reconcile_canvas_ui_after_remote_mutation(guard_ch_reorder, Some(&patch_ch_reorder), true, false);
        assert_eq!(app.interaction.canvas_focus(), &CanvasFocus::Chart(0));
        assert_eq!(app.chart_studio.inline_title_modal.as_ref().map(|d| d.index), Some(0));
        assert_eq!(app.chart_studio.selected_series, 0, "selected_series must clamp to new series len");
        assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::ChartStudio));

        let guard_ch_del = app.capture_canvas_ui_before_remote_mutation(&[0], false, true, false);
        let after_ch_del = vec![ch1.clone()];
        let patch_ch_del = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_charts(
            &app.wb,
            0,
            &after_ch_del,
            &[],
            "删除图表",
        )
        .unwrap();
        app.wb.preview_sheet_charts(0, after_ch_del.into());
        app.reconcile_canvas_ui_after_remote_mutation(guard_ch_del, Some(&patch_ch_del), true, false);
        assert_eq!(app.interaction.canvas_focus(), &CanvasFocus::Grid);
        assert!(app.active_non_ai_sidebar().is_none(), "ChartStudio must close when focused chart is deleted");
        assert!(app.chart_studio.inline_title_modal.is_none());
        assert!(app.chart_studio.pending_undo.is_none());

        // 3) Pictures: reorder remaps PictureFocus & pic_crop_dlg; delete clears both.
        let png = std::sync::Arc::new(sample_png_2x2());
        let p1 = sheetcore::pic::Picture {
            part: "xl/media/image1.png".into(),
            name: "Pic1".into(),
            rect: (0, 0, 2, 2),
            data: Some(png.clone()),
            ..Default::default()
        };
        let p2 = sheetcore::pic::Picture {
            part: "xl/media/image2.png".into(),
            name: "Pic2".into(),
            rect: (3, 0, 5, 2),
            data: Some(png),
            ..Default::default()
        };
        app.wb.preview_sheet_pictures(0, vec![p1.clone(), p2.clone()]);
        app.set_canvas_focus(CanvasFocus::Picture(1));
        app.dialogs.collab_chart_app.pic_crop_dlg = Some(1);

        let guard_p_reorder = app.capture_canvas_ui_before_remote_mutation(&[0], false, false, true);
        let after_p_reorder = vec![p2.clone(), p1.clone()];
        let patch_p_reorder = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_pictures(
            &app.wb,
            0,
            &after_p_reorder,
            Vec::new(),
            "重排图片",
        )
        .unwrap();
        app.wb.preview_sheet_pictures(0, after_p_reorder);
        app.reconcile_canvas_ui_after_remote_mutation(guard_p_reorder, Some(&patch_p_reorder), true, false);
        assert_eq!(app.interaction.canvas_focus(), &CanvasFocus::Picture(0));
        assert_eq!(app.dialogs.collab_chart_app.pic_crop_dlg, Some(0));

        let guard_p_del = app.capture_canvas_ui_before_remote_mutation(&[0], false, false, true);
        let after_p_del = vec![p1];
        let patch_p_del = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_pictures(
            &app.wb,
            0,
            &after_p_del,
            Vec::new(),
            "删除图片",
        )
        .unwrap();
        app.wb.preview_sheet_pictures(0, after_p_del);
        app.reconcile_canvas_ui_after_remote_mutation(guard_p_del, Some(&patch_p_del), true, false);
        assert_eq!(app.interaction.canvas_focus(), &CanvasFocus::Grid);
        assert!(app.dialogs.collab_chart_app.pic_crop_dlg.is_none());
    }

    #[test]
    fn collab_canvas_ui_entrypoints_and_protection_guards() {
        let env = TestEnv::new("canvas-ui-collab-entrypoints");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("A".into()), formula: None });
            sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(10.0), formula: None });
        });

        // 1) Sheet protection (ProtOp::EditObjects denied) & room_lost / in_snapshot gates block cleanly.
        guest.doc.collab.room_lost = true;
        assert!(!guest.object_edit_allowed("插入形状"));
        guest.doc.collab.room_lost = false;
        guest.doc.collab.in_snapshot = true;
        assert!(!guest.object_edit_allowed("插入形状"));
        guest.doc.collab.in_snapshot = false;

        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.sheet = true;
        prot.objects = true;
        prot.perms.edit_objects = false;
        guest.wb.sheet_mut(0).protection = Some(prot);
        guest.tb_create_kind(20.0, 20.0, 100.0, 40.0, sheetcore::textbox::ShapeKind::Rect);
        guest.clipboard.clip_pic = Some((2, 2, sample_png_2x2()));
        guest.paste_as_picture(&ctx);
        assert!(guest.wb.sheet(0).textboxes.is_empty());
        assert!(guest.wb.sheet(0).pictures.is_empty());
        assert!(!guest.net.as_ref().unwrap().pending_structure());
        guest.wb.sheet_mut(0).protection = None;

        // 2) Guest tb_create_kind -> host+guest converge -> auto-focuses shape -> undo/redo.
        guest.tb_create_kind(20.0, 20.0, 100.0, 40.0, sheetcore::textbox::ShapeKind::RoundedRect);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).textboxes.len() == 1 && g.wb.sheet(0).textboxes.len() == 1
        });
        assert_eq!(
            guest.interaction.canvas_focus(),
            &CanvasFocus::Shape {
                primary: 0,
                selected: vec![0],
            }
        );
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).textboxes.is_empty() && g.wb.sheet(0).textboxes.is_empty()
        });
        assert!(guest.apply_undo(true), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).textboxes.len() == 1 && g.wb.sheet(0).textboxes.len() == 1
        });

        // 3) Guest paste_as_picture -> rotate -> crop -> duplicate -> embed-to-cell -> undo/redo.
        guest.sel = (2, 1);
        guest.sel_end = (2, 1);
        guest.clipboard.clip_pic = Some((2, 2, sample_png_2x2()));
        guest.paste_as_picture(&ctx);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).pictures.len() == 1 && g.wb.sheet(0).pictures.len() == 1
        });
        guest.pic_rotate_90(0);
        until(&mut host, &mut guest, |h, g| {
            (h.wb.sheet(0).pictures[0].rot_deg - 90.0).abs() < 0.01
                && (g.wb.sheet(0).pictures[0].rot_deg - 90.0).abs() < 0.01
        });
        guest.pic_set_crop(0, [0.1, 0.0, 0.1, 0.0]);
        until(&mut host, &mut guest, |h, g| {
            (h.wb.sheet(0).pictures[0].crop[0] - 0.1).abs() < 0.001
                && (g.wb.sheet(0).pictures[0].crop[0] - 0.1).abs() < 0.001
        });
        guest.pic_duplicate(0);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).pictures.len() == 2 && g.wb.sheet(0).pictures.len() == 2
        });

        // Atomic pic_embed_in_cell(0): removes floating picture 0 and writes _xlfn.DISPIMG on BOTH peers!
        let embed_anchor = guest.wb.sheet(0).pictures[0].shown_cells(guest.wb.sheet(0));
        guest.pic_embed_in_cell(0);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).pictures.len() == 1
                && g.wb.sheet(0).pictures.len() == 1
                && !h.wb.cell_images.is_empty()
                && h.wb.cell_images == g.wb.cell_images
        });
        assert!(host.wb.sheet(0).formula_of(embed_anchor.0, embed_anchor.1).is_some_and(|f| f.contains("DISPIMG")));
        assert!(guest.wb.sheet(0).formula_of(embed_anchor.0, embed_anchor.1).is_some_and(|f| f.contains("DISPIMG")));

        // Undo embed restores floating picture and clears cell image on BOTH peers.
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).pictures.len() == 2
                && g.wb.sheet(0).pictures.len() == 2
                && h.wb.sheet(0).formula_of(embed_anchor.0, embed_anchor.1).is_none()
                && g.wb.sheet(0).formula_of(embed_anchor.0, embed_anchor.1).is_none()
        });

        // 4) Guest delete_pictures_and_textboxes_in_sel covering both pictures & textbox -> atomic delete + undo!
        guest.sel = (0, 0);
        guest.sel_end = (20, 20);
        guest.delete_pictures_and_textboxes_in_sel();
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).pictures.is_empty()
                && g.wb.sheet(0).pictures.is_empty()
                && h.wb.sheet(0).textboxes.is_empty()
                && g.wb.sheet(0).textboxes.is_empty()
        });
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).pictures.len() == 2
                && g.wb.sheet(0).pictures.len() == 2
                && h.wb.sheet(0).textboxes.len() == 1
                && g.wb.sheet(0).textboxes.len() == 1
        });
    }

    #[test]
    fn rejected_shape_cut_preserves_original_object_and_clipboard() {
        let _env = crate::test_env::TestEnv::new("rejected-shape-cut");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.tb_create_kind(10.0, 10.0, 100.0, 40.0, sheetcore::textbox::ShapeKind::Rect);
        let mut protection = sheetcore::protection::SheetProtection::default();
        protection.perms.edit_objects = false;
        app.wb.sheet_mut(0).protection = Some(protection);
        app.tb_select_single(Some(0));
        assert!(!app.tb_copy_selected(true));
        assert!(app.clipboard.tb_clip_objs.is_empty());
        assert_eq!(app.wb.sheet(0).textboxes.len(), 1);
        assert!(!app.status.contains("已剪切"));
    }

    #[test]
    fn c6_shape_create_duplicate_paste_after_delete_generates_unique_names() {
        let _env = crate::test_env::TestEnv::new("c6-unique-shape-names");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.tb_create_kind(10.0, 10.0, 100.0, 40.0, sheetcore::textbox::ShapeKind::Rect);
        app.tb_create_kind(130.0, 10.0, 100.0, 40.0, sheetcore::textbox::ShapeKind::Rect);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 2);

        // Delete the first shape so "矩形 2" remains, then create another Rect: must not collide!
        app.tb_select_single(Some(0));
        app.tb_delete_selected();
        assert_eq!(app.wb.sheet(0).textboxes.len(), 1);
        app.tb_create_kind(250.0, 10.0, 100.0, 40.0, sheetcore::textbox::ShapeKind::Rect);
        assert_eq!(app.wb.sheet(0).textboxes.len(), 2);

        // Duplicate both shapes and paste them too; every name on the sheet must stay unique.
        app.focus_shape_multi(Some(0), vec![0, 1]);
        app.tb_duplicate_selected();
        assert_eq!(app.wb.sheet(0).textboxes.len(), 4);
        assert!(app.tb_copy_selected(false));
        assert!(app.tb_paste_clipboard());
        assert_eq!(app.wb.sheet(0).textboxes.len(), 6);

        let names: std::collections::HashSet<&str> = app
            .wb
            .sheet(0)
            .textboxes
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            names.len(),
            app.wb.sheet(0).textboxes.len(),
            "duplicate shape names created: {:?}",
            app.wb.sheet(0).textboxes.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn h16_pic_delete_and_embed_hydrate_lazy_bytes_for_save_undo_resave() {
        let env = crate::test_env::TestEnv::new("h16-lazy-pic-app");
        let path = env.path("lazy_pics.xlsx");
        let ctx = egui::Context::default();

        let png1 = sample_png_2x2();
        let mut png2 = sample_png_2x2();
        png2.extend_from_slice(b"second");

        // Save workbook with 2 floating pictures so reloading makes them lazy (data == None).
        let mut wb = sheetcore::Workbook::new_blank();
        let part1 = sheetcore::pic_write::memory_part(&png1, "png");
        let part2 = sheetcore::pic_write::memory_part(&png2, "png");
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 2, 2),
            part: part1.clone(),
            data: Some(std::sync::Arc::new(png1.clone())),
            ext: "png".into(),
            name: "图A".into(),
            ..Default::default()
        });
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (4, 0, 6, 2),
            part: part2.clone(),
            data: Some(std::sync::Arc::new(png2.clone())),
            ext: "png".into(),
            name: "图B".into(),
            ..Default::default()
        });
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

        // 1) Lazy pic_delete -> save (prunes part1) -> undo -> save -> reload must restore png1!
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        assert!(app.wb.sheet(0).pictures[0].data.is_none());
        app.pic_delete(0);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        app.wb.save_compaction.media = true;
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        assert!(!sheetcore::fixups::parts(&path).contains(&part1));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).pictures.len(), 2);
        assert_eq!(
            app.wb.sheet(0).pictures[0].data.as_deref().map(Vec::as_slice),
            Some(png1.as_slice()),
            "pic_delete undo must restore hydrated lazy bytes"
        );
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].pictures.len(), 2);
        assert_eq!(reopened.read_picture_bytes(&reopened.sheets[0].pictures[0]), Some(png1.clone()));

        // 2) Lazy pic_embed_in_cell -> save (prunes floating part1) -> undo -> save -> reload must restore png1!
        let mut app2 = SheetApp::new_with_context(&ctx, None);
        app2.wb = sheetcore::xlsx::load(&path).unwrap();
        assert!(app2.wb.sheet(0).pictures[0].data.is_none());
        app2.pic_embed_in_cell(0);
        assert_eq!(app2.wb.sheet(0).pictures.len(), 1);
        app2.wb.save_compaction.media = true;
        sheetcore::xlsx::save_atomic(&path, &app2.wb).unwrap();
        assert!(!sheetcore::fixups::parts(&path).contains(&part1));
        app2.do_undo(false);
        assert_eq!(app2.wb.sheet(0).pictures.len(), 2);
        assert_eq!(
            app2.wb.sheet(0).pictures[0].data.as_deref().map(Vec::as_slice),
            Some(png1.as_slice()),
            "pic_embed_in_cell undo must restore hydrated lazy floating bytes"
        );
        sheetcore::xlsx::save_atomic(&path, &app2.wb).unwrap();
        let reopened2 = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reopened2.sheets[0].pictures.len(), 2);
        assert_eq!(reopened2.read_picture_bytes(&reopened2.sheets[0].pictures[0]), Some(png1));
    }

    #[test]
    fn exif_rotated_portrait_jpeg_inserts_and_fits_with_upright_aspect_ratio() {
        let env = crate::test_env::TestEnv::new("exif-portrait-insert-fit");
        let jpeg_path = env.path("phone_portrait.jpg");
        // Raw sensor 240x120 (2:1 landscape) tagged EXIF Orientation=6 (90 deg CW -> 120x240 portrait 1:2).
        let bytes = crate::image_cache::make_exif_jpeg_for_test(240, 120, 6);
        std::fs::write(&jpeg_path, &bytes).unwrap();

        let loaded = load_floating_image_payload(&jpeg_path).expect("load EXIF JPEG");
        assert_eq!((loaded.width, loaded.height), (120, 240));

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (1, 1);
        app.insert_picture_file(&jpeg_path);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        let sh = app.wb.sheet(0);
        let (x0, y0, x1, y1) = sh.pictures[0].bounds_px(&sh.cols, &sh.rows);
        let (w, h) = (x1 - x0, y1 - y0);
        assert!(
            h > w * 1.9 && h < w * 2.1,
            "inserted Orientation=6 portrait JPEG must have upright 1:2 aspect ratio, got {w}x{h}"
        );

        // Fit into a square 160x160 cell: upright 1:2 portrait image must fit height=156, width=78.
        app.wb.sheet_mut(0).cols.set(1, 160.0);
        app.wb.sheet_mut(0).rows.set(1, 160.0);
        app.pic_fit_to_cell(0);
        let sh = app.wb.sheet(0);
        let (fx0, fy0, fx1, fy1) = sh.pictures[0].bounds_px(&sh.cols, &sh.rows);
        let (fw, fh) = (fx1 - fx0, fy1 - fy0);
        assert!(
            fh > fw * 1.9 && fh < fw * 2.1,
            "pic_fit_to_cell on Orientation=6 JPEG must keep upright 1:2 aspect ratio, got {fw}x{fh}"
        );
    }

    #[test]
    fn pic_fit_to_cell_and_duplicate_keep_one_cell_and_absolute_placement_coherent() {
        let _env = crate::test_env::TestEnv::new("pic-placement-fit-dup");
        let img = image::RgbImage::from_pixel(200, 100, image::Rgb([30, 120, 210]));
        let mut png_cur = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png_cur, image::ImageFormat::Png)
            .unwrap();
        let png_bytes = png_cur.into_inner();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheet_mut(0).cols.set(1, 160.0);
        app.wb.sheet_mut(0).rows.set(1, 120.0);

        let part = sheetcore::pic_write::memory_part(&png_bytes, "png");
        let mut one_cell = sheetcore::pic::Picture {
            rect: (1, 1, 1, 1),
            off: [0; 4],
            placement: sheetcore::pic::PicturePlacement::OneCell {
                width_emu: 400 * 9525,
                height_emu: 200 * 9525,
            },
            part: part.clone(),
            data: Some(std::sync::Arc::new(png_bytes.clone())),
            ext: "png".into(),
            name: "OneCellPic".into(),
            ..Default::default()
        };
        one_cell.reconcile_rect_for_sheet(app.wb.sheet(0));

        let mut abs_pic = sheetcore::pic::Picture {
            rect: (1, 1, 1, 1),
            off: [0; 4],
            placement: sheetcore::pic::PicturePlacement::Absolute {
                x_emu: 100 * 9525,
                y_emu: 40 * 9525,
                width_emu: 300 * 9525,
                height_emu: 150 * 9525,
            },
            part,
            data: Some(std::sync::Arc::new(png_bytes)),
            ext: "png".into(),
            name: "AbsPic".into(),
            ..Default::default()
        };
        abs_pic.reconcile_rect_for_sheet(app.wb.sheet(0));

        app.wb.sheet_mut(0).pictures = vec![one_cell, abs_pic];

        // 1) pic_fit_to_cell on OneCell updates placement EMU dimensions to fit inside 160x120 cell.
        app.pic_fit_to_cell(0);
        match app.wb.sheet(0).pictures[0].placement {
            sheetcore::pic::PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => {
                let w_px = sheetcore::pic::emu_to_px(width_emu);
                let h_px = sheetcore::pic::emu_to_px(height_emu);
                assert!(
                    (w_px - 156.0).abs() < 1.0 && (h_px - 78.0).abs() < 1.0,
                    "fitted OneCell size mismatch: {w_px}x{h_px}"
                );
            }
            other => panic!("expected OneCell placement preserved, got {other:?}"),
        }

        // 2) pic_duplicate on OneCell shifts anchor by (+1, +1) and keeps fixed EMU size.
        let orig_one_cell = app.wb.sheet(0).pictures[0].clone();
        app.pic_duplicate(0);
        let dup_one_cell = &app.wb.sheet(0).pictures[2];
        assert_eq!((dup_one_cell.rect.0, dup_one_cell.rect.1), (orig_one_cell.rect.0 + 1, orig_one_cell.rect.1 + 1));
        assert_eq!(dup_one_cell.placement, orig_one_cell.placement);

        // 3) pic_duplicate on Absolute shifts x_emu / y_emu so duplicate does not overlap original.
        let orig_abs = app.wb.sheet(0).pictures[1].clone();
        app.pic_duplicate(1);
        let dup_abs = &app.wb.sheet(0).pictures[3];
        match (orig_abs.placement, dup_abs.placement) {
            (
                sheetcore::pic::PicturePlacement::Absolute {
                    x_emu: ox,
                    y_emu: oy,
                    width_emu: ow,
                    height_emu: oh,
                },
                sheetcore::pic::PicturePlacement::Absolute {
                    x_emu: dx,
                    y_emu: dy,
                    width_emu: dw,
                    height_emu: dh,
                },
            ) => {
                assert!(dx > ox && dy > oy, "duplicated Absolute picture must shift position");
                assert_eq!((dw, dh), (ow, oh), "duplicated Absolute picture must keep size");
            }
            other => panic!("expected Absolute placement preserved, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod m5p2c_q;

#[cfg(test)]
mod m5p2d_edits_1462;
