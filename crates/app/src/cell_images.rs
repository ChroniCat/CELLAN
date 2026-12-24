pub(crate) mod batch_ui;
pub(crate) mod worker;
#[cfg(test)]
mod batch_tests;

use crate::{ImgCache, ImgTexState, SheetApp};
use anyhow::{Result, ensure};
use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use sheetcore::cell_images::{CellImage, ImageSpec};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, mpsc},
};

const LIMIT: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct ImageLinks {
    allowed: HashSet<u64>,
    pending: HashMap<(u64, String), mpsc::Receiver<Result<CellImage, String>>>,
    ready: HashMap<(u64, String), Result<CellImage, String>>,
    order: VecDeque<(u64, String)>,
    bytes: usize,
}
impl ImageLinks {
    pub(super) fn forget(&mut self, uid: u64) {
        self.allowed.remove(&uid);
        self.pending.retain(|(doc, _), _| *doc != uid);
        self.ready.retain(|(doc, _), _| *doc != uid);
        self.order.retain(|(doc, _)| *doc != uid);
        self.bytes = self
            .ready
            .values()
            .filter_map(|v| v.as_ref().ok())
            .map(|v| v.data.len())
            .sum();
    }

    fn request(
        &mut self,
        uid: u64,
        source: &str,
        ctx: &egui::Context,
    ) -> Result<Option<CellImage>, &'static str> {
        if !self.allowed.contains(&uid) {
            return Err("#BLOCKED!");
        }
        let key = (uid, source.to_owned());
        if let Some(asset) = self.ready.get(&key) {
            return asset.as_ref().cloned().map(Some).map_err(|_| "#CONNECT!");
        }
        if let Some(rx) = self.pending.get(&key) {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("图片加载中断".into())),
            };
            if let Some(result) = result {
                self.pending.remove(&key);
                let img = result.as_ref().cloned().map(Some).map_err(|_| "#CONNECT!");
                self.bytes += result.as_ref().map_or(0, |a| a.data.len());
                self.order.push_back(key.clone());
                self.ready.insert(key, result);
                while self.bytes > 128 * 1024 * 1024 || self.order.len() > 256 {
                    let Some(old) = self.order.pop_front() else {
                        break;
                    };
                    if let Some(Ok(a)) = self.ready.remove(&old) {
                        self.bytes -= a.data.len();
                    }
                }
                return img;
            }
        } else if self.pending.len() < 4 {
            let (send, recv) = mpsc::channel();
            self.pending.insert(key.clone(), recv);
            let ctx = ctx.clone();
            crate::bg_gate::spawn_named("cellan-cell-images", move || {
                let image = download_image(&key.1)
                    .and_then(|data| make_asset(data, String::new()))
                    .map_err(|e| e.to_string());
                let _ = send.send(image);
                ctx.request_repaint();
            });
        }
        Ok(None)
    }
}

fn image_header(data: &[u8]) -> Result<(&'static str, u32, u32)> {
    let reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let ext = match reader.format() {
        Some(image::ImageFormat::Jpeg) => "jpeg",
        Some(image::ImageFormat::Png) => "png",
        Some(image::ImageFormat::Gif) => "gif",
        Some(image::ImageFormat::Bmp) => "bmp",
        Some(image::ImageFormat::Tiff) => "tiff",
        Some(image::ImageFormat::Ico) => "ico",
        Some(image::ImageFormat::WebP) => "webp",
        _ => anyhow::bail!("不支持的图像格式"),
    };
    let (width, height) = reader.into_dimensions()?;
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
        "图片像素数过大"
    );
    Ok((ext, width, height))
}

pub(super) fn check_shared_asset(asset: &CellImage) -> Result<()> {
    let (actual, _, _) = image_header(asset.data.as_slice())?;
    let ext = asset.ext.to_ascii_lowercase();
    ensure!(actual == ext || matches!((actual,ext.as_str()), ("jpeg","jpg") | ("tiff","tif")),
        "单元格图片内容与扩展名不匹配");
    // The OOXML extent is a display size and may differ from the encoded raster.
    ensure!(u64::from(asset.width) * u64::from(asset.height) <= 64 * 1024 * 1024, "图片显示尺寸过大");
    Ok(())
}

fn decode_ico_embedded_png(data: &[u8]) -> Option<image::DynamicImage> {
    if data.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([data[0], data[1]]);
    let ty = u16::from_le_bytes([data[2], data[3]]);
    let count = usize::from(u16::from_le_bytes([data[4], data[5]]));
    if reserved != 0 || ty != 1 || count == 0 || data.len() < 6 + count * 16 {
        return None;
    }
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let base = 6 + i * 16;
        let w = if data[base] == 0 { 256u32 } else { u32::from(data[base]) };
        let h = if data[base + 1] == 0 { 256u32 } else { u32::from(data[base + 1]) };
        let size = u32::from_le_bytes([
            data[base + 8],
            data[base + 9],
            data[base + 10],
            data[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            data[base + 12],
            data[base + 13],
            data[base + 14],
            data[base + 15],
        ]) as usize;
        let Some(end) = offset.checked_add(size) else {
            continue;
        };
        if end > data.len() {
            continue;
        }
        let slice = &data[offset..end];
        if slice.starts_with(b"\x89PNG\r\n\x1a\n") {
            let area = w * h;
            if best.is_none_or(|(best_area, _)| area > best_area) {
                best = Some((area, slice));
            }
        }
    }
    let (_, png_slice) = best?;
    image::load_from_memory_with_format(png_slice, image::ImageFormat::Png).ok()
}

