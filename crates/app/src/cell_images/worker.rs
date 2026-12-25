//! Background worker tasks for Batch Cell Image Companion Tools.
//!
//! Narrow-interface module: strictly zero references to `SheetApp`, `&mut Workbook`,
//! `&mut Sheet`, `&mut UndoStack`, or `&mut Net`. Every spawned job carries a shared
//! `Arc<WorkerControl>` cancel flag and automatically cancels on `Drop` when the
//! dialog closes or the user switches documents (M7/M9).

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use image::GenericImageView as _;
use sheetcore::cell_images::{Assets, CellImage};
use sheetcore::image_batch::{
    BatchInsertMode, ConvertDirection, ConvertItemStatus, ConvertOptions, ConvertPlan,
    ExportFormat, ExportImageSource, ExportOptions, ExportPlan, ImageBatchIntent,
    MatchInsertOptions, MatchPlan, allocate_cell_image_id, fit_picture_to_cell_anchor,
    plan_image_export, plan_match_insert, prepare_read_snapshot, scan_existing_filenames_lower,
    scan_image_folder,
};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::tx::CellWrite;
use sheetcore::undo::RowHeightChange;

/// Polling cadence while a background scan/decode/export worker is running.
pub(crate) const WORKER_POLL: Duration = Duration::from_millis(50);
/// Maximum single source image file size (32 MiB, matching `cell_images.rs`).
const MAX_SINGLE_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum single decoded pixel count (64M px).
const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
/// Maximum cumulative decoded bytes per offline batch (256 MiB).
const MAX_OFFLINE_BATCH_BYTES: usize = 256 * 1024 * 1024;
/// Maximum cumulative raw bytes per collab floating picture transaction (24 MiB wire cap).
const MAX_COLLAB_FLOATING_BATCH_BYTES: usize = 24 * 1024 * 1024;
/// Maximum single picture bytes in collab floating picture transaction (8 MiB wire cap).
const MAX_COLLAB_SINGLE_PIC_BYTES: usize = 8 * 1024 * 1024;

static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Shared cancellation & progress control between UI thread and background worker.
#[derive(Debug, Default)]
pub(crate) struct WorkerControl {
    cancelled: AtomicBool,
    done: AtomicUsize,
    total: AtomicUsize,
}

impl WorkerControl {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub(crate) fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    pub(crate) fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn progress(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

/// Generic background job wrapper. Dropping cancels the worker immediately.
pub(crate) struct BgJob<T> {
    ctl: Arc<WorkerControl>,
    rx: mpsc::Receiver<Result<T, String>>,
    started: Instant,
}

impl<T> Drop for BgJob<T> {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}

impl<T: Send + 'static> BgJob<T> {
    pub(crate) fn spawn(
        name: &'static str,
        work: impl FnOnce(&WorkerControl) -> Result<T> + Send + 'static,
    ) -> Self {
        let ctl = Arc::new(WorkerControl::default());
        let (tx, rx) = mpsc::channel();
        let worker_ctl = ctl.clone();
        crate::bg_gate::spawn_named(name, move || {
            let outcome = work(&worker_ctl).map_err(|e| format!("{e:#}"));
            let _ = tx.send(outcome);
        });
        Self {
            ctl,
            rx,
            started: Instant::now(),
        }
    }

    pub(crate) fn cancel(&self) {
        self.ctl.cancel();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.ctl.is_cancelled()
    }

    pub(crate) fn progress(&self) -> (usize, usize) {
        self.ctl.progress()
    }

    pub(crate) fn slow(&self) -> bool {
        self.started.elapsed() > Duration::from_millis(200)
    }

    pub(crate) fn poll(&self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("后台图片任务意外中断".into())),
        }
    }

    #[cfg(test)]
    pub(crate) fn wait(self) -> Result<T, String> {
        self.rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|e| Err(e.to_string()))
    }
}

// ============================================================================
// Stamp / Guard captured before background decode & verified before commit
// ============================================================================

fn pictures_fingerprint(pics: &[Picture]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    pics.len().hash(&mut h);
    for p in pics {
        p.rect.hash(&mut h);
        p.off.hash(&mut h);
        p.placement.hash(&mut h);
        p.part.hash(&mut h);
        p.ext.hash(&mut h);
        p.name.hash(&mut h);
        let rot = if p.rot_deg == 0.0 {
            0u32
        } else {
            p.rot_deg.to_bits()
        };
        rot.hash(&mut h);
        p.flip_h.hash(&mut h);
        p.flip_v.hash(&mut h);
        for c in p.crop {
            let bits = if c == 0.0 { 0u32 } else { c.to_bits() };
            bits.hash(&mut h);
        }
        match &p.data {
            Some(bytes) => {
                true.hash(&mut h);
                bytes.len().hash(&mut h);
                bytes.as_slice().hash(&mut h);
            }
            None => false.hash(&mut h),
        }
    }
    h.finish()
}

fn charts_fingerprint(charts: &[sheetcore::charts::Chart]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    charts.len().hash(&mut h);
    for ch in charts {
        ch.uid.raw().hash(&mut h);
        ch.picture_depth.hash(&mut h);
    }
    h.finish()
}

