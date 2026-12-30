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
    running: std::collections::HashSet<DecodeTicket>,
    closed: bool,
}

impl ImgJobQueue {
    fn start_next(&mut self) -> Option<ImgDecodeJob> {
        let job = self.queue.pop_front()?;
        self.running.insert(job.ticket().clone());
        Some(job)
    }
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

type DecodeTicket = (String, u64);
type DecodeResult = (DecodeTicket, Option<egui::ColorImage>);
type SourceSize = std::sync::Arc<std::sync::OnceLock<(u32, u32)>>;

enum ImgDecodeJob {
    ZipPart {
        source_size: SourceSize,
        key: DecodeTicket,
        doc_uid: u64,
        wb_path: PathBuf,
        part: String,
        max_dim: u32,
        wake: egui::Context,
    },
    MemBytes {
        key: DecodeTicket,
        bytes: std::sync::Arc<Vec<u8>>,
        max_dim: u32,
        wake: egui::Context,
    },
}

impl ImgDecodeJob {
    fn ticket(&self) -> &DecodeTicket {
        match self {
            Self::ZipPart { key, .. } | Self::MemBytes { key, .. } => key,
        }
    }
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
    source_sizes: HashMap<String, SourceSize>,
    entry_docs: HashMap<String, Vec<u64>>,
    bytes_used: usize,
    lru: std::collections::VecDeque<String>,
    in_flight: HashMap<String, u64>,
    next_ticket: u64,
    // A weak handle identifies an in-memory asset without retaining its pixel bytes.
    memory_assets: HashMap<String, std::sync::Weak<Vec<u8>>>,
    job_tx: Option<ImgJobSender>,
    done_rx: Option<std::sync::mpsc::Receiver<DecodeResult>>,
}

impl Drop for ImgCache {
    fn drop(&mut self) {
        if let Some(tx) = self.job_tx.take()
            && let Ok(mut q) = tx.shared.0.lock()
        {
            q.closed = true;
            q.queue.clear();
            q.running.clear();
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
        Self::decode_with_size(bytes, max_dim, None)
    }

    fn decode_with_size(bytes: &[u8], max_dim: u32, size: Option<&SourceSize>) -> Option<egui::ColorImage> {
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
        if let Some(slot) = size {
            let _ = slot.set((w, h));
        }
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
            let (dtx, drx) = std::sync::mpsc::channel::<DecodeResult>();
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
                        let mut zip_owner = None;
                        loop {
                            let job = {
                                let (lock, cvar) = &*shared_c;
                                let Ok(mut q) = lock.lock() else { break };
                                loop {
                                    if let Some(j) = q.start_next() {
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
                                    source_size,
                                    key,
                                    doc_uid,
                                    wb_path,
                                    part,
                                    max_dim,
                                    wake,
                                } => {
                                    if zip_owner != Some(doc_uid) {
                                        zip_reader.drop_handle();
                                        zip_owner = Some(doc_uid);
                                    }
                                    let decoded = zip_reader
                                        .read_part(&wb_path, &part)
                                        .and_then(|bytes| Self::decode_with_size(&bytes, max_dim, Some(&source_size)));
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
                            // Serialize only the nonblocking send with retirement. No image
                            // decoding or repaint callback runs under the queue lock.
                            {
                                let Ok(mut q) = shared_c.0.lock() else { break };
                                if !q.running.remove(&key) {
                                    drop(q);
                                    zip_reader.drop_handle();
                                    continue;
                                }
                                if dtx_c.send((key, img)).is_err() {
                                    break;
                                }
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
                    self.source_sizes.remove(&evict);
                    self.entry_docs.remove(&evict);
                    self.memory_assets.remove(&evict);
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
        // Retire both pending and running tickets before draining delivered replies.
        // After the last document closes, the canvas may never poll again.
        if let Some(tx) = &self.job_tx
            && let Ok(mut q) = tx.shared.0.lock()
        {
            q.queue.retain(|job| !evict_set.contains(job.ticket().0.as_str()));
            q.running.retain(|(name, _)| !evict_set.contains(name.as_str()));
        }
        self.lru.retain(|k| !evict_set.contains(k.as_str()));
        for key in &evicted {
            self.entries.remove(key);
            self.source_sizes.remove(key);
            self.memory_assets.remove(key);
            self.in_flight.remove(key);
            if let Some(b) = self.entry_bytes.remove(key) {
                self.bytes_used = self.bytes_used.saturating_sub(b);
            }
        }
        self.discard_retired_results();
    }

    fn discard_retired_results(&self) {
        if self.in_flight.is_empty() && let Some(rx) = &self.done_rx {
            for _ in rx.try_iter() {}
        }
    }

    /// A synchronous replacement can be evicted before the tab closes. Retire
    /// the old ticket now, while this key still has a document association.
    fn cancel_decode(&mut self, key: &str) {
        let Some(ticket) = self.in_flight.remove(key) else { return };
        self.source_sizes.remove(key);
        if let Some(tx) = &self.job_tx
            && let Ok(mut q) = tx.shared.0.lock()
        {
            let old = (key.to_owned(), ticket);
            if !q.running.remove(&old) {
                q.queue.retain(|job| job.ticket() != &old);
            }
        }
        self.discard_retired_results();
    }

    fn begin_decode(&mut self, key: &str) -> Option<DecodeTicket> {
        if self.in_flight.contains_key(key) {
            return None;
        }
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.in_flight.insert(key.to_owned(), self.next_ticket);
        Some((key.to_owned(), self.next_ticket))
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        let mut ready = Vec::new();
        if let Some(rx) = &self.done_rx {
            while let Ok(item) = rx.try_recv() {
                ready.push(item);
            }
        }
        for ((key, ticket), img) in ready {
            if self.in_flight.get(&key) != Some(&ticket) {
                // A retired request cannot consume a newer request for the same path/key.
                continue;
            }
            self.in_flight.remove(&key);
            let tex = img.map(|color| {
                ctx.load_texture(key.clone(), color, egui::TextureOptions::LINEAR)
            });
            self.insert_lru(key, tex);
        }
    }

    pub(crate) fn zip_source_size(&self, doc_uid: u64, key: &str) -> Option<(u32, u32)> {
        self.source_sizes
            .get(&format!("zip/{doc_uid}/{key}"))?
            .get()
            .copied()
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
            self.cancel_decode(key);
            self.insert_lru(key.to_owned(), None);
            return ImgTexState::Failed;
        };
        if sync_now {
            self.cancel_decode(key);
            let source_size = SourceSize::default();
            let loaded = sheetcore::pic::read_part(path, part)
                .and_then(|bytes| Self::decode_with_size(&bytes, max_dim, Some(&source_size)))
                .map(|color| ctx.load_texture(key.to_owned(), color, egui::TextureOptions::LINEAR));
            self.source_sizes.insert(key.to_owned(), source_size);
            self.insert_lru(key.to_owned(), loaded.clone());
            return match loaded {
                Some(t) => ImgTexState::Ready(t),
                None => ImgTexState::Failed,
            };
        }
        if let Some(ticket) = self.begin_decode(key) {
            let source_size = SourceSize::default();
            self.source_sizes.insert(key.to_owned(), source_size.clone());
            let tx = self.ensure_worker();
            tx.send(ImgDecodeJob::ZipPart {
                source_size,
                key: ticket,
                doc_uid,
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
            self.cancel_decode(key);
            let loaded = Self::decode_color_image(bytes, max_dim)
                .map(|color| ctx.load_texture(key.to_owned(), color, egui::TextureOptions::LINEAR));
            self.insert_lru(key.to_owned(), loaded.clone());
            return match loaded {
                Some(t) => ImgTexState::Ready(t),
                None => ImgTexState::Failed,
            };
        }
        if let Some(ticket) = self.begin_decode(key) {
            let tx = self.ensure_worker();
            tx.send(ImgDecodeJob::MemBytes {
                key: ticket,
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
        let key = format!("zip/{doc_uid}/{key}");
        self.caches.img_cache
            .get_or_request_part(doc_uid, &key, path.as_deref(), part, max_dim, sync_now, ctx)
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
        let cache = &mut self.caches.img_cache;
        // A collaboration content digest can be shared across workbooks. Plain part
        // names and lengths are only hints, even after undo within the same tab.
        let owned;
        let key = if key.starts_with("media#") {
            key
        } else {
            owned = format!("mem/{doc_uid}/{key}");
            let handle = std::sync::Arc::downgrade(bytes);
            if !cache.memory_assets.get(&owned).is_some_and(|old| old.ptr_eq(&handle)) {
                if cache.memory_assets.insert(owned.clone(), handle).is_some() {
                    cache.entries.remove(&owned);
                    cache.cancel_decode(&owned);
                    cache.lru.retain(|entry| entry != &owned);
                    if let Some(n) = cache.entry_bytes.remove(&owned) {
                        cache.bytes_used = cache.bytes_used.saturating_sub(n);
                    }
                }
            }
            &owned
        };
        cache.get_or_request_mem(doc_uid, key, bytes, max_dim, sync_now, ctx)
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
        cache.begin_decode("doc1_inflight").unwrap();
        cache.tag_doc("doc1_inflight", 1);

        cache.forget_document(1);
        assert!(!cache.entries.contains_key("doc1_only"));
        assert!(!cache.in_flight.contains_key("doc1_inflight"));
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

#[cfg(test)]
mod texture_receipts {
    use super::SheetApp;
    use crate::test_env::TestEnv;
    use eframe::egui::{self, Context, Event, Key, Modifiers, Pos2, Rect, TextureId};
    use sheetcore::{model::Workbook, xlsx};
    use std::{
        collections::HashMap,
        path::Path,
        time::{Duration, Instant},
    };

    fn color(rgb: [u8; 3]) -> char {
        match rgb {
            [255, 0, 0] => 'R',
            [0, 0, 255] => 'B',
            _ => '?',
        }
    }

    fn pixel(bytes: &[u8]) -> char {
        color(
            image::load_from_memory(bytes)
                .unwrap()
                .to_rgb8()
                .get_pixel(0, 0)
                .0,
        )
    }

    fn image(red: bool) -> Vec<u8> {
        let rgb = if red { [255, 0, 0] } else { [0, 0, 255] };
        let mut dst = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(136, 108, image::Rgb(rgb))
            .write_to(&mut dst, image::ImageFormat::Png)
            .unwrap();
        // 用标准 tEXt 分块使红、蓝两张合法 PNG 均为 44,240 字节。
        let mut bytes = dst.into_inner();
        let iend = bytes.split_off(bytes.len() - 12);
        assert_eq!(&iend[4..8], b"IEND");
        let size = 44_240 - bytes.len() - iend.len() - 12;
        bytes.extend((size as u32).to_be_bytes());
        let first = bytes.len();
        bytes.extend_from_slice(b"tEXtNote\0");
        bytes.resize(first + 4 + size, b'a');
        let mut crc = u32::MAX;
        for b in &bytes[first..] {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xedb88320
                };
            }
        }
        bytes.extend((!crc).to_be_bytes());
        bytes.extend(iend);
        assert_eq!(bytes.len(), 44_240);
        assert_eq!(pixel(&bytes), color(rgb));
        bytes
    }

    fn files(a: &Path, b: &Path, reverse: bool) -> (Vec<u8>, Vec<u8>) {
        let first = image(!reverse);
        let second = image(reverse);
        let mut w = Workbook::new_blank();
        let part = sheetcore::pic_write::memory_part(&first, "png");
        w.sheet_mut(0).pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 5, 1),
            name: "Icon".into(),
            ext: "png".into(),
            part: part.clone(),
            data: Some(std::sync::Arc::new(first.clone())),
            ..Default::default()
        });
        w.sheet_mut(0).pictures_dirty = true;
        xlsx::save_atomic(a, &w).unwrap();
        std::fs::copy(a, b).unwrap();
        sheetcore::patch::rewrite_zip_where(b, |n| n == part, |_, _| second.clone()).unwrap();
        for (path, expected) in [(a, &first), (b, &second)] {
            let opened = xlsx::load(path).unwrap();
            assert_eq!(opened.sheet(0).pictures[0].part, part);
            assert_eq!(&raw(&opened), expected);
        }
        (first, second)
    }

    fn raw(w: &Workbook) -> Vec<u8> {
        assert_eq!(w.sheet(0).pictures.len(), 1);
        w.read_picture_bytes(&w.sheet(0).pictures[0]).unwrap()
    }
    struct Ui {
        a: Box<SheetApp>,
        ctx: Context,
        size: egui::Vec2,
        labels: Vec<(String, Pos2)>,
        tex: HashMap<TextureId, char>,
        draw: Vec<(TextureId, char, Rect)>,
        saved: bool,
        deleted: bool,
    }
    impl Ui {
        fn new(width: f32, height: f32) -> Self {
            let ctx = Context::default();
            crate::install_fonts(&ctx);
            crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
            let mut a = SheetApp::new_with_context(&ctx, None);
            a.app.prefs.lang = crate::i18n::AppLang::ZhCn as u8;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.local_history = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            a.app.prefs.name_onboarded = true;
            Self {
                a,
                ctx,
                size: egui::vec2(width, height),
                labels: vec![],
                tex: Default::default(),
                draw: vec![],
                saved: false,
                deleted: false,
            }
        }
        fn frame(&mut self, events: Vec<Event>) {
            self.frame_drop(events, None);
        }
        fn frame_drop(&mut self, events: Vec<Event>, file: Option<&Path>) {
            let modifiers = events
                .iter()
                .find_map(|e| match e {
                    Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let dropped_files = file
                .map(|f| {
                    vec![egui::DroppedFile {
                        path: Some(f.to_path_buf()),
                        ..Default::default()
                    }]
                })
                .unwrap_or_default();
            let input = egui::RawInput {
                dropped_files,
                events,
                modifiers,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let out = self.ctx.run(input, |ctx| {
                eframe::App::update(&mut *self.a, ctx, &mut frame)
            });
            for (id, d) in &out.textures_delta.set {
                if *id != TextureId::default()
                    && let egui::ImageData::Color(img) = &d.image
                    && let Some(first) = img.pixels.first()
                {
                    let [r, g, b, _] = first.to_array();
                    let c = color([r, g, b]);
                    if c != '?' {
                        assert!(img.pixels.iter().all(|p| p == first));
                        self.tex.insert(*id, c);
                    }
                }
            }
            fn collect(s: &egui::Shape, clip: Rect, ui: &mut Ui) {
                match s {
                    egui::Shape::Text(t) => {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        if clip.contains(p) {
                            let label = t.galley.text().to_string();
                            ui.saved |= label == "已保存";
                            ui.deleted |= label == "已删除图片";
                            ui.labels.push((label, p));
                        }
                    }
                    egui::Shape::Mesh(m) if clip.contains(m.calc_bounds().center()) => {
                        if let Some(c) = ui.tex.get(&m.texture_id) {
                            ui.draw.push((m.texture_id, *c, m.calc_bounds()));
                        }
                    }
                    egui::Shape::Vec(v) => {
                        for x in v {
                            collect(x, clip, ui)
                        }
                    }
                    _ => {}
                }
            }
            self.draw.clear();
            self.labels.clear();
            for s in out.shapes {
                collect(&s.shape, s.clip_rect, self);
            }
            assert!(self.a.net.is_none());
        }
        fn still(&mut self, n: usize) {
            for _ in 0..n {
                self.frame(vec![]);
                std::thread::sleep(Duration::from_millis(6));
            }
        }
        fn until(&mut self, step: &str, p: impl Fn(&Self) -> bool) {
            let t = Instant::now();
            let mut n = 0;
            while n < 4 {
                self.still(1);
                if p(self)
                    && !self.a.tasks.busy
                    && !self.a.tasks.recalc_pending()
                    && !self.a.has_pending_save()
                    && self.a.caches.img_cache.in_flight.is_empty()
                {
                    n += 1;
                } else {
                    n = 0;
                }
                assert!(
                    t.elapsed().as_secs() < 8,
                    "step={step} pictures={} draw={:?} viewer={} selected={:?}",
                    self.a.wb.sheet(0).pictures.len(),
                    self.draw,
                    self.has_viewer(),
                    self.a.interaction.selected_picture()
                );
            }
        }
        fn open(&mut self, path: &Path, second_tab: bool) {
            self.still(4);
            self.frame_drop(
                vec![Event::PointerMoved(egui::pos2(320., 300.))],
                Some(path),
            );
            let t = Instant::now();
            while self.a.wb.path.as_deref() != Some(path)
                || self.a.tasks.open_rx.is_some()
                || (self.draw.is_empty() && self.a.caches.img_cache.in_flight.is_empty())
            {
                self.still(1);
                assert!(t.elapsed().as_secs() < 8, "first image after file drop");
            }
            assert_eq!(self.a.wb.path.as_deref(), Some(path));
            assert!(!self.a.wb.dirty);
            assert_eq!(self.a.workspace.active_tab, if second_tab { 1 } else { 0 });
        }
        fn pos(&self, s: &str) -> Option<Pos2> {
            self.labels
                .iter()
                .rev()
                .find(|(x, _)| x == s)
                .map(|(_, p)| *p)
        }
        fn point(&mut self, pos: Pos2) {
            self.frame(vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.frame(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ]);
            }
            self.frame(vec![Event::PointerGone]);
        }
        fn key(&mut self, key: Key, ctrl: bool) -> bool {
            let mut saving = false;
            for pressed in [true, false] {
                self.frame(vec![Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: Modifiers {
                        ctrl,
                        command: ctrl,
                        ..Default::default()
                    },
                }]);
                saving |= self.a.has_pending_save();
            }
            saving
        }
        fn cell(&self, r: u32, c: u32) -> Pos2 {
            let snap = self.a.interaction.last_grid_hit.as_ref().unwrap();
            let (cols, rows) = self.a.view_axes();
            snap.rect.min
                + snap.header
                + egui::vec2(
                    cols.pos(c) + cols.size(c) * 0.5,
                    rows.pos(r) + rows.size(r) * 0.5,
                )
                - self.a.doc.view.scroll
        }
        fn grid(&mut self) -> char {
            self.until("grid", |x| !x.has_viewer() && x.draw.len() == 1);
            self.draw[0].1
        }
        fn select(&mut self) {
            self.grid();
            if self.a.interaction.selected_picture() != Some(0) {
                self.point(self.draw[0].2.center());
            }
            self.until("toolbar", |x| {
                x.pos("查看大图").is_some() && x.a.interaction.selected_picture() == Some(0)
            });
        }
        fn has_viewer(&self) -> bool {
            self.a.dialogs.data.image_viewer.is_some()
        }
        fn undo(&mut self) {
            assert!(self.a.wb.sheet(0).pictures[0].data.is_none());
            self.select();
            self.deleted = false;
            self.key(Key::Delete, false);
            self.until("del", |x| {
                x.a.wb.sheet(0).pictures.is_empty() && x.draw.is_empty()
            });
            self.key(Key::Z, true);
            self.grid();
            assert!(self.a.wb.sheet(0).pictures[0].data.is_some());
        }

        fn look(&mut self, expected: &[u8]) {
            assert_eq!(raw(&self.a.wb), expected);
            assert_eq!(self.grid(), pixel(expected));
            self.select();
            self.point(self.pos("查看大图").unwrap());
            for key in [None, Some(Key::Num1), Some(Key::Num0)] {
                if let Some(k) = key {
                    self.key(k, false);
                }
                self.until("viewer", |v| v.has_viewer() && v.draw.len() == 2);
                assert_eq!(
                    self.a.dialogs.data.image_viewer.as_ref().unwrap().doc_uid,
                    self.a.doc_uid
                );
                assert!(
                    self.draw.iter().all(|(_, c, _)| *c == pixel(expected)),
                    "{:?}",
                    self.draw
                );
            }
            self.key(Key::Escape, false);
            assert_eq!(self.grid(), pixel(expected));
        }

        fn export(&mut self, path: &Path, folder: &Path, src: &[u8]) {
            std::fs::create_dir(folder).unwrap();
            self.a.ribbon_action("ExportSheetImages", &self.ctx);
            let d = self.a.dialogs.data.batch_image_tools.as_mut().unwrap();
            d.set_export_folder(folder.to_path_buf());
            d.export_opts.naming_cols = vec![];
            assert_eq!(
                d.export_opts.scope,
                sheetcore::image_batch::ExportScope::CurrentSheet
            );
            assert_eq!(
                d.export_opts.format,
                sheetcore::image_batch::ExportFormat::Original
            );
            self.until("export dialog", |x| x.pos("导出 1 张图片").is_some());
            self.point(self.pos("导出 1 张图片").unwrap());
            self.until("exported", |x| {
                x.labels.iter().any(|(s, _)| s.starts_with("成功导出"))
            });
            let files = std::fs::read_dir(folder)
                .unwrap()
                .map(|f| f.unwrap().path())
                .collect::<Vec<_>>();
            assert_eq!(files.len(), 1);
            let bytes = std::fs::read(&files[0]).unwrap();
            self.point(self.pos("关闭").unwrap());
            self.until("closed", |x| x.a.dialogs.data.batch_image_tools.is_none());
            self.grid();
            assert_eq!(bytes, src);
            let (r, c) = (17, 6);
            let p = self.cell(r, c);
            assert!(!self.draw[0].2.contains(p));
            self.point(p);
            self.frame(vec![Event::Text("2027".to_string())]);
            self.key(Key::Enter, false);
            self.until("marker", |x| x.a.wb.display_cell(0, r, c) == "2027");
            self.key(Key::S, true);
            self.until("Ctrl+S", |v| !v.a.wb.dirty && !v.a.has_pending_save());
            assert_eq!(self.a.wb.path.as_deref(), Some(path));
            let fresh = xlsx::load(path).unwrap();
            assert_eq!(fresh.display_cell(0, 17, 6), "2027");
            assert_eq!(raw(&fresh), src);
            self.look(src);
        }
    }

    #[test]
    fn same_part_and_length_across_tabs_do_not_alias_after_picture_undo() {
        let env = TestEnv::new("picture-two-tabs");
        let _display_guard = env.chinese_controls();

        env.sc("SC_AUTO_SHARE", "0");
        for reverse in [false, true] {
            let a = env.path(&format!("a-{reverse}.xlsx"));
            let b = env.path(&format!("b-{reverse}.xlsx"));
            let (first, second) = files(&a, &b, reverse);
            let mut v = Ui::new(1760., 1140.);
            v.open(&a, false);
            assert_eq!(v.grid(), pixel(&first));
            v.undo();
            v.look(&first);
            v.open(&b, true);
            assert_eq!(v.grid(), pixel(&second));
            v.undo();
            v.look(&second);
            v.export(&b, &env.path(&format!("out-{reverse}")), &second);
            let uid = v.a.doc_uid;
            v.key(Key::W, true);
            v.until("closed", |v| v.a.wb.path.as_deref() == Some(a.as_path()));
            assert_eq!(v.grid(), pixel(&first));
            v.open(&b, true);
            assert_ne!(v.a.doc_uid, uid);
            v.look(&second);
        }
    }

    #[test]
    fn delayed_decode_cannot_take_the_slot_of_a_reopened_file() {
        let env = TestEnv::new("picture-same-path");
        let _display_guard = env.chinese_controls();

        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("actual.xlsx");
        let other = env.path("replacement.xlsx");
        let (_, blue) = files(&path, &other, false);
        let mut v = Ui::new(1760., 1140.);
        // 只延后回执送达，解码、关闭、重开和再绘制用真实入口。
        let _ = v.a.caches.img_cache.ensure_worker();
        let done = v.a.caches.img_cache.done_rx.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        v.a.caches.img_cache.done_rx = Some(rx);
        v.open(&path, false);
        let uid = v.a.doc_uid;
        assert_eq!(v.a.caches.img_cache.in_flight.len(), 1);
        let old = done.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(old.1.as_ref().unwrap().pixels[0], egui::Color32::RED);
        v.key(Key::W, true);
        v.until("closed", |v| {
            !v.a.workspace.has_open_workbook || v.a.wb.path.as_deref() != Some(path.as_path())
        });
        assert!(v.a.caches.img_cache.in_flight.is_empty());
        std::fs::rename(&path, env.path("former.xlsx")).unwrap();
        std::fs::rename(&other, &path).unwrap();
        v.open(&path, false);
        assert_ne!(v.a.doc_uid, uid);
        let new = done.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(new.1.as_ref().unwrap().pixels[0], egui::Color32::BLUE);
        assert_eq!(v.a.caches.img_cache.in_flight.len(), 1);
        tx.send(old).unwrap();
        v.a.caches.img_cache.poll(&v.ctx);
        assert_eq!(
            v.a.caches.img_cache.in_flight.len(),
            1,
            "旧回执不能移除重开的请求"
        );
        v.frame(vec![]);
        assert!(v.draw.is_empty());
        tx.send(new).unwrap();
        v.a.caches.img_cache.poll(&v.ctx);
        assert!(v.a.caches.img_cache.in_flight.is_empty());
        v.a.caches.img_cache.done_rx = Some(done);
        v.look(&blue);
        v.export(&path, &env.path("out"), &blue);
    }
}

#[cfg(test)]
mod m5p2b_s_view;