pub(crate) fn decode_image_for_transcode(
    data: &[u8],
    format: Option<image::ImageFormat>,
) -> Result<image::DynamicImage> {
    match image::load_from_memory(data) {
        Ok(img) => Ok(img),
        Err(err) => {
            if format == Some(image::ImageFormat::Ico)
                && let Some(img) = decode_ico_embedded_png(data)
            {
                return Ok(img);
            }
            Err(err.into())
        }
    }
}

pub(super) fn make_asset(data: Vec<u8>, alt: String) -> Result<CellImage> {
    ensure!(data.len() <= LIMIT, "图片大于 32 MiB");
    let (ext, width, height) = image_header(&data)?;
    // WebP/TIFF/ICO 在 WPS/Excel 及 PDF 打印链路中不受普遍支持，嵌入时统一转为 PNG。
    if matches!(ext, "webp" | "tiff" | "ico") {
        let fmt = match ext {
            "webp" => Some(image::ImageFormat::WebP),
            "tiff" => Some(image::ImageFormat::Tiff),
            "ico" => Some(image::ImageFormat::Ico),
            _ => None,
        };
        let decoded = decode_image_for_transcode(&data, fmt)?;
        let (w, h) = (decoded.width().max(1), decoded.height().max(1));
        ensure!(u64::from(w) * u64::from(h) <= 64 * 1024 * 1024, "图片像素数过大");
        let mut cursor = std::io::Cursor::new(Vec::new());
        decoded.write_to(&mut cursor, image::ImageFormat::Png)?;
        let png = cursor.into_inner();
        ensure!(png.len() <= LIMIT, "转码后的 PNG 图片大于 32 MiB");
        return Ok(CellImage {
            data: Arc::new(png),
            ext: "png".into(),
            width: w,
            height: h,
            alt,
        });
    }
    Ok(CellImage {
        data: Arc::new(data),
        ext: ext.into(),
        width,
        height,
        alt,
    })
}

pub(super) fn allocate_cell_image_id(wb: &sheetcore::Workbook, asset: &CellImage) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(asset.data.as_slice());
    hash.update(asset.alt.as_bytes());
    let base_id = format!("ID_{}", hex::encode_upper(&hash.finalize()[..16]));
    let mut id = base_id.clone();
    let mut suffix = 1u32;
    while wb
        .cell_images
        .get(&id)
        .is_some_and(|existing| existing.data.as_slice() != asset.data.as_slice())
    {
        id = format!("{base_id}_{suffix}");
        suffix = suffix.saturating_add(1);
    }
    id
}

pub(super) fn load_cell_image_file(path: &std::path::Path) -> Result<CellImage> {
    ensure!(
        std::fs::metadata(path)?.len() <= LIMIT as u64,
        "图片大于 32 MiB"
    );
    make_asset(
        std::fs::read(path)?,
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    )
}

impl SheetApp {
    pub(super) fn choose_cell_image(&mut self) {
        if !self.write_preflight(&[self.sel], "插入单元格图片")
            || self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入单元格图片")
        {
            return;
        }
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter(
                "图片",
                &[
                    "png", "jpg", "jpeg", "bmp", "gif", "tif", "tiff", "ico", "webp",
                ],
            )
            .pick_files()
        {
            if !paths.is_empty() {
                self.insert_cell_image_files_at(&paths, self.sel);
            }
        }
    }
    pub(super) fn replay_local_image_in_room(&mut self) -> Option<bool> {
        let next = self.undo.pending_local_image_redo(&self.wb)?;
        let (entry, patch) = match next {
            Ok(next) => next,
            Err(reason) => { self.status=reason.into(); return Some(false); }
        };
        if self.doc.collab.shift_intro.conditional_queue.iter().any(|q| q.local_image_redo==Some(entry)) {
            self.status="正在等待宿主确认图片重做".into();
            return Some(true);
        }
        let Ok(id)=getrandom::u64() else { self.status="无法创建图片协作事务".into(); return Some(false) };
        let submitted=self.queue_room_paste(id,sheetcore::sync::CellShiftPhase::Forward,
            Arc::new(sheetcore::tx::RoomTxPatch::ConditionalPaste(patch)),None);
        if submitted && let Some(last)=self.doc.collab.shift_intro.conditional_queue.back_mut() {
            last.local_image_redo=Some(entry);
        }
        Some(submitted)
    }

    #[cfg(test)]
    pub(super) fn insert_cell_image(&mut self, asset: CellImage) -> Result<()> {
        self.insert_cell_image_at(self.sel, asset)
    }

    pub(super) fn insert_cell_image_at(
        &mut self,
        target: (u32, u32),
        asset: CellImage,
    ) -> Result<()> {
        let target = self.merge_anchor_at(target.0, target.1);
        ensure!(
            !self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入单元格图片")
                && self.write_preflight(&[target], "插入单元格图片"),
            "{}",
            self.status
        );
        let id = allocate_cell_image_id(&self.wb, &asset);
        let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
        let existed = self.wb.cell_images.contains_key(&id);
        let cell = sheetcore::model::Cell {
            formula: Some(formula.into()),
            value: sheetcore::model::Value::Text(asset.alt.clone().into()),
        };
        if self.net.is_some() || self.doc.collab.room_lost {
            let original = self.wb.clone();
            self.wb.cell_images.insert(id, asset);
            self.wb
                .sheet_mut(self.sheet_idx)
                .set(target.0, target.1, cell);
            ensure!(
                self.submit_room_paste(original, false, false),
                "{}",
                self.status
            );
            return Ok(());
        }
        self.wb.cell_images.insert(id.clone(), asset.clone());
        let batch = sheetcore::tx::CellBatchIntent {
            sheet: self.sheet_idx,
            writes: vec![sheetcore::tx::CellWrite::cell(target.0, target.1, cell)],
        };
        match self.execute_cell_batch_tx(
            batch,
            Some("插入单元格图片".into()),
            (self.sheet_idx, target.0, target.1),
        ) {
            Ok((entry_id, _)) => {
                self.wb.retired_cell_images.remove(&id);
                if self.wb.cell_image_catalog.insert(id.clone()) {
                    self.undo.attach_added_image(entry_id, id, asset);
                }
            }
            Err(e) => {
                if !existed {
                    self.wb.cell_images.remove(&id);
                }
                anyhow::bail!("{e:?}");
            }
        }
        self.status = "已插入单元格图片".into();
        Ok(())
    }

