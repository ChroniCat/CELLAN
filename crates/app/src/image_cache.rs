//! 工作表图片的后台解码与有界纹理缓存。

use crate::SheetApp;
use eframe::egui;
use std::collections::HashMap;
use std::path::PathBuf;

const IMG_CACHE_MAX: usize = 256;
const IMG_CACHE_VRAM_BUDGET: usize = 192 * 1024 * 1024;
const WORKER_ZIP_IDLE_DROP: std::time::Duration = std::time::Duration::from_millis(2500);
const WORKER_ZIP_MAX_PART_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct ImgJobQueue {
    queue: std::collections::VecDeque<ImgDecodeJob>,
    closed: bool,
}

#[derive(Clone)]
struct ImgJobSender {
    shared: std::sync::Arc<(std::sync::Mutex<ImgJobQueue>, std::sync::Condvar)>,
}

impl ImgJobSender {
    fn send(&self, job: ImgDecodeJob) {
        if let Ok(mut q) = self.shared.0.lock()
            && !q.closed
        {
            q.queue.push_back(job);
            self.shared.1.notify_one();
        }
    }
}

/// Worker-local short-lived `.xlsx` ZIP archive cache: avoids reopening and re-parsing the
/// ZIP central directory for every decoded image, while automatically closing the file handle
/// after `WORKER_ZIP_IDLE_DROP` idle time so Windows saves/renames are never blocked.
pub(crate) struct WorkerZipCache {
    path: PathBuf,
    len: u64,
    mtime: Option<std::time::SystemTime>,
    archive: sheetcore::pic::MediaZipSource,
}

#[derive(Default)]
pub(crate) struct WorkerZipReader {
    cached: Option<WorkerZipCache>,
    #[cfg(test)]
    pub(crate) open_count: usize,
}

impl WorkerZipReader {
    pub(crate) fn read_part(&mut self, wb_path: &std::path::Path, part: &str) -> Option<Vec<u8>> {
        let Ok(meta) = std::fs::metadata(wb_path) else {
            self.cached = None;
            return sheetcore::pic::read_part(wb_path, part);
        };
        let len = meta.len();
        let mtime = meta.modified().ok();
        let reuse = self.cached.as_ref().is_some_and(|c| {
            c.path == wb_path && c.len == len && c.mtime == mtime
        });
        if !reuse {
            self.cached = None;
            let archive = sheetcore::pic::MediaZipSource::open_file(wb_path)?;
            #[cfg(test)]
            {
                self.open_count += 1;
            }
            self.cached = Some(WorkerZipCache {
                path: wb_path.to_path_buf(),
                len,
                mtime,
                archive,
            });
        }
        if let Some(c) = self.cached.as_mut() {
            if let Some(bytes) = c.archive.read_part(part, WORKER_ZIP_MAX_PART_BYTES) {
                return Some(bytes);
            }
            // Retry once with stripped leading slash if needed.
            if let Some(stripped) = part.strip_prefix('/')
                && let Some(bytes) = c.archive.read_part(stripped, WORKER_ZIP_MAX_PART_BYTES)
            {
                return Some(bytes);
            }
        }
        None
    }

    #[inline]
    pub(crate) fn has_open_handle(&self) -> bool {
        self.cached.is_some()
    }

    #[inline]
    pub(crate) fn drop_handle(&mut self) {
        self.cached = None;
    }
}

enum ImgDecodeJob {
    ZipPart {
        key: String,
        wb_path: PathBuf,
        part: String,
        max_dim: u32,
        wake: egui::Context,
    },
    MemBytes {
        key: String,
        bytes: std::sync::Arc<Vec<u8>>,
        max_dim: u32,
        wake: egui::Context,
    },
}

pub(super) enum ImgTexState {
    Ready(egui::TextureHandle),
    Loading,
    Failed,
}

#[derive(Default)]
pub(super) struct ImgCache {
    entries: HashMap<String, Option<egui::TextureHandle>>,
    entry_bytes: HashMap<String, usize>,
    entry_docs: HashMap<String, Vec<u64>>,
    bytes_used: usize,
    lru: std::collections::VecDeque<String>,
    in_flight: std::collections::HashSet<String>,
    job_tx: Option<ImgJobSender>,
    done_rx: Option<std::sync::mpsc::Receiver<(String, Option<egui::ColorImage>)>>,
}

