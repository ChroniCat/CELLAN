pub(crate) mod batch_ui;
mod float_embed;
pub(crate) mod viewer;
pub(crate) mod worker;
#[cfg(test)]
mod batch_tests;
#[cfg(test)]
mod float_embed_tests;
#[cfg(test)]
mod viewer_tests;

pub(crate) use float_embed::ORIGINAL_NOT_KEPT;
use crate::{ImgCache, ImgTexState, SheetApp};
use anyhow::{Context as _, Result, ensure};
use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use sheetcore::cell_images::{CellImage, ImageSpec};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, mpsc},
};

const LIMIT: usize = 32 * 1024 * 1024;

fn format_convert_failed_tail(failed_items: &[(String, String)]) -> String {
    if failed_items.is_empty() {
        return String::new();
    }
    const MAX_LISTED: usize = 5;
    let listed: Vec<String> = failed_items
        .iter()
        .take(MAX_LISTED)
        .map(|(target, reason)| format!("{target}：{reason}"))
        .collect();
    let extra = if failed_items.len() > MAX_LISTED {
        format!(" 等共 {} 张", failed_items.len())
    } else {
        String::new()
    };
    format!(
        "；{} 张失败已保留原图（{}{}）",
        failed_items.len(),
        listed.join("；"),
        extra
    )
}

#[derive(Clone, Debug)]
pub(crate) enum RemoteImagePeek {
    Blocked,
    Pending,
    Ready(CellImage),
    Failed(String),
}

#[derive(Clone, Debug)]
pub(crate) enum ResolvedCellImageKind {
    DirectLocalDispimg {
        id: String,
        asset: Option<CellImage>,
    },
    FormulaLocalDispimg {
        id: String,
        asset: Option<CellImage>,
    },
    RemoteImage {
        url: String,
        alt: String,
        peek: RemoteImagePeek,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedCellImage {
    pub(crate) anchor: (u32, u32),
    pub(crate) kind: ResolvedCellImageKind,
}

impl ResolvedCellImage {
    pub(crate) fn asset(&self) -> Option<&CellImage> {
        match &self.kind {
            ResolvedCellImageKind::DirectLocalDispimg { asset, .. }
            | ResolvedCellImageKind::FormulaLocalDispimg { asset, .. } => asset.as_ref(),
            ResolvedCellImageKind::RemoteImage {
                peek: RemoteImagePeek::Ready(asset),
                ..
            } => Some(asset),
            ResolvedCellImageKind::RemoteImage { .. } => None,
        }
    }
}

/// Atomically save a single image buffer to `dest`, preserving original bytes when the
/// destination extension matches `orig_ext` or transcoding cleanly to PNG / JPEG otherwise.
pub(crate) fn save_single_image_to_path(
    bytes: &[u8],
    orig_ext: &str,
    dest: &std::path::Path,
) -> Result<()> {
    ensure!(!bytes.is_empty(), "图片数据为空，无法保存");
    let bytes = &*sheetcore::picture_origin::strip(bytes);
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow::anyhow!("无效的目标文件名"))?;
    std::fs::create_dir_all(dir)?;

    let dst_ext = dest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let src_ext = orig_ext.trim().to_ascii_lowercase();
    let same_fmt = dst_ext.is_empty()
        || dst_ext == src_ext
        || matches!(
            (src_ext.as_str(), dst_ext.as_str()),
            ("jpeg", "jpg") | ("jpg", "jpeg") | ("tiff", "tif") | ("tif", "tiff")
        );

    let out_bytes: std::borrow::Cow<'_, [u8]> = if same_fmt {
        std::borrow::Cow::Borrowed(bytes)
    } else if dst_ext == "png" {
        let img = decode_image_for_transcode(bytes, None)?;
        let (encoded, _) = worker::encode_dynamic_image(&img, false, 92)?;
        std::borrow::Cow::Owned(encoded)
    } else if matches!(dst_ext.as_str(), "jpg" | "jpeg") {
        let img = decode_image_for_transcode(bytes, None)?;
        let (encoded, _) = worker::encode_dynamic_image(&img, true, 92)?;
        std::borrow::Cow::Owned(encoded)
    } else {
        let format = image::ImageFormat::from_extension(&dst_ext)
            .ok_or_else(|| anyhow::anyhow!("无法保存为该格式，请选择原格式、PNG 或 JPEG"))?;
        let img = decode_image_for_transcode(bytes, None)?;
        let mut encoded = std::io::Cursor::new(Vec::new());
        img.write_to(&mut encoded, format)?;
        std::borrow::Cow::Owned(encoded.into_inner())
    };

    let ctl = worker::WorkerControl::default();
    let _ = worker::atomic_write_bytes(dir, file_name, &out_bytes, false, &ctl)?;
    Ok(())
}

fn sanitize_single_export_stem(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    let stem = if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(80).collect()
    };
    let upper = stem.to_ascii_uppercase();
    let base = upper.split('.').next().unwrap_or("");
    if matches!(
        base,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        format!("_{stem}")
    } else {
        stem
    }
}