    /// 批量从本地图片文件嵌入到目标单元格起连续可见行（`DISPIMG`）。返回成功插入的图片数。
    pub(super) fn insert_cell_image_files_at(
        &mut self,
        paths: &[std::path::PathBuf],
        anchor: (u32, u32),
    ) -> usize {
        if paths.is_empty()
            || self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入单元格图片")
        {
            return 0;
        }
        let mut loaded = Vec::with_capacity(paths.len());
        let mut first_err: Option<String> = None;
        for path in paths {
            match load_cell_image_file(path) {
                Ok(asset) => loaded.push(asset),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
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

        // 计算目标连续可见行（尊重合并单元格高度，避免覆盖同一合并区）
        let mut targets = Vec::with_capacity(loaded.len());
        let mut cur_r = anchor.0.min(1_048_575);
        let col = anchor.1.min(16_383);
        for _ in 0..loaded.len() {
            let (mr1, mc1, mr2, _) = self
                .merge_rect_at(cur_r, col)
                .unwrap_or((cur_r, col, cur_r, col));
            targets.push((mr1, mc1));
            let next_start = mr2.saturating_add(1);
            if next_start > 1_048_575 {
                break;
            }
            match self.wb.sheet(self.sheet_idx).rows.next_visible(next_start) {
                Some(nr) if nr <= 1_048_575 => cur_r = nr,
                _ => break,
            }
        }
        if targets.is_empty() || !self.write_preflight(&targets, "插入单元格图片") {
            return 0;
        }
        let count = loaded.len().min(targets.len());
        loaded.truncate(count);
        targets.truncate(count);

        let failed = paths.len().saturating_sub(count);
        let first_target = targets[0];

        if self.net.is_some() || self.doc.collab.room_lost {
            let original = self.wb.clone();
            for (&target, asset) in targets.iter().zip(loaded.into_iter()) {
                let id = allocate_cell_image_id(&self.wb, &asset);
                let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
                let cell = sheetcore::model::Cell {
                    formula: Some(formula.into()),
                    value: sheetcore::model::Value::Text(asset.alt.clone().into()),
                };
                self.wb.cell_images.insert(id, asset);
                self.wb
                    .sheet_mut(self.sheet_idx)
                    .set(target.0, target.1, cell);
            }
            if !self.submit_room_paste(original, false, false) {
                return 0;
            }
            self.sel = first_target;
            self.sel_end = first_target;
            self.doc.view.extra_sel.clear();
            self.clear_canvas_focus();
            self.status = if count == 1 && failed == 0 {
                format!(
                    "已将图片嵌入单元格 {}",
                    crate::cell_name(first_target.0, first_target.1)
                )
            } else if failed == 0 {
                format!(
                    "已从 {} 起嵌入 {} 张单元格图片",
                    crate::cell_name(first_target.0, first_target.1),
                    count
                )
            } else {
                format!(
                    "已从 {} 起嵌入 {} 张单元格图片（{} 张失败）",
                    crate::cell_name(first_target.0, first_target.1),
                    count,
                    failed
                )
            };
            return count;
        }

        let mut cell_writes = Vec::with_capacity(count);
        let mut added_cell_images = sheetcore::cell_images::Assets::new();
        let mut local_ids: std::collections::BTreeMap<String, Arc<Vec<u8>>> = self
            .wb
            .cell_images
            .iter()
            .map(|(k, v)| (k.clone(), v.data.clone()))
            .collect();
        for (&target, asset) in targets.iter().zip(loaded.into_iter()) {
            let base = allocate_cell_image_id(&self.wb, &asset);
            let mut id = base.clone();
            let mut suffix = 1u32;
            while local_ids
                .get(&id)
                .is_some_and(|existing| existing.as_slice() != asset.data.as_slice())
            {
                id = format!("{base}_{suffix}");
                suffix = suffix.saturating_add(1);
            }
            local_ids
                .entry(id.clone())
                .or_insert_with(|| asset.data.clone());
            let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
            let cell = sheetcore::model::Cell {
                formula: Some(formula.into()),
                value: sheetcore::model::Value::Text(asset.alt.clone().into()),
            };
            cell_writes.push(sheetcore::tx::CellWrite::cell(target.0, target.1, cell));
            added_cell_images.entry(id).or_insert(asset);
        }
        let label = if count == 1 {
            "插入单元格图片".to_owned()
        } else {
            format!("批量插入 {count} 张单元格图片")
        };
        let intent = sheetcore::image_batch::ImageBatchIntent {
            sheet: self.sheet_idx,
            label,
            cell_writes,
            added_cell_images,
            retire_cell_image_ids: Vec::new(),
            pictures_after: None,
            hydrated_before_pictures: None,
            row_heights: Vec::new(),
        };
        match self.execute_image_batch_tx(intent, (self.sheet_idx, first_target.0, first_target.1))
        {
            Ok(_) => {
                self.sel = first_target;
                self.sel_end = first_target;
                self.doc.view.extra_sel.clear();
                self.clear_canvas_focus();
                self.status = if count == 1 && failed == 0 {
                    format!(
                        "已将图片嵌入单元格 {}（可撤销）",
                        crate::cell_name(first_target.0, first_target.1)
                    )
                } else if failed == 0 {
                    format!(
                        "已从 {} 起嵌入 {} 张单元格图片（可撤销）",
                        crate::cell_name(first_target.0, first_target.1),
                        count
                    )
                } else {
                    format!(
                        "已从 {} 起嵌入 {} 张单元格图片（{} 张失败，可撤销）",
                        crate::cell_name(first_target.0, first_target.1),
                        count,
                        failed
                    )
                };
                count
            }
            Err(e) => {
                self.status = e.message().to_owned();
                0
            }
        }
    }
    pub(super) fn enable_image_links(&mut self) {
        self.caches.image_links.allowed.insert(self.doc_uid);
        self.caches.image_links
            .ready
            .retain(|(doc, _), res| *doc != self.doc_uid || res.is_ok());
        self.caches.image_links
            .order
            .retain(|k| self.caches.image_links.ready.contains_key(k));
        self.status = "已允许此工作簿从 HTTPS 来源加载 IMAGE 图片".into();
    }
    pub(super) fn paint_cell_image(
        &mut self,
        spec: ImageSpec,
        rect: Rect,
        painter: &egui::Painter,
        ctx: &egui::Context,
        bg: Color32,
        dump: bool,
    ) {
        let asset = if spec.remote {
            match self.caches.image_links.request(self.doc_uid, &spec.source, ctx) {
                Ok(img) => img,
                Err(status) => {
                    let clip = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
                    clip.rect_filled(rect.shrink(1.), 0., bg);
                    clip.text(
                        rect.left_center() + Vec2::new(2., 0.),
                        egui::Align2::LEFT_CENTER,
                        status,
                        egui::FontId::proportional(13. * self.doc.view.zoom),
                        Color32::from_rgb(145, 56, 43),
                    );
                    return;
                }
            }
        } else {
            self.wb.cell_images.get(&spec.source).cloned()
        };
        let Some(asset) = asset else {
            return;
        };
        let size = Vec2::new(asset.width as f32, asset.height as f32);
        let fit = rect.shrink(1.0);
        if !fit.is_positive() {
            return;
        }
        let draw_size = match spec.size {
            1 => fit.size(),
            2 => size * self.doc.view.zoom,
            3 => {
                let w = spec
                    .width
                    .unwrap_or_else(|| spec.height.unwrap_or(size.y) * size.x / size.y);
                let h = spec.height.unwrap_or(w * size.y / size.x);
                Vec2::new(w, h) * self.doc.view.zoom
            }
            _ => size * (fit.width() / size.x).min(fit.height() / size.y),
        };
        let target = if spec.size < 2 {
            Rect::from_center_size(fit.center(), draw_size)
        } else {
            Rect::from_min_size(fit.min, draw_size)
        };
        let dim = ImgCache::bucket_dim(draw_size.x.max(draw_size.y) * ctx.pixels_per_point());
        let key = format!(
            "cellimage/{}/{}/{}@{dim}",
            self.doc_uid,
            spec.source,
            Arc::as_ptr(&asset.data) as usize
        );
        if let ImgTexState::Ready(tex) = self.mem_texture_state(&key, &asset.data, dim, dump, ctx) {
            painter.rect_filled(fit, 0., bg);
            painter.image(
                tex.id(),
                target,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1., 1.)),
                Color32::WHITE,
            );
        }
    }

