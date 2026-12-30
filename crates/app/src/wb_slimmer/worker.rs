//! 工作簿瘦身后台异步分析与图片压缩/去重工作线程（零 `SheetApp` 耦合）。
//!
//! 约束：
//! - 所有重计算（ZIP 读取、深度分析、图片解码/缩放/重新编码、SHA-256 去重）均在具名后台线程
//!   `cellan-wb-slim-scan` / `cellan-wb-slim-apply` 中执行，绝不阻塞 UI 主线程；
//! - `Drop` 自动置位原子取消标志，切标签/关闭弹窗立即中止剩余图片压缩并释放克隆快照堆内存；
//! - 严格保留含透明像素 PNG 的 Alpha 通道，仅当重新编码后字节严格小于原图时才替换。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ExtendedColorType, GenericImageView, ImageEncoder};
use sheetcore::picture_origin;
use sheetcore::pic::MediaDigest;
use sheetcore::workbook_slim::{
    analyze_workbook_with_disk, build_slim_intent, is_compressible_image_ext,
    CompressedMediaResult, ImageQualityPreset, MediaRefKind, SlimAnalysis, SlimOptions,
    WorkbookSlimIntent,
};
use sheetcore::Workbook;

/// 后台任务轮询重绘间隔。
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(60);

/// 单张媒体部件解码安全上限（64 MiB），防止恶意超大图 OOM。
const MAX_SLIM_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// 后台图片压缩/处理进度与原子取消令牌。
pub(crate) struct SlimJobProgress {
    done: AtomicUsize,
    total: AtomicUsize,
    cancel: AtomicBool,
}

impl SlimJobProgress {
    pub(crate) fn new(total: usize) -> Self {
        Self {
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(total),
            cancel: AtomicBool::new(false),
        }
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn fraction(&self) -> f32 {
        let (done, total) = self.counts();
        if total == 0 {
            1.0
        } else {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        }
    }

    pub(crate) fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// 异步深度诊断扫描句柄（`Drop` 自动置位取消）。
pub(crate) struct SlimScanHandle {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<SlimAnalysis, String>>,
}

impl SlimScanHandle {
    pub(crate) fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(crate) fn poll(&self) -> Option<Result<SlimAnalysis, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("工作簿扫描线程意外中止".into())),
        }
    }
}

impl Drop for SlimScanHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// 后台图片处理与事务意图构建产物。
#[derive(Clone, Debug)]
pub(crate) struct SlimApplyPlan {
    pub(crate) intent: WorkbookSlimIntent,
    pub(crate) before_bytes_ref: u64,
    pub(crate) before_is_exact_disk: bool,
    pub(crate) images_skipped_not_smaller: usize,
}

/// 异步瘦身准备（图片压缩/去重 + 构建事务意图）句柄（`Drop` 自动置位取消）。
pub(crate) struct SlimApplyHandle {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) progress: Arc<SlimJobProgress>,
    rx: Receiver<Result<SlimApplyPlan, String>>,
}

impl SlimApplyHandle {
    pub(crate) fn request_cancel(&self) {
        self.progress.request_cancel();
    }

    pub(crate) fn poll(&self) -> Option<Result<SlimApplyPlan, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("工作簿瘦身处理线程意外中止".into())),
        }
    }
}

impl Drop for SlimApplyHandle {
    fn drop(&mut self) {
        self.progress.request_cancel();
    }
}

