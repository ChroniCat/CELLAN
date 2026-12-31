//! 「多模态 AI 图片转表格」弹窗：剪贴板截图 / 本地图片 / PDF 扫描页交接 →
//! 多模态视觉模型流式识别 → 弹窗内可编辑预览网格 → 单步原子写入工作簿。
//!
//! 架构约束：
//! - 不直接引用 `SheetApp` 或修改活动工作簿，只读取 `SplitView` 与 `AiConfig` 快照；
//! - 图片缩放编码与多模态 HTTP/SSE 请求全部在后台线程完成，复用 `ai_runtime::provider::complete_single_turn_with_token`；
//! - 关闭弹窗或切换文档时自动取消后台请求并释放缩略图 GPU 纹理；
//! - 全部控件严格复用 `ui_kit`，外层自适应滚动区保证 `1092x614` 与 `853x480` 底部按钮完整可见。

use super::split::{POLL, SplitView};
use crate::ai_agent::AiConfig;
use crate::ai_runtime::protocol::{ImageAttachment, ModelProviderConfig};
use crate::ai_runtime::provider::{
    ProviderError, complete_single_turn_with_token, is_vision_unsupported_error,
    validate_provider_endpoint,
};
use crate::ai_runtime::traits::CancelToken;
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader, RgbImage, RgbaImage};
use sheetcore::model::{Sheet, Workbook, cell_name, col_label};
use sheetcore::sheet_split;
use sheetcore::style::StyleTable;
use sheetcore::vision_table::{
    self, ParseSource, VisionBuildOptions, VisionPastePlan, VisionTable,
};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

/// Raw source image file cap (32 MiB) to prevent memory spikes from corrupt/oversized files.
pub(crate) const MAX_SOURCE_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum pixel count allowed when decoding an image (80 MP).
const MAX_SOURCE_PIXELS: u64 = 80_000_000;
/// Maximum long edge sent to vision models so fine table text stays crisp while payloads stay fast.
pub(crate) const MAX_LONG_EDGE_PX: u32 = 2048;
/// Maximum long edge for the in-dialog thumbnail preview texture.
const THUMB_MAX_EDGE_PX: u32 = 420;
/// Prefer PNG up to 1.5 MiB for sharp table edges; switch to high-quality JPEG above this threshold.
const PNG_PREFERRED_MAX_BYTES: usize = 1_536 * 1024;
/// Upper bound for encoded image bytes before secondary JPEG compression.
const MAX_ENCODED_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Interactive preview grid row/column display caps to keep UI rendering smooth (M8).
const MAX_PREVIEW_EDIT_ROWS: usize = 80;
const MAX_PREVIEW_EDIT_COLS: usize = 24;

/// Supported local image extensions for `crate::native_dialog::FileDialog`.
pub(crate) const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "bmp", "webp", "tif", "tiff",
];

/// Prepared multimodal image + lightweight thumbnail ready for preview & wire upload.
#[derive(Clone, Debug)]
pub(crate) struct PreparedImage {
    pub label: String,
    pub original_size: (u32, u32),
    pub prepared_size: (u32, u32),
    pub prepared_bytes: usize,
    pub attachment: ImageAttachment,
    pub thumb_size: [usize; 2],
    pub thumb_rgba: Vec<u8>,
}

/// Output destination for the recognized table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ImageTableTarget {
    #[default]
    CurrentSelection,
    NewSheet,
    NewWorkbook,
}

/// Prepared commit payload handed back to the host for atomic single-undo execution.
pub(super) enum ImageTableOutput {
    Paste {
        sheet_identity: u64,
        plan: VisionPastePlan,
        summary: String,
    },
    Sheet {
        sheets: Vec<Sheet>,
        styles: StyleTable,
        images: sheetcore::cell_images::Assets,
        summary: String,
    },
    Workbook {
        book: Box<Workbook>,
        summary: String,
    },
}

/// Events emitted by [`ImageTablePanel::show`] to the host (`wps_data_tools.rs`).
pub(super) enum ImageTableEvent {
    None,
    Close,
    PickImageFile,
    OpenAiSettings,
    Commit(ImageTableOutput),
}

// ============================================================================
// Image Preparation (Decode, Flatten Alpha, Downscale <= 2048px, Encode, Thumb)
// ============================================================================

/// Decodes raw image file bytes (PNG/JPEG/BMP/WebP/TIFF), downscales cleanly to at most
/// 2048 px on the long edge, encodes an optimal PNG/JPEG base64 [`ImageAttachment`], and
/// builds a compact RGBA thumbnail for UI display.
pub(crate) fn prepare_image_bytes(
    raw_bytes: &[u8],
    label: impl Into<String>,
) -> Result<PreparedImage, String> {
    prepare_image_bytes_cancellable(raw_bytes, label, &CancelToken::new())
}

/// Cancellable variant of [`prepare_image_bytes`] for background worker threads.
pub(crate) fn prepare_image_bytes_cancellable(
    raw_bytes: &[u8],
    label: impl Into<String>,
    cancel: &CancelToken,
) -> Result<PreparedImage, String> {
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    if raw_bytes.is_empty() {
        return Err(pick("图片内容为空", "Image data is empty").to_owned());
    }
    if raw_bytes.len() > MAX_SOURCE_IMAGE_BYTES {
        return Err(pick(
            "图片文件超过 32 MB 上限，请先裁剪或压缩后再导入",
            "Image file exceeds the 32 MB limit; please crop or compress it first",
        )
        .to_owned());
    }
    let reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|e| format!("{}{e}", pick("无法读取图片格式：", "Cannot read image format: ")))?;
    let format = reader.format();
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("{}{e}", pick("无法解析图片尺寸：", "Cannot inspect image dimensions: ")))?;
    validate_dimensions(w, h)?;
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }

    let decoded = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|e| format!("{}{e}", pick("无法读取图片：", "Cannot read image: ")))?
        .decode()
        .map_err(|e| format!("{}{e}", pick("图片解码失败：", "Failed to decode image: ")))?;

    prepare_dynamic_image_cancellable(
        decoded,
        (w, h),
        format == Some(ImageFormat::Jpeg),
        label.into(),
        cancel,
    )
}

/// Reads and prepares an image file on a background thread with cancellation checks.
pub(crate) fn load_image_file_cancellable(
    path: &Path,
    cancel: &CancelToken,
) -> Result<PreparedImage, String> {
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    let label = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("image")
        .to_owned();
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_SOURCE_IMAGE_BYTES as u64 => {
            return Err(pick(
                "图片文件超过 32 MB 上限，请先裁剪或压缩后再导入",
                "Image file exceeds the 32 MB limit; please crop or compress it first",
            )
            .to_owned());
        }
        Err(e) => {
            return Err(format!(
                "{}{e}",
                pick("无法读取图片文件：", "Cannot read image file: ")
            ));
        }
        Ok(_) => {}
    }
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    let bytes = std::fs::read(path).map_err(|e| {
        format!(
            "{}{e}",
            pick("读取图片文件失败：", "Failed to read image file: ")
        )
    })?;
    prepare_image_bytes_cancellable(&bytes, label, cancel)
}

/// Converts raw RGBA pixels (e.g. from `arboard::Clipboard::get_image()`) into a [`PreparedImage`].
pub(crate) fn prepare_rgba_image(
    width: u32,
    height: u32,
    rgba: &[u8],
    label: impl Into<String>,
) -> Result<PreparedImage, String> {
    prepare_rgba_image_cancellable(width, height, rgba, label, &CancelToken::new())
}