/// Immutable workbook/sheet state fingerprint verified on the UI thread immediately
/// before committing a background-decoded batch edit (M6/M7/M10).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SheetCommitStamp {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) sheet: usize,
    pub(crate) sheet_id: u64,
    pub(crate) cell_rev: u64,
    pub(crate) coord_rev: u64,
    pub(crate) hidden_rev: u64,
    pub(crate) hidden_user_rev: u64,
    pub(crate) merges_rev: u64,
    pub(crate) rows_rev: u64,
    pub(crate) cols_rev: u64,
    pub(crate) pic_count: usize,
    pub(crate) pictures_fp: u64,
    pub(crate) charts_fp: u64,
    pub(crate) protection: Option<sheetcore::protection::SheetProtection>,
    pub(crate) protected_ranges: Vec<sheetcore::protection::ProtectedRange>,
}

impl SheetCommitStamp {
    pub(crate) fn capture(doc_uid: u64, wb_epoch: u64, wb: &Workbook, sheet: usize) -> Option<Self> {
        let sh = wb.sheets.get(sheet)?;
        Some(Self {
            doc_uid,
            wb_epoch,
            sheet,
            sheet_id: sh.identity,
            cell_rev: sh.cell_revision(),
            coord_rev: sh.coordinate_revision(),
            hidden_rev: sh.hidden_rows.revision(),
            hidden_user_rev: sh.hidden_rows_user.revision(),
            merges_rev: sh.merges_revision(),
            rows_rev: sh.rows.revision(),
            cols_rev: sh.cols.revision(),
            pic_count: sh.pictures.len(),
            pictures_fp: pictures_fingerprint(&sh.pictures),
            charts_fp: charts_fingerprint(&sh.charts),
            protection: sh.protection.clone(),
            protected_ranges: sh.protected_ranges.clone(),
        })
    }

    pub(crate) fn matches(&self, doc_uid: u64, wb_epoch: u64, wb: &Workbook) -> bool {
        if self.doc_uid != doc_uid || self.wb_epoch != wb_epoch {
            return false;
        }
        let Some(sh) = wb.sheets.get(self.sheet) else {
            return false;
        };
        sh.identity == self.sheet_id
            && sh.cell_revision() == self.cell_rev
            && sh.coordinate_revision() == self.coord_rev
            && sh.hidden_rows.revision() == self.hidden_rev
            && sh.hidden_rows_user.revision() == self.hidden_user_rev
            && sh.merges_revision() == self.merges_rev
            && sh.rows.revision() == self.rows_rev
            && sh.cols.revision() == self.cols_rev
            && sh.pictures.len() == self.pic_count
            && pictures_fingerprint(&sh.pictures) == self.pictures_fp
            && charts_fingerprint(&sh.charts) == self.charts_fp
            && sh.protection == self.protection
            && sh.protected_ranges == self.protected_ranges
    }
}

// ============================================================================
// Image Decode / Downscale / Transform / Format Conversion Helpers
// ============================================================================

fn probe_image_bytes(bytes: &[u8]) -> Result<(image::ImageFormat, &'static str, u32, u32)> {
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= MAX_SINGLE_IMAGE_BYTES,
        "图片大小超过 32 MiB 或为空"
    );
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("无法识别图片格式")?;
    let format = reader.format().context("不支持的图片格式")?;
    let ext = match format {
        image::ImageFormat::Png => "png",
        image::ImageFormat::Jpeg => "jpeg",
        image::ImageFormat::Gif => "gif",
        image::ImageFormat::Bmp => "bmp",
        image::ImageFormat::WebP => "webp",
        image::ImageFormat::Tiff => "tiff",
        image::ImageFormat::Ico => "ico",
        _ => bail!("不支持的图片格式"),
    };
    let (w, h) = reader.into_dimensions().context("无法读取图片尺寸")?;
    ensure!(
        w > 0 && h > 0 && u64::from(w).saturating_mul(u64::from(h)) <= MAX_IMAGE_PIXELS,
        "图片像素尺寸超出安全上限（{w}×{h}）"
    );
    Ok((format, ext, w, h))
}

pub(super) fn encode_dynamic_image(
    img: &image::DynamicImage,
    prefer_jpeg: bool,
    jpeg_quality: u8,
) -> Result<(Vec<u8>, &'static str)> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    if prefer_jpeg {
        let rgb = composite_over_white(img);
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut cursor,
            jpeg_quality.clamp(60, 100),
        );
        rgb.write_with_encoder(enc).context("JPEG 编码失败")?;
        Ok((cursor.into_inner(), "jpeg"))
    } else {
        img.write_to(&mut cursor, image::ImageFormat::Png)
            .context("PNG 编码失败")?;
        Ok((cursor.into_inner(), "png"))
    }
}

fn composite_over_white(img: &image::DynamicImage) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = image::RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        if a == 255 {
            out.put_pixel(x, y, image::Rgb([r, g, b]));
        } else {
            let af = u16::from(a);
            let inv = 255 - af;
            let cr = ((u16::from(r) * af + 255 * inv) / 255) as u8;
            let cg = ((u16::from(g) * af + 255 * inv) / 255) as u8;
            let cb = ((u16::from(b) * af + 255 * inv) / 255) as u8;
            out.put_pixel(x, y, image::Rgb([cr, cg, cb]));
        }
    }
    out
}

