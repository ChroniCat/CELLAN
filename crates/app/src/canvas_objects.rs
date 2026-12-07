//! Canvas pictures and text boxes: object edits, drag gestures and undo.

use super::*;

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
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| "这张图无法解码（文件可能损坏）".to_string())?;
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
            let decoded = image::load_from_memory(&bytes)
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

impl SheetApp {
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
            if self.is_collab_guest() {
                self.status = "协作访客暂不支持同步浮动图片，可按住 Shift 拖入以单元格图片同步插入".into();
            }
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
        let last_idx = {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.pictures.extend(new_pics);
            sh.pictures.len() - 1
        };
        let label = if inserted == 1 {
            "插入图片".to_string()
        } else {
            format!("插入 {inserted} 张图片")
        };
        self.sel = first_anchor;
        self.sel_end = first_anchor;
        self.doc.view.extra_sel.clear();
        self.interaction.chart_sel = None;
        self.interaction.tb_sel = None;
        self.interaction.pic_sel = Some(last_idx);
        self.pic_commit(&label, before);

        let failed = paths.len().saturating_sub(inserted);
        let cell_lbl = cell_name(first_anchor.0, first_anchor.1);
        self.status = if inserted == 1 && failed == 0 {
            format!("已插入图片到 {cell_lbl}（可拖动缩放，或点上方「嵌入单元格」）")
        } else if failed == 0 {
            format!("已从 {cell_lbl} 起插入 {inserted} 张图片（可撤销）")
        } else {
            format!("已从 {cell_lbl} 起插入 {inserted} 张图片（{failed} 张失败，可撤销）")
        };
        inserted
    }

    /// 读取工作表上某张浮动图片的原始字节（兼容未保存的内存图与已保存的工作簿包内图）。
    fn read_picture_bytes(&self, pic: &sheetcore::pic::Picture) -> Option<Vec<u8>> {
        if let Some(data) = &pic.data {
            return Some(data.as_ref().clone());
        }
        let wb_path = self.wb.path.as_deref()?;
        sheetcore::pic::read_part(wb_path, &pic.part)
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
        let Some((w, h)) = image::ImageReader::new(std::io::Cursor::new(&raw))
            .with_guessed_format()
            .ok()
            .and_then(|r| r.into_dimensions().ok())
            .filter(|&(w, h)| w > 0 && h > 0)
        else {
            self.status = "无法解析图片尺寸".into();
            return;
        };
        let slot = self
            .merge_rect_at(pic.rect.0, pic.rect.1)
            .unwrap_or((pic.rect.0, pic.rect.1, pic.rect.0, pic.rect.1));
        let (rect, off) = {
            let sh = self.wb.sheet(self.sheet_idx);
            let slot_x0 = sh.cols.pos(slot.1);
            let slot_y0 = sh.rows.pos(slot.0);
            let slot_x1 = sh.cols.pos(slot.3) + sh.cols.size(slot.3).max(1.0);
            let slot_y1 = sh.rows.pos(slot.2) + sh.rows.size(slot.2).max(1.0);
            let (x0, y0, x1, y1) = contain_box_in_slot(slot_x0, slot_y0, slot_x1, slot_y1, w, h);
            picture_anchor_for_px(&sh.cols, &sh.rows, x0, y0, x1, y1)
        };
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(i) {
            p.rect = rect;
            p.off = off;
        }
        self.pic_commit("图片贴合单元格", before);
        self.status = format!(
            "已将图片等比贴合到单元格 {}（可撤销）",
            cell_name(slot.0, slot.1)
        );
    }

    /// 将选中的浮动图片转为嵌入单元格图片（`DISPIMG`），单步可同时撤销单元格与浮动图。
    pub(crate) fn pic_embed_in_cell(&mut self, i: usize) {
        if !self.object_edit_allowed("图片嵌入单元格") {
            return;
        }
        let Some(pic) = self.wb.sheet(self.sheet_idx).pictures.get(i).cloned() else {
            return;
        };
        let anchor = self.merge_anchor_at(pic.rect.0, pic.rect.1);
        if !self.write_preflight(&[anchor], "图片嵌入单元格") {
            return;
        }
        let Some(raw) = self.read_picture_bytes(&pic) else {
            self.status = "无法读取原工作簿中的图片数据".into();
            return;
        };
        let alt = if pic.name.trim().is_empty() {
            format!("图片 {}", i + 1)
        } else {
            pic.name.clone()
        };
        let asset = match crate::cell_images::make_asset(raw, alt) {
            Ok(a) => a,
            Err(e) => {
                self.status = e.to_string();
                return;
            }
        };

        if self.net.is_some() || self.doc.collab.room_lost {
            if let Err(e) = self.insert_cell_image_at(anchor, asset) {
                self.status = e.to_string();
                return;
            }
            self.pic_delete(i);
            self.sel = anchor;
            self.sel_end = anchor;
            self.doc.view.extra_sel.clear();
            self.status = format!(
                "已将图片嵌入单元格 {}",
                cell_name(anchor.0, anchor.1)
            );
            return;
        }

        let id = crate::cell_images::allocate_cell_image_id(&self.wb, &asset);
        let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
        let new_cell = sheetcore::model::Cell {
            formula: Some(formula.into()),
            value: sheetcore::model::Value::Text(asset.alt.clone().into()),
        };

        let si = self.sheet_idx;
        let (before_pics, after_pics, depths, before_cell, before_style, before_dynamic) = {
            let sh = self.wb.sheet_mut(si);
            let before_pics = sh.pictures.clone();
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
        self.interaction.pic_sel = None;
        if self.dialogs.collab_chart_app.pic_crop_dlg == Some(i) {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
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
        let entry_id = self.commit_cell_action_tx(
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
            true,
            sheetcore::tx::RecalcScope::Cells(vec![(si, anchor.0, anchor.1)]),
            true,
        );
        if self.wb.cell_image_catalog.insert(id.clone())
            && let Some(eid) = entry_id
        {
            self.undo.attach_added_image(eid, id, asset);
        }
        self.status = format!(
            "已将图片嵌入单元格 {}（可撤销）",
            cell_name(anchor.0, anchor.1)
        );
    }

    /// Delete 命中选中的图片：删除并进撤销栈
    pub(crate) fn pic_delete(&mut self, i: usize) {
        if !self.object_edit_allowed("删除图片") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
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
        self.interaction.pic_sel = None;
        if self.dialogs.collab_chart_app.pic_crop_dlg == Some(i) {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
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
        self.interaction.pic_sel = Some(target);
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
        dup.rect = (
            dup.rect.0.saturating_add(1),
            dup.rect.1.saturating_add(1),
            dup.rect.2.saturating_add(1),
            dup.rect.3.saturating_add(1),
        );
        dup.name = format!("{} 副本", dup.name);
        let new_idx = {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.pictures.push(dup);
            sh.pictures.len() - 1
        };
        self.interaction.pic_sel = Some(new_idx);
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
        self.wb.sheet_mut(self.sheet_idx).pictures[i].crop = crop;
        self.pic_commit("裁剪图片", before);
        self.status = "已更新图片裁剪比例（可撤销）".into();
    }

    /// 图片裁剪与旋转设置对话框
    pub(crate) fn pic_crop_dialog(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.dialogs.collab_chart_app.pic_crop_dlg else { return };
        let Some(pic_snapshot) = self.wb.sheet(self.sheet_idx).pictures.get(idx).cloned() else {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
            return;
        };
        let mut crop = pic_snapshot.crop;
        let mut rot = pic_snapshot.rot_deg;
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
        .show(ctx, |ui| {
            dlg_section(ui, if en { "Rotation" } else { "旋转角度" });
            ui.horizontal(|ui| {
                ui.add(egui::Slider::new(&mut rot, 0.0..=359.0).suffix("°").fixed_decimals(0));
                if ui_kit::secondary_button(ui, "+90°").clicked() {
                    rot = (rot + 90.0).rem_euclid(360.0);
                }
            });
            dlg_section(ui, if en { "Crop Margins" } else { "四边裁剪比例" });
            let [ref mut cl, ref mut ct, ref mut cr, ref mut cb] = crop;
            let crop_rows = [
                (if en { "Left" } else { "左裁剪" }, cl),
                (if en { "Top" } else { "上裁剪" }, ct),
                (if en { "Right" } else { "右裁剪" }, cr),
                (if en { "Bottom" } else { "下裁剪" }, cb),
            ];
            for (label, val) in crop_rows {
                let mut pct = *val * 100.0;
                ui_kit::field(ui, label, |ui| {
                    if ui
                        .add(egui::Slider::new(&mut pct, 0.0..=45.0).suffix("%").fixed_decimals(0))
                        .changed()
                    {
                        *val = pct / 100.0;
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
        });
        if reset {
            if self.object_edit_allowed("还原图片变换") {
                let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(idx) {
                    p.crop = [0.0; 4];
                    p.rot_deg = 0.0;
                }
                self.pic_commit("还原图片变换", before);
                self.status = "已还原图片裁剪与旋转".into();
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
            open = false;
        }
        if !open {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
        }
    }

    /// 本表文本框的屏幕矩形（相对表格原点；调用方自己加 gx(0)/gy(0)）
    pub(crate) fn tb_rect_px(&self, tb: &sheetcore::textbox::TextBox) -> (f32, f32, f32, f32) {
        let (cols, rows) = self.view_axes();
        tb.rect_px(&cols, &rows)
    }

    /// 新建文本框（像素矩形，相对表格原点）：写模型 + 记撤销 + 打开编辑框
    pub(crate) fn tb_create(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.tb_create_kind(x, y, w, h, sheetcore::textbox::ShapeKind::TextBox);
    }

    /// 新建指定几何类型的矢量形状或文本框（圆角矩形/箭头/直线/椭圆/菱形/标注框等，可撤销）
    pub(crate) fn tb_create_kind(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        kind: sheetcore::textbox::ShapeKind,
    ) {
        if self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入形状")
            || self.block_unsynced_guest_edit("插入形状")
        {
            return;
        }
        let (cols, rows) = self.view_axes();
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut tb = sheetcore::textbox::TextBox {
            kind,
            text: String::new(),
            fill: if kind == sheetcore::textbox::ShapeKind::Line {
                None
            } else {
                Some([0xDE, 0xEB, 0xF7])
            },
            line: Some([0x2F, 0x55, 0x97]),
            ..Default::default()
        };
        let max_id = before.iter().map(|t| t.id).max().unwrap_or(1);
        tb.id = max_id + 1;
        tb.name = format!("{} {}", kind.label(), before.len() + 1);
        tb.set_rect_px(&cols, &rows, x.max(0.0), y.max(0.0), w.max(60.0), h.max(24.0));
        let sh = self.wb.sheet_mut(self.sheet_idx);
        sh.textboxes.push(tb);
        sh.textboxes_dirty = true;
        let idx = sh.textboxes.len() - 1;
        let after = sh.textboxes.clone();
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: format!("插入{}", kind.label()),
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
        self.interaction.tb_sel = Some(idx);
        if self.net.is_some() {
            self.set_status_warn(format!(
                "已插入{}（协作期间形状修改仅保留在本机，暂不同步给其他成员）",
                kind.label()
            ));
        } else {
            self.status = format!("已插入{}：可在对话框中编辑文字与样式", kind.label());
        }
    }

    /// 选中的文本框进编辑对话框
    pub(crate) fn tb_open_edit(&mut self, idx: usize) {
        if !self.object_edit_allowed("编辑文本框") {
            return;
        }
        if let Some(tb) = self.wb.sheet(self.sheet_idx).textboxes.get(idx).cloned() {
            self.dialogs.collab_chart_app.tb_dlg = Some((idx, tb));
        }
    }

    /// 对话框「确定」：整组前后进撤销栈
    pub(crate) fn tb_commit(&mut self, idx: usize, draft: sheetcore::textbox::TextBox) {
        if !self.object_edit_allowed("修改文本框") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut changed = false;
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            if let Some(tb) = sh.textboxes.get_mut(idx) {
                if *tb != draft {
                    *tb = draft;
                    changed = true;
                }
                sh.textboxes_dirty |= changed;
            }
        }
        if !changed {
            return;
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: "修改文本框".into(),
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
        if self.net.is_some() {
            self.set_status_warn(
                "文本框已更新（协作期间形状修改仅保留在本机，暂不同步给其他成员）",
            );
        } else {
            self.status = "文本框已更新".into();
        }
    }

    /// 文本框拖动开始：手柄优先（缩放），其次点在框里（移动），绘制模式从起点画新框。
    /// 坐标是表格坐标（像素，相对表格原点）。
    pub(crate) fn tb_drag_begin(
        &mut self,
        pos: egui::Pos2,
        rects: &[(usize, (f32, f32, f32, f32))],
        tbs: &[sheetcore::textbox::TextBox],
    ) -> Option<TbDrag> {
        // 1) 已选中文本框的手柄
        if let Some(i) = self.interaction.tb_sel {
            if let Some((_, (x, y, w, h))) = rects.iter().find(|(k, _)| *k == i) {
                let r = Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h));
                if let Some(mode) = chart_handle_at(r, pos) {
                    if !self.object_edit_allowed("调整文本框") {
                        return None;
                    }
                    return Some(TbDrag {
                        idx: i,
                        mode,
                        start: pos,
                        rect: (*x, *y, x + w, y + h),
                        before: tbs.to_vec(),
                    });
                }
            }
        }
        // 2) 绘制模式：mode 5 表示拖动右下角，起始矩形退化为点，首帧新建后固定 idx 避免每帧重复插入
        if self.interaction.tb_insert {
            if !self.object_edit_allowed("插入文本框") {
                self.interaction.tb_insert = false;
                return None;
            }
            return Some(TbDrag {
                idx: usize::MAX,
                mode: 5,
                start: pos,
                rect: (pos.x, pos.y, pos.x, pos.y),
                before: tbs.to_vec(),
            });
        }
        // 3) 点在框里：选中并整体移动
        for (i, (x, y, w, h)) in rects.iter().rev() {
            let r = Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h));
            if r.contains(pos) {
                if !self.object_edit_allowed("移动文本框") {
                    return None;
                }
                self.interaction.tb_sel = Some(*i);
                return Some(TbDrag {
                    idx: *i,
                    mode: 0,
                    start: pos,
                    rect: (*x, *y, x + w, y + h),
                    before: tbs.to_vec(),
                });
            }
        }
        None
    }

    /// 拖动中：按手柄方向改矩形，写回模型（松手才进撤销栈）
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
        let sh = self.wb.sheet_mut(self.sheet_idx);
        if d.idx == usize::MAX {
            let mut tb = sheetcore::textbox::TextBox {
                name: format!("文本框 {}", sh.textboxes.len() + 1),
                id: sh.textboxes.iter().map(|t| t.id).max().unwrap_or(1) + 1,
                ..Default::default()
            };
            tb.set_rect_px(&cols, &rows, x0, y0, x1 - x0, y1 - y0);
            sh.textboxes.push(tb);
            sh.textboxes_dirty = true;
            let new_idx = sh.textboxes.len() - 1;
            d.idx = new_idx;
            self.interaction.tb_sel = Some(new_idx);
        } else if let Some(tb) = sh.textboxes.get_mut(d.idx) {
            tb.set_rect_px(&cols, &rows, x0, y0, x1 - x0, y1 - y0);
            sh.textboxes_dirty = true;
        }
    }

    /// 松手：变化进撤销栈；绘制模式结束后直接打开编辑框
    pub(crate) fn tb_drag_end(&mut self, mut d: TbDrag) {
        if d.idx == usize::MAX {
            // 绘制模式：拖出来的就是最后一个
            if let Some(last) = self.wb.sheet(self.sheet_idx).textboxes.len().checked_sub(1) {
                d.idx = last;
                self.interaction.tb_sel = Some(last);
            }
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        if after != d.before {
            let label = if d.mode == 0 { "移动文本框" } else { "调整文本框大小" };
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
                        before: d.before,
                        after,
                    }),
                    refresh_sizes: None,
                },
                false,
                sheetcore::tx::RecalcScope::None,
                false,
            );
            if self.net.is_some() {
                self.set_status_warn(format!(
                    "{label}（协作期间形状修改仅保留在本机，暂不同步给其他成员）"
                ));
            } else {
                self.status = format!("{label}（保存后写回 Excel）");
            }
        }
        if self.interaction.tb_insert {
            self.interaction.tb_insert = false;
            self.tb_open_edit(d.idx);
        }
    }

    /// 删除选中的文本框
    pub(crate) fn tb_delete(&mut self, idx: usize) {
        if !self.object_edit_allowed("删除文本框") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        if idx >= before.len() {
            return;
        }
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.textboxes.remove(idx);
            sh.textboxes_dirty = true;
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: "删除文本框".into(),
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
        self.interaction.tb_sel = None;
        if self.net.is_some() {
            self.set_status_warn("已删除文本框（协作期间形状修改仅保留在本机，暂不同步给其他成员）");
        } else {
            self.status = "已删除文本框".into();
        }
    }

    /// 文本框对话框：文字 / 字号 / 粗斜体 / 颜色 / 填充 / 边框 / 对齐 / 换行
    pub(crate) fn tb_dialog(&mut self, ctx: &egui::Context) {
        let Some((idx, mut d)) = self.dialogs.collab_chart_app.tb_dlg.clone() else {
            return;
        };
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut ok = false;
        let mut del = false;
        ui_kit::window(
            ctx,
            if en {
                "Format Shape & Text Box"
            } else {
                "设置形状与文本框"
            },
            if en { 460.0_f32 } else { 440.0_f32 },
        )
        .open(&mut open)
        .resizable(false)
        .show(ctx, |ui| {
            ui_kit::field(ui, if en { "Shape" } else { "形状" }, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for k in sheetcore::textbox::ShapeKind::ALL {
                        let k_label = if en {
                            match k {
                                sheetcore::textbox::ShapeKind::TextBox => "Text Box",
                                sheetcore::textbox::ShapeKind::Rect => "Rectangle",
                                sheetcore::textbox::ShapeKind::RoundedRect => "Rounded Rect",
                                sheetcore::textbox::ShapeKind::RightArrow => "Right Arrow",
                                sheetcore::textbox::ShapeKind::Line => "Line",
                                sheetcore::textbox::ShapeKind::Ellipse => "Oval",
                                sheetcore::textbox::ShapeKind::Diamond => "Diamond",
                                sheetcore::textbox::ShapeKind::Callout => "Callout",
                            }
                        } else {
                            k.label()
                        };
                        if ui.selectable_label(d.kind == k, k_label).clicked() {
                            d.kind = k;
                        }
                    }
                });
            });
            ui_kit::field(ui, if en { "Text" } else { "文字" }, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut d.text)
                        .desired_rows(3)
                        .desired_width(300.0)
                        .hint_text(if en {
                            "Multiple lines supported"
                        } else {
                            "可以分多行"
                        }),
                );
            });
            ui.horizontal(|ui| {
                ui_kit::field(ui, if en { "Size" } else { "字号" }, |ui| {
                    let mut v = d.size as f64;
                    if ui_kit::spin(ui, &mut v, 6.0, 72.0, 1.0, 64.0) {
                        d.size = v as f32;
                    }
                });
                ui.checkbox(&mut d.bold, if en { "Bold" } else { "粗体" });
                ui.checkbox(&mut d.italic, if en { "Italic" } else { "斜体" });
                ui.checkbox(&mut d.wrap, if en { "Wrap Text" } else { "自动换行" });
            });
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if en { "Align" } else { "对齐" })
                        .size(12.0)
                        .weak(),
                );
                let aligns = if en {
                    [(0u8, "Left"), (1, "Center"), (2, "Right")]
                } else {
                    [(0u8, "左"), (1, "中"), (2, "右")]
                };
                for (v, name) in aligns {
                    if ui.radio(d.align == v, name).clicked() {
                        d.align = v;
                    }
                }
            });
            ui.add_space(2.0);
            let swatch_row = |ui: &mut egui::Ui, title: &str, cur: &mut Option<[u8; 3]>| {
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(if en { 84.0_f32 } else { 64.0_f32 }, 20.0),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.label(egui::RichText::new(title).size(12.0).weak());
                        },
                    );
                    if ui.radio(cur.is_none(), if en { "None" } else { "无" }).clicked() {
                        *cur = None;
                    }
                    for c in [
                        [0x00, 0x00, 0x00],
                        [0xFF, 0xFF, 0xFF],
                        [0xFF, 0xF2, 0xCC],
                        [0xDE, 0xEB, 0xF7],
                        [0x00, 0xB0, 0x50],
                        [0xFF, 0x00, 0x00],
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
            let mut fill = d.fill;
            swatch_row(ui, if en { "Fill" } else { "填充" }, &mut fill);
            d.fill = fill;
            let mut line = d.line;
            swatch_row(ui, if en { "Border" } else { "边框" }, &mut line);
            d.line = line;
            ui_kit::footer(ui, |ui| {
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
        if ok {
            self.tb_commit(idx, d);
            self.dialogs.collab_chart_app.tb_dlg = None;
            return;
        }
        self.dialogs.collab_chart_app.tb_dlg = if open { Some((idx, d)) } else { None };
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
        assert_eq!(app.interaction.pic_sel, Some(0));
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
}