fn prepare_rgba_image_cancellable(
    width: u32,
    height: u32,
    rgba: &[u8],
    label: impl Into<String>,
    cancel: &CancelToken,
) -> Result<PreparedImage, String> {
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    validate_dimensions(width, height)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| pick("图片尺寸溢出", "Image dimensions overflow").to_owned())?;
    if rgba.len() != expected {
        return Err(pick("剪贴板图像像素数据不完整", "Clipboard image buffer is incomplete").to_owned());
    }
    let img = RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| pick("无法构造图像缓冲区", "Cannot build image buffer").to_owned())?;
    prepare_dynamic_image_cancellable(
        DynamicImage::ImageRgba8(img),
        (width, height),
        false,
        label.into(),
        cancel,
    )
}

/// Reads an image from the system clipboard (`arboard::Clipboard::get_image()`).
#[allow(dead_code)]
pub(crate) fn load_clipboard_image() -> Result<PreparedImage, String> {
    load_clipboard_image_cancellable(&CancelToken::new())
}

/// Cancellable variant of [`load_clipboard_image`] for background worker threads.
pub(crate) fn load_clipboard_image_cancellable(cancel: &CancelToken) -> Result<PreparedImage, String> {
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    #[cfg(test)]
    {
        Err(pick(
            "当前测试环境未访问系统剪贴板，请直接传入测试图片",
            "System clipboard is not accessed in headless tests",
        )
        .to_owned())
    }
    #[cfg(not(test))]
    {
        let _wait = crate::slow_frame::Wait::Clipboard.begin();
        let mut cb = arboard::Clipboard::new().map_err(|e| {
            format!(
                "{}{e}",
                pick("无法访问系统剪贴板：", "Cannot access system clipboard: ")
            )
        })?;
        let img = cb.get_image().map_err(|_| {
            pick(
                "剪贴板中没有图片；请先截图（如 Win+Shift+S）或复制图片后再粘贴",
                "No image found in clipboard; capture a screenshot or copy an image first",
            )
            .to_owned()
        })?;
        let w = u32::try_from(img.width)
            .map_err(|_| pick("剪贴板图片宽度超出范围", "Clipboard image width overflow").to_owned())?;
        let h = u32::try_from(img.height)
            .map_err(|_| pick("剪贴板图片高度超出范围", "Clipboard image height overflow").to_owned())?;
        prepare_rgba_image_cancellable(
            w,
            h,
            img.bytes.as_ref(),
            pick("剪贴板截图", "Clipboard Screenshot"),
            cancel,
        )
    }
}

fn validate_dimensions(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err(pick("图片尺寸无效（宽或高为 0）", "Invalid image dimensions (0 px)").to_owned());
    }
    if w > 24_000 || h > 24_000 || u64::from(w) * u64::from(h) > MAX_SOURCE_PIXELS {
        return Err(pick(
            "图片分辨率过高（超过 8000 万像素），请先缩小后再导入",
            "Image resolution exceeds 80 MP; please resize it before importing",
        )
        .to_owned());
    }
    Ok(())
}

fn flatten_on_white(img: &DynamicImage) -> RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        if a == 255 {
            out.put_pixel(x, y, image::Rgb([r, g, b]));
        } else {
            let alpha = u16::from(a);
            let inv = 255u16 - alpha;
            let blend = |c: u8| ((u16::from(c) * alpha + 255u16 * inv + 127u16) / 255u16) as u8;
            out.put_pixel(x, y, image::Rgb([blend(r), blend(g), blend(b)]));
        }
    }
    out
}

fn encode_jpeg(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let enc = JpegEncoder::new_with_quality(&mut out, quality);
    image::ImageEncoder::write_image(
        enc,
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("{}{e}", pick("JPEG 编码失败：", "JPEG encoding failed: ")))?;
    Ok(out)
}

fn prepare_dynamic_image_cancellable(
    decoded: DynamicImage,
    original_size: (u32, u32),
    prefer_jpeg: bool,
    label: String,
    cancel: &CancelToken,
) -> Result<PreparedImage, String> {
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    let (w, h) = decoded.dimensions();
    let long_edge = w.max(h);
    let resized = if long_edge > MAX_LONG_EDGE_PX {
        let scale = f64::from(MAX_LONG_EDGE_PX) / f64::from(long_edge);
        let nw = ((f64::from(w) * scale).round() as u32).max(1);
        let nh = ((f64::from(h) * scale).round() as u32).max(1);
        decoded.resize_exact(nw, nh, FilterType::Lanczos3)
    } else {
        decoded
    };
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    let prepared_size = resized.dimensions();

    // Build compact thumbnail RGBA for UI preview.
    let thumb_img = if prepared_size.0.max(prepared_size.1) > THUMB_MAX_EDGE_PX {
        resized.thumbnail(THUMB_MAX_EDGE_PX, THUMB_MAX_EDGE_PX)
    } else {
        resized.clone()
    };
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    let thumb_rgba_img = thumb_img.to_rgba8();
    let thumb_size = [thumb_rgba_img.width() as usize, thumb_rgba_img.height() as usize];
    let thumb_rgba = thumb_rgba_img.into_raw();

    // Encode crisp PNG for screenshots/tables when compact; fall back to high-quality JPEG
    // for large photos or scans to keep multimodal upload payloads fast and well-bounded.
    let rgb = flatten_on_white(&resized);
    if cancel.is_cancelled() {
        return Err(pick("已取消图片处理", "Image preparation cancelled").to_owned());
    }
    let (mime_type, encoded) = if prefer_jpeg {
        let mut jpg = encode_jpeg(&rgb, 88)?;
        if jpg.len() > MAX_ENCODED_IMAGE_BYTES {
            jpg = encode_jpeg(&rgb, 75)?;
        }
        ("image/jpeg".to_owned(), jpg)
    } else {
        let mut png = Vec::new();
        DynamicImage::ImageRgb8(rgb.clone())
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .map_err(|e| format!("{}{e}", pick("PNG 编码失败：", "PNG encoding failed: ")))?;
        if png.len() <= PNG_PREFERRED_MAX_BYTES {
            ("image/png".to_owned(), png)
        } else {
            let mut jpg = encode_jpeg(&rgb, 88)?;
            if jpg.len() > MAX_ENCODED_IMAGE_BYTES {
                jpg = encode_jpeg(&rgb, 75)?;
            }
            if jpg.len() < png.len() {
                ("image/jpeg".to_owned(), jpg)
            } else {
                ("image/png".to_owned(), png)
            }
        }
    };

    if encoded.len() > MAX_ENCODED_IMAGE_BYTES * 2 {
        return Err(pick(
            "压缩后的图片仍过大，请裁剪表格区域后重试",
            "Compressed image is still too large; please crop the table area and retry",
        )
        .to_owned());
    }

    let prepared_bytes = encoded.len();
    let attachment = ImageAttachment {
        mime_type,
        base64_data: vision_table::encode_base64(&encoded),
        label: label.clone(),
    };

    Ok(PreparedImage {
        label,
        original_size,
        prepared_size,
        prepared_bytes,
        attachment,
        thumb_size,
        thumb_rgba,
    })
}

// ============================================================================
// Background Streaming Recognition Job
// ============================================================================

#[derive(Default)]
struct VisionStreamProgress {
    chars_received: usize,
    tail_preview: String,
}

struct VisionJobError {
    message: String,
    vision_unsupported: bool,
}

struct VisionJob {
    cancel: CancelToken,
    rx: mpsc::Receiver<Result<VisionTable, VisionJobError>>,
    progress: Arc<Mutex<VisionStreamProgress>>,
    started: Instant,
}