/// Load a local image file, optionally downscaling its longer edge to `max_dim_px`,
/// and optionally ensuring Excel-compatible floating format (`PNG/JPEG/GIF/BMP`).
pub(crate) fn load_and_prepare_image(
    path: &Path,
    max_dim_px: Option<u32>,
    floating_compat: bool,
) -> Result<(Vec<u8>, String, u32, u32)> {
    let meta = std::fs::metadata(path).with_context(|| format!("读取文件失败：{}", path.display()))?;
    ensure!(meta.len() <= MAX_SINGLE_IMAGE_BYTES, "图片大于 32 MiB");
    let raw = std::fs::read(path).with_context(|| format!("读取图片失败：{}", path.display()))?;
    prepare_image_bytes(raw, max_dim_px, floating_compat)
}

pub(super) fn prepare_image_bytes(
    raw: Vec<u8>,
    max_dim_px: Option<u32>,
    _office_compat: bool,
) -> Result<(Vec<u8>, String, u32, u32)> {
    let (format, ext, w, h) = probe_image_bytes(&raw)?;
    let needs_downscale = max_dim_px.is_some_and(|cap| cap > 0 && (w > cap || h > cap));
    // 无论浮动图还是单元格内嵌图，WebP/TIFF/ICO 均统一转码为 PNG 以确保 Excel/WPS/PDF 兼容。
    let needs_compat_transcode = matches!(
        format,
        image::ImageFormat::WebP | image::ImageFormat::Tiff | image::ImageFormat::Ico
    );

    if !needs_downscale && !needs_compat_transcode {
        return Ok((raw, ext.to_owned(), w, h));
    }

    let mut decoded = super::decode_image_for_transcode(&raw, Some(format)).context("图片解码失败")?;
    if let Some(cap) = max_dim_px
        && cap > 0
        && (decoded.width() > cap || decoded.height() > cap)
    {
        decoded = decoded.resize(cap, cap, image::imageops::FilterType::Triangle);
    }
    let (nw, nh) = decoded.dimensions();
    let has_alpha = decoded.color().has_alpha();
    let prefer_jpeg = format == image::ImageFormat::Jpeg && !has_alpha;
    let (encoded, out_ext) = encode_dynamic_image(&decoded, prefer_jpeg, 88)?;
    ensure!(
        encoded.len() as u64 <= MAX_SINGLE_IMAGE_BYTES,
        "处理后的图片仍超过 32 MiB"
    );
    Ok((encoded, out_ext.to_owned(), nw.max(1), nh.max(1)))
}

/// Apply optional crop `[l, t, r, b]` and 90°/180°/270° rotation when baking a floating
/// picture into a `DISPIMG` cell image (which has no OOXML `srcRect`/`rot` attributes).
fn bake_floating_transform(
    raw: Vec<u8>,
    crop: [f32; 4],
    rot_deg: f32,
) -> Result<(Vec<u8>, String, u32, u32)> {
    let has_crop = crop.iter().any(|&v| v > 1e-4);
    let norm_rot = rot_deg.rem_euclid(360.0);
    let quarter_turns = ((norm_rot / 90.0).round() as i32).rem_euclid(4);
    let has_rot = norm_rot > 0.5 && norm_rot < 359.5;
    if !has_crop && !has_rot {
        return prepare_image_bytes(raw, None, true);
    }

    let (format, _, _, _) = probe_image_bytes(&raw)?;
    let mut img = super::decode_image_for_transcode(&raw, Some(format)).context("图片解码失败")?;
    if has_crop {
        let (w, h) = img.dimensions();
        let u0 = crop[0].clamp(0.0, 0.9);
        let v0 = crop[1].clamp(0.0, 0.9);
        let u1 = (1.0 - crop[2]).clamp((u0 + 0.02).min(1.0), 1.0);
        let v1 = (1.0 - crop[3]).clamp((v0 + 0.02).min(1.0), 1.0);
        let x0 = ((u0 * w as f32).round() as u32).min(w.saturating_sub(1));
        let y0 = ((v0 * h as f32).round() as u32).min(h.saturating_sub(1));
        let cw = (((u1 * w as f32).round() as u32).clamp(x0 + 1, w)) - x0;
        let ch = (((v1 * h as f32).round() as u32).clamp(y0 + 1, h)) - y0;
        img = img.crop_imm(x0, y0, cw.max(1), ch.max(1));
    }
    if has_rot {
        img = match quarter_turns {
            1 => img.rotate90(),
            2 => img.rotate180(),
            3 => img.rotate270(),
            _ => img,
        };
    }
    let (nw, nh) = img.dimensions();
    let prefer_jpeg = format == image::ImageFormat::Jpeg && !img.color().has_alpha();
    let (encoded, out_ext) = encode_dynamic_image(&img, prefer_jpeg, 90)?;
    Ok((encoded, out_ext.to_owned(), nw.max(1), nh.max(1)))
}

// ============================================================================
// Tool 1 Jobs: Folder Scan + Match Preview & Image Decode
// ============================================================================

/// Spawn background folder scan + key-column match preview.
pub(crate) fn spawn_match_preview_job(
    wb: &Workbook,
    finish_pending_calc: bool,
    sheet: usize,
    opts: MatchInsertOptions,
) -> BgJob<MatchPlan> {
    let snapshot = prepare_read_snapshot(wb, finish_pending_calc);
    BgJob::spawn("cellan-img-match-preview", move |ctl| {
        let scan = scan_image_folder(&opts.folder, opts.recursive, &|| ctl.is_cancelled())?;
        let plan = plan_match_insert(
            &snapshot,
            sheet,
            scan.files,
            scan.truncated,
            &opts,
            &|| ctl.is_cancelled(),
        );
        crate::recalc_sched::drop_large_workbook_and_collect(snapshot);
        plan
    })
}