/// 压缩单张位图图片字节。
///
/// 安全规则：
/// - 跳过 GIF/SVG/EMF/WMF 等不可安全位图压缩格式；
/// - 解码后先按 EXIF Orientation 旋正像素，避免重新编码剥离 EXIF 后照片倒转或宽高颠倒；
/// - 检测真实像素 Alpha 通道：含透明/半透明像素时强制保留 PNG (`CompressionType::Best`)，
///   全不透明图片转为指定质量 JPEG（`50..=95`）；
/// - 仅在最长边超出 `max_dim` 时按比例 Lanczos3 缩放到 `max_dim`；
/// - 仅当编码结果非空且严格小于原始字节数时返回 `Some((bytes, ext, w, h))`，绝不反向变大。
pub(crate) fn compress_single_image_bytes(
    orig: &[u8],
    orig_ext: &str,
    max_dim: u32,
    jpeg_quality: u8,
) -> Option<(Vec<u8>, String, u32, u32)> {
    use image::ImageDecoder as _;
    use image::metadata::Orientation;

    if orig.is_empty() || !is_compressible_image_ext(orig_ext, Some(orig)) {
        return None;
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(orig))
        .with_guessed_format()
        .ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    if orientation != Orientation::NoTransforms {
        img.apply_orientation(orientation);
    }
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }

    let has_real_alpha = img.color().has_alpha()
        && img.to_rgba8().pixels().any(|px| px[3] < 255);

    let max_edge = w.max(h);
    let (resized, nw, nh) = if max_dim > 0 && max_edge > max_dim {
        let scale = max_dim as f64 / max_edge as f64;
        let target_w = ((w as f64 * scale).round() as u32).max(1);
        let target_h = ((h as f64 * scale).round() as u32).max(1);
        (
            img.resize_exact(target_w, target_h, image::imageops::FilterType::Lanczos3),
            target_w,
            target_h,
        )
    } else {
        (img, w, h)
    };

    let mut encoded = Vec::new();
    let new_ext = if has_real_alpha {
        let rgba = resized.to_rgba8();
        let encoder = PngEncoder::new_with_quality(
            &mut encoded,
            CompressionType::Best,
            PngFilterType::Adaptive,
        );
        encoder
            .write_image(rgba.as_raw(), nw, nh, ExtendedColorType::Rgba8)
            .ok()?;
        "png".to_owned()
    } else {
        let rgb = resized.to_rgb8();
        let encoder = JpegEncoder::new_with_quality(&mut encoded, jpeg_quality.clamp(50, 95));
        encoder
            .write_image(rgb.as_raw(), nw, nh, ExtendedColorType::Rgb8)
            .ok()?;
        "jpg".to_owned()
    };

    if encoded.is_empty() || encoded.len() >= orig.len() {
        return None;
    }
    Some((encoded, new_ext, nw, nh))
}

/// [`compress_single_image_bytes`] for a cell picture, which may carry the floating picture it was
/// made from. Both are made smaller, so that it can still float again with its settings.
pub(crate) fn compress_cell_image_bytes(
    file: &[u8],
    ext: &str,
    max_dim: u32,
    jpeg_quality: u8,
    size: Option<(u32, u32)>,
) -> Option<(Vec<u8>, String, u32, u32)> {
    let Some(kept) = picture_origin::read(file) else {
        return compress_single_image_bytes(file, ext, max_dim, jpeg_quality);
    };
    let compress = |bytes: &[u8], ext: &str| {
        compress_single_image_bytes(bytes, ext, max_dim, jpeg_quality)
            .map_or_else(|| (bytes.to_vec(), ext.to_owned()), |(bytes, ext, ..)| (bytes, ext))
    };
    let (shown, shown_ext) = compress(&picture_origin::strip(file), ext);
    let original = kept.ext.map(|ext| compress(&kept.bytes, &ext));
    let original = original.as_ref().map(|(bytes, ext)| {
        (bytes.as_slice(), if ext == "jpg" { "jpeg" } else { ext.as_str() })
    });
    let out = picture_origin::attach(&shown, &kept.origin, original)?;
    // The size to show it with, which can have other proportions than the pixels.
    let (w, h) = size?;
    (out.len() < file.len()).then_some((out, shown_ext, w, h))
}