impl Drop for VisionJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl VisionJob {
    fn spawn(
        cfg: ModelProviderConfig,
        attachment: ImageAttachment,
        user_hint: String,
        keep_merges: bool,
    ) -> Self {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let progress = Arc::new(Mutex::new(VisionStreamProgress::default()));
        let worker_progress = Arc::clone(&progress);
        let (tx, rx) = mpsc::channel();

        crate::bg_gate::spawn_named("cellan-vision-table-ocr", move || {
            let sys = vision_table::system_prompt(keep_merges);
            let user = vision_table::user_prompt(&user_hint, keep_merges);
            let res = complete_single_turn_with_token(
                &cfg,
                &sys,
                &user,
                std::slice::from_ref(&attachment),
                worker_cancel,
                |delta| {
                    if let Ok(mut guard) = worker_progress.lock() {
                        guard.chars_received =
                            guard.chars_received.saturating_add(delta.chars().count());
                        guard.tail_preview.push_str(delta);
                        let char_count = guard.tail_preview.chars().count();
                        if char_count > 120 {
                            let drop_n = char_count - 120;
                            if let Some((byte_idx, _)) =
                                guard.tail_preview.char_indices().nth(drop_n)
                            {
                                guard.tail_preview.drain(..byte_idx);
                            }
                        }
                    }
                },
            );
            let outcome = match res {
                Ok(raw) => vision_table::parse_vision_table(&raw).map(|mut table| {table.resolve_recognized_merges(); table}).map_err(|e| VisionJobError {
                    message: format!("{e:#}"),
                    vision_unsupported: false,
                }),
                Err(ProviderError::Cancelled) => Err(VisionJobError {
                    message: "已取消识别".to_owned(),
                    vision_unsupported: false,
                }),
                Err(err) => {
                    let unsupported = is_vision_unsupported_error(&err);
                    let message = if unsupported {
                        format!(
                            "当前所选模型不支持图片识别（多模态视觉）。请在「视觉模型名」中填写支持视觉的模型（如 qwen2.5vl、gpt-4o、gemini-2.5-flash），或在「AI 设置」中切换支持视觉的模型服务。\n{}",
                            err.message()
                        )
                    } else {
                        err.message().to_owned()
                    };
                    Err(VisionJobError {
                        message,
                        vision_unsupported: unsupported,
                    })
                }
            };
            let _ = tx.send(outcome);
        });

        Self {
            cancel,
            rx,
            progress,
            started: Instant::now(),
        }
    }

    fn cancel(&self) {
        self.cancel.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn progress_snapshot(&self) -> (usize, String) {
        self.progress
            .lock()
            .map(|g| (g.chars_received, g.tail_preview.clone()))
            .unwrap_or_default()
    }

    fn poll(&self) -> Option<Result<VisionTable, VisionJobError>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(VisionJobError {
                message: "识别后台任务意外中断".to_owned(),
                vision_unsupported: false,
            })),
        }
    }
}

// ============================================================================
// Background Image Preparation Job (File / Clipboard / Bytes off UI thread)
// ============================================================================

struct ImagePrepareJob {
    cancel: CancelToken,
    rx: mpsc::Receiver<Result<PreparedImage, String>>,
    label: String,
}

impl Drop for ImagePrepareJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl ImagePrepareJob {
    fn spawn_file(path: PathBuf, label: String) -> Self {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        crate::bg_gate::spawn_named("cellan-vision-img-prep", move || {
            let res = load_image_file_cancellable(&path, &worker_cancel);
            let _ = tx.send(res);
        });
        Self { cancel, rx, label }
    }

    fn spawn_bytes(bytes: Vec<u8>, label: String) -> Self {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let worker_label = label.clone();
        let (tx, rx) = mpsc::channel();
        crate::bg_gate::spawn_named("cellan-vision-bytes-prep", move || {
            let res = prepare_image_bytes_cancellable(&bytes, worker_label, &worker_cancel);
            let _ = tx.send(res);
        });
        Self { cancel, rx, label }
    }

    fn spawn_clipboard() -> Self {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let label = pick("剪贴板截图", "Clipboard Screenshot").to_owned();
        crate::bg_gate::spawn_named("cellan-vision-clip-prep", move || {
            let res = load_clipboard_image_cancellable(&worker_cancel);
            let _ = tx.send(res);
        });
        Self { cancel, rx, label }
    }

    fn cancel(&self) {
        self.cancel.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn poll(&self) -> Option<Result<PreparedImage, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(
                pick("图片处理后台任务意外中断", "Image preparation worker disconnected")
                    .to_owned(),
            )),
        }
    }
}

// ============================================================================
// ImageTablePanel UI & State
// ============================================================================

pub(super) struct ImageTablePanel {
    pub folder: Option<PathBuf>,
    pub image: Option<PreparedImage>,
    prepare_job: Option<ImagePrepareJob>,
    texture: Option<egui::TextureHandle>,
    texture_dirty: bool,
    pub model_override: String,
    pub user_hint: String,
    pub smart_typing: bool,
    pub keep_merges: bool,
    pub style_table: bool,
    pub target: ImageTableTarget,
    pub sheet_name: String,
    pub table: Option<VisionTable>,
    job: Option<VisionJob>,
    pub error: String,
    pub vision_unsupported_hint: bool,
}

impl Drop for ImageTablePanel {
    fn drop(&mut self) {
        // Ensure background prepare/stream jobs abort and GPU preview texture is freed immediately.
        self.prepare_job = None;
        self.job = None;
        self.texture = None;
    }
}

impl ImageTablePanel {
    pub(super) fn new(folder: Option<PathBuf>) -> Self {
        Self {
            folder,
            image: None,
            prepare_job: None,
            texture: None,
            texture_dirty: false,
            model_override: String::new(),
            user_hint: String::new(),
            smart_typing: true,
            keep_merges: true,
            style_table: true,
            target: ImageTableTarget::CurrentSelection,
            sheet_name: "图片识别表格".to_owned(),
            table: None,
            job: None,
            error: String::new(),
            vision_unsupported_hint: false,
        }
    }

    /// Creates a panel preloaded with image bytes (e.g. scanned-PDF page handoff from `PdfImport`),
    /// decoded and encoded off the UI thread.
    pub(super) fn with_image(bytes: Vec<u8>, label: String, folder: Option<PathBuf>) -> Self {
        let mut panel = Self::new(folder);
        panel.start_prepare_bytes(bytes, label);
        panel
    }