/// Decoded payload ready for pre-verified UI-thread commit of Tool 1 (Match & Insert).
#[derive(Clone, Debug)]
pub(crate) struct PreparedMatchCommit {
    pub(crate) stamp: SheetCommitStamp,
    pub(crate) mode: BatchInsertMode,
    pub(crate) intent: ImageBatchIntent,
    /// Purely additive floating pictures built in background and appended onto live `sh.pictures`
    /// at commit time (never replacing live `sh.pictures` from a stale background snapshot).
    pub(crate) appended_pictures: Vec<Picture>,
    pub(crate) inserted_count: usize,
    pub(crate) failed_items: Vec<(String, String)>,
}

/// Spawn background decode/downscale job for all matched rows in `plan`.
pub(crate) fn spawn_match_decode_job(
    wb: &Workbook,
    stamp: SheetCommitStamp,
    plan: &MatchPlan,
    opts: MatchInsertOptions,
    in_collab: bool,
) -> BgJob<PreparedMatchCommit> {
    let matched: Vec<((u32, u32), PathBuf, String)> = plan
        .matched_rows()
        .map(|(row, file)| (row.target_coord, file.path.clone(), file.file_name.clone()))
        .collect();
    let snapshot = wb.clone();
    BgJob::spawn("cellan-img-match-decode", move |ctl| {
        let total = matched.len();
        ctl.begin(total);
        ensure!(total > 0, "没有可插入的匹配图片");

        let is_floating = opts.insert_mode == BatchInsertMode::Floating;
        let max_batch_bytes = if is_floating && in_collab {
            MAX_COLLAB_FLOATING_BATCH_BYTES
        } else {
            MAX_OFFLINE_BATCH_BYTES
        };
        let mut total_bytes = 0usize;
        let mut cell_writes = Vec::new();
        let mut added_cell_images: Assets = BTreeMap::new();
        let mut new_pictures: Vec<Picture> = Vec::new();
        let mut row_heights: Vec<RowHeightChange> = Vec::new();
        let mut row_height_seen: HashSet<u32> = HashSet::new();
        let mut failed_items: Vec<(String, String)> = Vec::new();
        let mut inserted_count = 0usize;

        let sh = snapshot
            .sheets
            .get(stamp.sheet)
            .context("目标工作表不存在")?;

        // Track IDs allocated within this batch so identical images reuse one ID cleanly.
        let mut local_ids: BTreeMap<String, Arc<Vec<u8>>> = snapshot
            .cell_images
            .iter()
            .map(|(k, v)| (k.clone(), v.data.clone()))
            .collect();

        for (target_coord, path, file_name) in matched {
            ensure!(!ctl.is_cancelled(), "已取消批量插图");
            match load_and_prepare_image(&path, opts.max_dim_px, true) {
                Ok((bytes, ext, w, h)) => {
                    if is_floating && in_collab && bytes.len() > MAX_COLLAB_SINGLE_PIC_BYTES {
                        failed_items.push((
                            file_name,
                            "单张图片超过协作浮图 8 MiB 上限，请调小像素上限".into(),
                        ));
                        ctl.step();
                        continue;
                    }
                    let next_total = total_bytes.saturating_add(bytes.len());
                    if next_total > max_batch_bytes {
                        failed_items.push((
                            file_name,
                            format!(
                                "本批图片总大小超过 {:.0} MiB 上限，已跳过后续项",
                                max_batch_bytes as f64 / (1024.0 * 1024.0)
                            ),
                        ));
                        ctl.step();
                        continue;
                    }
                    total_bytes = next_total;

                    if is_floating {
                        let (rect, off) =
                            fit_picture_to_cell_anchor(sh, target_coord.0, target_coord.1, w, h, true);
                        let part = sheetcore::pic_write::memory_part(&bytes, &ext);
                        let stem = path
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| file_name.clone());
                        new_pictures.push(Picture {
                            rect,
                            off,
                            part,
                            data: Some(Arc::new(bytes)),
                            ext,
                            name: stem,
                            ..Default::default()
                        });
                    } else {
                        let asset = CellImage {
                            data: Arc::new(bytes),
                            ext,
                            alt: file_name.clone(),
                            width: w,
                            height: h,
                        };
                        let id = allocate_unique_batch_id(&snapshot, &mut local_ids, &asset);
                        let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
                        cell_writes.push(CellWrite::cell(
                            target_coord.0,
                            target_coord.1,
                            Cell {
                                value: Value::text(asset.alt.clone()),
                                formula: Some(formula.into()),
                            },
                        ));
                        added_cell_images.entry(id).or_insert(asset);

                        if opts.auto_fit_row_height && row_height_seen.insert(target_coord.0) {
                            let target_h = opts
                                .target_row_height_px
                                .clamp(
                                    sheetcore::image_batch::MIN_ROW_HEIGHT_PX,
                                    sheetcore::image_batch::MAX_ROW_HEIGHT_PX,
                                );
                            let cur_h = sh.rows.size(target_coord.0);
                            if target_h > cur_h + 0.5 {
                                row_heights.push(RowHeightChange {
                                    row: target_coord.0,
                                    before: sh.rows.custom_size_at(target_coord.0),
                                    after: Some(target_h),
                                    before_auto: sh.auto_row_heights.contains(&target_coord.0),
                                    after_auto: false,
                                });
                            }
                        }
                    }
                    inserted_count += 1;
                }
                Err(e) => {
                    failed_items.push((file_name, format!("{e:#}")));
                }
            }
            ctl.step();
        }

        ensure!(
            inserted_count > 0,
            "{}",
            failed_items
                .first()
                .map(|(n, e)| format!("{n}: {e}"))
                .unwrap_or_else(|| "所有匹配图片均解码失败".into())
        );

        let label = if is_floating {
            format!("批量匹配插入 {inserted_count} 张浮动图片")
        } else {
            format!("批量匹配插入 {inserted_count} 张单元格图片")
        };

        let intent = ImageBatchIntent {
            sheet: stamp.sheet,
            label,
            cell_writes,
            added_cell_images,
            retire_cell_image_ids: Vec::new(),
            pictures_after: None,
            hydrated_before_pictures: None,
            row_heights,
        };

        crate::recalc_sched::drop_large_workbook_and_collect(snapshot);
        Ok(PreparedMatchCommit {
            stamp,
            mode: opts.insert_mode,
            intent,
            appended_pictures: new_pictures,
            inserted_count,
            failed_items,
        })
    })
}