impl Drop for ImgCache {
    fn drop(&mut self) {
        if let Some(tx) = self.job_tx.take()
            && let Ok(mut q) = tx.shared.0.lock()
        {
            q.closed = true;
            tx.shared.1.notify_all();
        }
    }
}

impl ImgCache {
    #[cfg(test)]
    pub(crate) fn has_failed_entries_for_test(&self) -> bool {
        self.entries.values().any(|v| v.is_none())
    }

    #[inline]
    pub(super) fn bucket_dim(px: f32) -> u32 {
        let p = px.ceil().max(64.0) as u32;
        for b in [256u32, 512, 1024, 2048, 4096] {
            if p <= b {
                return b;
            }
        }
        4096
    }

    pub(crate) fn decode_color_image(bytes: &[u8], max_dim: u32) -> Option<egui::ColorImage> {
        use image::ImageDecoder as _;
        use image::metadata::Orientation;

        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let mut decoder = reader.into_decoder().ok()?;
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
        if orientation != Orientation::NoTransforms {
            img.apply_orientation(orientation);
        }
        let (w, h) = (img.width(), img.height());
        if max_dim > 0 && (w > max_dim || h > max_dim) {
            img = img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
        }
        let rgba = img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        Some(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
    }

    fn ensure_worker(&mut self) -> &ImgJobSender {
        if self.job_tx.is_none() {
            let shared = std::sync::Arc::new((
                std::sync::Mutex::new(ImgJobQueue::default()),
                std::sync::Condvar::new(),
            ));
            let (dtx, drx) = std::sync::mpsc::channel::<(String, Option<egui::ColorImage>)>();
            let workers = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 4))
                .unwrap_or(4);
            for idx in 0..workers {
                let shared_c = shared.clone();
                let dtx_c = dtx.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("cellan-img-{idx}"))
                    .spawn(move || {
                        let mut zip_reader = WorkerZipReader::default();
                        loop {
                            let job = {
                                let (lock, cvar) = &*shared_c;
                                let Ok(mut q) = lock.lock() else { break };
                                loop {
                                    if let Some(j) = q.queue.pop_front() {
                                        break Some(j);
                                    }
                                    if q.closed {
                                        break None;
                                    }
                                    if zip_reader.has_open_handle() {
                                        match cvar.wait_timeout(q, WORKER_ZIP_IDLE_DROP) {
                                            Ok((guard, timeout)) => {
                                                q = guard;
                                                if timeout.timed_out() && q.queue.is_empty() {
                                                    // Release Windows file handle cleanly after idle timeout.
                                                    zip_reader.drop_handle();
                                                }
                                            }
                                            Err(_) => break None,
                                        }
                                    } else {
                                        match cvar.wait(q) {
                                            Ok(guard) => q = guard,
                                            Err(_) => break None,
                                        }
                                    }
                                }
                            };
                            let Some(job) = job else {
                                zip_reader.drop_handle();
                                break;
                            };
                            let (key, img, wake) = match job {
                                ImgDecodeJob::ZipPart {
                                    key,
                                    wb_path,
                                    part,
                                    max_dim,
                                    wake,
                                } => {
                                    let decoded = zip_reader
                                        .read_part(&wb_path, &part)
                                        .and_then(|bytes| Self::decode_color_image(&bytes, max_dim));
                                    (key, decoded, wake)
                                }
                                ImgDecodeJob::MemBytes {
                                    key,
                                    bytes,
                                    max_dim,
                                    wake,
                                } => {
                                    let decoded = Self::decode_color_image(&bytes, max_dim);
                                    (key, decoded, wake)
                                }
                            };
                            if dtx_c.send((key, img)).is_err() {
                                zip_reader.drop_handle();
                                break;
                            }
                            wake.request_repaint();
                        }
                    });
            }
            self.job_tx = Some(ImgJobSender { shared });
            self.done_rx = Some(drx);
        }
        self.job_tx.as_ref().unwrap()
    }

    fn touch_lru(&mut self, key: &str) {
        if self.lru.back().map(String::as_str) == Some(key) {
            return;
        }
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.to_owned());
    }

    fn insert_lru(&mut self, key: String, tex: Option<egui::TextureHandle>) {
        let new_bytes = tex
            .as_ref()
            .map(|t| {
                let sz = t.size();
                sz[0].saturating_mul(sz[1]).saturating_mul(4)
            })
            .unwrap_or(0);
        if let Some(old_b) = self.entry_bytes.remove(&key) {
            self.bytes_used = self.bytes_used.saturating_sub(old_b);
        }
        if !self.entries.contains_key(&key) {
            while self.lru.len() >= IMG_CACHE_MAX
                || (!self.lru.is_empty()
                    && self.bytes_used.saturating_add(new_bytes) > IMG_CACHE_VRAM_BUDGET)
            {
                if let Some(evict) = self.lru.pop_front() {
                    self.entries.remove(&evict);
                    self.entry_docs.remove(&evict);
                    if let Some(b) = self.entry_bytes.remove(&evict) {
                        self.bytes_used = self.bytes_used.saturating_sub(b);
                    }
                }
            }
            self.lru.push_back(key.clone());
        } else {
            self.touch_lru(&key);
        }
        self.bytes_used = self.bytes_used.saturating_add(new_bytes);
        self.entry_bytes.insert(key.clone(), new_bytes);
        self.entries.insert(key, tex);
    }

    fn tag_doc(&mut self, key: &str, doc_uid: u64) {
        let docs = self.entry_docs.entry(key.to_owned()).or_default();
        if !docs.contains(&doc_uid) {
            docs.push(doc_uid);
        }
    }

    /// Evict cached GPU textures and in-flight decode records exclusively owned by a closed
    /// workbook tab so closed documents do not retain up to 192 MiB of VRAM/RAM until LRU fills.
    pub(super) fn forget_document(&mut self, doc_uid: u64) {
        if self.entry_docs.is_empty() {
            return;
        }
        let mut evicted: Vec<String> = Vec::new();
        self.entry_docs.retain(|key, docs| {
            docs.retain(|&id| id != doc_uid);
            if docs.is_empty() {
                evicted.push(key.clone());
                false
            } else {
                true
            }
        });
        if evicted.is_empty() {
            return;
        }
        let evict_set: std::collections::HashSet<&str> =
            evicted.iter().map(String::as_str).collect();
        self.lru.retain(|k| !evict_set.contains(k.as_str()));
        for key in &evicted {
            self.entries.remove(key);
            self.in_flight.remove(key);
            if let Some(b) = self.entry_bytes.remove(key) {
                self.bytes_used = self.bytes_used.saturating_sub(b);
            }
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        if self.in_flight.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        if let Some(rx) = &self.done_rx {
            while let Ok(item) = rx.try_recv() {
                ready.push(item);
            }
        }
        for (key, img) in ready {
            if !self.in_flight.remove(&key) {
                // Document was closed while decoding in background; drop decoded pixels immediately.
                continue;
            }
            let tex = img.map(|color| {
                ctx.load_texture(key.clone(), color, egui::TextureOptions::LINEAR)
            });
            self.insert_lru(key, tex);
        }
    }

    fn get_or_request_part(
        &mut self,
        doc_uid: u64,
        key: &str,
        wb_path: Option<&std::path::Path>,
        part: &str,
        max_dim: u32,
        sync_now: bool,
        ctx: &egui::Context,
    ) -> ImgTexState {
        self.tag_doc(key, doc_uid);
        if let Some(v) = self.entries.get(key).cloned() {
            self.touch_lru(key);
            return match v {
                Some(t) => ImgTexState::Ready(t),
                None => ImgTexState::Failed,
            };
        }
        let Some(path) = wb_path else {
            self.insert_lru(key.to_owned(), None);
            return ImgTexState::Failed;
        };
        if sync_now {
            let loaded = sheetcore::pic::read_part(path, part)
                .and_then(|bytes| Self::decode_color_image(&bytes, max_dim))
                .map(|color| ctx.load_texture(key.to_owned(), color, egui::TextureOptions::LINEAR));
            self.insert_lru(key.to_owned(), loaded.clone());
            return match loaded {
                Some(t) => ImgTexState::Ready(t),
                None => ImgTexState::Failed,
            };
        }
        if self.in_flight.insert(key.to_owned()) {
            let tx = self.ensure_worker();
            let _ = tx.send(ImgDecodeJob::ZipPart {
                key: key.to_owned(),
                wb_path: path.to_path_buf(),
                part: part.to_owned(),
                max_dim,
                wake: ctx.clone(),
            });
        }
        ImgTexState::Loading
    }

    fn get_or_request_mem(
        &mut self,
        doc_uid: u64,
        key: &str,
        bytes: &std::sync::Arc<Vec<u8>>,
        max_dim: u32,
        sync_now: bool,
        ctx: &egui::Context,
    ) -> ImgTexState {
        self.tag_doc(key, doc_uid);
        if let Some(v) = self.entries.get(key).cloned() {
            self.touch_lru(key);
            return match v {
                Some(t) => ImgTexState::Ready(t),
                None => ImgTexState::Failed,
            };
        }
        if sync_now {
            let loaded = Self::decode_color_image(bytes, max_dim)
                .map(|color| ctx.load_texture(key.to_owned(), color, egui::TextureOptions::LINEAR));
            self.insert_lru(key.to_owned(), loaded.clone());
            return match loaded {
                Some(t) => ImgTexState::Ready(t),
                None => ImgTexState::Failed,
            };
        }
        if self.in_flight.insert(key.to_owned()) {
            let tx = self.ensure_worker();
            let _ = tx.send(ImgDecodeJob::MemBytes {
                key: key.to_owned(),
                bytes: bytes.clone(),
                max_dim,
                wake: ctx.clone(),
            });
        }
        ImgTexState::Loading
    }
}