    /// Loads an image from a local path picked by the host file dialog on a cancellable
    /// background worker so large (up to 32 MiB / 80 MP) images never stall the UI thread.
    pub(super) fn load_image_file(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            self.folder = Some(parent.to_path_buf());
        }
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("image")
            .to_owned();
        self.begin_background_prepare(ImagePrepareJob::spawn_file(path.to_path_buf(), label));
    }

    /// Replaces the current image from raw encoded bytes (PNG/JPEG/BMP/WebP/TIFF) off the UI thread.
    pub(super) fn set_image_bytes(&mut self, bytes: &[u8], label: impl Into<String>) {
        self.start_prepare_bytes(bytes.to_vec(), label.into());
    }

    fn start_prepare_bytes(&mut self, bytes: Vec<u8>, label: String) {
        self.begin_background_prepare(ImagePrepareJob::spawn_bytes(bytes, label));
    }

    /// Captures and prepares a bitmap directly from the system clipboard on a background worker.
    pub(super) fn paste_clipboard_image(&mut self) {
        self.begin_background_prepare(ImagePrepareJob::spawn_clipboard());
    }

    fn begin_background_prepare(&mut self, job: ImagePrepareJob) {
        self.job = None;
        self.prepare_job = Some(job);
        self.error.clear();
        self.vision_unsupported_hint = false;
    }

    /// Cancels any active background image decode/resize/encode job.
    pub(super) fn cancel_prepare(&mut self) {
        if let Some(prep) = self.prepare_job.take() {
            prep.cancel();
        }
    }

    /// Polls an in-flight background image preparation job. Returns `true` while still running.
    pub(super) fn poll_prepare_job(&mut self) -> bool {
        let Some(prep) = &self.prepare_job else {
            return false;
        };
        let Some(outcome) = prep.poll() else {
            return true;
        };
        let cancelled = prep.is_cancelled();
        self.prepare_job = None;
        if cancelled {
            return false;
        }
        match outcome {
            Ok(prepared) => self.install_prepared_image(prepared),
            Err(err) => {
                self.error = err;
                self.vision_unsupported_hint = false;
            }
        }
        false
    }

    #[cfg(test)]
    pub(super) fn is_preparing_image(&self) -> bool {
        self.prepare_job.is_some()
    }

    #[cfg(test)]
    pub(super) fn wait_image_prepare(&mut self) {
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while self.prepare_job.is_some() {
            if Instant::now() > deadline {
                self.prepare_job = None;
                panic!("等待后台图片处理超时");
            }
            let _ = self.poll_prepare_job();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn install_prepared_image(&mut self, prepared: PreparedImage) {
        self.job = None;
        self.texture = None;
        self.texture_dirty = true;
        self.table = None;
        self.error.clear();
        self.vision_unsupported_hint = false;
        self.image = Some(prepared);
    }

    fn effective_provider_config(&self, ai_config: &AiConfig) -> ModelProviderConfig {
        let mut cfg = ai_config.to_provider_config();
        let override_name = self.model_override.trim();
        if !override_name.is_empty() {
            cfg.model = override_name.to_owned();
        }
        cfg
    }

    fn endpoint_ready(&self, ai_config: &AiConfig) -> Result<ModelProviderConfig, String> {
        let cfg = self.effective_provider_config(ai_config);
        validate_provider_endpoint(&cfg, cfg.wire_api)
            .map(|_| cfg)
            .map_err(|e| e.message().to_owned())
    }

    /// Starts background multimodal vision recognition against the configured AI provider.
    pub(super) fn start_recognition(&mut self, ai_config: &AiConfig) -> Result<(), String> {
        if self.prepare_job.is_some() {
            return Err(pick(
                "图片仍在后台处理中，请稍候完成后再开始识别",
                "Image is still being prepared in the background; please wait",
            )
            .to_owned());
        }
        let Some(img) = self.image.as_ref() else {
            return Err(pick("请先粘贴截图或选择一张本地图片", "Paste a screenshot or select an image first").to_owned());
        };
        let cfg = self.endpoint_ready(ai_config)?;
        let job = VisionJob::spawn(
            cfg,
            img.attachment.clone(),
            self.user_hint.clone(),
            self.keep_merges,
        );
        self.install_recognition_job(job);
        Ok(())
    }

    fn install_recognition_job(&mut self, job: VisionJob) {
        // Only the successful result in poll_job replaces the reviewed table.
        self.error.clear();
        self.vision_unsupported_hint = false;
        self.job = Some(job);
    }

    fn replacing_table(&self) -> bool {
        self.prepare_job.is_some() || self.job.is_some()
    }

    /// Cancels an active background recognition request.
    pub(super) fn cancel_recognition(&mut self) {
        if let Some(job) = &self.job {
            job.cancel();
        }
    }

    /// Polls any in-flight recognition job and installs the parsed table or error.
    pub(super) fn poll_job(&mut self) -> bool {
        let Some(job) = &self.job else {
            return false;
        };
        let Some(outcome) = job.poll() else {
            return true;
        };
        let cancelled = job.is_cancelled();
        self.job = None;
        if cancelled {
            return false;
        }
        match outcome {
            Ok(table) => {
                if let Some((name, _)) = sheetcore::sheet_manage::sanitize_sheet_name(&table.title) {
                    self.sheet_name = name;
                }
                self.table = Some(table);
                self.error.clear();
                self.vision_unsupported_hint = false;
            }
            Err(err) => {
                self.error = err.message;
                self.vision_unsupported_hint = err.vision_unsupported;
            }
        }
        false
    }

    #[cfg(test)]
    pub(super) fn wait_recognition(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while self.job.is_some() {
            if Instant::now() > deadline {
                self.job = None;
                return Err("等待多模态识别超时".to_owned());
            }
            let _ = self.poll_job();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if self.error.is_empty() {
            Ok(())
        } else {
            Err(self.error.clone())
        }
    }

    /// Builds the atomic commit payload for the currently previewed (and possibly user-edited) table.
    pub(super) fn build_output(
        &self,
        view: &SplitView<'_>,
        active_sheet_idx: usize,
        anchor: (u32, u32),
    ) -> Result<ImageTableOutput, String> {
        if self.replacing_table() {
            return Err(pick("请等待本次图片处理完成或取消", "Wait for image processing or cancel it").to_owned());
        }
        let Some(table) = self.table.as_ref().filter(|t| !t.is_empty()) else {
            return Err(pick("请先完成表格识别", "Recognize a table first").to_owned());
        };
        let opts = VisionBuildOptions {
            sheet_name: self.sheet_name.clone(),
            smart_typing: self.smart_typing,
            keep_merges: self.keep_merges,
            style_table: self.style_table,
            autofit_columns: true,
            freeze_headers: true,
            date_system: view.book.date_system,
        };
        let rows = table.row_count();
        let cols = table.col_count();

        match self.target {
            ImageTableTarget::CurrentSelection => {
                let sheet = view
                    .book
                    .sheets
                    .get(active_sheet_idx)
                    .ok_or_else(|| pick("当前工作表不存在", "Active worksheet not found").to_owned())?;
                if view.room {
                    let max_cells = sheetcore::cell_shift_patch::MAX_CONDITIONAL_PASTE_ENTRIES;
                    if rows.saturating_mul(cols) > max_cells {
                        return Err(format!(
                            "协作房间单次粘贴上限为 {max_cells} 格，当前识别结果为 {} 格，请改为输出到新工作簿",
                            rows.saturating_mul(cols)
                        ));
                    }
                }
                let plan = vision_table::build_paste_writes(
                    table,
                    active_sheet_idx,
                    sheet,
                    anchor,
                    &opts,
                )
                .map_err(|e| format!("{e:#}"))?;
                let pos = cell_name(anchor.0, anchor.1);
                let summary = if is_en() {
                    format!("Inserted AI table ({rows}×{cols}) at {pos}")
                } else {
                    format!("已将 AI 识别表格（{rows} 行 × {cols} 列）插入至 {pos}")
                };
                Ok(ImageTableOutput::Paste {
                    sheet_identity: sheet.identity,
                    plan,
                    summary,
                })
            }
            ImageTableTarget::NewSheet => {
                if view.room
                    && rows.saturating_mul(cols) > sheetcore::room_tx::MAX_SHEET_TAB_CELLS
                {
                    return Err(format!(
                        "协作房间单次新增工作表最多 {} 个单元格，请改为输出到新工作簿",
                        sheetcore::room_tx::MAX_SHEET_TAB_CELLS
                    ));
                }
                let mut styles = StyleTable::default();
                let sheet = vision_table::build_sheet(table, &opts, &mut styles)
                    .map_err(|e| format!("{e:#}"))?;
                let sheets = if view.room {
                    sheet_split::prepare_for_room(vec![sheet]).map_err(|e| format!("{e:#}"))?
                } else {
                    vec![sheet]
                };
                let summary = if is_en() {
                    format!("Created AI table sheet ({rows}×{cols})")
                } else {
                    format!("已新建 AI 识别工作表（{rows} 行 × {cols} 列）")
                };
                Ok(ImageTableOutput::Sheet {
                    sheets,
                    styles,
                    images: Default::default(),
                    summary,
                })
            }
            ImageTableTarget::NewWorkbook => {
                let book =
                    vision_table::build_workbook(table, &opts).map_err(|e| format!("{e:#}"))?;
                let summary = if is_en() {
                    format!("Opened AI table ({rows}×{cols}) in a new workbook")
                } else {
                    format!("已在新工作簿中生成 AI 识别表格（{rows} 行 × {cols} 列）")
                };
                Ok(ImageTableOutput::Workbook {
                    book: Box::new(book),
                    summary,
                })
            }
        }
    }

    fn ensure_thumbnail_texture(&mut self, ctx: &egui::Context) {
        if !self.texture_dirty {
            return;
        }
        self.texture_dirty = false;
        self.texture = self.image.as_ref().map(|img| {
            let color_img =
                egui::ColorImage::from_rgba_unmultiplied(img.thumb_size, &img.thumb_rgba);
            ctx.load_texture(
                format!("vision_table_thumb_{}", img.label),
                color_img,
                egui::TextureOptions::LINEAR,
            )
        });
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &SplitView<'_>,
        active_sheet_idx: usize,
        anchor: (u32, u32),
        ai_config: &AiConfig,
    ) -> ImageTableEvent {
        let preparing = self.poll_prepare_job();
        let recognizing = self.poll_job();
        if preparing || recognizing {
            ctx.request_repaint_after(POLL);
        }
        self.ensure_thumbnail_texture(ctx);

        let win_w = (ctx.screen_rect().width() - 32.0_f32).clamp(480.0_f32, 780.0_f32);
        let mut open = true;
        let mut event = ImageTableEvent::None;
        ui_kit::window(
            ctx,
            pick("多模态 AI 图片转表格", "AI Image to Table"),
            win_w,
        )
        .id_salt("wps_ai_image_to_table")
        .open(&mut open)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0_f32;
            event = self.body(ui, view, active_sheet_idx, anchor, ai_config);
        });
        if !open {
            self.prepare_job = None;
            self.job = None;
            return ImageTableEvent::Close;
        }
        event
    }

    fn body(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        active_sheet_idx: usize,
        anchor: (u32, u32),
        ai_config: &AiConfig,
    ) -> ImageTableEvent {
        let running = self.job.is_some();
        let mut event = ImageTableEvent::None;
        let endpoint_check = self.endpoint_ready(ai_config);

        let banner_h = if self.error.is_empty() {
            0.0
        } else if self.vision_unsupported_hint {
            112.0
        } else {
            80.0
        };
        let progress_h = if running { 58.0 } else { 0.0 };
        let body_max_h = (ui_kit::body_height_above_footer(ui) - banner_h - progress_h).max(1.0);

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("image_table_body_scroll")
            .max_height(body_max_h)
            .min_scrolled_height(0.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;
                ui.add_enabled_ui(!running, |ui| {
                    if let Some(ev) = self.ai_status_section(ui, ai_config, &endpoint_check) {
                        event = ev;
                    }
                    if let Some(ev) = self.image_source_section(ui) {
                        event = ev;
                    }
                    self.options_section(ui, endpoint_check.is_ok(), ai_config);
                });
                self.preview_section(ui, running);
                ui.add_enabled_ui(!running, |ui| {
                    self.output_section(ui, view, active_sheet_idx, anchor);
                });
            });

        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                if self.vision_unsupported_hint {
                    pick("当前模型不支持视觉识别", "Model does not support vision")
                } else {
                    pick("识别或写入未完成", "Action did not finish")
                },
                &self.error,
            );
            if self.vision_unsupported_hint
                && ui_kit::small_action(ui, pick("打开 AI 设置…", "Open AI Settings…")).clicked()
            {
                event = ImageTableEvent::OpenAiSettings;
            }
        }

        if let Some(job) = &self.job {
            let (chars, tail) = job.progress_snapshot();
            let elapsed_s = job.started.elapsed().as_secs();
            let label = if job.is_cancelled() {
                pick("正在取消识别…", "Cancelling…").to_owned()
            } else if chars == 0 {
                if is_en() {
                    format!("Recognizing table in image… ({elapsed_s}s)")
                } else {
                    format!("正在识别图片中的表格…（已等待 {elapsed_s} 秒）")
                }
            } else if is_en() {
                format!("Receiving structured table… ({chars} chars)")
            } else {
                format!("正在流式接收表格结构…（已接收 {chars} 字）")
            };
            let pulse = if chars == 0 { 0.25_f32 } else { 0.72_f32 };
            ui_kit::progress_bar(ui, pulse, &label);
            if !tail.trim().is_empty() {
                let compact_tail: String = tail.replace(['\r', '\n'], " ");
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(compact_tail)
                            .size(ui_kit::T_SMALL)
                            .color(crate::theme::palette().text_weak),
                    )
                    .truncate(),
                );
            }
            let stoppable = !job.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止识别", "Stop"))
                });
                if stop.inner.clicked() {
                    job.cancel();
                }
            });
            return event;
        }

        let can_commit = !self.replacing_table() && self.table.as_ref().is_some_and(|t| !t.is_empty());
        let ok_label = if let Some(tbl) = self.table.as_ref().filter(|t| !t.is_empty()) {
            let (r, c) = (tbl.row_count(), tbl.col_count());
            match (self.target, is_en()) {
                (ImageTableTarget::CurrentSelection, false) => format!("插入表格（{r}×{c}）"),
                (ImageTableTarget::CurrentSelection, true) => format!("Insert Table ({r}×{c})"),
                (ImageTableTarget::NewSheet, false) => format!("新建工作表（{r}×{c}）"),
                (ImageTableTarget::NewSheet, true) => format!("New Sheet ({r}×{c})"),
                (ImageTableTarget::NewWorkbook, false) => format!("新建工作簿（{r}×{c}）"),
                (ImageTableTarget::NewWorkbook, true) => format!("New Workbook ({r}×{c})"),
            }
        } else {
            pick("写入表格", "Insert Table").to_owned()
        };

        let (ok, cancel) = ui_kit::footer_ok_cancel(
            ui,
            &ok_label,
            can_commit,
            pick("取消", "Cancel"),
        );
        if cancel {
            ImageTableEvent::Close
        } else if ok {
            match self.build_output(view, active_sheet_idx, anchor) {
                Ok(output) => ImageTableEvent::Commit(output),
                Err(err) => {
                    self.error = err;
                    self.vision_unsupported_hint = false;
                    ImageTableEvent::None
                }
            }
        } else {
            event
        }
    }

    fn ai_status_section(
        &mut self,
        ui: &mut egui::Ui,
        ai_config: &AiConfig,
        endpoint_check: &Result<ModelProviderConfig, String>,
    ) -> Option<ImageTableEvent> {
        let pal = crate::theme::palette();
        let mut ev = None;
        if let Err(reason) = endpoint_check {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick("尚未配置可用的 AI 模型服务", "AI endpoint not configured"),
                reason,
            );
            ui.horizontal(|ui| {
                if ui_kit::compact_primary_button(ui, pick("打开 AI 设置…", "Open AI Settings…"))
                    .clicked()
                {
                    ev = Some(ImageTableEvent::OpenAiSettings);
                }
            });
            return ev;
        }

        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui_kit::StatusBadge::new(
                    ui,
                    pick("多模态 AI 就绪", "Multimodal Ready"),
                    pal.info_bg,
                    pal.info_border(),
                    pal.info_fg,
                    true,
                )
                .show(ui);
                let active_model = if self.model_override.trim().is_empty() {
                    ai_config.model.as_str()
                } else {
                    self.model_override.trim()
                };
                let summary = format!("{} · {}", ai_config.display_name, active_model);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(summary)
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    )
                    .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui_kit::link_button(ui, pick("AI 设置…", "AI Settings…")).clicked() {
                        ev = Some(ImageTableEvent::OpenAiSettings);
                    }
                });
            });
            ui_kit::field(ui, pick("视觉模型覆盖", "Vision Model"), |ui| {
                ui_kit::compact_text_input(
                    ui,
                    Some(egui::Id::new("vision_model_override_input")),
                    &mut self.model_override,
                    pick(
                        "留空使用当前默认模型（如默认模型仅支持文本，可填 qwen2.5vl / gpt-4o）",
                        "Optional vision model override (e.g. qwen2.5vl / gpt-4o)",
                    ),
                );
            });
        });
        ev
    }

    fn image_source_section(&mut self, ui: &mut egui::Ui) -> Option<ImageTableEvent> {
        let pal = crate::theme::palette();
        let mut ev = None;
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui_kit::dialog_section_title(ui, pick("图片来源", "Image Source"));
                if ui_kit::compact_button(ui, pick("粘贴剪贴板截图", "Paste Screenshot"))
                    .clicked()
                {
                    self.paste_clipboard_image();
                }
                if ui_kit::compact_button(ui, pick("选择本地图片…", "Choose Image…")).clicked() {
                    ev = Some(ImageTableEvent::PickImageFile);
                }
                if (self.image.is_some() || self.prepare_job.is_some())
                    && ui_kit::small_action(ui, pick("清除图片", "Clear")).clicked()
                {
                    self.cancel_prepare();
                    self.image = None;
                    self.texture = None;
                    self.table = None;
                    self.error.clear();
                    self.vision_unsupported_hint = false;
                }
            });

            if let Some(prep) = &self.prepare_job {
                let loading_lbl = if is_en() {
                    format!("Preparing image in background ({})…", prep.label)
                } else {
                    format!("正在后台读取并缩放图片（{}）…", prep.label)
                };
                let mut cancel_clicked = false;
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(loading_lbl)
                            .size(ui_kit::T_SMALL)
                            .color(pal.info_fg),
                    );
                    if ui_kit::small_action(ui, pick("取消加载", "Cancel")).clicked() {
                        cancel_clicked = true;
                    }
                });
                if cancel_clicked {
                    self.cancel_prepare();
                }
            } else if let Some(img) = &self.image {
                ui.horizontal(|ui| {
                    if let Some(tex) = &self.texture {
                        let [tw, th] = img.thumb_size;
                        let aspect = (tw.max(1) as f32) / (th.max(1) as f32);
                        let max_h = 110.0_f32;
                        let max_w = 220.0_f32;
                        let draw_h = max_h.min(max_w / aspect);
                        let draw_w = (draw_h * aspect).min(max_w);
                        egui::Frame::NONE
                            .fill(pal.surface_subtle())
                            .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                            .corner_radius(4.0_f32)
                            .inner_margin(2.0_f32)
                            .show(ui, |ui| {
                                ui.image((tex.id(), egui::vec2(draw_w, draw_h)));
                            });
                    }
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&img.label)
                                    .size(ui_kit::T_BODY)
                                    .color(pal.text),
                            )
                            .truncate(),
                        );
                        let kb = img.prepared_bytes.div_ceil(1024);
                        let res_info = if img.original_size == img.prepared_size {
                            format!(
                                "{} × {} px · {} KB ({})",
                                img.prepared_size.0,
                                img.prepared_size.1,
                                kb,
                                img.attachment.mime_type
                            )
                        } else {
                            format!(
                                "{}×{} → {}×{} px · {} KB ({})",
                                img.original_size.0,
                                img.original_size.1,
                                img.prepared_size.0,
                                img.prepared_size.1,
                                kb,
                                img.attachment.mime_type
                            )
                        };
                        ui.label(
                            egui::RichText::new(res_info)
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                    });
                });
            } else {
                ui.label(
                    egui::RichText::new(pick(
                        "支持直接粘贴截图（Win+Shift+S / 微信截图）或选择 PNG / JPG / WebP / BMP / TIFF 图片。",
                        "Paste a screenshot or pick a PNG / JPG / WebP / BMP / TIFF image.",
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
                );
            }
        });
        ev
    }

    fn options_section(
        &mut self,
        ui: &mut egui::Ui,
        endpoint_ok: bool,
        ai_config: &AiConfig,
    ) {
        ui_kit::field(ui, pick("识别提示", "Hint"), |ui| {
            ui_kit::compact_text_input(
                ui,
                Some(egui::Id::new("vision_user_hint_input")),
                &mut self.user_hint,
                pick(
                    "可选：如“只提取明细区”、“忽略印章文字”、“保留多级合并表头”",
                    "Optional: e.g. 'Extract line items only, keep merged headers'",
                ),
            );
        });
        ui_kit::field(ui, pick("选项", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui_kit::checkbox(
                    ui,
                    &mut self.smart_typing,
                    pick("智能识别数字与日期", "Smart numbers & dates"),
                )
                .on_hover_text(pick(
                    "自动解析金额、千分位、百分比与日期；严格保留前导零编码（00123）及 16 位以上卡号/身份证号为文本",
                    "Parses currency, percents, and dates while keeping leading-zero codes and 16+ digit IDs as text",
                ));
                ui_kit::checkbox(
                    ui,
                    &mut self.keep_merges,
                    pick("保留合并单元格", "Keep merged cells"),
                );
                ui_kit::checkbox(
                    ui,
                    &mut self.style_table,
                    pick("套用清晰表头与边框", "Apply clean header & borders"),
                );
            });
        });

        let can_recognize = self.image.is_some() && self.prepare_job.is_none() && endpoint_ok;
        ui.horizontal(|ui| {
            let label = if self.table.is_some() {
                pick("重新识别图片", "Re-recognize Image")
            } else {
                pick("开始 AI 识别表格", "Recognize Table with AI")
            };
            let btn = ui.add_enabled_ui(can_recognize, |ui| {
                ui_kit::compact_primary_button(ui, label)
            });
            if btn.inner.clicked() {
                if let Err(err) = self.start_recognition(ai_config) {
                    self.error = err;
                    self.vision_unsupported_hint = false;
                }
            }
            if !can_recognize {
                let reason = if self.prepare_job.is_some() {
                    pick("正在后台处理图片，请稍候…", "Preparing image in background…")
                } else if self.image.is_none() {
                    pick("请先选择或粘贴图片", "Add an image first")
                } else {
                    pick("请先完成 AI 接口配置", "Configure AI endpoint first")
                };
                ui.label(
                    egui::RichText::new(reason)
                        .size(ui_kit::T_SMALL)
                        .color(crate::theme::palette().text_weak),
                );
            }
        });
    }

    fn preview_section(&mut self, ui: &mut egui::Ui, running: bool) {
        let Some(table) = self.table.as_mut() else {
            return;
        };
        let pal = crate::theme::palette();
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let total_rows = table.row_count();
            let total_cols = table.col_count();

            ui.horizontal_wrapped(|ui| {
                ui_kit::dialog_section_title(
                    ui,
                    pick("可编辑识别预览", "Editable Preview"),
                );
                let mut stats = if is_en() {
                    format!("{total_rows} rows × {total_cols} cols")
                } else {
                    format!("{total_rows} 行 × {total_cols} 列")
                };
                if self.keep_merges && !table.merges.is_empty() {
                    if is_en() {
                        stats.push_str(&format!(" · {} merges", table.merges.len()));
                    } else {
                        stats.push_str(&format!(" · {} 处合并", table.merges.len()));
                    }
                }
                if self.keep_merges && table.dropped_merges>0 {
                    stats.push_str(&if is_en() {
                        format!(" · {} conflicting or invalid merges skipped",table.dropped_merges)
                    } else {
                        format!(" · 已跳过 {} 处冲突或无效合并",table.dropped_merges)
                    });
                }
                if table.source != ParseSource::Json {
                    let src_label = match table.source {
                        ParseSource::MarkdownTable => "Markdown",
                        ParseSource::DelimitedText => "TSV/CSV",
                        ParseSource::Json => "JSON",
                    };
                    stats.push_str(&format!(" ({src_label})"));
                }
                ui.label(
                    egui::RichText::new(stats)
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );

                ui.add_space(8.0_f32);
                ui.label(
                    egui::RichText::new(pick("表头行数", "Headers"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let mut hdr = table.headers as f64;
                let max_hdr = total_rows.min(10) as f64;
                ui.add_enabled_ui(!running, |ui| {
                    if ui_kit::spin(ui, &mut hdr, 0.0, max_hdr, 1.0, 56.0_f32) {
                        table.set_headers(hdr.round() as usize);
                    }
                });
            });

            if !table.notes.trim().is_empty() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "{}{}",
                            pick("模型备注：", "Model note: "),
                            table.notes.trim()
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
            }

            let show_rows = total_rows.min(MAX_PREVIEW_EDIT_ROWS);
            let show_cols = total_cols.min(MAX_PREVIEW_EDIT_COLS);
            let grid_h = (ui.ctx().screen_rect().height() * 0.35).clamp(120.0, 320.0);
            let mut del_row: Option<usize> = None;
            let mut del_col: Option<usize> = None;

            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::both()
                .id_salt("vision_editable_preview_grid")
                .max_height(grid_h)
                .min_scrolled_height(116.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add_enabled_ui(!running, |ui| {
                        let gap = 4.0;
                        let row_num_w = 56.0;
                        ui.spacing_mut().item_spacing = egui::Vec2::splat(gap);
                        let col_w = ui_kit::preview_column_width(
                            ui, show_cols, row_num_w, gap, 80.0, 180.0,
                        );

                        // Column headers + per-column delete button
                        ui.horizontal(|ui| {
                            ui.allocate_exact_size(
                                egui::vec2(row_num_w, 22.0_f32),
                                egui::Sense::hover(),
                            );
                            for c in 0..show_cols {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(col_w, 22.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_min_width(col_w);
                                        ui.label(
                                            egui::RichText::new(col_label(c as u32))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        if total_cols > 1
                                            && ui_kit::small_action(ui, "×")
                                                .on_hover_text(pick("删除该列", "Delete column"))
                                                .clicked()
                                        {
                                            del_col = Some(c);
                                        }
                                    },
                                );
                            }
                        });

                        for r in 0..show_rows {
                            let is_header = r < table.headers;
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(row_num_w, 26.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_min_width(row_num_w);
                                        let r_lbl = if is_header {
                                            format!("H{}", r + 1)
                                        } else {
                                            format!("{}", r + 1)
                                        };
                                        ui.label(
                                            egui::RichText::new(r_lbl)
                                                .size(ui_kit::T_SMALL)
                                                .color(if is_header {
                                                    pal.brand_ink()
                                                } else {
                                                    pal.text_weak
                                                }),
                                        );
                                        if total_rows > 1
                                            && ui_kit::small_action(ui, "×")
                                                .on_hover_text(pick("删除该行", "Delete row"))
                                                .clicked()
                                        {
                                            del_row = Some(r);
                                        }
                                    },
                                );
                                for c in 0..show_cols {
                                    let non_anchor =
                                        self.keep_merges && table.is_merged_non_anchor(r, c);
                                    if non_anchor {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(col_w, 26.0_f32),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.set_min_width(col_w);
                                                ui.label(
                                                    egui::RichText::new(pick("↳ 合并", "↳ merged"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                            },
                                        );
                                    } else {
                                        let cell_buf = &mut table.rows[r][c];
                                        // 编辑框的内边距也计入列宽，与表头和合并格对齐。
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(col_w, 26.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui_kit::text_input_sized(
                                                    ui,
                                                    Some(egui::Id::new(("vision_cell_edit", r, c))),
                                                    cell_buf,
                                                    "",
                                                    egui::vec2(col_w, 24.0),
                                                );
                                            },
                                        );
                                    }
                                }
                            });
                        }
                    });
                });

            if let Some(r) = del_row {
                table.delete_row(r);
            } else if let Some(c) = del_col {
                table.delete_col(c);
            }

            if total_rows > show_rows || total_cols > show_cols {
                let note = if is_en() {
                    format!(
                        "Showing first {show_rows}×{show_cols} cells for editing; committing writes all {total_rows}×{total_cols} cells."
                    )
                } else {
                    format!(
                        "预览网格展示前 {show_rows} 行 × {show_cols} 列供核对修改，确认写入时将输出全部 {total_rows} 行 × {total_cols} 列。"
                    )
                };
                ui.label(
                    egui::RichText::new(note)
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
        });
    }

    fn output_section(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        active_sheet_idx: usize,
        anchor: (u32, u32),
    ) {
        ui_kit::field(ui, pick("写入位置", "Output"), |ui| {
            if let Some(target) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.target),
                &[
                    (
                        ImageTableTarget::CurrentSelection,
                        pick("插入到当前选区起点", "At Active Cell"),
                    ),
                    (ImageTableTarget::NewSheet, pick("新建工作表", "New Sheet")),
                    (
                        ImageTableTarget::NewWorkbook,
                        pick("新建工作簿", "New Workbook"),
                    ),
                ],
            ) {
                self.target = target;
            }
        });

        match self.target {
            ImageTableTarget::CurrentSelection => {
                let sheet_name = view
                    .book
                    .sheets
                    .get(active_sheet_idx)
                    .map_or("", |s| s.name.as_str());
                let target_desc = format!("{sheet_name}!{}", cell_name(anchor.0, anchor.1));
                ui_kit::field(ui, pick("起点位置", "Anchor"), |ui| {
                    ui.label(
                        egui::RichText::new(target_desc)
                            .size(ui_kit::T_SMALL)
                            .color(crate::theme::palette().text_weak),
                    );
                });
            }
            ImageTableTarget::NewSheet | ImageTableTarget::NewWorkbook => {
                ui_kit::field(ui, pick("工作表名", "Sheet Name"), |ui| {
                    ui_kit::compact_text_input(
                        ui,
                        Some(egui::Id::new("vision_output_sheet_name")),
                        &mut self.sheet_name,
                        pick("图片识别表格", "AI Table"),
                    );
                });
            }
        }
    }
}