fn allocate_unique_batch_id(
    wb: &Workbook,
    local_ids: &mut BTreeMap<String, Arc<Vec<u8>>>,
    asset: &CellImage,
) -> String {
    let base = allocate_cell_image_id(wb, asset);
    let mut id = base.clone();
    let mut suffix = 1u32;
    while local_ids
        .get(&id)
        .is_some_and(|existing| existing.as_slice() != asset.data.as_slice())
    {
        id = format!("{base}_{suffix}");
        suffix = suffix.saturating_add(1);
    }
    local_ids.entry(id.clone()).or_insert_with(|| asset.data.clone());
    id
}

// ============================================================================
// Tool 2 Job: Floating <-> Embedded Atomic Conversion Prepare
// ============================================================================

/// Extra metadata for single-picture Floating -> Embedded in live collaboration
/// (reuses existing Gen 5 `CanvasObjectsPatch::prepare_embed_picture_to_cell`).
#[derive(Clone, Debug)]
pub(crate) struct SingleCollabEmbed {
    pub(crate) pic_index: usize,
    pub(crate) anchor: (u32, u32),
    pub(crate) image_id: String,
    pub(crate) image_asset: CellImage,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedConvertCommit {
    pub(crate) stamp: SheetCommitStamp,
    pub(crate) direction: ConvertDirection,
    pub(crate) clear_source_cell: bool,
    pub(crate) intent: ImageBatchIntent,
    /// Purely additive floating pictures for `EmbeddedToFloating`, appended onto live `sh.pictures`
    /// at commit time rather than overwriting from a stale background snapshot.
    pub(crate) appended_pictures: Vec<Picture>,
    pub(crate) converted_count: usize,
    pub(crate) single_collab_embed: Option<SingleCollabEmbed>,
    pub(crate) failed_items: Vec<(String, String)>,
}

/// Spawn background preparation job for Tool 2 (Floating <-> Embedded).
///
/// Opens `Workbook::open_media_zip_source()` AT MOST ONCE for lazy disk-backed pictures,
/// hydrates removed pictures into `hydrated_before_pictures` so `Convert -> Save -> Undo -> Resave`
/// is 100% lossless, and optionally bakes crop/rot transforms.
pub(crate) fn spawn_convert_prepare_job(
    wb: &Workbook,
    stamp: SheetCommitStamp,
    plan: &ConvertPlan,
    opts: ConvertOptions,
) -> BgJob<PreparedConvertCommit> {
    let ready_items: Vec<_> = plan
        .items
        .iter()
        .filter(|it| it.status == ConvertItemStatus::Ready)
        .cloned()
        .collect();
    let snapshot = wb.clone();
    BgJob::spawn("cellan-img-convert", move |ctl| {
        ctl.begin(ready_items.len());
        ensure!(!ready_items.is_empty(), "没有可转换的图片");
        let sh = snapshot
            .sheets
            .get(stamp.sheet)
            .context("目标工作表不存在")?;

        let mut failed_items = Vec::new();
        match opts.direction {
            ConvertDirection::FloatingToEmbedded => {
                let mut zip_source = snapshot.open_media_zip_source();
                let mut hydrated_before = sh.pictures.clone();
                let mut removed_indices: HashSet<usize> = HashSet::new();
                let mut cell_writes = Vec::new();
                let mut added_cell_images: Assets = BTreeMap::new();
                let mut local_ids: BTreeMap<String, Arc<Vec<u8>>> = snapshot
                    .cell_images
                    .iter()
                    .map(|(k, v)| (k.clone(), v.data.clone()))
                    .collect();
                let mut single_embed_candidate: Option<SingleCollabEmbed> = None;

                for item in &ready_items {
                    ensure!(!ctl.is_cancelled(), "已取消图片转换");
                    let Some(pi) = item.pic_index else {
                        ctl.step();
                        continue;
                    };
                    let Some(pic) = sh.pictures.get(pi) else {
                        ctl.step();
                        continue;
                    };
                    let raw_opt = if let Some(data) = &pic.data {
                        Some(data.as_ref().clone())
                    } else {
                        zip_source
                            .as_mut()
                            .and_then(|src| src.read_part(&pic.part, MAX_SINGLE_IMAGE_BYTES as usize))
                    };
                    let Some(raw) = raw_opt else {
                        failed_items.push((item.label.clone(), "无法读取原浮动图片数据".into()));
                        ctl.step();
                        continue;
                    };
                    // Hydrate `before` snapshot with the original raw bytes for lossless Undo after Save.
                    if let Some(before_slot) = hydrated_before.get_mut(pi)
                        && before_slot.data.is_none()
                    {
                        before_slot.data = Some(Arc::new(raw.clone()));
                    }
                    let prepared = if opts.bake_transform {
                        bake_floating_transform(raw, pic.crop, pic.rot_deg)
                    } else {
                        prepare_image_bytes(raw, None, true)
                    };
                    match prepared {
                        Ok((bytes, ext, w, h)) => {
                            let asset = CellImage {
                                data: Arc::new(bytes),
                                ext,
                                alt: item.label.clone(),
                                width: w,
                                height: h,
                            };
                            let id = allocate_unique_batch_id(&snapshot, &mut local_ids, &asset);
                            let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
                            cell_writes.push(CellWrite::cell(
                                item.cell_coord.0,
                                item.cell_coord.1,
                                Cell {
                                    value: Value::text(asset.alt.clone()),
                                    formula: Some(formula.into()),
                                },
                            ));
                            added_cell_images.entry(id.clone()).or_insert_with(|| asset.clone());
                            removed_indices.insert(pi);
                            if removed_indices.len() == 1 {
                                single_embed_candidate = Some(SingleCollabEmbed {
                                    pic_index: pi,
                                    anchor: item.cell_coord,
                                    image_id: id,
                                    image_asset: asset,
                                });
                            } else {
                                single_embed_candidate = None;
                            }
                        }
                        Err(e) => {
                            failed_items.push((item.label.clone(), format!("{e:#}")));
                        }
                    }
                    ctl.step();
                }

                let converted_count = removed_indices.len();
                ensure!(
                    converted_count > 0,
                    "{}",
                    failed_items
                        .first()
                        .map(|(n, e)| format!("{n}: {e}"))
                        .unwrap_or_else(|| "没有图片转换成功".into())
                );

                let mut removed_sorted: Vec<usize> = removed_indices.iter().copied().collect();
                removed_sorted.sort_unstable();
                let after_pics: Vec<Picture> = sh
                    .pictures
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !removed_indices.contains(i))
                    .map(|(_, p)| p.clone())
                    .collect();
                let mut chart_depths = Vec::new();
                for ch in sh.charts.iter() {
                    if ch.picture_depth != usize::MAX {
                        let below = removed_sorted.partition_point(|&p| p < ch.picture_depth);
                        if below > 0 {
                            chart_depths.push((
                                ch.uid.raw(),
                                ch.picture_depth,
                                ch.picture_depth - below,
                            ));
                        }
                    }
                }

                let label = if converted_count == 1 {
                    "浮动图片转为单元格图片".into()
                } else {
                    format!("批量将 {converted_count} 张浮动图片转为单元格图片")
                };

                let intent = ImageBatchIntent {
                    sheet: stamp.sheet,
                    label,
                    cell_writes,
                    added_cell_images,
                    retire_cell_image_ids: Vec::new(),
                    pictures_after: Some((after_pics, chart_depths)),
                    hydrated_before_pictures: Some(hydrated_before),
                    row_heights: Vec::new(),
                };

                crate::recalc_sched::drop_large_workbook_and_collect(snapshot);
                Ok(PreparedConvertCommit {
                    stamp,
                    direction: ConvertDirection::FloatingToEmbedded,
                    clear_source_cell: false,
                    intent,
                    appended_pictures: Vec::new(),
                    converted_count,
                    single_collab_embed: single_embed_candidate,
                    failed_items,
                })
            }
            ConvertDirection::EmbeddedToFloating => {
                let mut new_pics = Vec::new();
                let mut cell_writes = Vec::new();
                let mut retire_ids = Vec::new();

                for item in &ready_items {
                    ensure!(!ctl.is_cancelled(), "已取消图片转换");
                    let Some(id) = item.image_id.as_ref() else {
                        ctl.step();
                        continue;
                    };
                    let Some(asset) = snapshot.cell_images.get(id) else {
                        failed_items.push((item.label.clone(), "未找到对应内嵌图片字节".into()));
                        ctl.step();
                        continue;
                    };
                    // Convert WebP/TIFF/ICO to PNG for Excel floating drawing compatibility;
                    // for PNG/JPEG/GIF/BMP share the exact `Arc<Vec<u8>>` zero-copy!
                    let low_ext = asset.ext.to_ascii_lowercase();
                    let (arc_bytes, out_ext, w, h) =
                        if matches!(low_ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp") {
                            let ext_norm = if low_ext == "jpg" {
                                "jpeg".to_owned()
                            } else {
                                low_ext
                            };
                            (
                                asset.data.clone(),
                                ext_norm,
                                asset.width.max(1),
                                asset.height.max(1),
                            )
                        } else {
                            match prepare_image_bytes(asset.data.as_ref().clone(), None, true) {
                                Ok((bytes, ext, w, h)) => (Arc::new(bytes), ext, w, h),
                                Err(e) => {
                                    failed_items.push((item.label.clone(), format!("{e:#}")));
                                    ctl.step();
                                    continue;
                                }
                            }
                        };

                    let (rect, off) = fit_picture_to_cell_anchor(
                        sh,
                        item.cell_coord.0,
                        item.cell_coord.1,
                        w,
                        h,
                        opts.fit_to_cell_bounds,
                    );
                    let part = sheetcore::pic_write::memory_part(&arc_bytes, &out_ext);
                    let name = if asset.alt.trim().is_empty() {
                        format!("图片_{}", sheetcore::model::cell_name(item.cell_coord.0, item.cell_coord.1))
                    } else {
                        asset.alt.clone()
                    };
                    new_pics.push(Picture {
                        rect,
                        off,
                        part,
                        data: Some(arc_bytes),
                        ext: out_ext,
                        name,
                        ..Default::default()
                    });
                    if opts.clear_source_cell {
                        cell_writes.push(CellWrite::cell(
                            item.cell_coord.0,
                            item.cell_coord.1,
                            Cell::default(),
                        ));
                        retire_ids.push(id.clone());
                    }
                    ctl.step();
                }

                let converted_count = new_pics.len();
                ensure!(
                    converted_count > 0,
                    "{}",
                    failed_items
                        .first()
                        .map(|(n, e)| format!("{n}: {e}"))
                        .unwrap_or_else(|| "没有图片转换成功".into())
                );

                let label = if converted_count == 1 {
                    "单元格图片转为浮动图片".into()
                } else {
                    format!("批量将 {converted_count} 张单元格图片转为浮动图片")
                };

                let intent = ImageBatchIntent {
                    sheet: stamp.sheet,
                    label,
                    cell_writes,
                    added_cell_images: BTreeMap::new(),
                    retire_cell_image_ids: retire_ids,
                    pictures_after: None,
                    hydrated_before_pictures: None,
                    row_heights: Vec::new(),
                };

                crate::recalc_sched::drop_large_workbook_and_collect(snapshot);
                Ok(PreparedConvertCommit {
                    stamp,
                    direction: ConvertDirection::EmbeddedToFloating,
                    clear_source_cell: opts.clear_source_cell,
                    intent,
                    appended_pictures: new_pics,
                    converted_count,
                    single_collab_embed: None,
                    failed_items,
                })
            }
        }
    })
}