/// 启动后台工作簿瘦身深度扫描线程。
pub(crate) fn spawn_scan_job(
    doc_uid: u64,
    wb_epoch: u64,
    book: Workbook,
    wake: egui::Context,
) -> SlimScanHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    let (tx, rx) = mpsc::channel();

    crate::bg_gate::spawn_named("cellan-wb-slim-scan", move || {
        let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
        let res = if cancel_bg.load(Ordering::Relaxed) {
            Err("已取消扫描".into())
        } else {
            let analysis = analyze_workbook_with_disk(&book);
            if cancel_bg.load(Ordering::Relaxed) {
                Err("已取消扫描".into())
            } else {
                Ok(analysis)
            }
        };
        crate::recalc_sched::drop_large_workbook_and_collect(book);
        let _ = tx.send(res);
        wake.request_repaint();
    });

    SlimScanHandle {
        doc_uid,
        wb_epoch,
        cancel,
        rx,
    }
}

struct StagedMediaEntry {
    kind: MediaRefKind,
    orig_bytes: Arc<Vec<u8>>,
    orig_storage_key: String,
    orig_part: Option<String>,
    new_bytes: Arc<Vec<u8>>,
    new_ext: String,
    new_width: Option<u32>,
    new_height: Option<u32>,
    was_compressed: bool,
    was_deduplicated: bool,
    final_digest: MediaDigest,
}