    /// Open (or switch tab inside) the unified Batch Cell Image Companion Tools dialog.
    pub(crate) fn open_batch_image_tools(&mut self, tab: batch_ui::BatchImageTab) {
        if !self.finish_pending_edit() {
            return;
        }
        let sel_rects = self.sel_rects();
        let selected_pics = self.selected_floating_picture_indices();
        let view = batch_ui::BatchImageView {
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            book: &self.wb,
            sheet: self.sheet_idx,
            active: self.sel,
            sel_rects: &sel_rects,
            selected_pics: &selected_pics,
            finish_pending_calc: self.wb.calc_pending && !self.wb.calc_manual,
            in_collab: self.net.is_some(),
            room_lost: self.doc.collab.room_lost,
        };
        if let Some(dlg) = self.dialogs.data.batch_image_tools.as_mut()
            && dlg.doc_uid == self.doc_uid
        {
            dlg.switch_tab(tab, &view);
            return;
        }
        self.dialogs.data.batch_image_tools =
            Some(Box::new(batch_ui::BatchImageToolsDialog::new(tab, &view)));
    }

    fn selected_floating_picture_indices(&self) -> Vec<usize> {
        match self.interaction.canvas_focus() {
            crate::app_state::CanvasFocus::Picture(pi) => vec![*pi],
            crate::app_state::CanvasFocus::Objects { pictures, .. } => pictures.clone(),
            _ => Vec::new(),
        }
    }