// ============================================================================
// Tool 3 Jobs: Export Preview & Atomic File Export
// ============================================================================

/// Spawn background export plan calculation (reads existing dir names & resolves cells).
pub(crate) fn spawn_export_preview_job(
    wb: &Workbook,
    finish_pending_calc: bool,
    active_sheet: usize,
    sel_rects: Vec<(u32, u32, u32, u32)>,
    opts: ExportOptions,
) -> BgJob<ExportPlan> {
    let snapshot = prepare_read_snapshot(wb, finish_pending_calc);
    BgJob::spawn("cellan-img-export-preview", move |ctl| {
        ensure!(!ctl.is_cancelled(), "已取消导出预览");
        let existing = if opts.avoid_existing_overwrite && !opts.output_dir.as_os_str().is_empty() {
            scan_existing_filenames_lower(&opts.output_dir)
        } else {
            HashSet::new()
        };
        let plan = plan_image_export(&snapshot, active_sheet, &sel_rects, &existing, &opts);
        crate::recalc_sched::drop_large_workbook_and_collect(snapshot);
        Ok(plan)
    })
}

#[derive(Clone, Debug)]
pub(crate) struct ExportReport {
    pub(crate) output_dir: PathBuf,
    pub(crate) exported_count: usize,
    pub(crate) skipped_count: usize,
    pub(crate) failed_items: Vec<(String, String)>,
    pub(crate) cancelled: bool,
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn is_already_exists_err(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::AlreadyExists
        || matches!(err.raw_os_error(), Some(80 | 183))
}

fn persist_noclobber(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        // The raw call has no long-path support of its own, unlike `std::fs`.
        let wide = |path: &Path| -> std::io::Result<Vec<u16>> {
            let full = std::path::absolute(path)?;
            let text: Vec<u16> = full.as_os_str().encode_wide().collect();
            let sep = u16::from(b'\\');
            let mut out: Vec<u16> = Vec::with_capacity(text.len() + 9);
            if text.starts_with(&[sep, sep, u16::from(b'?'), sep])
                || text.starts_with(&[sep, sep, u16::from(b'.'), sep])
            {
                out.extend_from_slice(&text);
            } else if text.starts_with(&[sep, sep]) {
                out.extend(r"\\?\UNC".encode_utf16());
                out.extend_from_slice(&text[1..]);
            } else {
                out.extend(r"\\?\".encode_utf16());
                out.extend_from_slice(&text);
            }
            out.push(0);
            Ok(out)
        };
        let (src_w, dst_w) = (wide(src)?, wide(dst)?);
        let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) != 0 };
        if ok {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(src, dst)?;
        let _ = std::fs::remove_file(src);
        Ok(())
    }
}