/// Returns the EXIF orientation metadata embedded in encoded image bytes,
/// defaulting to `Orientation::NoTransforms` if absent or unsupported.
pub(crate) fn image_orientation(bytes: &[u8]) -> image::metadata::Orientation {
    use image::ImageDecoder as _;
    use image::metadata::Orientation;

    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_decoder().ok())
        .and_then(|mut d| d.orientation().ok())
        .unwrap_or(Orientation::NoTransforms)
}

/// Returns display `(width, height)` after applying EXIF orientation transposition
/// (`Rotate90`, `Rotate270`, `Rotate90FlipH`, `Rotate270FlipH` swap width and height).
pub(crate) fn oriented_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    use image::ImageDecoder as _;
    use image::metadata::Orientation;

    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => Some((h, w)),
        _ => Some((w, h)),
    }
}

impl SheetApp {
    /// 获取或后台异步解码 ZIP 图片纹理（多线程按需降采样 + 192MB 显存预算 LRU）
    pub(super) fn img_texture_state(
        &mut self,
        key: &str,
        part: &str,
        max_dim: u32,
        sync_now: bool,
        ctx: &egui::Context,
    ) -> ImgTexState {
        let doc_uid = self.doc_uid;
        let path = self.wb.path.clone();
        self.caches.img_cache
            .get_or_request_part(doc_uid, key, path.as_deref(), part, max_dim, sync_now, ctx)
    }