fn gallery_pics_fingerprint(sheet: &sheetcore::Sheet) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // shown_cells depends on both the rotation and the visible grid geometry.
    sheet.rows.revision().hash(&mut h);
    sheet.cols.revision().hash(&mut h);
    sheet.hidden_rows.revision().hash(&mut h);
    sheet.hidden_rows_user.revision().hash(&mut h);
    sheet.hidden_cols.revision().hash(&mut h);
    sheet.pictures.len().hash(&mut h);
    for p in &sheet.pictures {
        p.rect.hash(&mut h);
        p.off.hash(&mut h);
        p.placement.hash(&mut h);
        p.rot_deg.to_bits().hash(&mut h);
        p.part.hash(&mut h);
        p.name.hash(&mut h);
    }
    h.finish()
}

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

    /// Drain up to the four active requests, even if the old cells scrolled offscreen.
    pub(super) fn poll(&mut self) {
        let mut completed = Vec::new();
        self.pending.retain(|key, rx| {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => Err("图片加载中断".into()),
            };
            completed.push((key.clone(), result));
            false
        });
        for (key, result) in completed {
            self.bytes += result.as_ref().map_or(0, |a| a.data.len());
            self.order.push_back(key.clone());
            self.ready.insert(key, result);
        }
        while self.bytes > 128 * 1024 * 1024 || self.order.len() > 256 {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(Ok(a)) = self.ready.remove(&old) {
                self.bytes -= a.data.len();
            }
        }
    }

    pub(super) fn peek(&self, uid: u64, source: &str) -> RemoteImagePeek {
        if !self.allowed.contains(&uid) {
            return RemoteImagePeek::Blocked;
        }
        let key = (uid, source.to_owned());
        if let Some(asset) = self.ready.get(&key) {
            return match asset {
                Ok(img) => RemoteImagePeek::Ready(img.clone()),
                Err(err) => RemoteImagePeek::Failed(err.clone()),
            };
        }
        RemoteImagePeek::Pending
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
        self.poll();
        if let Some(asset) = self.ready.get(&key) {
            return asset.as_ref().cloned().map(Some).map_err(|_| "#CONNECT!");
        }
        if self.pending.len() < 4 && !self.pending.contains_key(&key) {
            let (send, recv) = mpsc::channel();
            self.pending.insert(key.clone(), recv);
            #[cfg(test)]
            if source == LOCAL_FIFTH_IMAGE_TEST {
                let _ = send.send(Err("synthetic fifth".into()));
                return Ok(None);
            }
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
    let (width, height) = crate::image_cache::oriented_dimensions(data).context("无法读取图片尺寸")?;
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

/// Decodes to upright pixels, because an encoded copy no longer carries the EXIF orientation.
pub(crate) fn decode_image_for_transcode(
    data: &[u8],
    format: Option<image::ImageFormat>,
) -> Result<image::DynamicImage> {
    match image::load_from_memory(data) {
        Ok(mut img) => {
            img.apply_orientation(crate::image_cache::image_orientation(data));
            Ok(img)
        }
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

/// The display size of a cell picture, for its upright pixels. `shown` is their size when it is
/// already known. Files written before photos were turned upright keep the size of the photo
/// lying on its side, so a JPEG whose proportions are exactly swapped is turned as well.
fn upright_size(asset: &CellImage, shown: Option<[usize; 2]>) -> (u32, u32) {
    let (w, h) = (asset.width.max(1), asset.height.max(1));
    if !matches!(asset.ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg") {
        return (w, h);
    }
    let shown = shown
        .map(|[w, h]| (w as f32, h as f32))
        .or_else(|| crate::image_cache::oriented_dimensions(&asset.data).map(|(w, h)| (w as f32, h as f32)));
    let Some((sw, sh)) = shown.filter(|&(sw, sh)| sw > 0.0 && sh > 0.0) else { return (w, h) };
    let near = |a: f32, b: f32| (a / b - 1.0).abs() < 0.03;
    let (stored, upright) = (w as f32 / h as f32, sw / sh);
    // The size of a stretched picture may also be a swapped one, but it is not that of the file.
    let lying = || {
        sheetcore::pic_write::image_size(&asset.data)
            .is_some_and(|(w, h)| near(w as f32 / h.max(1) as f32, stored))
    };
    if near(stored, 1.0 / upright) && !near(stored, upright) && lying() { (h, w) } else { (w, h) }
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

/// The cell picture for a floating one, and whether its original had to be left out.
pub(super) fn embed_floating(
    raw: &[u8],
    origin: &sheetcore::picture_origin::PictureOrigin,
    alt: String,
    in_room: bool,
) -> Result<(CellImage, bool)> {
    let limit = if in_room { sheetcore::canvas_sync::MAX_CANVAS_PICTURE_BYTES } else { LIMIT };
    let embedded = float_embed::embed(raw, origin, alt, true, limit)?;
    Ok((embedded.asset, embedded.original_lost))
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
        if let Some(paths) = crate::native_dialog::FileDialog::new()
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
        let (cols, rows) = self.view_axes();
        let col = anchor.1;
        let mut start = anchor.0;
        while targets.len() < loaded.len()
            && col < sheetcore::sync::MAX_COLS
            && cols.size(col) > 0.0
        {
            let Some(row) = rows
                .next_visible(start)
                .filter(|r| *r < sheetcore::sync::MAX_ROWS)
            else {
                break;
            };
            let (top, left, bottom, _) =
                self.merge_rect_at(row, col).unwrap_or((row, col, row, col));
            // An otherwise visible row may belong to a merge with a hidden anchor.
            if rows.size(top) > 0.0 && cols.size(left) > 0.0 {
                targets.push((top, left));
            }
            start = bottom.saturating_add(1);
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
        let fit = rect.shrink(1.0);
        if !fit.is_positive() {
            return;
        }
        let zoom = self.doc.view.zoom;
        let draw_size = |(w, h): (u32, u32)| {
            let size = Vec2::new(w as f32, h as f32);
            match spec.size {
                1 => fit.size(),
                2 => size * zoom,
                3 => {
                    let w = spec
                        .width
                        .unwrap_or_else(|| spec.height.unwrap_or(size.y) * size.x / size.y);
                    let h = spec.height.unwrap_or(w * size.y / size.x);
                    Vec2::new(w, h) * zoom
                }
                _ => size * (fit.width() / size.x).min(fit.height() / size.y),
            }
        };
        let expected = draw_size((asset.width, asset.height));
        let dim = ImgCache::bucket_dim(expected.x.max(expected.y) * ctx.pixels_per_point());
        let key = format!(
            "cellimage/{}/{}/{}@{dim}",
            self.doc_uid,
            spec.source,
            Arc::as_ptr(&asset.data) as usize
        );
        if let ImgTexState::Ready(tex) = self.mem_texture_state(&key, &asset.data, dim, dump, ctx) {
            let draw_size = draw_size(upright_size(&asset, Some(tex.size())));
            let target = if spec.size < 2 {
                Rect::from_center_size(fit.center(), draw_size)
            } else {
                Rect::from_min_size(fit.min, draw_size)
            };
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
            can_float_cells: self.can_float_cell_images(),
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
                can_float_cells: self.can_float_cell_images(),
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
                if let Some(dir) = crate::native_dialog::FileDialog::new().pick_folder() {
                    dlg.set_match_folder(dir);
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::PickExportFolder => {
                if let Some(dir) = crate::native_dialog::FileDialog::new().pick_folder() {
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
                let origin = batch_ui::BatchImageTab::MatchInsert;
                match self.commit_prepared_match_images(prepared) {
                    Ok(msg) => dlg.set_commit_success(origin, msg),
                    Err(err) => dlg.set_commit_error(origin, err),
                }
                self.dialogs.data.batch_image_tools = Some(dlg);
            }
            batch_ui::BatchImageEvent::CommitConvert(prepared) => {
                let origin = batch_ui::BatchImageTab::Convert;
                let partial_warning = !prepared.failed_items.is_empty();
                match self.commit_prepared_convert_images(prepared) {
                    Ok(msg) => dlg.set_commit_success_with_warning(origin, msg, partial_warning),
                    Err(err) => dlg.set_commit_error(origin, err),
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

        let failed_tail = format_convert_failed_tail(&prepared.failed_items);
        let has_failures = !prepared.failed_items.is_empty();

        if prepared.direction == sheetcore::image_batch::ConvertDirection::EmbeddedToFloating {
            if prepared.appended_pictures.is_empty() {
                return Err("没有可转换的图片".into());
            }
            let added = std::mem::take(&mut prepared.appended_pictures);
            if self.net.is_some() {
                let emptied = prepared.clear_source_cell.then_some(&coords);
                self.submit_floated_in_room(sheet, emptied, added, &prepared.intent.label)?;
                let msg = format!(
                    "已提交协作生成 {} 张浮动图片，等待主持人确认…{failed_tail}",
                    prepared.converted_count
                );
                if has_failures {
                    self.set_status_warn(&msg);
                } else {
                    self.set_status_info(&msg);
                }
                return Ok(msg);
            }
            let mut after_pics = self.wb.sheet(sheet).pictures.clone();
            after_pics.extend(added);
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
                let mut msg = "已提交协作浮图转嵌图，等待主持人确认…".to_owned();
                if prepared.originals_lost > 0 {
                    msg = format!("{msg}（{}）", float_embed::ORIGINAL_NOT_KEPT);
                }
                if has_failures {
                    msg.push_str(&failed_tail);
                    self.set_status_warn(&msg);
                } else {
                    self.set_status_info(&msg);
                }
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
                let lost = match prepared.originals_lost {
                    0 => String::new(),
                    n => format!("；其中 {n} 张{}", float_embed::ORIGINAL_NOT_KEPT),
                };
                format!("已将 {count} 张浮动图片转为单元格内嵌图片（单步可撤销）{lost}{failed_tail}")
            }
            sheetcore::image_batch::ConvertDirection::EmbeddedToFloating => {
                format!("已将 {count} 张单元格内嵌图片转为浮动图片（单步可撤销）{failed_tail}")
            }
        };
        if has_failures {
            self.set_status_warn(&msg);
        } else {
            self.set_status_info(&msg);
        }
        Ok(msg)
    }

    // ========================================================================
    // Unified Image Lightbox Viewer, Direct Embedded -> Floating, Copy & Save
    // ========================================================================

    /// Resolve whether `(sheet, row, col)` displays an embedded or formula cell image.
    /// Zero-allocation O(1) rejection for ordinary non-image cells.
    pub(crate) fn resolve_cell_image_at(
        &self,
        sheet: usize,
        row: u32,
        col: u32,
    ) -> Option<ResolvedCellImage> {
        let sh = self.wb.sheets.get(sheet)?;
        let anchor = sh
            .merges
            .at(row, col)
            .map_or((row, col), |(r1, c1, _, _)| (r1, c1));
        let formula = sh.formula_of(anchor.0, anchor.1)?;
        let val = sh.value(anchor.0, anchor.1);
        if !sheetcore::cell_images::may_show_image(formula, &val, !self.wb.cell_images.is_empty()) {
            return None;
        }
        let spec = sheetcore::cell_images::resolve(&self.wb, sheet, anchor.0, anchor.1, formula)?;
        let kind = if spec.remote {
            let peek = self.caches.image_links.peek(self.doc_uid, &spec.source);
            ResolvedCellImageKind::RemoteImage {
                url: spec.source,
                alt: spec.alt,
                peek,
            }
        } else {
            let asset = self.wb.cell_images.get(&spec.source).cloned();
            if sheetcore::cell_images::is_direct_image_formula(formula) {
                ResolvedCellImageKind::DirectLocalDispimg {
                    id: spec.source,
                    asset,
                }
            } else {
                ResolvedCellImageKind::FormulaLocalDispimg {
                    id: spec.source,
                    asset,
                }
            }
        };
        Some(ResolvedCellImage { anchor, kind })
    }

    /// True when `(sheet, row, col)` currently renders a cell image (and not showing formulas).
    pub(crate) fn cell_has_viewable_image(&self, sheet: usize, row: u32, col: u32) -> bool {
        !self.doc.view.show_formulas && self.resolve_cell_image_at(sheet, row, col).is_some()
    }

    /// Context-menu classification for the active cell's embedded image state (`O(1)`).
    pub(crate) fn cell_image_ctx_kind_at_sel(&self) -> crate::ctx_menu_ops::CellImageCtxKind {
        if self.doc.view.show_formulas {
            return crate::ctx_menu_ops::CellImageCtxKind::None;
        }
        match self.resolve_cell_image_at(self.sheet_idx, self.sel.0, self.sel.1) {
            None => crate::ctx_menu_ops::CellImageCtxKind::None,
            Some(res) => match res.kind {
                ResolvedCellImageKind::DirectLocalDispimg { asset: Some(_), .. } => {
                    crate::ctx_menu_ops::CellImageCtxKind::LocalDirect
                }
                ResolvedCellImageKind::FormulaLocalDispimg { asset: Some(_), .. }
                | ResolvedCellImageKind::RemoteImage {
                    peek: RemoteImagePeek::Ready(_),
                    ..
                } => crate::ctx_menu_ops::CellImageCtxKind::FormulaOrRemoteReady,
                ResolvedCellImageKind::DirectLocalDispimg { asset: None, .. }
                | ResolvedCellImageKind::FormulaLocalDispimg { asset: None, .. }
                | ResolvedCellImageKind::RemoteImage { .. } => {
                    crate::ctx_menu_ops::CellImageCtxKind::RemoteOrPending
                }
            },
        }
    }

    /// Open the unified Image Lightbox Viewer for an embedded/formula cell image.
    pub(crate) fn open_image_viewer_for_cell(
        &mut self,
        sheet: usize,
        row: u32,
        col: u32,
        opened_pass: u64,
    ) {
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return;
        };
        let anchor = sh
            .merges
            .at(row, col)
            .map_or((row, col), |(r1, c1, _, _)| (r1, c1));
        self.interaction.ctx_menu = None;
        self.interaction.pic_ctx_menu = None;
        self.interaction.tb_ctx_menu = None;
        self.interaction.chart_ctx_menu = None;
        self.dialogs.data.image_viewer = Some(Box::new(viewer::ImageViewerModal::new(
            self.doc_uid,
            viewer::ImageViewerTarget::Embedded {
                sheet,
                row: anchor.0,
                col: anchor.1,
            },
            opened_pass,
        )));
    }

    /// Open the unified Image Lightbox Viewer for a floating picture.
    pub(crate) fn open_image_viewer_for_floating(
        &mut self,
        sheet: usize,
        pic_idx: usize,
        opened_pass: u64,
    ) {
        let Some(pic) = self
            .wb
            .sheets
            .get(sheet)
            .and_then(|s| s.pictures.get(pic_idx))
        else {
            return;
        };
        let target = viewer::ImageViewerTarget::Floating {
            sheet,
            index: pic_idx,
            part: pic.part.clone(),
            name: pic.name.clone(),
        };
        self.interaction.ctx_menu = None;
        self.interaction.pic_ctx_menu = None;
        self.interaction.tb_ctx_menu = None;
        self.interaction.chart_ctx_menu = None;
        self.interaction.pic_drag = None;
        self.dialogs.data.image_viewer = Some(Box::new(viewer::ImageViewerModal::new(
            self.doc_uid,
            target,
            opened_pass,
        )));
    }

    /// Whether cell pictures can become floating ones and empty their cells here: always offline,
    /// in a room once no member is too old for it.
    pub(crate) fn can_float_cell_images(&self) -> bool {
        self.net.as_ref().is_none_or(crate::net::Net::supports_cell_float)
    }

    /// Adds floating pictures through the room, emptying the cells they come from if there are any.
    fn submit_floated_in_room(
        &mut self,
        sheet: usize,
        emptied: Option<&Vec<(u32, u32)>>,
        added: Vec<sheetcore::pic::Picture>,
        label: &str,
    ) -> std::result::Result<u64, String> {
        use sheetcore::canvas_sync::CanvasObjectsPatch;
        let patch = match emptied {
            Some(cells) => CanvasObjectsPatch::prepare_float_cell_pictures(&self.wb, sheet, cells, added, label),
            None => {
                let mut after = self.wb.sheet(sheet).pictures.clone();
                after.extend(added);
                CanvasObjectsPatch::prepare_pictures(&self.wb, sheet, &after, Vec::new(), label)
            }
        };
        self.submit_canvas_objects_in_room(patch.map_err(|e| e.message())?)
    }

    /// Convert one or more embedded cell images on `sheet` into floating worksheet pictures.
    ///
    /// - Offline (`clear_source = true`): atomic single-step `TxIntent::ImageBatch` via
    ///   `execute_image_batch_tx` (clears source `DISPIMG` cell, retires unreferenced assets,
    ///   adds floating picture, full single-step Undo/Redo).
    /// - Offline (`clear_source = false`): adds floating picture copy while keeping source cell/formula.
    /// - Live collaboration (`clear_source = false`): atomic Gen 5 `CanvasObjectsPatch::prepare_pictures`.
    /// - Live collaboration (`clear_source = true`): `CanvasObjectsPatch::prepare_float_cell_pictures`, one
    ///   transaction for the pictures and their cells. Refused while a member's client is too old for it.
    pub(crate) fn cell_image_to_floating(
        &mut self,
        sheet: usize,
        coords: &[(u32, u32)],
        clear_source: bool,
    ) -> std::result::Result<usize, String> {
        let label = if clear_source {
            "单元格图片转为浮动图片"
        } else {
            "提取为浮动图片"
        };
        if sheet >= self.wb.sheets.len() {
            let msg = "目标工作表不存在".to_owned();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.doc.collab.room_lost {
            let msg = format!("协作连接已断开，请重连后再{label}");
            self.status = msg.clone();
            return Err(msg);
        }

        // Deduplicate merged anchors in stable coordinate order.
        let mut anchors: Vec<(u32, u32)> = Vec::with_capacity(coords.len());
        let mut seen = HashSet::with_capacity(coords.len());
        {
            let sh = self.wb.sheet(sheet);
            for &(r, c) in coords {
                let a = sh.merges.at(r, c).map_or((r, c), |(r1, c1, _, _)| (r1, c1));
                if seen.insert(a) {
                    anchors.push(a);
                }
            }
        }
        if anchors.is_empty() {
            let msg = "当前位置没有可转换的单元格图片".to_owned();
            self.status = msg.clone();
            return Err(msg);
        }

        // Resolve image payload for each anchor before preflight & mutation.
        struct ResolvedFloatItem {
            coord: (u32, u32),
            retire_id: Option<String>,
            asset: CellImage,
        }
        let mut items: Vec<ResolvedFloatItem> = Vec::new();
        let mut first_skip_reason: Option<String> = None;
        for coord in anchors {
            let Some(resolved) = self.resolve_cell_image_at(sheet, coord.0, coord.1) else {
                continue;
            };
            match resolved.kind {
                ResolvedCellImageKind::DirectLocalDispimg { id, asset: Some(asset) } => {
                    items.push(ResolvedFloatItem {
                        coord,
                        retire_id: clear_source.then_some(id),
                        asset,
                    });
                }
                ResolvedCellImageKind::FormulaLocalDispimg { asset: Some(asset), .. }
                | ResolvedCellImageKind::RemoteImage {
                    peek: RemoteImagePeek::Ready(asset),
                    ..
                } => {
                    if clear_source {
                        if first_skip_reason.is_none() {
                            first_skip_reason = Some(
                                "该单元格为公式引用或远程 IMAGE 链接，请使用「提取为浮动图片（保留原格）」"
                                    .into(),
                            );
                        }
                    } else {
                        items.push(ResolvedFloatItem {
                            coord,
                            retire_id: None,
                            asset,
                        });
                    }
                }
                _ => {
                    if first_skip_reason.is_none() {
                        first_skip_reason = Some("单元格图片数据尚未就绪或缺失，无法转为浮动图片".into());
                    }
                }
            }
        }
        if items.is_empty() {
            let msg = first_skip_reason
                .unwrap_or_else(|| "所选单元格中没有可转为浮动图片的内嵌图片".into());
            self.status = msg.clone();
            return Err(msg);
        }

        let preflight_coords: Vec<(u32, u32)> = if clear_source {
            items.iter().map(|it| it.coord).collect()
        } else {
            Vec::new()
        };
        if !self.write_preflight_on_op(
            sheet,
            &preflight_coords,
            label,
            Some(sheetcore::protection::ProtOp::EditObjects),
        ) {
            return Err(self.status.clone());
        }

        let mut new_pics: Vec<sheetcore::pic::Picture> = Vec::with_capacity(items.len());
        let mut cell_writes: Vec<sheetcore::tx::CellWrite> = Vec::new();
        let mut retire_ids: Vec<String> = Vec::new();
        for item in &items {
            let pic = float_embed::float(self.wb.sheet(sheet), item.coord, &item.asset, false);
            new_pics.push(pic.map_err(|e| {
                self.status = format!("{e:#}");
                self.status.clone()
            })?);
            if clear_source {
                cell_writes.push(sheetcore::tx::CellWrite::cell(
                    item.coord.0,
                    item.coord.1,
                    sheetcore::model::Cell::default(),
                ));
                retire_ids.extend(item.retire_id.clone());
            }
        }

        let count = new_pics.len();
        let tx_label = if count == 1 {
            label.to_owned()
        } else if clear_source {
            format!("将 {count} 张单元格图片转为浮动图片")
        } else {
            format!("提取 {count} 张浮动图片")
        };

        if self.net.is_some() {
            self.submit_floated_in_room(sheet, clear_source.then_some(&preflight_coords), new_pics, &tx_label)
                .inspect_err(|e| self.status = e.clone())?;
            self.status = format!("已提交协作{tx_label}，等待主持人确认…");
            return Ok(count);
        }

        let mut after_pics = self.wb.sheet(sheet).pictures.clone();
        let first_new_pic_idx = after_pics.len();
        after_pics.extend(new_pics);
        let focus = (sheet, items[0].coord.0, items[0].coord.1);
        let intent = sheetcore::image_batch::ImageBatchIntent {
            sheet,
            label: tx_label,
            cell_writes,
            added_cell_images: std::collections::BTreeMap::new(),
            retire_cell_image_ids: retire_ids,
            pictures_after: Some((after_pics, Vec::new())),
            hydrated_before_pictures: None,
            row_heights: Vec::new(),
        };
        let outcome = self.execute_image_batch_tx(intent, focus).map_err(|e| {
            let m = e.message().to_owned();
            self.status = m.clone();
            m
        })?;
        if outcome.entry_id == 0 {
            let msg = "操作未产生任何变更".to_owned();
            self.status = msg.clone();
            return Err(msg);
        }

        self.dialogs.collab_chart_app.pic_crop_dlg = None;
        if sheet == self.sheet_idx && count == 1 && first_new_pic_idx < self.wb.sheet(sheet).pictures.len() {
            self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(first_new_pic_idx));
        } else {
            self.clear_canvas_focus();
        }

        let first_lbl = crate::cell_name(items[0].coord.0, items[0].coord.1);
        self.status = match (count, clear_source) {
            (1, true) => format!("已将 {first_lbl} 的图片转为浮动图片（可拖动缩放，可撤销）"),
            (1, false) => format!("已从 {first_lbl} 提取浮动图片（保留原格，可撤销）"),
            (n, true) => format!("已将 {n} 张单元格图片转为浮动图片（单步可撤销）"),
            (n, false) => format!("已提取 {n} 张浮动图片（保留原格，单步可撤销）"),
        };
        Ok(count)
    }

    /// Convert selected cell image(s) in `sel_rects()` to floating picture(s) sparsely (M8 safe).
    pub(crate) fn float_selected_cell_images(&mut self, clear_source: bool) {
        if !self.finish_pending_edit() {
            return;
        }
        let rects = self.sel_rects();
        let single_cell = rects.len() == 1 && rects[0].0 == rects[0].2 && rects[0].1 == rects[0].3;
        let coords: Vec<(u32, u32)> = if single_cell {
            vec![self.merge_anchor_at(self.sel.0, self.sel.1)]
        } else {
            let sh = self.wb.sheet(self.sheet_idx);
            let mut found = Vec::new();
            let mut seen = HashSet::new();
            if rects.len() > 32 {
                let sel_idx = self.selection_index();
                for (loc, cell) in sh.formula_cells() {
                    if sh.hidden_rows.contains(&loc.row) {
                        continue;
                    }
                    if sel_idx.expanded_contains_cell(loc.row, loc.col)
                        && cell.formula_ref().is_some()
                        && seen.insert((loc.row, loc.col))
                    {
                        found.push((loc.row, loc.col));
                    }
                }
            } else {
                for &rect in &rects {
                    let norm = (
                        rect.0.min(rect.2).min(1_048_575),
                        rect.1.min(rect.3).min(16_383),
                        rect.0.max(rect.2).min(1_048_575),
                        rect.1.max(rect.3).min(16_383),
                    );
                    for (pos, cell) in sh.iter_rect(norm) {
                        if sh.hidden_rows.contains(&pos.row) {
                            continue;
                        }
                        if cell.formula.is_some() && seen.insert((pos.row, pos.col)) {
                            found.push((pos.row, pos.col));
                        }
                    }
                }
            }
            found.sort_unstable();
            if found.is_empty() {
                vec![self.merge_anchor_at(self.sel.0, self.sel.1)]
            } else {
                found
            }
        };
        let _ = self.cell_image_to_floating(self.sheet_idx, &coords, clear_source);
    }

    /// Copy image bytes to internal image clipboard & Windows clipboard (`arboard`).
    pub(crate) fn copy_image_bytes_to_clipboard(&mut self, bytes: &[u8], label: &str) -> bool {
        let Ok(decoded) = decode_image_for_transcode(bytes, None) else {
            self.status = "无法解码图片，复制失败".into();
            return false;
        };
        let rgba_img = decoded.to_rgba8();
        let (w, h) = rgba_img.dimensions();
        let rgba = rgba_img.into_raw();
        let mut png_cur = std::io::Cursor::new(Vec::new());
        if decoded.write_to(&mut png_cur, image::ImageFormat::Png).is_err() {
            self.status = "图片编码失败，无法复制到剪贴板".into();
            return false;
        }
        let png = png_cur.into_inner();
        self.retire_previous_clipboard();
        self.clipboard.clip_pic = Some((w, h, png));
        self.clipboard.clip = None;
        self.clipboard.clip_stamp = None;
        self.clipboard.clip_seq = None;
        self.clipboard.clip_seq_pending_sync = false;
        self.clipboard.clip_copied_at = None;
        self.clipboard.pic_clip_obj = None;
        self.clipboard.tb_clip_objs.clear();
        self.clipboard.chart_clip_obj = None;
        #[cfg(not(test))]
        {
            let img = arboard::ImageData {
                width: w as usize,
                height: h as usize,
                bytes: std::borrow::Cow::Borrowed(&rgba),
            };
            if let Ok(mut cb) = arboard::Clipboard::new() {
                let _ = cb.set_image(img);
            }
        }
        #[cfg(test)]
        let _ = rgba;
        self.clipboard.clip_seq = crate::current_os_clipboard_seq();
        self.status = format!("已复制「{label}」到剪贴板（{w}×{h} px）");
        true
    }

    /// Open native Save File dialog and atomically save one image to disk.
    pub(crate) fn save_single_image_dialog(
        &mut self,
        bytes: &[u8],
        orig_ext: &str,
        suggested_stem: &str,
    ) {
        let ext_clean = match orig_ext.trim().to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => "jpg",
            "gif" => "gif",
            "bmp" => "bmp",
            _ => "png",
        };
        let stem = sanitize_single_export_stem(suggested_stem, "图片");
        let default_name = format!("{stem}.{ext_clean}");
        let mut dlg = crate::native_dialog::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("PNG 图片", &["png"])
            .add_filter("JPEG 图片", &["jpg", "jpeg"])
            .add_filter("所有支持格式", &["png", "jpg", "jpeg", "gif", "bmp"]);
        if let Some(dir) = self.wb.path.as_deref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(dest) = dlg.save_file() {
            match save_single_image_to_path(bytes, orig_ext, &dest) {
                Ok(()) => {
                    self.status = format!("已另存为图片：{}", dest.display());
                }
                Err(e) => {
                    self.status = format!("另存为图片失败：{e}");
                }
            }
        }
    }

    /// Save the active cell's embedded/loaded image to a local file via Save dialog.
    pub(crate) fn save_cell_image_at_sel(&mut self) {
        let Some(resolved) = self.resolve_cell_image_at(self.sheet_idx, self.sel.0, self.sel.1)
        else {
            self.status = "当前单元格没有可保存的图片".into();
            return;
        };
        let Some(asset) = resolved.asset().cloned() else {
            self.status = "图片数据尚未加载完成，无法另存为".into();
            return;
        };
        let fallback = format!(
            "{}_{}",
            self.wb.sheet(self.sheet_idx).name,
            crate::cell_name(resolved.anchor.0, resolved.anchor.1)
        );
        let stem = if asset.alt.trim().is_empty() {
            fallback
        } else {
            asset.alt.clone()
        };
        self.save_single_image_dialog(&asset.data, &asset.ext, &stem);
    }

    /// Save floating picture `pi` on the current sheet to a local file via Save dialog.
    pub(crate) fn save_floating_picture_at(&mut self, pi: usize) {
        let Some(pic) = self.wb.sheet(self.sheet_idx).pictures.get(pi).cloned() else {
            return;
        };
        let Some(bytes) = self.wb.read_picture_bytes(&pic) else {
            self.status = "无法读取该图片的原始字节数据".into();
            return;
        };
        let sh = self.wb.sheet(self.sheet_idx);
        let (row, col, _, _) = pic.shown_cells(sh);
        let fallback = format!("{}_{}", sh.name, crate::cell_name(row, col));
        let stem = if pic.name.trim().is_empty() {
            fallback
        } else {
            pic.name.clone()
        };
        self.save_single_image_dialog(&bytes, &pic.ext, &stem);
    }

    /// Build or refresh the cached reading-order image gallery for `sheet` (sparse, bounded).
    fn refresh_viewer_gallery(&self, modal: &mut viewer::ImageViewerModal) {
        let sheet = modal.target.sheet();
        let Some(sh) = self.wb.sheets.get(sheet) else {
            modal.gallery.clear();
            return;
        };
        let stamp = viewer::GalleryCacheStamp {
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            sheet_idx: sheet,
            sheet_id: sh.identity,
            cell_rev: sh.cell_revision(),
            pics_fp: gallery_pics_fingerprint(sh),
        };
        if modal.gallery_stamp == stamp && !modal.gallery.is_empty() {
            return;
        }
        const MAX_GALLERY_ITEMS: usize = 2_000;
        let mut entries: Vec<viewer::ImageViewerEntry> = Vec::new();
        if sh.has_formulas() {
            let has_local_gallery = !self.wb.cell_images.is_empty();
            let mut resolver = sheetcore::cell_images::ImageResolver::new(&self.wb);
            for (loc, cell) in sh.formula_cells() {
                if entries.len() >= MAX_GALLERY_ITEMS {
                    break;
                }
                let Some(fr) = cell.formula_ref() else {
                    continue;
                };
                let formula = fr.as_cow();
                let val = cell.to_cell().value;
                if !sheetcore::cell_images::may_show_image(&formula, &val, has_local_gallery) {
                    continue;
                }
                if resolver.resolve(sheet, loc.row, loc.col, &formula).is_some() {
                    entries.push(viewer::ImageViewerEntry {
                        target: viewer::ImageViewerTarget::Embedded {
                            sheet,
                            row: loc.row,
                            col: loc.col,
                        },
                        sort_coord: (loc.row, loc.col),
                    });
                }
            }
        }
        for (i, pic) in sh.pictures.iter().enumerate() {
            if entries.len() >= MAX_GALLERY_ITEMS {
                break;
            }
            let (row, col, _, _) = pic.shown_cells(sh);
            entries.push(viewer::ImageViewerEntry {
                target: viewer::ImageViewerTarget::Floating {
                    sheet,
                    index: i,
                    part: pic.part.clone(),
                    name: pic.name.clone(),
                },
                sort_coord: (row, col),
            });
        }
        entries.sort_by(|a, b| {
            a.sort_coord.cmp(&b.sort_coord).then_with(|| match (&a.target, &b.target) {
                (viewer::ImageViewerTarget::Embedded { .. }, viewer::ImageViewerTarget::Floating { .. }) => {
                    std::cmp::Ordering::Less
                }
                (viewer::ImageViewerTarget::Floating { .. }, viewer::ImageViewerTarget::Embedded { .. }) => {
                    std::cmp::Ordering::Greater
                }
                (
                    viewer::ImageViewerTarget::Floating { index: ia, .. },
                    viewer::ImageViewerTarget::Floating { index: ib, .. },
                ) => ia.cmp(ib),
                _ => std::cmp::Ordering::Equal,
            })
        });
        if !entries.iter().any(|e| e.target == modal.target) {
            let coord = match &modal.target {
                viewer::ImageViewerTarget::Embedded { row, col, .. } => (*row, *col),
                viewer::ImageViewerTarget::Floating { index, .. } => sh
                    .pictures
                    .get(*index)
                    .map_or((0, 0), |p| (p.rect.0, p.rect.1)),
            };
            entries.insert(
                0,
                viewer::ImageViewerEntry {
                    target: modal.target.clone(),
                    sort_coord: coord,
                },
            );
        }
        modal.gallery = entries;
        modal.gallery_stamp = stamp;
    }

    /// Render and drive the unified Image Lightbox Viewer each frame.
    pub(crate) fn draw_image_viewer_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.dialogs.data.image_viewer.take() else {
            return;
        };
        if modal.doc_uid != self.doc_uid || modal.target.sheet() >= self.wb.sheets.len() {
            return;
        }
        self.caches.img_cache.poll(ctx);
        self.refresh_viewer_gallery(&mut modal);

        let dim = ImgCache::bucket_dim(modal.desired_texture_px(ctx));
        let gallery_pos = modal
            .gallery_index()
            .map(|i| (i + 1, modal.gallery.len()));
        let sheet = modal.target.sheet();
        let en = crate::i18n::is_en();
        let obj_allowed = self
            .wb
            .sheet(sheet)
            .protection
            .as_ref()
            .is_none_or(|p| !p.sheet || p.can(sheetcore::protection::ProtOp::EditObjects));
        let can_move = self.can_float_cell_images();
        let room_lost = self.doc.collab.room_lost;

        let mut copy_save_payload: Option<(Vec<u8>, String, String)> = None;
        let view = match modal.target.clone() {
            viewer::ImageViewerTarget::Embedded { sheet, row, col } => {
                let coord_lbl = crate::cell_name(row, col);
                let badge = if en {
                    format!("Cell {coord_lbl} · In-Cell")
                } else {
                    format!("单元格 {coord_lbl} · 嵌入图片")
                };
                match self.resolve_cell_image_at(sheet, row, col) {
                    Some(resolved) => match resolved.kind {
                        ResolvedCellImageKind::DirectLocalDispimg { id, asset: Some(asset) } => {
                            let key = format!(
                                "cellimage_view/{}/{}/{}@{dim}",
                                self.doc_uid,
                                id,
                                Arc::as_ptr(&asset.data) as usize
                            );
                            let media = match self.mem_texture_state(&key, &asset.data, dim, false, ctx) {
                                ImgTexState::Ready(tex) => viewer::ImageViewerMedia::Ready {
                                    texture_id: tex.id(),
                                    natural_size: upright_size(&asset, Some(tex.size())),
                                },
                                ImgTexState::Loading => {
                                    ctx.request_repaint_after(std::time::Duration::from_millis(30));
                                    viewer::ImageViewerMedia::Loading {
                                        message: crate::i18n::pick("正在解码高清图片…", "Decoding image…").into(),
                                    }
                                }
                                ImgTexState::Failed => viewer::ImageViewerMedia::Error {
                                    title: crate::i18n::pick("无法解码此图片", "Failed to Decode Image").into(),
                                    detail: crate::i18n::pick("图片数据可能已损坏或格式不受支持。", "Image bytes may be corrupted or unsupported.").into(),
                                },
                            };
                            let title = if asset.alt.trim().is_empty() {
                                format!("{} {}", crate::i18n::pick("单元格图片", "Cell Image"), coord_lbl)
                            } else {
                                asset.alt.clone()
                            };
                            let stem = if asset.alt.trim().is_empty() {
                                format!("{}_{coord_lbl}", self.wb.sheet(sheet).name)
                            } else {
                                asset.alt.clone()
                            };
                            let file = sheetcore::picture_origin::strip(&asset.data).into_owned();
                            let byte_len = Some(file.len());
                            copy_save_payload = Some((file, asset.ext.clone(), stem));
                            let cell_blocked = sheetcore::image_batch::cell_write_blocked_reason(&self.wb, sheet, row, col);
                            let float_disabled_reason = if room_lost {
                                Some(crate::i18n::pick("协作连接已断开，请重连后再操作", "Disconnected from room").into())
                            } else if !obj_allowed {
                                Some(crate::i18n::pick("工作表已受保护，不允许编辑对象", "Sheet protection blocks editing objects").into())
                            } else if can_move && let Some(r) = cell_blocked {
                                Some(r.to_owned())
                            } else {
                                None
                            };
                            viewer::ImageViewerView {
                                title,
                                badge_label: badge,
                                ext: asset.ext.clone(),
                                byte_len,
                                natural_size: Some(media.natural_size().unwrap_or((asset.width.max(1), asset.height.max(1)))),
                                crop: [0.0; 4],
                                base_rot_deg: 0.0,
                                flip: [false; 2],
                                media,
                                can_move_to_floating: can_move,
                                can_extract_to_floating: !can_move,
                                float_disabled_reason,
                                can_embed_to_cell: false,
                                embed_disabled_reason: None,
                                is_cell_image: true,
                                has_exportable_bytes: true,
                                gallery_pos,
                            }
                        }
                        ResolvedCellImageKind::FormulaLocalDispimg { id, asset: Some(asset) } => {
                            let key = format!(
                                "cellimage_view/{}/{}/{}@{dim}",
                                self.doc_uid,
                                id,
                                Arc::as_ptr(&asset.data) as usize
                            );
                            let media = match self.mem_texture_state(&key, &asset.data, dim, false, ctx) {
                                ImgTexState::Ready(tex) => viewer::ImageViewerMedia::Ready {
                                    texture_id: tex.id(),
                                    natural_size: upright_size(&asset, Some(tex.size())),
                                },
                                ImgTexState::Loading => {
                                    ctx.request_repaint_after(std::time::Duration::from_millis(30));
                                    viewer::ImageViewerMedia::Loading {
                                        message: crate::i18n::pick("正在解码高清图片…", "Decoding image…").into(),
                                    }
                                }
                                ImgTexState::Failed => viewer::ImageViewerMedia::Error {
                                    title: crate::i18n::pick("无法解码此图片", "Failed to Decode Image").into(),
                                    detail: crate::i18n::pick("图片数据可能已损坏或格式不受支持。", "Image bytes may be corrupted.").into(),
                                },
                            };
                            let title = if asset.alt.trim().is_empty() {
                                format!("{} {}", crate::i18n::pick("公式图片", "Formula Image"), coord_lbl)
                            } else {
                                asset.alt.clone()
                            };
                            let stem = if asset.alt.trim().is_empty() {
                                format!("{}_{coord_lbl}", self.wb.sheet(sheet).name)
                            } else {
                                asset.alt.clone()
                            };
                            let file = sheetcore::picture_origin::strip(&asset.data).into_owned();
                            let byte_len = Some(file.len());
                            copy_save_payload = Some((file, asset.ext.clone(), stem));
                            let float_disabled_reason = if room_lost {
                                Some(crate::i18n::pick("协作连接已断开，请重连后再操作", "Disconnected from room").into())
                            } else if !obj_allowed {
                                Some(crate::i18n::pick("工作表已受保护，不允许编辑对象", "Sheet protection blocks editing objects").into())
                            } else {
                                None
                            };
                            viewer::ImageViewerView {
                                title,
                                badge_label: if en {
                                    format!("Cell {coord_lbl} · Formula")
                                } else {
                                    format!("单元格 {coord_lbl} · 公式图片")
                                },
                                ext: asset.ext.clone(),
                                byte_len,
                                natural_size: Some(media.natural_size().unwrap_or((asset.width.max(1), asset.height.max(1)))),
                                crop: [0.0; 4],
                                base_rot_deg: 0.0,
                                flip: [false; 2],
                                media,
                                can_move_to_floating: false,
                                can_extract_to_floating: true,
                                float_disabled_reason,
                                can_embed_to_cell: false,
                                embed_disabled_reason: None,
                                is_cell_image: true,
                                has_exportable_bytes: true,
                                gallery_pos,
                            }
                        }
                        ResolvedCellImageKind::RemoteImage { url, alt, .. } => {
                            let req = self.caches.image_links.request(self.doc_uid, &url, ctx);
                            let title = if alt.trim().is_empty() {
                                format!("{} {}", crate::i18n::pick("远程图片", "Remote Image"), coord_lbl)
                            } else {
                                alt.clone()
                            };
                            let badge = if en {
                                format!("Cell {coord_lbl} · IMAGE()")
                            } else {
                                format!("单元格 {coord_lbl} · 远程 IMAGE")
                            };
                            match req {
                                Ok(Some(asset)) => {
                                    let key = format!(
                                        "cellimage_view/{}/{}/{}@{dim}",
                                        self.doc_uid,
                                        url,
                                        Arc::as_ptr(&asset.data) as usize
                                    );
                                    let media = match self.mem_texture_state(&key, &asset.data, dim, false, ctx) {
                                        ImgTexState::Ready(tex) => viewer::ImageViewerMedia::Ready {
                                            texture_id: tex.id(),
                                            natural_size: upright_size(&asset, Some(tex.size())),
                                        },
                                        ImgTexState::Loading => {
                                            ctx.request_repaint_after(std::time::Duration::from_millis(30));
                                            viewer::ImageViewerMedia::Loading {
                                                message: crate::i18n::pick("正在解码图片…", "Decoding image…").into(),
                                            }
                                        }
                                        ImgTexState::Failed => viewer::ImageViewerMedia::Error {
                                            title: crate::i18n::pick("远程图片解码失败", "Decode Failed").into(),
                                            detail: url.clone(),
                                        },
                                    };
                                    let stem = if alt.trim().is_empty() {
                                        format!("{}_{coord_lbl}", self.wb.sheet(sheet).name)
                                    } else {
                                        alt
                                    };
                                    let file = sheetcore::picture_origin::strip(&asset.data).into_owned();
                                    let byte_len = Some(file.len());
                                    copy_save_payload = Some((file, asset.ext.clone(), stem));
                                    let float_disabled_reason = if room_lost {
                                        Some(crate::i18n::pick("协作连接已断开", "Disconnected").into())
                                    } else if !obj_allowed {
                                        Some(crate::i18n::pick("工作表已受保护，不允许编辑对象", "Sheet protection blocks objects").into())
                                    } else {
                                        None
                                    };
                                    viewer::ImageViewerView {
                                        title,
                                        badge_label: badge,
                                        ext: asset.ext.clone(),
                                        byte_len,
                                        natural_size: Some(media.natural_size().unwrap_or((asset.width.max(1), asset.height.max(1)))),
                                        crop: [0.0; 4],
                                        base_rot_deg: 0.0,
                                        flip: [false; 2],
                                        media,
                                        can_move_to_floating: false,
                                        can_extract_to_floating: true,
                                        float_disabled_reason,
                                        can_embed_to_cell: false,
                                        embed_disabled_reason: None,
                                        is_cell_image: true,
                                        has_exportable_bytes: true,
                                        gallery_pos,
                                    }
                                }
                                Ok(None) => {
                                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                                    viewer::ImageViewerView {
                                        title,
                                        badge_label: badge,
                                        ext: String::new(),
                                        byte_len: None,
                                        natural_size: None,
                                        crop: [0.0; 4],
                                        base_rot_deg: 0.0,
                                        flip: [false; 2],
                                        media: viewer::ImageViewerMedia::Loading {
                                            message: crate::i18n::pick("正在从 HTTPS 加载图片…", "Downloading HTTPS image…").into(),
                                        },
                                        can_move_to_floating: false,
                                        can_extract_to_floating: false,
                                        float_disabled_reason: None,
                                        can_embed_to_cell: false,
                                        embed_disabled_reason: None,
                                        is_cell_image: true,
                                        has_exportable_bytes: false,
                                        gallery_pos,
                                    }
                                }
                                Err("#BLOCKED!") => viewer::ImageViewerView {
                                    title,
                                    badge_label: badge,
                                    ext: String::new(),
                                    byte_len: None,
                                    natural_size: None,
                                    crop: [0.0; 4],
                                    base_rot_deg: 0.0,
                                    flip: [false; 2],
                                    media: viewer::ImageViewerMedia::RemoteBlocked { url },
                                    can_move_to_floating: false,
                                    can_extract_to_floating: false,
                                    float_disabled_reason: None,
                                    can_embed_to_cell: false,
                                    embed_disabled_reason: None,
                                    is_cell_image: true,
                                    has_exportable_bytes: false,
                                    gallery_pos,
                                },
                                Err(code) => viewer::ImageViewerView {
                                    title,
                                    badge_label: badge,
                                    ext: String::new(),
                                    byte_len: None,
                                    natural_size: None,
                                    crop: [0.0; 4],
                                    base_rot_deg: 0.0,
                                    flip: [false; 2],
                                    media: viewer::ImageViewerMedia::Error {
                                        title: format!("{} ({code})", crate::i18n::pick("远程图片加载失败", "Remote Image Failed")),
                                        detail: url,
                                    },
                                    can_move_to_floating: false,
                                    can_extract_to_floating: false,
                                    float_disabled_reason: None,
                                    can_embed_to_cell: false,
                                    embed_disabled_reason: None,
                                    is_cell_image: true,
                                    has_exportable_bytes: false,
                                    gallery_pos,
                                },
                            }
                        }
                        ResolvedCellImageKind::DirectLocalDispimg { id, asset: None }
                        | ResolvedCellImageKind::FormulaLocalDispimg { id, asset: None } => {
                            let syncing = self.doc.collab.media.has_unhydrated_remote_dispimg(&self.wb);
                            viewer::ImageViewerView {
                                title: format!("{} {coord_lbl}", crate::i18n::pick("单元格图片", "Cell Image")),
                                badge_label: badge,
                                ext: String::new(),
                                byte_len: None,
                                natural_size: None,
                                crop: [0.0; 4],
                                base_rot_deg: 0.0,
                                flip: [false; 2],
                                media: if syncing {
                                    ctx.request_repaint_after(std::time::Duration::from_millis(80));
                                    viewer::ImageViewerMedia::Loading {
                                        message: crate::i18n::pick("图片正在从协作主持人同步中…", "Syncing image from host…").into(),
                                    }
                                } else {
                                    viewer::ImageViewerMedia::Error {
                                        title: crate::i18n::pick("找不到内嵌图片资源", "Embedded Image Missing").into(),
                                        detail: format!("ID: {id}"),
                                    }
                                },
                                can_move_to_floating: false,
                                can_extract_to_floating: false,
                                float_disabled_reason: None,
                                can_embed_to_cell: false,
                                embed_disabled_reason: None,
                                is_cell_image: true,
                                has_exportable_bytes: false,
                                gallery_pos,
                            }
                        }
                    },
                    None => viewer::ImageViewerView {
                        title: format!("{} {coord_lbl}", crate::i18n::pick("单元格", "Cell")),
                        badge_label: badge,
                        ext: String::new(),
                        byte_len: None,
                        natural_size: None,
                        crop: [0.0; 4],
                        base_rot_deg: 0.0,
                        flip: [false; 2],
                        media: viewer::ImageViewerMedia::Error {
                            title: crate::i18n::pick("该单元格已不含图片", "Cell No Longer Contains an Image").into(),
                            detail: crate::i18n::pick("单元格内容可能已被修改或删除。", "The cell content may have changed.").into(),
                        },
                        can_move_to_floating: false,
                        can_extract_to_floating: false,
                        float_disabled_reason: None,
                        can_embed_to_cell: false,
                        embed_disabled_reason: None,
                        is_cell_image: true,
                        has_exportable_bytes: false,
                        gallery_pos,
                    },
                }
            }
            viewer::ImageViewerTarget::Floating {
                sheet,
                index,
                part,
                name,
            } => {
                let Some(pic) = self
                    .wb
                    .sheets
                    .get(sheet)
                    .and_then(|s| s.pictures.get(index))
                    .cloned()
                else {
                    return;
                };
                let (row, col, _, _) = pic.shown_cells(&self.wb.sheets[sheet]);
                let anchor_lbl = crate::cell_name(row, col);
                let title = if pic.name.trim().is_empty() {
                    if !name.trim().is_empty() {
                        name
                    } else {
                        format!("{} {}", crate::i18n::pick("图片", "Picture"), index + 1)
                    }
                } else {
                    pic.name.clone()
                };
                let badge = if en {
                    format!("Floating · {anchor_lbl}")
                } else {
                    format!("浮动图片 · {anchor_lbl}")
                };

                let mut byte_len = pic.data.as_ref().map(|d| d.len());
                let mut header_dims = pic
                    .data
                    .as_ref()
                    .and_then(|d| crate::image_cache::oriented_dimensions(d))
                    .filter(|&(w, h)| w > 0 && h > 0);
                let media = if pic.data.is_none() {
                    match self.doc.collab.media.part_state(&pic.part) {
                        crate::collab_media::RemotePartState::Loading(sha) => {
                            self.doc.collab.media.mark_viewport_digest(sha);
                            self.pump_guest_media_scheduler(Some(ctx));
                            ctx.request_repaint_after(std::time::Duration::from_millis(50));
                            viewer::ImageViewerMedia::Loading {
                                message: crate::i18n::pick("正在从协作主持人下载图片…", "Downloading image from host…").into(),
                            }
                        }
                        crate::collab_media::RemotePartState::Failed(_) => {
                            viewer::ImageViewerMedia::Error {
                                title: crate::i18n::pick("远端图片加载失败", "Remote Picture Failed").into(),
                                detail: crate::i18n::pick(
                                    "从协作主持人同步该图片失败，请检查网络连接或稍后重试。",
                                    "Failed to sync this picture from the collaboration host.",
                                )
                                .into(),
                            }
                        }
                        crate::collab_media::RemotePartState::NotTracked => {
                            let wb_tag = self
                                .wb
                                .path
                                .as_ref()
                                .map(|p| p.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let key = format!("{wb_tag}#{}@{dim}", pic.part);
                            match self.img_texture_state(&key, &pic.part, dim, false, ctx) {
                                ImgTexState::Ready(tex) => {
                                    header_dims = self.caches.img_cache.zip_source_size(self.doc_uid, &key);
                                    if let Some(nat) = header_dims {
                                        viewer::ImageViewerMedia::Ready {
                                            texture_id: tex.id(),
                                            natural_size: nat,
                                        }
                                    } else {
                                        viewer::ImageViewerMedia::Error {
                                            title: crate::i18n::pick(
                                                "无法读取图片尺寸",
                                                "Image Size Unavailable",
                                            )
                                            .into(),
                                            detail: pic.part.clone(),
                                        }
                                    }
                                }
                                ImgTexState::Loading => {
                                    ctx.request_repaint_after(std::time::Duration::from_millis(30));
                                    viewer::ImageViewerMedia::Loading {
                                        message: crate::i18n::pick("正在从工作簿读取高清图片…", "Loading high-res image…").into(),
                                    }
                                }
                                ImgTexState::Failed => viewer::ImageViewerMedia::Error {
                                    title: crate::i18n::pick("无法读取图片数据", "Failed to Load Picture").into(),
                                    detail: if pic.part.is_empty() { part } else { pic.part.clone() },
                                },
                            }
                        }
                    }
                } else {
                    let data = pic.data.as_ref().unwrap();
                    byte_len = Some(data.len());
                    let key = match self.doc.collab.media.digest_for_part(&pic.part) {
                        Some(sha) => format!("media#{}@{dim}", crate::collab_media::digest_hex(&sha)),
                        None => format!("mem#{}#{}@{dim}", pic.part, data.len()),
                    };
                    match self.mem_texture_state(&key, data, dim, false, ctx) {
                        ImgTexState::Ready(tex) => {
                            let sz = tex.size();
                            let nat = header_dims
                                .unwrap_or((sz[0].max(1) as u32, sz[1].max(1) as u32));
                            header_dims = Some(nat);
                            viewer::ImageViewerMedia::Ready {
                                texture_id: tex.id(),
                                natural_size: nat,
                            }
                        }
                        ImgTexState::Loading => {
                            ctx.request_repaint_after(std::time::Duration::from_millis(30));
                            viewer::ImageViewerMedia::Loading {
                                message: crate::i18n::pick("正在解码高清图片…", "Decoding image…").into(),
                            }
                        }
                        ImgTexState::Failed => viewer::ImageViewerMedia::Error {
                            title: crate::i18n::pick("无法解码此图片", "Failed to Decode Picture").into(),
                            detail: pic.part.clone(),
                        },
                    }
                };
                let can_export = pic.data.is_some()
                    || (self.wb.path.is_some()
                        && matches!(
                            self.doc.collab.media.part_state(&pic.part),
                            crate::collab_media::RemotePartState::NotTracked
                        ));
                let anchor_cell = self.merge_anchor_at(row, col);
                let cell_blocked =
                    sheetcore::image_batch::cell_write_blocked_reason(&self.wb, sheet, anchor_cell.0, anchor_cell.1);
                let embed_disabled_reason = if room_lost {
                    Some(crate::i18n::pick("协作连接已断开，请重连后再操作", "Disconnected from room").into())
                } else if !obj_allowed {
                    Some(crate::i18n::pick("工作表已受保护，不允许编辑对象", "Sheet protection blocks objects").into())
                } else if let Some(r) = cell_blocked {
                    Some(r.to_owned())
                } else if !can_export {
                    Some(crate::i18n::pick("图片资源尚未同步完成", "Picture bytes not ready yet").into())
                } else {
                    None
                };
                viewer::ImageViewerView {
                    title,
                    badge_label: badge,
                    ext: pic.ext.clone(),
                    byte_len,
                    natural_size: header_dims,
                    crop: pic.crop,
                    base_rot_deg: pic.rot_deg,
                    flip: [pic.flip_h, pic.flip_v],
                    media,
                    can_move_to_floating: false,
                    can_extract_to_floating: false,
                    float_disabled_reason: None,
                    can_embed_to_cell: true,
                    embed_disabled_reason,
                    is_cell_image: false,
                    has_exportable_bytes: can_export,
                    gallery_pos,
                }
            }
        };

        let event = modal.show(ctx, &view);
        match event {
            viewer::ImageViewerEvent::None => {
                self.dialogs.data.image_viewer = Some(modal);
            }
            viewer::ImageViewerEvent::Close => {}
            viewer::ImageViewerEvent::StepGallery(delta) => {
                modal.step_gallery(delta);
                self.dialogs.data.image_viewer = Some(modal);
                ctx.request_repaint();
            }
            viewer::ImageViewerEvent::EnableRemoteLinks => {
                self.enable_image_links();
                self.dialogs.data.image_viewer = Some(modal);
                ctx.request_repaint();
            }
            viewer::ImageViewerEvent::ConvertEmbeddedToFloating { clear_source } => {
                if let viewer::ImageViewerTarget::Embedded { sheet, row, col } = modal.target {
                    if self.cell_image_to_floating(sheet, &[(row, col)], clear_source).is_err() {
                        self.dialogs.data.image_viewer = Some(modal);
                    }
                }
            }
            viewer::ImageViewerEvent::EmbedFloatingToCell => {
                if let viewer::ImageViewerTarget::Floating { sheet, index, .. } = modal.target
                    && sheet == self.sheet_idx
                {
                    let before_gen = self.doc_gen;
                    let before_pics = self.wb.sheet(sheet).pictures.len();
                    self.pic_embed_in_cell(index);
                    let changed = self.doc_gen != before_gen
                        || self.wb.sheet(sheet).pictures.len() != before_pics
                        || self.net.is_some();
                    if !changed {
                        self.dialogs.data.image_viewer = Some(modal);
                    }
                }
            }
            viewer::ImageViewerEvent::CopyImage => {
                let payload = copy_save_payload.or_else(|| {
                    if let viewer::ImageViewerTarget::Floating { sheet, index, .. } = &modal.target
                        && let Some(pic) = self.wb.sheets.get(*sheet).and_then(|s| s.pictures.get(*index))
                        && let Some(bytes) = self.wb.read_picture_bytes(pic)
                    {
                        let lbl = if pic.name.trim().is_empty() {
                            format!("图片 {}", index + 1)
                        } else {
                            pic.name.clone()
                        };
                        return Some((bytes, pic.ext.clone(), lbl));
                    }
                    None
                });
                if let Some((bytes, _, lbl)) = payload {
                    self.copy_image_bytes_to_clipboard(&bytes, &lbl);
                } else {
                    self.status = "无法读取图片数据进行复制".into();
                }
                self.dialogs.data.image_viewer = Some(modal);
            }
            viewer::ImageViewerEvent::SaveImageAs => {
                let payload = copy_save_payload.or_else(|| {
                    if let viewer::ImageViewerTarget::Floating { sheet, index, .. } = &modal.target
                        && let Some(pic) = self.wb.sheets.get(*sheet).and_then(|s| s.pictures.get(*index))
                        && let Some(bytes) = self.wb.read_picture_bytes(pic)
                    {
                        let sh = self.wb.sheet(*sheet);
                        let (row, col, _, _) = pic.shown_cells(sh);
                        let fallback = format!("{}_{}", sh.name, crate::cell_name(row, col));
                        let stem = if pic.name.trim().is_empty() {
                            fallback
                        } else {
                            pic.name.clone()
                        };
                        return Some((bytes, pic.ext.clone(), stem));
                    }
                    None
                });
                if let Some((bytes, ext, stem)) = payload {
                    self.save_single_image_dialog(&bytes, &ext, &stem);
                } else {
                    self.status = "无法读取图片数据进行保存".into();
                }
                self.dialogs.data.image_viewer = Some(modal);
            }
            viewer::ImageViewerEvent::EditCellFormula => {
                if let viewer::ImageViewerTarget::Embedded { sheet, row, col } = modal.target {
                    if sheet == self.sheet_idx {
                        self.clear_canvas_focus();
                        self.sel = (row, col);
                        self.sel_end = (row, col);
                        self.doc.view.extra_sel.clear();
                        self.begin_edit(None);
                    }
                }
            }
        }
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

#[cfg(test)]
const LOCAL_FIFTH_IMAGE_TEST: &str = "cellan-test-offline-fifth";

#[cfg(test)]
mod offscreen_image_tests {
    use super::*;

    #[test]
    fn finished_offscreen_image_requests_release_slots_without_revisiting_them() {
        let _env = crate::test_env::TestEnv::new("image-offscreen-drain");
        let _display_guard = _env.chinese_controls();

        let ctx = egui::Context::default();
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(60, 20, image::Rgba([16u8, 128, 22, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let image = make_asset(png.into_inner(), "sample".into()).unwrap();
        for (uid, disconnected) in [(1, false), (2, false), (2, true)] {
            let mut links = ImageLinks::default();
            links.allowed.extend([1, 2]);
            let mut senders = Vec::new();
            for i in 0..4 {
                let (tx, rx) = mpsc::channel();
                links.pending.insert((1, format!("old{i}")), rx);
                senders.push(tx);
            }
            let fifth = (uid, LOCAL_FIFTH_IMAGE_TEST.to_owned());
            assert!(
                links
                    .request(uid, LOCAL_FIFTH_IMAGE_TEST, &ctx)
                    .unwrap()
                    .is_none()
            );
            assert!(!links.pending.contains_key(&fifth));
            for (i, tx) in senders.into_iter().enumerate() {
                if disconnected && i == 3 {
                    continue;
                }
                let result = if i % 2 == 0 {
                    Ok(image.clone())
                } else {
                    Err("synthetic failure".into())
                };
                assert!(tx.send(result).is_ok());
            }
            let mut admitted = false;
            for _ in 0..5 {
                if links.pending.contains_key(&fifth) {
                    admitted = true;
                    break;
                }
                assert!(
                    links
                        .request(uid, LOCAL_FIFTH_IMAGE_TEST, &ctx)
                        .unwrap()
                        .is_none()
                );
                assert!(links.pending.len() <= 4);
            }
            assert!(admitted || links.pending.contains_key(&fifth));
            for _ in 0..5 {
                if links.pending.is_empty() {
                    break;
                }
                let _ = links.request(uid, LOCAL_FIFTH_IMAGE_TEST, &ctx);
            }
            assert!(links.pending.is_empty());
            for i in 0..4 {
                let observed = links.peek(1, &format!("old{i}"));
                if i % 2 == 0 {
                    assert!(matches!(observed, RemoteImagePeek::Ready(_)));
                } else {
                    assert!(matches!(observed, RemoteImagePeek::Failed(_)));
                }
            }
            assert_eq!(links.bytes, 2 * image.data.len());
            links.forget(1);
            assert_eq!(links.bytes, 0);
            assert!(links.pending.is_empty());
            links.forget(2);
            assert!(links.ready.is_empty());
        }
    }
}

#[cfg(test)]
mod m5p2a_r;

#[cfg(test)]
mod m5p2c_q;