fn suffixed_export_path(dir: &Path, file_name: &str, idx: u32) -> PathBuf {
    let p = Path::new(file_name);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or(std::borrow::Cow::Borrowed(file_name));
    match p.extension().map(|e| e.to_string_lossy()) {
        Some(ext) if !ext.is_empty() => dir.join(format!("{stem}_{idx}.{ext}")),
        _ => dir.join(format!("{stem}_{idx}")),
    }
}

pub(super) fn atomic_write_bytes(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    avoid_existing_overwrite: bool,
    ctl: &WorkerControl,
) -> Result<PathBuf> {
    ensure!(!ctl.is_cancelled(), "已取消导出");
    let seq = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(
        ".cellan_img_export_{}_{seq}.tmp",
        std::process::id()
    ));
    let mut guard = TempFileGuard::new(tmp_path.clone());
    {
        let mut file = std::fs::File::create(&tmp_path)
            .with_context(|| format!("无法创建临时文件：{}", tmp_path.display()))?;
        for chunk in bytes.chunks(64 * 1024) {
            ensure!(!ctl.is_cancelled(), "已取消导出");
            file.write_all(chunk)
                .with_context(|| format!("写入文件失败：{file_name}"))?;
        }
        file.flush()?;
        file.sync_all()?;
    }
    ensure!(!ctl.is_cancelled(), "已取消导出");
    let final_path = dir.join(file_name);
    if !avoid_existing_overwrite {
        std::fs::rename(&tmp_path, &final_path)
            .with_context(|| format!("落盘重命名失败：{}", final_path.display()))?;
        guard.disarm();
        return Ok(final_path);
    }
    for idx in 0u32..=10_000 {
        ensure!(!ctl.is_cancelled(), "已取消导出");
        let candidate = if idx == 0 {
            final_path.clone()
        } else {
            suffixed_export_path(dir, file_name, idx)
        };
        match persist_noclobber(&tmp_path, &candidate) {
            Ok(()) => {
                guard.disarm();
                return Ok(candidate);
            }
            Err(err) if is_already_exists_err(&err) => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("落盘重命名失败：{}", candidate.display()));
            }
        }
    }
    bail!("落盘重命名失败：目标目录中「{file_name}」重名文件过多")
}