    /// 内存字节的图片纹理（新插入、尚未保存；多线程按需降采样 + 显存预算 LRU）
    pub(super) fn mem_texture_state(
        &mut self,
        key: &str,
        bytes: &std::sync::Arc<Vec<u8>>,
        max_dim: u32,
        sync_now: bool,
        ctx: &egui::Context,
    ) -> ImgTexState {
        let doc_uid = self.doc_uid;
        self.caches.img_cache
            .get_or_request_mem(doc_uid, key, bytes, max_dim, sync_now, ctx)
    }
}

#[cfg(test)]
pub(crate) fn make_exif_jpeg_for_test(w: u32, h: u32, orientation: u8) -> Vec<u8> {
    let mut img = image::RgbImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            // Paint the raw top-left quadrant red and everything else blue so orientation
            // rotation can be verified by pixel position as well as dimensions.
            let px = if x < w / 2 && y < h / 2 {
                image::Rgb([240, 20, 20])
            } else {
                image::Rgb([20, 60, 220])
            };
            img.put_pixel(x, y, px);
        }
    }
    let mut raw = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut raw, image::ImageFormat::Jpeg)
        .expect("encode test jpeg");
    let jpeg = raw.into_inner();
    assert!(jpeg.starts_with(&[0xFF, 0xD8]), "expected JPEG SOI");

    // Build minimal little-endian EXIF APP1 segment containing Orientation tag (0x0112).
    let mut app1 = Vec::with_capacity(36);
    app1.extend_from_slice(&[0xFF, 0xE1]);
    app1.extend_from_slice(&(34u16).to_be_bytes());
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(b"II");
    app1.extend_from_slice(&42u16.to_le_bytes());
    app1.extend_from_slice(&8u32.to_le_bytes());
    app1.extend_from_slice(&1u16.to_le_bytes());
    app1.extend_from_slice(&0x0112u16.to_le_bytes());
    app1.extend_from_slice(&3u16.to_le_bytes());
    app1.extend_from_slice(&1u32.to_le_bytes());
    app1.extend_from_slice(&[orientation, 0, 0, 0]);
    app1.extend_from_slice(&0u32.to_le_bytes());

    let mut out = Vec::with_capacity(jpeg.len() + app1.len());
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&app1);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[cfg(test)]
mod img_cache_tests {
    use super::{IMG_CACHE_MAX, ImgCache, WorkerZipReader, make_exif_jpeg_for_test};