    /// Render and drive the Batch Cell Image Companion Tools dialog each frame.
    pub(crate) fn draw_batch_image_tools_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.data.batch_image_tools.take() else {
            return;
        };
        if dlg.doc_uid != self.doc_uid {
            return;
        }
        let sel_rects = self.sel_rects();
        let selected_pics = self.selected_floating_picture_indices();
        let event = {
            let view = batch_ui::BatchImageView {
                doc_uid: self.doc_uid,
                wb_epoch: self.workspace.wb_epoch,
                book: &self.wb,
                sheet: self.sheet_idx,
                active: self.sel,
                sel_rects: &sel_rects,
                selected_pics: &selected_pics,
                finish_pending_calc: self.wb.calc_pending && !self.wb.calc_manual,
                in_collab: self.net.is_some(),
                room_lost: self.doc.collab.room_lost,
            };
            dlg.show(ctx, &view)
        };
        match event {
            batch_ui::BatchImageEvent::None => {
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::Close => {}
            batch_ui::BatchImageEvent::PickMatchFolder => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    dlg.set_match_folder(dir);
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::PickExportFolder => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    dlg.set_export_folder(dir);
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::OpenFolder(dir) => {
                #[cfg(all(windows, not(test)))]
                {
                    let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
                }
                #[cfg(not(all(windows, not(test))))]
                {
                    let _ = &dir;
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::CommitMatch(prepared) => {
                match self.commit_prepared_match_images(prepared) {
                    Ok(msg) => dlg.set_commit_success(msg),
                    Err(err) => dlg.set_commit_error(err),
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::CommitConvert(prepared) => {
                match self.commit_prepared_convert_images(prepared) {
                    Ok(msg) => dlg.set_commit_success(msg),
                    Err(err) => dlg.set_commit_error(err),
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
        }
    }

    /// Pre-verified commit entry for Tool 1 (Batch Match & Insert).
    pub(crate) fn commit_prepared_match_images(
        &mut self,
        mut prepared: worker::PreparedMatchCommit,
    ) -> std::result::Result<String, String> {
        if !prepared
            .stamp
            .matches(self.doc_uid, self.workspace.wb_epoch, &self.wb)
        {
            return Err("工作表在图片解码期间已发生变更，请重新预览后再提交".into());
        }
        if self.doc.collab.room_lost {
            return Err("协作连接已断开，请重连后再执行批量插图".into());
        }
        let sheet = prepared.intent.sheet;
        let coords: Vec<(u32, u32)> = prepared
            .intent
            .cell_writes
            .iter()
            .map(|w| (w.row, w.col))
            .collect();
        if !self.write_preflight_on_op(
            sheet,
            &coords,
            "批量匹配插图",
            Some(sheetcore::protection::ProtOp::EditObjects),
        ) {
            return Err(self.status.clone());
        }
        if !prepared.intent.row_heights.is_empty()
            && !self.write_preflight_on_op(
                sheet,
                &[],
                "批量插图调整行高",
                Some(sheetcore::protection::ProtOp::FormatRows),
            )
        {
            return Err(self.status.clone());
        }

        let failed_tail = if prepared.failed_items.is_empty() {
            String::new()
        } else {
            format!("（{} 张解码失败已跳过）", prepared.failed_items.len())
        };

        if prepared.mode == sheetcore::image_batch::BatchInsertMode::Floating {
            if prepared.appended_pictures.is_empty() {
                return Err("没有可插入的浮动图片".into());
            }
            let mut after_pics = self.wb.sheet(sheet).pictures.clone();
            after_pics.extend(std::mem::take(&mut prepared.appended_pictures));
            if self.net.is_some() {
                let patch = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_pictures(
                    &self.wb,
                    sheet,
                    &after_pics,
                    Vec::new(),
                    &prepared.intent.label,
                )
                .map_err(|e| e.message())?;
                self.submit_canvas_objects_in_room(patch)?;
                let msg = format!(
                    "已提交协作批量插入 {} 张浮动图片，等待主持人确认…{failed_tail}",
                    prepared.inserted_count
                );
                self.status = msg.clone();
                return Ok(msg);
            }
            prepared.intent.pictures_after = Some((after_pics, Vec::new()));
        } else if self.net.is_some() {
            if !prepared.intent.row_heights.is_empty() {
                return Err(
                    "协作模式下插图暂不支持同时自动调整行高，请取消勾选后重试".into(),
                );
            }
            self.submit_cell_image_batch_in_room(
                sheet,
                prepared.intent.cell_writes,
                prepared.intent.added_cell_images,
            )?;
            let msg = format!(
                "已提交协作批量插入 {} 张单元格图片，等待主持人确认…{failed_tail}",
                prepared.inserted_count
            );
            self.status = msg.clone();
            return Ok(msg);
        }

        let focus = coords
            .first()
            .map_or((sheet, self.sel.0, self.sel.1), |&(r, c)| (sheet, r, c));
        let inserted = prepared.inserted_count;
        let is_floating = prepared.mode == sheetcore::image_batch::BatchInsertMode::Floating;
        let outcome = self
            .execute_image_batch_tx(prepared.intent, focus)
            .map_err(|e| e.message().to_owned())?;
        if outcome.entry_id == 0 {
            return Err("操作未产生任何变更".into());
        }
        self.clear_canvas_focus();
        let msg = if is_floating {
            format!("已批量插入 {inserted} 张浮动图片（单步可撤销）{failed_tail}")
        } else {
            format!("已批量插入 {inserted} 张单元格图片（单步可撤销）{failed_tail}")
        };
        self.status = msg.clone();
        Ok(msg)
    }

    /// Pre-verified commit entry for Tool 2 (Floating <-> Embedded Atomic Conversion).
    pub(crate) fn commit_prepared_convert_images(
        &mut self,
        mut prepared: worker::PreparedConvertCommit,
    ) -> std::result::Result<String, String> {
        if !prepared
            .stamp
            .matches(self.doc_uid, self.workspace.wb_epoch, &self.wb)
        {
            return Err("工作表在图片转换准备期间已发生变更，请重新检查后再提交".into());
        }
        if self.doc.collab.room_lost {
            return Err("协作连接已断开，请重连后再执行图片互转".into());
        }
        let sheet = prepared.intent.sheet;
        let coords: Vec<(u32, u32)> = prepared
            .intent
            .cell_writes
            .iter()
            .map(|w| (w.row, w.col))
            .collect();
        if !self.write_preflight_on_op(
            sheet,
            &coords,
            "图片互转",
            Some(sheetcore::protection::ProtOp::EditObjects),
        ) {
            return Err(self.status.clone());
        }

        if prepared.direction == sheetcore::image_batch::ConvertDirection::EmbeddedToFloating {
            if self.net.is_some() && prepared.clear_source_cell {
                return Err(
                    "协作模式下清除原单元格的嵌图转浮图请先退出协作，或改选「保留原格内嵌图」"
                        .into(),
                );
            }
            if prepared.appended_pictures.is_empty() {
                return Err("没有可转换的图片".into());
            }
            let mut after_pics = self.wb.sheet(sheet).pictures.clone();
            after_pics.extend(std::mem::take(&mut prepared.appended_pictures));
            if self.net.is_some() {
                let patch = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_pictures(
                    &self.wb,
                    sheet,
                    &after_pics,
                    Vec::new(),
                    &prepared.intent.label,
                )
                .map_err(|e| e.message())?;
                self.submit_canvas_objects_in_room(patch)?;
                let msg = format!(
                    "已提交协作生成 {} 张浮动图片，等待主持人确认…",
                    prepared.converted_count
                );
                self.status = msg.clone();
                return Ok(msg);
            }
            prepared.intent.pictures_after = Some((after_pics, Vec::new()));
        } else if self.net.is_some() {
            if prepared.converted_count == 1
                && let Some(single) = prepared.single_collab_embed
            {
                let patch =
                    sheetcore::canvas_sync::CanvasObjectsPatch::prepare_embed_picture_to_cell(
                        &self.wb,
                        sheet,
                        single.pic_index,
                        single.anchor,
                        single.image_id,
                        single.image_asset,
                        &prepared.intent.label,
                    )
                    .map_err(|e| e.message())?;
                self.submit_canvas_objects_in_room(patch)?;
                let msg = "已提交协作浮图转嵌图，等待主持人确认…".to_owned();
                self.status = msg.clone();
                return Ok(msg);
            }
            return Err(
                "协作模式下暂不支持单次批量转换多张浮动图片，请先退出协作或逐张嵌入".into(),
            );
        }

        let focus = coords
            .first()
            .map_or((sheet, self.sel.0, self.sel.1), |&(r, c)| (sheet, r, c));
        let count = prepared.converted_count;
        let dir = prepared.direction;
        let outcome = self
            .execute_image_batch_tx(prepared.intent, focus)
            .map_err(|e| e.message().to_owned())?;
        if outcome.entry_id == 0 {
            return Err("操作未产生任何变更".into());
        }
        self.clear_canvas_focus();
        self.dialogs.collab_chart_app.pic_crop_dlg = None;
        let msg = match dir {
            sheetcore::image_batch::ConvertDirection::FloatingToEmbedded => {
                format!("已将 {count} 张浮动图片转为单元格内嵌图片（单步可撤销）")
            }
            sheetcore::image_batch::ConvertDirection::EmbeddedToFloating => {
                format!("已将 {count} 张单元格内嵌图片转为浮动图片（单步可撤销）")
            }
        };
        self.status = msg.clone();
        Ok(msg)
    }
}

#[cfg(windows)]
fn download_image(url: &str) -> Result<Vec<u8>> {
    use std::{
        ffi::c_void,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::Networking::WinHttp::*;
    let url = url
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .and_then(|_| url.get(8..))
        .context("图片仅支持 HTTPS")?;
    use anyhow::Context;
    let (host, path) = url.split_once('/').map_or((url, ""), |(h, p)| (h, p));
    ensure!(
        !host.is_empty()
            && !host.contains(['@', '#', '?', '\\'])
            && !url.chars().any(char::is_control),
        "无效的 HTTPS 图片地址"
    );
    let (host, port) = if let Some((h, p)) = host.rsplit_once(':') {
        if !h.contains(':') {
            (h, p.parse::<u16>()?)
        } else {
            (host, 443)
        }
    } else {
        (host, 443)
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
    let handle = |h: *mut c_void| -> Result<Handle> {
        ensure!(
            !h.is_null(),
            "HTTPS 连接失败：{}",
            std::io::Error::last_os_error()
        );
        Ok(Handle(h))
    };
    unsafe {
        let session = handle(WinHttpOpen(
            wide("CELLAN").as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            null(),
            null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 5000, 8000, 10000, 20000);
        let conn = handle(WinHttpConnect(
            session.0,
            wide(host.trim_matches(['[', ']'])).as_ptr(),
            port,
            0,
        ))?;
        let path = wide(&format!("/{}", path.split('#').next().unwrap_or_default()));
        let req = handle(WinHttpOpenRequest(
            conn.0,
            wide("GET").as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null_mut(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let mut flags =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        ensure!(
            WinHttpSetOption(
                req.0,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw mut flags).cast(),
                4
            ) != 0,
            "无法设置图片访问策略"
        );
        ensure!(
            WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) != 0
                && WinHttpReceiveResponse(req.0, null_mut()) != 0,
            "图片连接失败：{}",
            std::io::Error::last_os_error()
        );
        let mut code = 0u32;
        let mut length = 4;
        ensure!(
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut code).cast(),
                &mut length,
                null_mut()
            ) != 0
                && code == 200,
            "图片 HTTP 状态 {code}"
        );
        let mut data = Vec::new();
        let mut buf = [0u8; 16384];
        loop {
            let mut count = 0;
            ensure!(
                WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut count) != 0,
                "读取图片失败"
            );
            if count == 0 {
                break;
            }
            ensure!(data.len() + count as usize <= LIMIT, "图片大于 32 MiB");
            data.extend_from_slice(&buf[..count as usize]);
        }
        Ok(data)
    }
}
#[cfg(not(windows))]
fn download_image(_: &str) -> Result<Vec<u8>> {
    anyhow::bail!("当前平台不支持 HTTPS 图片下载")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wps_image_formats_accept_office_picture_codecs() {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([209, 0, 86]),
        ));
        for (format, expected_ext) in [
            (image::ImageFormat::Png, "png"),
            (image::ImageFormat::Jpeg, "jpeg"),
            (image::ImageFormat::Gif, "gif"),
            (image::ImageFormat::Bmp, "bmp"),
            (image::ImageFormat::Ico, "png"),
            (image::ImageFormat::Tiff, "png"),
            (image::ImageFormat::WebP, "png"),
        ] {
            let mut cursor = std::io::Cursor::new(Vec::new());
            image.write_to(&mut cursor, format).unwrap();
            let asset = make_asset(cursor.into_inner(), String::new()).unwrap();
            assert_eq!(
                (asset.ext.as_str(), asset.width, asset.height),
                (expected_ext, 16, 16)
            );
            if matches!(
                format,
                image::ImageFormat::Ico | image::ImageFormat::Tiff | image::ImageFormat::WebP
            ) {
                assert!(
                    asset.data.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "{format:?} must be transcoded to valid PNG bytes"
                );
            }
            check_shared_asset(&asset).unwrap();
        }
    }

    /// Native WinHTTP probe for machines with outbound HTTPS, including Office
    /// interoperability verification. Offline test runs use the document-cache test.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires a public HTTPS image and network access"]
    fn approved_online_image_formula_downloads_and_draws_a_texture() {
        let _env = crate::test_env::TestEnv::new("image-online");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let url = "https://www.python.org/static/apple-touch-icon-144x144-precomposed.png";
        let spec = sheetcore::cell_images::resolve(
            &app.wb,
            0,
            0,
            0,
            &format!("IMAGE(\"{url}\",\"Python\",0)"),
        )
        .unwrap();
        assert!(spec.remote);
        assert!(matches!(
            app.caches.image_links.request(app.doc_uid, url, &ctx),
            Err("#BLOCKED!")
        ));
        app.enable_image_links();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
        let asset = loop {
            if let Some(a) = app.caches.image_links.request(app.doc_uid, url, &ctx).unwrap() {
                break a;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "image download did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!((asset.width, asset.height), (144, 144));
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            app.paint_cell_image(
                spec.clone(),
                Rect::from_min_size(Pos2::ZERO, Vec2::splat(160.0)),
                &ctx.debug_painter(),
                ctx,
                Color32::WHITE,
                true,
            );
        });
        assert!(output.shapes.iter().any(|s| matches!(&s.shape,
            egui::Shape::Mesh(m) if m.texture_id != egui::TextureId::default())));
    }

    #[test]
    fn wps_image_link_permission_failure_and_cache_are_document_scoped() {
        let _env = crate::test_env::TestEnv::new("wps-image-permissions");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let source = "https://example.invalid/product.png";
        let doc = app.doc_uid;
        assert_eq!(
            app.caches.image_links.request(doc, source, &ctx).unwrap_err(),
            "#BLOCKED!"
        );
        assert!(app.caches.image_links.pending.is_empty());
        app.enable_image_links();
        let k = (doc, source.to_string());
        app.caches.image_links
            .ready
            .insert(k.clone(), Err("offline".into()));
        assert_eq!(
            app.caches.image_links.request(doc, source, &ctx).unwrap_err(),
            "#CONNECT!"
        );
        let asset = CellImage {
            data: Arc::new(vec![1]),
            ext: "png".into(),
            width: 1,
            height: 1,
            alt: "sample".into(),
        };
        app.caches.image_links.ready.insert(k, Ok(asset.clone()));
        assert_eq!(
            app.caches.image_links.request(doc, source, &ctx).unwrap(),
            Some(asset)
        );
        assert_eq!(
            app.caches.image_links.request(doc + 1, source, &ctx).unwrap_err(),
            "#BLOCKED!"
        );
        app.caches.image_links.forget(doc);
        assert!(app.caches.image_links.ready.is_empty());
        assert_eq!(
            app.caches.image_links.request(doc, source, &ctx).unwrap_err(),
            "#BLOCKED!"
        );
    }

    #[test]
    fn wps_inserted_photo_undo_and_xlsx_reopen_render_cell_image() {
        let env = crate::test_env::TestEnv::new("wps-cell-photo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let img = image::RgbaImage::from_pixel(5, 3, image::Rgba([225, 4, 8, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        let bytes = cursor.into_inner();
        app.insert_cell_image(make_asset(bytes.clone(), "相片".into()).unwrap())
            .unwrap();
        assert!(
            app.wb.sheets[0]
                .get(0, 0)
                .unwrap()
                .formula
                .as_deref()
                .unwrap()
                .contains("DISPIMG")
        );
        let previously_saved = env.path("已保存过的图片.xlsx");
        sheetcore::xlsx::save_atomic(&previously_saved, &app.wb).unwrap();
        app.wb.path = Some(previously_saved.clone());
        app.do_undo(false);
        assert!(app.wb.sheets[0].get(0, 0).is_none());
        sheetcore::xlsx::save_atomic(&previously_saved, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&previously_saved).unwrap();
        assert!(reopened.cell_images.is_empty());
        assert!(!sheetcore::fixups::entries_of(&previously_saved).iter().any(|s|s.starts_with("xl/media/cellan_")));
        assert!(app.wb.cell_images.is_empty() && app.wb.cell_image_catalog.is_empty());
        let undone = env.path("撤销后的空白表.xlsx");
        sheetcore::xlsx::save_atomic(&undone, &app.wb).unwrap();
        assert!(
            sheetcore::xlsx::load(&undone)
                .unwrap()
                .cell_images
                .is_empty()
        );
        app.do_undo(true);
        let file = env.path("图片.xlsx");
        sheetcore::xlsx::save_atomic(&file, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&file).unwrap();
        let formula = app.wb.sheets[0].get(0, 0).unwrap().formula.clone().unwrap();
        let spec = sheetcore::cell_images::resolve(&app.wb, 0, 0, 0, &formula).unwrap();
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.debug_painter();
            app.paint_cell_image(
                spec.clone(),
                Rect::from_min_size(Pos2::ZERO, Vec2::new(100., 80.)),
                &painter,
                ctx,
                Color32::WHITE,
                true,
            );
        });
        assert!(output.shapes.iter().any(
            |p| matches!(&p.shape,egui::Shape::Mesh(m) if m.texture_id!=egui::TextureId::default())
        ));
        let layout = sheetcore::print::paginate(&app.wb.sheets[0], &app.wb.sheets[0].page);
        let page = sheetcore::print::page_ops(&app.wb, 0, &layout, 0);
        assert!(
            page.images
                .iter()
                .any(|(_, _, _, _, _, data, _)| data == &bytes)
        );
    }

    /// 图片套在 IF、IFERROR 里也要画出来，并随条件结果切换或消失。
    #[test]
    fn grid_draws_the_picture_a_nested_formula_selects() {
        use sheetcore::{Cell, Value};
        let _env = crate::test_env::TestEnv::new("nested-cell-photo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        for (id, pixel) in [("红", [225, 4, 8, 255]), ("蓝", [4, 8, 225, 255])] {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(5, 3, image::Rgba(pixel))
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            app.wb.cell_images.insert(id.into(), make_asset(png.into_inner(), id.into()).unwrap());
        }
        let number = |n| Cell { value: Value::Number(n), formula: None };
        app.wb.sheets[0].set(0, 0, number(1.0));
        for (r, formula) in [
            r#"=IF(A1=1,DISPIMG("红",1),IF(A1=2,DISPIMG("蓝",1),"无"))"#,
            r#"=IFERROR(DISPIMG("丢失",1),DISPIMG("蓝",1))"#,
            r#"=LEN(DISPIMG("红",1))"#,
            "=B1",
            r#"=IFERROR(VLOOKUP(A1,A1:B1,2,FALSE),"")"#,
            "=B3",
        ]
        .into_iter()
        .enumerate()
        {
            app.wb.sheets[0]
                .set(r as u32, 1, Cell { value: Value::Empty, formula: Some(formula.into()) });
        }
        let mut drawn = |app: &mut SheetApp, n: f64| {
            app.wb.sheets[0].set(0, 0, number(n));
            sheetcore::formula::recalc_all_force(&mut app.wb);
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 800.))),
                    ..Default::default()
                };
                let mut frame = eframe::Frame::_new_kittest();
                let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
            }
            let images = &app.caches.cf_inputs.grid.viewport.cell_images;
            images.iter().map(|(spec, ..)| spec.source.clone()).collect::<Vec<_>>()
        };
        assert_eq!(drawn(&mut app, 1.0), ["红", "蓝", "红", "红"]);
        assert_eq!(drawn(&mut app, 2.0), ["蓝", "蓝", "蓝", "蓝"]);
        assert_eq!(drawn(&mut app, 3.0), ["蓝"]);
    }

    #[test]
    fn m7_embedded_cell_image_worker_transcodes_webp_tiff_ico_to_png() {
        let env = crate::test_env::TestEnv::new("m7-worker-transcode");
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([20, 120, 210]),
        ));
        for (format, file_name) in [
            (image::ImageFormat::WebP, "sample.webp"),
            (image::ImageFormat::Tiff, "sample.tiff"),
            (image::ImageFormat::Ico, "sample.ico"),
        ] {
            let file_path = env.path(file_name);
            let mut cursor = std::io::Cursor::new(Vec::new());
            img.write_to(&mut cursor, format).unwrap();
            std::fs::write(&file_path, cursor.into_inner()).unwrap();

            // Even with floating_compat=false (embedded mode), WebP/TIFF/ICO must transcode to PNG.
            let (bytes, ext, w, h) = worker::load_and_prepare_image(&file_path, None, false).unwrap();
            assert_eq!((ext.as_str(), w, h), ("png", 16, 16), "failed for {file_name}");
            assert!(
                bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "{file_name} must transcode to valid PNG bytes"
            );
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (16, 16));
        }
    }
}