/// Spawn background atomic export of all items in `plan`.
///
/// Opens `MediaZipSource` ONCE, writes each image via temp-file -> flush -> rename so cancel
/// NEVER leaves half-written files or orphan temp files on disk.
pub(crate) fn spawn_export_run_job(
    wb: &Workbook,
    plan: ExportPlan,
    opts: ExportOptions,
) -> BgJob<ExportReport> {
    let snapshot = wb.clone();
    BgJob::spawn("cellan-img-export-run", move |ctl| {
        let dir = opts.output_dir.clone();
        ensure!(!dir.as_os_str().is_empty(), "请先选择导出文件夹");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("无法创建导出目录：{}", dir.display()))?;

        let total = plan.items.len();
        ctl.begin(total);
        let mut zip_source = snapshot.open_media_zip_source();
        let mut exported_count = 0usize;
        let mut skipped_count = 0usize;
        let mut failed_items = Vec::new();
        let mut cancelled = false;

        for item in &plan.items {
            if ctl.is_cancelled() {
                cancelled = true;
                break;
            }
            let raw_bytes: Option<Vec<u8>> = match &item.source {
                ExportImageSource::Embedded { image_id, .. } => snapshot
                    .cell_images
                    .get(image_id)
                    .map(|a| a.data.as_ref().clone()),
                ExportImageSource::Floating {
                    pic_index, part, ..
                } => {
                    let mem = snapshot
                        .sheets
                        .get(item.sheet)
                        .and_then(|sh| sh.pictures.get(*pic_index))
                        .and_then(|p| p.data.as_ref())
                        .map(|d| d.as_ref().clone());
                    mem.or_else(|| {
                        zip_source
                            .as_mut()
                            .and_then(|src| src.read_part(part, MAX_SINGLE_IMAGE_BYTES as usize))
                    })
                }
            };
            let Some(raw) = raw_bytes else {
                skipped_count += 1;
                failed_items.push((item.file_name.clone(), "图片原始数据缺失或尚未下载".into()));
                ctl.step();
                continue;
            };

            let encoded_res: Result<Vec<u8>> = match opts.format {
                ExportFormat::Original => Ok(raw),
                ExportFormat::Png => {
                    let orig_is_png = item.orig_ext.eq_ignore_ascii_case("png")
                        && raw.starts_with(b"\x89PNG\r\n\x1a\n");
                    if orig_is_png {
                        Ok(raw)
                    } else {
                        image::load_from_memory(&raw)
                            .context("解码原图失败")
                            .and_then(|img| encode_dynamic_image(&img, false, 90).map(|(b, _)| b))
                    }
                }
                ExportFormat::Jpeg => image::load_from_memory(&raw)
                    .context("解码原图失败")
                    .and_then(|img| {
                        encode_dynamic_image(&img, true, opts.jpeg_quality).map(|(b, _)| b)
                    }),
            };

            let out_bytes = match encoded_res {
                Ok(b) => b,
                Err(e) => {
                    failed_items.push((item.file_name.clone(), format!("{e:#}")));
                    ctl.step();
                    continue;
                }
            };

            match atomic_write_bytes(
                &dir,
                &item.file_name,
                &out_bytes,
                opts.avoid_existing_overwrite,
                ctl,
            ) {
                Ok(_) => exported_count += 1,
                Err(_) if ctl.is_cancelled() => {
                    cancelled = true;
                    break;
                }
                Err(e) => {
                    failed_items.push((item.file_name.clone(), format!("{e:#}")));
                }
            }
            ctl.step();
        }

        crate::recalc_sched::drop_large_workbook_and_collect(snapshot);
        Ok(ExportReport {
            output_dir: dir,
            exported_count,
            skipped_count,
            failed_items,
            cancelled,
        })
    })
}