#[cfg(test)]
mod vision_handoff {
    use super::*;
    use crate::SheetApp;
    use eframe::egui;
    use egui::{Event as E, Pos2};

    fn base(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.user_name = "测试甲".into();
        a.app.my_name = "测试甲".into();
        a.app.prefs.name_onboarded = true;
        a
    }
    fn frame(a: &mut SheetApp, ctx: &egui::Context, mode: u8, events: Vec<E>) -> egui::FullOutput {
        let mut f = eframe::Frame::_new_kittest();
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                E::PointerButton { modifiers, .. } | E::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        ctx.run(
            egui::RawInput {
                modifiers,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(2040., 1520.),
                )),
                ..Default::default()
            },
            |ctx| {
                assert_eq!(mode, 2);
                eframe::App::update(a, ctx, &mut f);
            },
        )
    }
    fn click(a: &mut SheetApp, ctx: &egui::Context, mode: u8, s: &str) -> Option<egui::FullOutput> {
        for _ in 0..4 {
            let _ = frame(a, ctx, mode, vec![]);
        }
        let mut out = frame(a, ctx, mode, vec![]);
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        let names = nodes
            .iter()
            .filter_map(|(_, n)| n.label())
            .filter(|s| {
                s.contains("删除") || s.contains("选项") || s.contains("上移") || s.contains("插入")
            })
            .collect::<Vec<_>>();
        let _ = names;
        let pos = out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(_, n)| {
                if n.label() == Some(s) {
                    n.bounds()
                        .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
                } else {
                    None
                }
            })
            .or_else(|| {
                out.shapes.iter().find_map(|v| match &v.shape {
                    egui::Shape::Text(t) if t.galley.text() == s => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                    }
                    _ => None,
                })
            })?;
        let _ = frame(a, ctx, mode, vec![E::PointerMoved(pos)]);
        for pressed in [true, false] {
            out = frame(
                a,
                ctx,
                mode,
                vec![
                    E::PointerMoved(pos),
                    E::PointerButton {
                        pressed,
                        pos,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        Some(out)
    }

    fn settle(a: &mut SheetApp, c: &egui::Context, n: usize) {
        for _ in 0..n {
            let _ = frame(a, c, 2, vec![]);
        }
    }
    #[test]
    fn changing_image_blocks_old_insert_but_preserves_cancelled_draft() {
        let env = crate::test_env::TestEnv::new("qcvisionind");
        let _display_guard = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        for mode in ["pending", "success", "cancel", "failed"] {
            let c = egui::Context::default();
            c.enable_accesskit();
            let mut a = base(&c);
            a.ai.cfg = AiConfig::default();
            a.app.prefs.autorecover = false;
            a.sel = (0, 0);
            a.sel_end = a.sel;
            settle(&mut a, &c, 6);
            a.open_data_tool("ImageToTable");
            let panel = a
                .dialogs
                .data
                .wps_data_dialog
                .as_mut()
                .unwrap()
                .image_table
                .as_mut()
                .unwrap();
            let mut blob = std::io::Cursor::new(Vec::new());
            DynamicImage::new_rgba8(12, 12)
                .write_to(&mut blob, ImageFormat::Png)
                .unwrap();
            panel.install_prepared_image(prepare_image_bytes(blob.get_ref(), "first.png").unwrap());
            panel.table = Some(
                vision_table::parse_vision_table(
                    r#"{"title":"First","headers":1,"rows":[["Name","Amount"],["A","120"]]}"#,
                )
                .unwrap(),
            );
            panel.table.as_mut().unwrap().rows[1][1] = "125".into();
            let (tx, rx) = mpsc::channel();
            panel.begin_background_prepare(ImagePrepareJob {
                cancel: CancelToken::new(),
                rx,
                label: "second.png".into(),
            });
            if mode == "success" {
                tx.send(Ok(
                    prepare_image_bytes(blob.get_ref(), "second.png").unwrap()
                ))
                .ok()
                .unwrap();
            } else if mode == "cancel" {
                panel.cancel_prepare();
                // Even an already-completed stale result must not resurrect the cancelled switch.
                let _ = tx.send(Ok(
                    prepare_image_bytes(blob.get_ref(), "second.png").unwrap()
                ));
            } else if mode == "failed" {
                tx.send(Err("local synthetic failure".into())).ok().unwrap();
            }
            settle(&mut a, &c, 12);
            let out = frame(&mut a, &c, 2, vec![]);
            let labels = out
                .shapes
                .iter()
                .filter_map(|x| match &x.shape {
                    egui::Shape::Text(t) => Some(t.galley.text()),
                    _ => None,
                })
                .filter(|s| {
                    s.contains("插入表")
                        || s.contains("写入表")
                        || s.contains("png")
                        || s.contains("125")
                        || s.contains("后台读取")
                })
                .collect::<Vec<_>>();

            let p = a
                .dialogs
                .data
                .wps_data_dialog
                .as_ref()
                .unwrap()
                .image_table
                .as_ref()
                .unwrap();
            let reusable = matches!(mode, "cancel" | "failed");
            assert_eq!(p.prepare_job.is_some(), mode == "pending");
            assert_eq!(
                p.build_output(&a.split_view(), 0, (0, 0)).is_ok(),
                reusable,
                "{mode}, {labels:?}"
            );
            if reusable {
                assert_eq!(p.table.as_ref().unwrap().rows[1][1], "125");
            }
            if mode == "success" {
                assert!(p.table.is_none());
            }
            assert_eq!(a.undo.depth(), (0, 0));
            let before = a.wb.dirty;

            let hit = click(&mut a, &c, 2, "插入表格（2×2）").is_some();
            settle(&mut a, &c, 5);
            let file = env.path(&format!("out-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
            let w = sheetcore::xlsx::load(&file).unwrap();
            assert_eq!(a.dialogs.data.wps_data_dialog.is_none(), reusable);
            if reusable {
                assert!(hit);
                assert_eq!(a.undo.depth(), (1, 0));
                assert_eq!(w.sheet(0).value(1, 1), sheetcore::Value::Number(125.));
                a.do_undo(false);
                assert_eq!(a.wb.sheet(0).value(1, 1), sheetcore::Value::Empty);
                a.do_undo(true);
                assert_eq!(a.wb.sheet(0).value(1, 1), sheetcore::Value::Number(125.));
            } else {
                assert_eq!((a.undo.depth(), a.wb.dirty), ((0, 0), before));
                assert_eq!(w.sheet(0).value(1, 1), sheetcore::Value::Empty);
            }
            drop(tx);
        }
    }
}

#[cfg(test)]
#[test]
fn recognition_launch_keeps_prior_review_until_a_successful_replacement() {
    let env = crate::test_env::TestEnv::new("vision-retry-owner");
    let _display_guard = env.chinese_controls();

    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mut blob = std::io::Cursor::new(Vec::new());
    DynamicImage::new_rgba8(12, 12)
        .write_to(&mut blob, ImageFormat::Png)
        .unwrap();
    for terminal in ["cancelled_ok", "failed", "disconnected", "success"] {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        let mut p = ImageTablePanel::new(None);
        p.install_prepared_image(prepare_image_bytes(blob.get_ref(), "only.png").unwrap());
        p.table = Some(
            vision_table::parse_vision_table(
                r#"{"title":"First","headers":1,"rows":[["Name","Amount"],["A","120"]]}"#,
            )
            .unwrap(),
        );
        p.table.as_mut().unwrap().rows[1][1] = "125".into();
        let (tx, rx) = mpsc::channel();
        p.install_recognition_job(VisionJob {
            cancel: CancelToken::new(),
            rx,
            progress: Arc::new(Mutex::new(VisionStreamProgress::default())),
            started: Instant::now(),
        });
        assert!(p.poll_job());
        assert!(p.build_output(&a.split_view(), 0, (0, 0)).is_err());
        let next = || {
            vision_table::parse_vision_table(
                r#"{"title":"Second","headers":1,"rows":[["Name","Amount"],["A","300"]]}"#,
            )
            .unwrap()
        };
        match terminal {
            "cancelled_ok" => {
                p.cancel_recognition();
                let _ = tx.send(Ok(next()));
            }
            "failed" => tx
                .send(Err(VisionJobError {
                    message: "rejected".into(),
                    vision_unsupported: false,
                }))
                .ok()
                .unwrap(),
            "disconnected" => {}
            "success" => tx.send(Ok(next())).ok().unwrap(),
            _ => unreachable!(),
        }
        drop(tx);
        assert!(!p.poll_job() && p.job.is_none());
        assert_eq!(
            p.table.as_ref().unwrap().rows[1][1],
            if terminal == "success" { "300" } else { "125" }
        );
        if matches!(terminal, "failed" | "disconnected") {
            assert!(!p.error.is_empty());
        }
        assert_eq!(a.undo.depth(), (0, 0));
        let out = p.build_output(&a.split_view(), 0, (0, 0)).unwrap();
        a.commit_image_table(a.doc_uid, out).unwrap();
        assert_eq!(a.undo.depth(), (1, 0));
        let expected = sheetcore::Value::Number(if terminal == "success" { 300. } else { 125. });
        assert_eq!(a.wb.sheet(0).value(1, 1), expected);
        let file = env.path(&format!("recognition-{terminal}.xlsx"));
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&file).unwrap().sheet(0).value(1, 1),
            expected
        );
    }
}