/// 同步构建瘦身执行计划（供后台线程和单元测试共用）。
pub(crate) fn build_apply_plan_sync(
    book: &Workbook,
    analysis: &SlimAnalysis,
    opts: &SlimOptions,
    progress: Option<&SlimJobProgress>,
    wake: Option<&egui::Context>,
) -> Result<SlimApplyPlan, String> {
    let check_cancelled = || -> Result<(), String> {
        if progress.is_some_and(SlimJobProgress::is_cancelled) {
            Err("已取消瘦身处理".into())
        } else {
            Ok(())
        }
    };

    check_cancelled()?;

    let mut media_results: Vec<CompressedMediaResult> = Vec::new();
    let mut images_skipped_not_smaller = 0usize;

    let want_compress =
        opts.compress_images && opts.image_preset != ImageQualityPreset::DedupOnly;
    let want_media_pass = want_compress || opts.dedup_media;

    if want_media_pass && !analysis.media_items.is_empty() {
        let orphan_set: HashSet<&str> = if opts.clean_orphan_cell_images {
            analysis
                .orphan_cell_image_ids
                .iter()
                .map(String::as_str)
                .collect()
        } else {
            HashSet::new()
        };

        let mut zip_src = book.open_media_zip_source();
        let max_dim = opts.image_preset.max_dim().unwrap_or(0);
        let jpeg_q = opts.jpeg_quality.clamp(50, 95);

        // 按原始 SHA-256 缓存压缩结果，多份重复大图仅解码/编码一次
        let mut compress_cache: HashMap<
            MediaDigest,
            Option<(Arc<Vec<u8>>, String, u32, u32)>,
        > = HashMap::new();
        let mut staged: Vec<StagedMediaEntry> = Vec::new();

        for item in &analysis.media_items {
            check_cancelled()?;

            if item.protected {
                if let Some(p) = progress {
                    p.done.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            if matches!(&item.kind, MediaRefKind::CellImage { id } if orphan_set.contains(id.as_str()))
            {
                if let Some(p) = progress {
                    p.done.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }

            let (orig_bytes, orig_storage_key, orig_part, orig_ext, orig_dims) = match &item.kind {
                MediaRefKind::Floating { sheet, pic_idx } => {
                    let Some(sh) = book.sheets.get(*sheet) else {
                        continue;
                    };
                    let Some(pic) = sh.pictures.get(*pic_idx) else {
                        continue;
                    };
                    let bytes_opt = if let Some(data) = pic.data.as_ref() {
                        Some(Arc::clone(data))
                    } else if !pic.part.is_empty() {
                        zip_src
                            .as_mut()
                            .and_then(|src| src.read_part(&pic.part, MAX_SLIM_IMAGE_BYTES))
                            .map(Arc::new)
                    } else {
                        None
                    };
                    let Some(bytes) = bytes_opt else {
                        if let Some(p) = progress {
                            p.done.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    };
                    let key = if !pic.part.is_empty() {
                        format!("part:{}", pic.part)
                    } else {
                        format!("flt:{sheet}:{pic_idx}")
                    };
                    let ext = if pic.ext.is_empty() {
                        item.ext.clone()
                    } else {
                        pic.ext.to_ascii_lowercase()
                    };
                    (bytes, key, Some(pic.part.clone()), ext, item.pixel_size)
                }
                MediaRefKind::CellImage { id } => {
                    let Some(asset) = book.cell_images.get(id) else {
                        continue;
                    };
                    let ext = if asset.ext.is_empty() {
                        item.ext.clone()
                    } else {
                        asset.ext.to_ascii_lowercase()
                    };
                    let dims = if asset.width > 0 && asset.height > 0 {
                        Some((asset.width, asset.height))
                    } else {
                        item.pixel_size
                    };
                    (
                        Arc::clone(&asset.data),
                        format!("ci:{id}"),
                        None,
                        ext,
                        dims,
                    )
                }
            };

            let orig_digest = MediaDigest::of_arc(&orig_bytes);
            let mut new_bytes = Arc::clone(&orig_bytes);
            let mut new_ext = orig_ext.clone();
            let mut new_width = orig_dims.map(|(w, _)| w);
            let mut new_height = orig_dims.map(|(_, h)| h);
            let mut was_compressed = false;

            if want_compress && item.compression_candidate() {
                let cached = compress_cache.entry(orig_digest).or_insert_with(|| {
                    let compressed = match &item.kind {
                        MediaRefKind::CellImage { .. } => compress_cell_image_bytes(
                            &orig_bytes, &orig_ext, max_dim, jpeg_q, orig_dims,
                        ),
                        MediaRefKind::Floating { .. } => {
                            compress_single_image_bytes(&orig_bytes, &orig_ext, max_dim, jpeg_q)
                        }
                    };
                    compressed.map(|(b, e, w, h)| (Arc::new(b), e, w, h))
                });
                if let Some((cb, ce, cw, ch)) = cached {
                    new_bytes = Arc::clone(cb);
                    new_ext = ce.clone();
                    new_width = Some(*cw);
                    new_height = Some(*ch);
                    was_compressed = true;
                } else if orig_bytes.len() >= 8 * 1024 {
                    images_skipped_not_smaller += 1;
                }
            }

            let final_digest = MediaDigest::of_arc(&new_bytes);
            staged.push(StagedMediaEntry {
                kind: item.kind.clone(),
                orig_bytes,
                orig_storage_key,
                orig_part,
                new_bytes,
                new_ext,
                new_width,
                new_height,
                was_compressed,
                was_deduplicated: false,
                final_digest,
            });

            if let Some(p) = progress {
                p.done.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        }

        // SHA-256 重复媒体合并去重：同哈希项统一共享单份 `Arc<Vec<u8>>` 与规范媒体部件
        if opts.dedup_media {
            let mut groups: HashMap<MediaDigest, Vec<usize>> = HashMap::new();
            for (idx, entry) in staged.iter().enumerate() {
                groups.entry(entry.final_digest).or_default().push(idx);
            }
            for indices in groups.into_values() {
                if indices.len() < 2 {
                    continue;
                }
                let mut distinct_storage: HashSet<String> = HashSet::new();
                for &idx in &indices {
                    distinct_storage.insert(staged[idx].orig_storage_key.clone());
                }
                if distinct_storage.len() < 2 {
                    continue;
                }

                let first = indices[0];
                let canon_bytes = Arc::clone(&staged[first].new_bytes);
                let canon_ext = staged[first].new_ext.clone();
                let canon_float_part =
                    sheetcore::pic_write::memory_part(&canon_bytes, &canon_ext);

                // 判断浮动图组内是否存在多个不同 part（需统一改写到同一 `canon_float_part`）
                let mut floating_parts: HashSet<&str> = HashSet::new();
                let mut ci_count = 0usize;
                for &idx in &indices {
                    match &staged[idx].kind {
                        MediaRefKind::Floating { .. } => {
                            if let Some(p) = staged[idx].orig_part.as_deref() {
                                floating_parts.insert(p);
                            }
                        }
                        MediaRefKind::CellImage { .. } => {
                            ci_count += 1;
                        }
                    }
                }
                let need_unify_floating = floating_parts.len() > 1;
                let need_unify_ci = ci_count > 1;

                for (pos, &idx) in indices.iter().enumerate() {
                    let entry = &mut staged[idx];
                    entry.new_bytes = Arc::clone(&canon_bytes);
                    entry.new_ext = canon_ext.clone();
                    match &entry.kind {
                        MediaRefKind::Floating { .. } => {
                            if need_unify_floating
                                && entry.orig_part.as_deref() != Some(canon_float_part.as_str())
                            {
                                entry.was_deduplicated = true;
                            }
                        }
                        MediaRefKind::CellImage { .. } => {
                            if need_unify_ci && pos > 0 {
                                entry.was_deduplicated = true;
                            }
                        }
                    }
                }
            }
        }

        for entry in staged {
            if entry.was_compressed || entry.was_deduplicated {
                media_results.push(CompressedMediaResult {
                    kind: entry.kind,
                    original_bytes: entry.orig_bytes,
                    new_bytes: entry.new_bytes,
                    new_ext: entry.new_ext,
                    new_width: entry.new_width,
                    new_height: entry.new_height,
                    was_compressed: entry.was_compressed,
                    was_deduplicated: entry.was_deduplicated,
                });
            }
        }
    }

    check_cancelled()?;

    let intent = build_slim_intent(book, analysis, opts, &media_results);
    let est = analysis.estimate_savings(opts);

    Ok(SlimApplyPlan {
        intent,
        before_bytes_ref: est.before_bytes,
        before_is_exact_disk: est.before_is_exact_disk,
        images_skipped_not_smaller,
    })
}

/// 启动后台瘦身图片压缩/去重与事务意图构建线程。
pub(crate) fn spawn_apply_job(
    doc_uid: u64,
    wb_epoch: u64,
    book: Workbook,
    analysis: SlimAnalysis,
    opts: SlimOptions,
    wake: egui::Context,
) -> SlimApplyHandle {
    let total = analysis.media_items.len();
    let progress = Arc::new(SlimJobProgress::new(total));
    let progress_bg = Arc::clone(&progress);
    let (tx, rx) = mpsc::channel();

    crate::bg_gate::spawn_named("cellan-wb-slim-apply", move || {
        let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
        let res = build_apply_plan_sync(&book, &analysis, &opts, Some(&progress_bg), Some(&wake));
        crate::recalc_sched::drop_large_workbook_and_collect(book);
        let _ = tx.send(res);
        wake.request_repaint();
    });

    SlimApplyHandle {
        doc_uid,
        wb_epoch,
        progress,
        rx,
    }
}

#[cfg(test)]
pub(super) fn staged_slim_job_for_test(
    doc_uid: u64,
    wb_epoch: u64,
) -> (mpsc::Sender<Result<SlimApplyPlan, String>>, SlimApplyHandle) {
    let (tx, rx) = mpsc::channel();
    (
        tx,
        SlimApplyHandle {
            doc_uid,
            wb_epoch,
            progress: Arc::new(SlimJobProgress::new(1)),
            rx,
        },
    )
}


#[cfg(test)]
mod m5p2c_q;