    #[test]
    fn img_cache_evicts_lru_over_bound() {
        let mut cache = ImgCache::default();
        for i in 0..(IMG_CACHE_MAX + 12) {
            cache.insert_lru(format!("k{i}"), None);
        }
        assert_eq!(cache.entries.len(), IMG_CACHE_MAX);
        assert_eq!(cache.lru.len(), IMG_CACHE_MAX);
        // Earliest 12 keys were evicted; newest key remains.
        assert!(!cache.entries.contains_key("k0"));
        assert!(!cache.entries.contains_key("k11"));
        assert!(cache.entries.contains_key("k12"));
        assert!(cache.entries.contains_key(&format!("k{}", IMG_CACHE_MAX + 11)));

        // Touching k12 moves it to MRU so next insert evicts k13 instead of k12.
        cache.touch_lru("k12");
        cache.insert_lru("k_extra".into(), None);
        assert_eq!(cache.entries.len(), IMG_CACHE_MAX);
        assert!(cache.entries.contains_key("k12"));
        assert!(!cache.entries.contains_key("k13"));
        assert!(cache.entries.contains_key("k_extra"));
    }

    #[test]
    fn img_cache_forget_document_evicts_exclusive_entries_and_preserves_shared() {
        let mut cache = ImgCache::default();
        cache.tag_doc("doc1_only", 1);
        cache.insert_lru("doc1_only".into(), None);
        cache.entry_bytes.insert("doc1_only".into(), 4096);
        cache.bytes_used += 4096;

        cache.tag_doc("shared_key", 1);
        cache.tag_doc("shared_key", 2);
        cache.insert_lru("shared_key".into(), None);
        cache.entry_bytes.insert("shared_key".into(), 2048);
        cache.bytes_used += 2048;

        cache.tag_doc("doc2_only", 2);
        cache.insert_lru("doc2_only".into(), None);
        cache.in_flight.insert("doc1_inflight".into());
        cache.tag_doc("doc1_inflight", 1);

        cache.forget_document(1);
        assert!(!cache.entries.contains_key("doc1_only"));
        assert!(!cache.in_flight.contains("doc1_inflight"));
        assert!(cache.entries.contains_key("shared_key"));
        assert!(cache.entries.contains_key("doc2_only"));
        assert_eq!(cache.bytes_used, 2048);

        cache.forget_document(2);
        assert!(cache.entries.is_empty());
        assert!(cache.lru.is_empty());
        assert_eq!(cache.bytes_used, 0);
    }

    #[test]
    fn worker_zip_reader_reuses_archive_invalidates_and_releases_handle() {
        let env = crate::test_env::TestEnv::new("img-cache-zip-reuse");
        let path = env.path("media.xlsx");
        let make_zip = |p: &std::path::Path, extra: &[u8]| -> (String, String) {
            let mut wb = sheetcore::Workbook::new_blank();
            let p1 = sheetcore::pic_write::memory_part(b"PNG_ONE", "png");
            let p2 = sheetcore::pic_write::memory_part(extra, "png");
            wb.sheets[0].pictures.push(sheetcore::pic::Picture {
                rect: (0, 0, 1, 1),
                name: "P1".into(),
                part: p1.clone(),
                data: Some(std::sync::Arc::new(b"PNG_ONE".to_vec())),
                ..Default::default()
            });
            wb.sheets[0].pictures.push(sheetcore::pic::Picture {
                rect: (2, 0, 3, 1),
                name: "P2".into(),
                part: p2.clone(),
                data: Some(std::sync::Arc::new(extra.to_vec())),
                ..Default::default()
            });
            wb.sheets[0].pictures_dirty = true;
            sheetcore::xlsx::save_atomic(p, &wb).unwrap();
            let loaded = sheetcore::xlsx::load(p).unwrap();
            (
                loaded.sheets[0].pictures[0].part.clone(),
                loaded.sheets[0].pictures[1].part.clone(),
            )
        };
        let (part1, part2) = make_zip(&path, b"PNG_TWO");
        let mut reader = WorkerZipReader::default();
        let b1 = reader.read_part(&path, &part1).expect("part1");
        let b2 = reader.read_part(&path, &part2).expect("part2");
        assert_eq!(b1, b"PNG_ONE");
        assert_eq!(b2, b"PNG_TWO");
        assert_eq!(reader.open_count, 1, "two reads from same zip must reuse open archive");

        // Drop handle so Windows file rename / rewrite is never blocked.
        reader.drop_handle();
        assert!(!reader.has_open_handle());
        let renamed = env.path("media-renamed.xlsx");
        std::fs::rename(&path, &renamed).expect("file handle must be closed for rename");

        // Reopen on new path, then force length mismatch to verify cache invalidation without explicit drop.
        let _ = reader.read_part(&renamed, &part1).expect("reopen");
        assert_eq!(reader.open_count, 2);
        if let Some(c) = reader.cached.as_mut() {
            c.len = c.len.wrapping_add(1);
        }
        let _ = reader.read_part(&renamed, &part2).expect("reopen on len change");
        assert_eq!(reader.open_count, 3);

        // Rewrite file with longer payload after releasing handle and verify fresh bytes.
        reader.drop_handle();
        let (_, part2_new) = make_zip(&renamed, b"PNG_TWO_UPDATED_LONGER");
        let b2_new = reader.read_part(&renamed, &part2_new).expect("updated part2");
        assert_eq!(b2_new, b"PNG_TWO_UPDATED_LONGER");
        assert_eq!(reader.open_count, 4);
    }

    #[test]
    fn exif_orientation_swaps_dimensions_and_decodes_upright_before_resize() {
        // Raw 40x20 landscape JPEG tagged Orientation=6 (90 deg CW -> 20x40 portrait).
        let rot90 = make_exif_jpeg_for_test(40, 20, 6);
        assert_eq!(super::oriented_dimensions(&rot90), Some((20, 40)));

        let decoded = ImgCache::decode_color_image(&rot90, 1024).expect("decode rot90");
        assert_eq!(decoded.size, [20, 40], "Orientation=6 must produce upright portrait texture");
        // Raw top-left red quadrant rotates 90 deg CW to top-right quadrant.
        let top_right = decoded.pixels[18 + 2 * 20];
        let top_left = decoded.pixels[2 + 2 * 20];
        assert!(
            top_right.r() > 150 && top_right.b() < 100,
            "expected top-right pixel red after 90 CW rotation, got {top_right:?}"
        );
        assert!(
            top_left.b() > 150 && top_left.r() < 100,
            "expected top-left pixel blue after 90 CW rotation, got {top_left:?}"
        );

        // Downscaling with max_dim must preserve upright portrait aspect ratio.
        let resized = ImgCache::decode_color_image(&rot90, 16).expect("decode resized");
        assert_eq!(resized.size, [8, 16]);

        // Orientation=8 (270 deg CW), 5 (Rotate90FlipH), 7 (Rotate270FlipH) also swap W/H.
        for orient in [5u8, 6, 7, 8] {
            let bytes = make_exif_jpeg_for_test(40, 20, orient);
            assert_eq!(
                super::oriented_dimensions(&bytes),
                Some((20, 40)),
                "orientation {orient} must swap W/H"
            );
        }
        // Non-transposing orientations preserve W/H.
        for orient in [1u8, 2, 3, 4] {
            let bytes = make_exif_jpeg_for_test(40, 20, orient);
            assert_eq!(
                super::oriented_dimensions(&bytes),
                Some((40, 20)),
                "orientation {orient} must keep W/H"
            );
        }
    }
}
