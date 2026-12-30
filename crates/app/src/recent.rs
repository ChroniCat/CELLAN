//! 最近打开的文件 + 启动页数据。
//!
//! 存 `%LOCALAPPDATA%\CELLAN\recent.txt`，一行一个路径（以 `*` 开头表示已固定），新的在上面。
//! 不自动删除条目；手动清理时，共享盘断开的条目保留给用户。支持固定/取消固定与手动移除。

use std::path::{Path, PathBuf};

mod shell;
pub(crate) use shell::ShellAction;

pub const MAX: usize = 24;

/// 每类用户触发的文件操作只允许一个阻塞调用在途，断线共享盘不占用工作簿保存线程。
pub(crate) fn spawn_file_action(
    busy: &'static std::sync::atomic::AtomicBool,
    job: impl FnOnce() + Send + 'static,
) -> Result<(), &'static str> {
    use crate::i18n::pick;
    use std::sync::atomic::{AtomicBool, Ordering};
    struct InFlight(&'static AtomicBool);
    impl Drop for InFlight {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    if busy.swap(true, Ordering::AcqRel) {
        return Err(pick("上一项操作尚未结束，请稍后重试", "The previous operation is still active"));
    }
    let guard = InFlight(busy);
    std::thread::Builder::new().name("home-file-action".into()).spawn(move || {
        let _guard = guard;
        job();
    }).map(|_| ()).map_err(|_| pick("无法启动文件操作", "Could not start file operation"))
}

/// 用于界面和资源管理器的路径表示。不要 canonicalize 离线共享盘。
pub(crate) fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', r"\");
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw
    }
}

/// 单帧最多上传的首页缩略图 GPU 纹理数，避免一次性上传尖峰。
pub(crate) const THUMB_UPLOAD_BUDGET_PER_FRAME: usize = 4;
const THUMB_QUEUE_CAP: usize = MAX * 2;

/// Windows 脱机 / 云按需占位文件属性位（OneDrive Files On-Demand 等 Cloud Filter 提供程序）。
pub(crate) const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
pub(crate) const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub(crate) const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
pub(crate) const CLOUD_PLACEHOLDER_MASK: u32 =
    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

/// 判断 Windows 文件属性是否包含脱机/云按需占位位（命中时严禁 `File::open`，避免触发同步回拉）。
/// 本地已下载的普通 OneDrive 文件不含上述占位位，可正常读取缩略图。
#[inline]
pub(crate) fn is_cloud_placeholder_attrs(attrs: u32) -> bool {
    (attrs & CLOUD_PLACEHOLDER_MASK) != 0
}

/// 缩略图扩展名白名单：仅 OOXML 容器（`.xlsx`/`.xlsm`/`.xltx`/`.xltm`）才可能含 `docProps/thumbnail.jpeg`，
/// `.xls`/`.csv` 等格式直接跳过，绝不 `File::open`。
pub(crate) fn is_thumbnail_supported_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("xlsx")
        || ext.eq_ignore_ascii_case("xlsm")
        || ext.eq_ignore_ascii_case("xltx")
        || ext.eq_ignore_ascii_case("xltm")
}

pub(crate) struct DecodedThumbnail {
    pub(crate) size: [usize; 2],
    pub(crate) rgba: Vec<u8>,
}

/// 在后台线程安全提取并缩放 OOXML 缩略图（绝不在 UI 绘制线程调用）。
pub(crate) fn load_thumbnail_rgba(path: &Path) -> Option<DecodedThumbnail> {
    if !is_thumbnail_supported_ext(path) || is_network_path(path) {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let md = std::fs::symlink_metadata(path).ok()?;
        if is_cloud_placeholder_attrs(md.file_attributes()) {
            return None;
        }
        if md.file_type().is_symlink() {
            let target_md = std::fs::metadata(path).ok()?;
            if is_cloud_placeholder_attrs(target_md.file_attributes()) || !target_md.is_file() {
                return None;
            }
        } else if !md.is_file() {
            return None;
        }
    }
    #[cfg(not(windows))]
    {
        if !path.is_file() {
            return None;
        }
    }
    let bytes = sheetcore::xlsx::read_part(path, "docProps/thumbnail.jpeg")?;
    let img = image::load_from_memory(&bytes).ok()?;
    let thumb = img.thumbnail(160, 120).to_rgba8();
    let w = thumb.width() as usize;
    let h = thumb.height() as usize;
    if w == 0 || h == 0 {
        return None;
    }
    Some(DecodedThumbnail {
        size: [w, h],
        rgba: thumb.into_raw(),
    })
}

/// 首页最近文件缩略图后台解码器：单工作线程、有界队列、去重，并在 `Drop` 时非阻塞发信号退出。
#[derive(Default)]
pub(crate) struct ThumbnailWorker {
    tx: Option<std::sync::mpsc::SyncSender<(PathBuf, eframe::egui::Context)>>,
    rx: Option<std::sync::mpsc::Receiver<(PathBuf, Option<DecodedThumbnail>)>>,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    in_flight: std::collections::HashSet<PathBuf>,
    ready: std::collections::VecDeque<(PathBuf, Option<DecodedThumbnail>)>,
    ready_paths: std::collections::HashSet<PathBuf>,
    // A path can remain in the list across a save, reopen or replacement.
    recent_version: (u64, u64),
    obsolete_requests: std::collections::HashSet<PathBuf>,
    #[cfg(test)]
    submitted_count: usize,
}

impl ThumbnailWorker {
    fn ensure_started(&mut self) -> bool {
        if self.tx.is_some() {
            return true;
        }
        let (work_tx, work_rx) =
            std::sync::mpsc::sync_channel::<(PathBuf, eframe::egui::Context)>(THUMB_QUEUE_CAP);
        let (res_tx, res_rx) =
            std::sync::mpsc::channel::<(PathBuf, Option<DecodedThumbnail>)>();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = std::sync::Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name("cellan-home-thumbs".into())
            .spawn(move || {
                while !worker_cancel.load(std::sync::atomic::Ordering::Acquire) {
                    let Ok((path, wake)) = work_rx.recv() else {
                        break;
                    };
                    if worker_cancel.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let decoded = load_thumbnail_rgba(&path);
                    if worker_cancel.load(std::sync::atomic::Ordering::Acquire)
                        || res_tx.send((path, decoded)).is_err()
                    {
                        break;
                    }
                    wake.request_repaint();
                }
            });
        match spawned {
            Ok(_handle) => {
                self.tx = Some(work_tx);
                self.rx = Some(res_rx);
                self.cancel = Some(cancel);
                true
            }
            Err(_) => false,
        }
    }

    /// Reuse the recent-list generation. Never stat a file or wait for a writer
    /// from paint, including on offline or mapped drives.
    fn invalidate_updates(
        &mut self,
        ctx: &eframe::egui::Context,
        thumbs: &mut std::collections::HashMap<PathBuf, Option<eframe::egui::TextureHandle>>,
    ) -> bool {
        let changes = match RECENT_IO_LOCK.try_lock() {
            Ok(changes) => changes,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(20));
                return false;
            }
        };
        let version = (changes.generation, changes.foreign_changes);
        let previous = self.recent_version;
        if version != previous {
            let stale = |path: &Path| {
                version.1 != previous.1 || changes.by_path.get(&normalize_path_for_compare(path))
                    .is_some_and(|&generation| generation > previous.0)
            };
            thumbs.retain(|path, _| !stale(path));
            self.ready_paths.retain(|path| !stale(path));
            self.ready.retain(|(path, _)| self.ready_paths.contains(path));
            self.obsolete_requests.extend(self.in_flight.iter().filter(|p| stale(p)).cloned());
            self.recent_version = version;
        }
        true
    }

    /// 非阻塞提交可见条目的缩略图解码请求；非白名单扩展名直接缓存 `None` 且不启线程、不触盘。
    pub(crate) fn request(
        &mut self,
        ctx: &eframe::egui::Context,
        path: &Path,
        thumbs: &mut std::collections::HashMap<PathBuf, Option<eframe::egui::TextureHandle>>,
    ) {
        if !self.invalidate_updates(ctx, thumbs)
            || thumbs.contains_key(path)
            || self.in_flight.contains(path)
            || self.ready_paths.contains(path)
        {
            return;
        }
        if !is_thumbnail_supported_ext(path) {
            thumbs.insert(path.to_path_buf(), None);
            return;
        }
        if !self.ensure_started() {
            thumbs.insert(path.to_path_buf(), None);
            return;
        }
        let Some(tx) = &self.tx else {
            return;
        };
        match tx.try_send((path.to_path_buf(), ctx.clone())) {
            Ok(()) => {
                self.in_flight.insert(path.to_path_buf());
                #[cfg(test)]
                {
                    self.submitted_count += 1;
                }
            }
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                // 队列满时不写缓存，待在途任务完成并唤醒重绘后由下一可见帧补发。
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                thumbs.insert(path.to_path_buf(), None);
            }
        }
    }

    /// 轮询后台解码结果并按 `max_uploads` 限额上传 GPU 纹理。
    /// 若仍有剩余待上传结果，调用 `ctx.request_repaint()` 延续到下一帧；队列空时保持 0 Hz 休眠。
    pub(crate) fn poll_uploads(
        &mut self,
        ctx: &eframe::egui::Context,
        thumbs: &mut std::collections::HashMap<PathBuf, Option<eframe::egui::TextureHandle>>,
        max_uploads: usize,
    ) -> usize {
        if !self.invalidate_updates(ctx, thumbs) {
            return 0;
        }
        self.drain_decoded_without_upload();
        let budget = max_uploads.max(1);
        let mut uploaded = 0usize;
        while uploaded < budget {
            let Some((path, decoded)) = self.ready.pop_front() else {
                break;
            };
            self.ready_paths.remove(&path);
            match decoded {
                Some(d) => {
                    let color = eframe::egui::ColorImage::from_rgba_unmultiplied(d.size, &d.rgba);
                    let tex = ctx.load_texture(
                        format!("home-thumb:{}", path.display()),
                        color,
                        eframe::egui::TextureOptions::LINEAR,
                    );
                    thumbs.insert(path, Some(tex));
                    uploaded += 1;
                }
                None => {
                    thumbs.insert(path, None);
                }
            }
        }
        if !self.ready.is_empty() {
            ctx.request_repaint();
        }
        uploaded
    }

    #[cfg(test)]
    pub(crate) fn has_worker_thread(&self) -> bool {
        self.tx.is_some()
    }

    #[cfg(test)]
    pub(crate) fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    #[cfg(test)]
    pub(crate) fn ready_len(&self) -> usize {
        self.ready.len()
    }

    #[cfg(test)]
    pub(crate) fn submitted_count(&self) -> usize {
        self.submitted_count
    }

    fn drain_decoded_without_upload(&mut self) {
        if let Some(rx) = &self.rx {
            for item in rx.try_iter() {
                self.in_flight.remove(&item.0);
                if self.obsolete_requests.remove(&item.0) {
                    continue;
                }
                if self.ready_paths.insert(item.0.clone()) {
                    self.ready.push_back(item);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn write_synthetic_xlsx_with_thumbnail(path: &Path) {
    let wb = sheetcore::Workbook::new_blank();
    sheetcore::xlsx::save(path, &wb).expect("save blank xlsx");
    let img = image::RgbImage::from_pixel(320, 240, image::Rgb([36, 118, 210]));
    let mut jpg = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut jpg), image::ImageFormat::Jpeg)
        .expect("encode synthetic jpeg thumbnail");
    sheetcore::patch::append_entry(path, "docProps/thumbnail.jpeg", &jpg)
        .expect("append docProps/thumbnail.jpeg");
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        // 与 `MetadataWorker` 一致：发取消信号并关闭通道让后台线程自行退出，
        // 绝不在 UI 退出路径同步阻塞 `handle.join()`（防杀软/慢盘 I/O 导致退出卡死）。
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.tx.take();
        self.rx.take();
    }
}

/// One bounded worker per UI session. Even a stalled mapped drive or reparse
/// point can only occupy this worker, never a paint call or an unbounded thread.
pub struct MetadataWorker {
    wake: eframe::egui::Context,
    channels: Option<(std::sync::mpsc::SyncSender<PathBuf>, std::sync::mpsc::Receiver<(PathBuf, String, Option<u64>)>)>,
    pending: std::collections::HashSet<PathBuf>,
    thumbs: ThumbnailWorker,
}

impl MetadataWorker {
    pub fn new(wake: &eframe::egui::Context) -> Self {
        Self {
            wake: wake.clone(),
            channels: None,
            pending: Default::default(),
            thumbs: ThumbnailWorker::default(),
        }
    }

    pub(crate) fn thumbnail_worker_mut(&mut self) -> &mut ThumbnailWorker {
        &mut self.thumbs
    }

    pub fn request(&mut self, path: &Path) {
        if self.pending.contains(path) { return }
        let (work, _) = self.channels.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<PathBuf>(MAX);
            let (result, results) = std::sync::mpsc::channel();
            let wake = self.wake.clone();
            crate::bg_gate::spawn_named("cellan-recent", move || {
                for path in rx {
                    let (size, time) = describe_path(&path);
                    if result.send((path, size, time)).is_err() { break }
                    wake.request_repaint();
                }
            });
            (tx, results)
        });
        if work.try_send(path.to_owned()).is_ok() { self.pending.insert(path.to_owned()); }
    }

    pub fn poll(&mut self, rows: Option<&mut Vec<crate::HomeRecentEntry>>) {
        let Some((_, rx)) = &self.channels else { return };
        let mut rows = rows;
        for (path, size, time) in rx.try_iter() {
            self.pending.remove(&path);
            if let Some(row) = rows.as_deref_mut().and_then(|list| list.iter_mut().find(|row| row.path == path)) {
                row.size_txt = size;
                row.modified_ms = time;
            }
        }
    }
}

fn describe_path(path: &Path) -> (String, Option<u64>) {
    if is_network_path(path) { return ("共享盘".into(), None) }
    let Ok(md) = std::fs::metadata(path) else { return ("—".into(), None) };
    let size = if md.len() >= 1_048_576 {
        format!("{:.1} MB", md.len() as f64 / 1_048_576.0)
    } else {
        format!("{:.1} KB", (md.len() as f64 / 1024.0).max(0.1))
    };
    let time = md.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    (size, time)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentEntry {
    pub path: PathBuf,
    pub pinned: bool,
}

// recent.txt 保持旧版逐行格式。短锁保护读改写，锁文件只保存 8 字节序号。
// 同一进程知道具体哪个条目有变化，其他实例的写入则使本轮缺失判定整体失效。
// 网络文件的存在性探测必须在两次持锁之间进行。
struct RecentChanges {
    generation: u64,
    foreign_changes: u64,
    by_path: std::collections::BTreeMap<String, u64>,
}

static RECENT_IO_LOCK: std::sync::Mutex<RecentChanges> = std::sync::Mutex::new(RecentChanges {
    generation: 0,
    foreign_changes: 0,
    by_path: std::collections::BTreeMap::new(),
});

struct RecentWrite {
    lock: std::fs::File,
    changes: std::sync::MutexGuard<'static, RecentChanges>,
}

impl RecentWrite {
    fn begin() -> std::io::Result<Self> {
        use std::io::Read;
        let mut changes = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = crate::debug_flags::app_dir();
        std::fs::create_dir_all(&dir)?;
        let mut lock = std::fs::OpenOptions::new()
            .read(true).write(true).create(true).truncate(false).open(dir.join("recent.lock"))?;
        // 持有者被挂起时，不能让本实例的界面一直等它。
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(40);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let mut bytes = [0; 8];
        if lock.metadata()?.len() >= 8 {
            lock.read_exact(&mut bytes)?;
        }
        let generation = u64::from_le_bytes(bytes);
        if generation != changes.generation {
            changes.generation = generation;
            changes.foreign_changes = changes.foreign_changes.wrapping_add(1);
            changes.by_path.clear();
        }
        Ok(Self { lock, changes })
    }

    fn save(&mut self, list: &[RecentEntry], updated: Option<&Path>) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        // 先公布序号。若原子替换失败，最多保守跳过一次清理，不会按旧判定删除新记录。
        let changes = &mut self.changes;
        let generation = changes.generation.wrapping_add(1);
        self.lock.rewind()?;
        self.lock.write_all(&generation.to_le_bytes())?;
        changes.generation = generation;
        if let Some(path) = updated {
            changes.by_path.insert(normalize_path_for_compare(path), generation);
        }
        if changes.by_path.len() > MAX.max(list.len()) {
            let live: std::collections::HashSet<_> = list.iter()
                .map(|e| normalize_path_for_compare(&e.path)).collect();
            changes.by_path.retain(|p, _| live.contains(p));
        }
        sheetcore::atomic_file::write(&store(), serialize_entries(list).as_bytes())
    }
}

fn store() -> PathBuf {
    crate::debug_flags::app_dir().join("recent.txt")
}

fn read_entries() -> std::io::Result<Vec<RecentEntry>> {
    match std::fs::read_to_string(store()) {
        Ok(text) => Ok(parse_entries(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn load_entries_unlocked() -> Vec<RecentEntry> {
    read_entries().unwrap_or_default()
}

/// 快速加载最近打开条目（含固定状态；固定项排在最前，不触盘校验避免断网 SMB 阻塞）。
pub fn load_entries() -> Vec<RecentEntry> {
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_entries_unlocked()
}

/// 兼容旧调用点：返回路径列表（固定项在前，未固定项按最近顺序在后）。
pub fn load() -> Vec<PathBuf> {
    load_entries().into_iter().map(|e| e.path).collect()
}

fn parse_entries(text: &str) -> Vec<RecentEntry> {
    let mut pinned = Vec::new();
    let mut normal = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (is_pin, rest) = if let Some(r) = trimmed.strip_prefix('*') {
            (true, r.trim())
        } else {
            (false, trimmed)
        };
        if rest.is_empty() {
            continue;
        }
        let entry = RecentEntry {
            path: PathBuf::from(rest),
            pinned: is_pin,
        };
        if is_pin {
            pinned.push(entry);
        } else {
            normal.push(entry);
        }
    }
    let normal_cap = MAX.saturating_sub(pinned.len());
    normal.truncate(normal_cap);
    pinned.extend(normal);
    pinned
}

/// 不再在启动后台静默删除离线/网盘文件条目，避免临时断网导致历史记录永久丢失。
/// 保留签名兼容现有启动代码；手动清理请调用 `start_manual_prune`。
pub fn prune_missing_async(
    _wake: Option<eframe::egui::Context>,
) -> Option<std::sync::mpsc::Receiver<Vec<PathBuf>>> {
    None
}

/// 探测一条最近记录得到的结论。只有 `Missing` 可以清理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Exists,
    Missing,
    /// 共享盘未连接、没有权限等，无法断定文件是否还在。
    Unknown,
}

/// 一次手动清理的结果，用来向用户说明哪些记录留下了、为什么。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PruneReport {
    pub(crate) removed: usize,
    /// 文件已不存在，但用户固定了这条记录。
    pub(crate) pinned: usize,
    /// 无法断定文件是否还在。
    pub(crate) unknown: usize,
    failure: Option<PruneFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PruneFailure {
    Changed,
    Read(std::io::ErrorKind),
    Write(std::io::ErrorKind),
}

impl PruneFailure {
    fn message(self) -> String {
        use crate::i18n::pick;
        let (what, kind) = match self {
            Self::Changed => return pick(
                "检查期间其他窗口更新了最近文件列表，请重试",
                "Another window updated the recent files list during the check. Try again.",
            ).to_owned(),
            Self::Read(kind) => (pick("无法读取最近文件列表", "Could not read the recent files list"), kind),
            Self::Write(kind) => (pick("无法保存最近文件列表", "Could not save the recent files list"), kind),
        };
        format!("{what} ({kind}){}", pick("，请检查文件占用和访问权限后重试", ". Check access and try again."))
    }
}

impl PruneReport {
    fn message(self) -> String {
        let Self { removed, pinned, unknown, failure } = self;
        if crate::i18n::is_en() {
            let mut text = match removed {
                0 if failure.is_some() => "No entries removed".to_owned(),
                0 => "No missing entries to clean".to_owned(),
                n => format!("Missing entries removed: {n}"),
            };
            if pinned > 0 {
                text += &format!(". Missing but pinned: {pinned} (unpin to clean)");
            }
            if unknown > 0 {
                text += &format!(". Could not be checked, kept: {unknown}");
            }
            if let Some(error) = failure {
                text += &format!(". {}", error.message());
            }
            text
        } else {
            let mut text = match removed {
                0 if failure.is_some() => "未清理任何记录".to_owned(),
                0 => "没有可清理的失效记录".to_owned(),
                n => format!("已清理 {n} 条失效记录"),
            };
            if pinned > 0 {
                text += &format!("，另有 {pinned} 条已失效但被固定，取消固定后可清理");
            }
            if unknown > 0 {
                text += &format!("，{unknown} 条暂时无法访问，已保留");
            }
            if let Some(error) = failure {
                text += &format!("。{}", error.message());
            }
            text
        }
    }
}

/// 读取路径是否为普通文件。会访问磁盘或网络，仅限后台线程。
fn stat_is_file(path: &Path) -> std::io::Result<bool> {
    // 测试不得访问真实网络地址，UNC 路径一律视为断线（ERROR_BAD_NETPATH）。
    #[cfg(test)]
    if display_path(path).starts_with(r"\\") {
        return Err(std::io::Error::from_raw_os_error(53));
    }
    std::fs::metadata(path).map(|md| md.is_file())
}

/// 系统明确回答“找不到文件或目录”。
/// 不能用 `ErrorKind::NotFound`：标准库把“找不到网络路径”（53、67）也归为这一类。
fn says_not_found(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(2 | 3))
}

/// 判断本地文件是否还在。
fn probe_local(path: &Path, stat: &mut impl FnMut(&Path) -> std::io::Result<bool>) -> Presence {
    use std::io::ErrorKind;
    match stat(path) {
        Ok(true) => Presence::Exists,
        Ok(false) => Presence::Missing,
        Err(e) if says_not_found(&e) || matches!(
            e.kind(),
            ErrorKind::NotADirectory | ErrorKind::InvalidFilename | ErrorKind::InvalidInput
        ) => {
            // A disconnected drive and a deleted directory can both report error 3.
            // Ok(false) is a reachable directory, not another missing path.
            match path.ancestors().last() {
                Some(root) if root != path && root.is_absolute() && matches!(stat(root), Ok(false)) => {
                    Presence::Missing
                }
                _ => Presence::Unknown,
            }
        }
        Err(_) => Presence::Unknown,
    }
}

/// 判断共享盘上的文件是否还在。断线的映射盘也会报“找不到路径”，
/// 所以查询文件的前后都要确认共享根目录可达，才能认定文件已删除。
/// 断线的根目录记入 `offline`，同一共享盘只等待一次超时。
fn probe_share(
    path: &Path,
    offline: &mut std::collections::HashSet<PathBuf>,
    stat: &mut impl FnMut(&Path) -> std::io::Result<bool>,
) -> Presence {
    let shown = PathBuf::from(display_path(path));
    let Some(root) = shown.ancestors().last().map(Path::to_path_buf) else {
        return Presence::Unknown;
    };
    if offline.contains(&root) {
        return Presence::Unknown;
    }
    let reachable = |stat: &mut dyn FnMut(&Path) -> std::io::Result<bool>| match stat(&root) {
        Ok(_) => true,
        // 根目录不允许读取，说明服务器有应答。
        Err(e) => e.raw_os_error() == Some(5),
    };
    let mut found = Presence::Unknown;
    if reachable(stat) {
        found = match stat(path) {
            Ok(true) => return Presence::Exists,
            Ok(false) => Presence::Missing,
            Err(e) if says_not_found(&e) => Presence::Missing,
            Err(_) => Presence::Unknown,
        };
        if reachable(stat) {
            return found;
        }
        found = Presence::Unknown;
    }
    offline.insert(root);
    found
}

/// 仅在读取和提交列表时持锁，探测期间允许用户重开文件。
/// - 阶段 1：短持 `RECENT_IO_LOCK` 读取快照后立刻释放锁；
/// - 阶段 2：**不持有任何锁**逐条执行 `probe` 探测（避免 SMB / 离线盘探测阻塞并发读写），
///   返回 `None` 的条目不参与本轮；
/// - 阶段 3：重新短持 `RECENT_IO_LOCK` 读取最新列表，仅移除仍未固定且命中 `missing` 的条目，
///   保留探测期间并发发生的 `touch` / `toggle_pin` / `forget` 改动。
fn prune_missing_manual_with(mut probe: impl FnMut(&Path) -> Option<Presence>) -> PruneReport {
    let mut report = PruneReport::default();
    let (snapshot, version, foreign_changes) = {
        let snapshot = RecentWrite::begin().and_then(|op| {
            Ok((read_entries()?, op.changes.generation, op.changes.foreign_changes))
        });
        match snapshot {
            Ok(state) => state,
            Err(error) => {
                report.failure = Some(PruneFailure::Read(error.kind()));
                return report;
            }
        }
    };
    let mut missing = std::collections::HashSet::new();
    for e in snapshot {
        match probe(&e.path) {
            Some(Presence::Missing) if e.pinned => report.pinned += 1,
            Some(Presence::Missing) => { missing.insert(normalize_path_for_compare(&e.path)); }
            Some(Presence::Unknown) => report.unknown += 1,
            Some(Presence::Exists) | None => {}
        }
    }
    if missing.is_empty() {
        return report;
    }
    let mut op = match RecentWrite::begin() {
        Ok(op) => op,
        Err(error) => {
            report.failure = Some(PruneFailure::Write(error.kind()));
            return report;
        }
    };
    if op.changes.foreign_changes != foreign_changes {
        report.failure = Some(PruneFailure::Changed);
        return report;
    }
    let mut list = match read_entries() {
        Ok(entries) => entries,
        Err(error) => {
            report.failure = Some(PruneFailure::Read(error.kind()));
            return report;
        }
    };
    let before = list.len();
    list.retain(|e| {
        let key = normalize_path_for_compare(&e.path);
        e.pinned || !missing.contains(&key) || op.changes.by_path.get(&key).is_some_and(|v| *v > version)
    });
    if before > list.len() {
        match op.save(&list, None) {
            Ok(()) => report.removed = before - list.len(),
            Err(error) => report.failure = Some(PruneFailure::Write(error.kind())),
        }
    }
    report
}

/// 先清理本地记录，再检查共享盘。`local_done` 在两轮之间调用，断线共享盘的超时不拖延本地结果。
fn prune_missing_manual(
    mut stat: impl FnMut(&Path) -> std::io::Result<bool>,
    local_done: impl FnOnce(),
) -> PruneReport {
    let local = prune_missing_manual_with(|p| (!is_network_path(p)).then(|| probe_local(p, &mut stat)));
    if local.removed > 0 {
        local_done();
    }
    let mut offline = std::collections::HashSet::new();
    let share = prune_missing_manual_with(|p| is_network_path(p).then(|| probe_share(p, &mut offline, &mut stat)));
    PruneReport {
        removed: local.removed + share.removed,
        pinned: local.pinned + share.pinned,
        unknown: local.unknown + share.unknown,
        failure: local.failure.or(share.failure),
    }
}

/// 后台清理的进度。收到通知时再从本地历史读取列表，防止覆盖期间发生的重命名或重新定位。
pub(crate) enum PruneStep {
    ListChanged,
    Done(PruneReport),
}

fn prune_missing_manual_async(wake: eframe::egui::Context) -> std::sync::mpsc::Receiver<PruneStep> {
    let (tx, rx) = std::sync::mpsc::channel();
    crate::bg_gate::spawn_named("cellan-recent", move || {
        let report = prune_missing_manual(stat_is_file, || {
            let _ = tx.send(PruneStep::ListChanged);
            wake.request_repaint();
        });
        let _ = tx.send(PruneStep::Done(report));
        wake.request_repaint();
    });
    rx
}

/// 首页不显示状态栏，清理的进度和结果同时用浮动提示告知。
fn announce(ctx: &eframe::egui::Context, status: &mut String, text: String, level: crate::ui_kit::ToastLevel, secs: f32) {
    crate::frame_pipeline::push_floating_toast(ctx, text.clone(), level, secs);
    *status = text;
}

/// 在后台清理失效的最近文件记录，避免 UI 线程触盘或阻塞断线共享盘。
pub(crate) fn start_manual_prune(
    job: &mut Option<std::sync::mpsc::Receiver<PruneStep>>,
    status: &mut String,
    ctx: &eframe::egui::Context,
) {
    if job.is_none() {
        *job = Some(prune_missing_manual_async(ctx.clone()));
    }
    let text = crate::i18n::pick("正在检查失效记录…", "Checking for missing entries…");
    announce(ctx, status, text.into(), crate::ui_kit::ToastLevel::Info, 2.0);
}

/// 收取后台清理的结果。返回 `true` 表示最近列表需要重新读取。
pub(crate) fn poll_manual_prune(
    job: &mut Option<std::sync::mpsc::Receiver<PruneStep>>,
    status: &mut String,
    ctx: &eframe::egui::Context,
) -> bool {
    use std::sync::mpsc::TryRecvError;
    let mut changed = false;
    while let Some(rx) = job {
        match rx.try_recv() {
            Ok(PruneStep::ListChanged) => changed = true,
            Ok(PruneStep::Done(report)) => {
                *job = None;
                use crate::ui_kit::ToastLevel;
                changed |= report.failure.is_none() || report.removed > 0;
                let level = if report.failure.is_some() {
                    ToastLevel::Error
                } else if report.removed > 0 {
                    ToastLevel::Success
                } else {
                    ToastLevel::Info
                };
                let secs = if report.failure.is_some() || report.pinned + report.unknown > 0 { 5.0 } else { 2.5 };
                announce(ctx, status, report.message(), level, secs);
            }
            Err(TryRecvError::Disconnected) => *job = None,
            Err(TryRecvError::Empty) => break,
        }
    }
    changed
}

/// 把一个文件提到最前（打开/保存时调用；若已固定则保持固定并提到固定区最前）。
pub fn touch(path: &Path) {
    let Ok(mut op) = RecentWrite::begin() else { return };
    let Ok(mut list) = read_entries() else { return };
    let was_pinned = list.iter().any(|e| e.pinned && same(&e.path, path));
    list.retain(|e| !same(&e.path, path));
    if was_pinned {
        list.insert(
            0,
            RecentEntry {
                path: path.to_path_buf(),
                pinned: true,
            },
        );
    } else {
        let first_unpinned = list.iter().position(|e| !e.pinned).unwrap_or(list.len());
        list.insert(
            first_unpinned,
            RecentEntry {
                path: path.to_path_buf(),
                pinned: false,
            },
        );
    }
    trim_preserving_pinned(&mut list);
    let _ = op.save(&list, Some(path));
}

/// 菜单提交绘制时的目标状态。条目已经移除时不再重建。
pub(crate) fn set_existing_pin(path: &Path, pinned: bool) {
    change_pin(path, Some(pinned));
}

#[cfg(test)]
pub fn toggle_pin(path: &Path) -> bool {
    change_pin(path, None)
}

fn change_pin(path: &Path, desired: Option<bool>) -> bool {
    let Ok(mut op) = RecentWrite::begin() else { return is_pinned(path) };
    let Ok(mut list) = read_entries() else { return false };
    let now_pinned;
    if let Some(pos) = list.iter().position(|e| same(&e.path, path)) {
        let mut entry = list.remove(pos);
        if desired == Some(entry.pinned) {
            return entry.pinned;
        }
        entry.pinned = desired.unwrap_or(!entry.pinned);
        now_pinned = entry.pinned;
        if entry.pinned {
            list.insert(0, entry);
        } else {
            let first_unpinned = list.iter().position(|e| !e.pinned).unwrap_or(list.len());
            list.insert(first_unpinned, entry);
        }
    } else {
        if desired.is_some() {
            return false;
        }
        now_pinned = true;
        list.insert(
            0,
            RecentEntry {
                path: path.to_path_buf(),
                pinned: true,
            },
        );
    }
    trim_preserving_pinned(&mut list);
    if op.save(&list, Some(path)).is_err() {
        return load_entries_unlocked().iter().any(|e| e.pinned && same(&e.path, path));
    }
    now_pinned
}

pub fn is_pinned(path: &Path) -> bool {
    load_entries()
        .iter()
        .any(|e| e.pinned && same(&e.path, path))
}

pub fn forget(path: &Path) {
    let Ok(mut op) = RecentWrite::begin() else { return };
    let Ok(mut list) = read_entries() else { return };
    let before = list.len();
    list.retain(|e| !same(&e.path, path));
    if list.len() != before {
        let _ = op.save(&list, None);
    }
}

/// 文件已由用户移走时，仅原位更新最近记录。对话框返回后重新核对列表，不探测工作簿。
pub(crate) fn relink(old: &Path, new: &Path) -> std::io::Result<bool> {
    use std::io::ErrorKind;

    let mut op = RecentWrite::begin()?;
    let path = store();
    let mut list = parse_entries(&std::fs::read_to_string(&path)?);
    let pos = list
        .iter()
        .position(|e| same(&e.path, old))
        .ok_or(ErrorKind::NotFound)?;
    if same(&list[pos].path, new) {
        return Ok(false);
    }
    if list.iter().any(|e| same(&e.path, new)) {
        return Err(ErrorKind::AlreadyExists.into());
    }
    // recent.txt 一行一项，不能让新路径在重读时变成其他记录。
    let text = new.to_str().ok_or(ErrorKind::InvalidInput)?;
    if text.is_empty()
        || text.trim() != text
        || text.starts_with('*')
        || text.contains(['\r', '\n'])
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    list[pos].path = new.to_owned();
    op.save(&list, Some(new))?;
    Ok(true)
}

/// 文件同目录重命名后同步更新最近打开列表（保留原固定状态与排序位置，若不在列表中则登记新路径）。
pub fn rename(old_path: &Path, new_path: &Path) {
    let Ok(mut op) = RecentWrite::begin() else { return };
    let Ok(mut list) = read_entries() else { return };
    let mut updated = false;
    let mut pinned = false;
    if let Some(pos) = list.iter().position(|e| same_spelling(&e.path, old_path)) {
        pinned = list[pos].pinned;
        list[pos].path = new_path.to_path_buf();
        updated = true;
    }
    if updated {
        let mut seen = false;
        list.retain(|e| {
            if same_spelling(&e.path, new_path) {
                if seen {
                    return false;
                }
                seen = true;
            }
            true
        });
        if pinned {
            if let Some(entry) = list.iter_mut().find(|e| same_spelling(&e.path, new_path)) {
                entry.pinned = true;
            }
        }
    } else {
        let was_pinned = list.iter().any(|e| e.pinned && same_spelling(&e.path, new_path));
        list.retain(|e| !same_spelling(&e.path, new_path));
        if was_pinned {
            list.insert(
                0,
                RecentEntry {
                    path: new_path.to_path_buf(),
                    pinned: true,
                },
            );
        } else {
            let first_unpinned = list.iter().position(|e| !e.pinned).unwrap_or(list.len());
            list.insert(
                first_unpinned,
                RecentEntry {
                    path: new_path.to_path_buf(),
                    pinned: false,
                },
            );
        }
    }
    trim_preserving_pinned(&mut list);
    let _ = op.save(&list, Some(new_path));
}

fn trim_preserving_pinned(list: &mut Vec<RecentEntry>) {
    let pinned_cnt = list.iter().filter(|e| e.pinned).count();
    let cap = MAX.max(pinned_cnt);
    list.truncate(cap);
}

#[cfg(test)]
thread_local! {
    static SHARE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Until the guard is dropped, this thread takes everything below `root` for a network share.
#[cfg(test)]
pub(crate) fn treat_as_share(root: &Path) -> impl Drop {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            SHARE.with(|share| share.take());
        }
    }
    SHARE.with(|share| *share.borrow_mut() = Some(root.to_owned()));
    Guard
}

/// 判断路径是否在本机磁盘上。只查对象管理器里的盘符映射，不访问磁盘或网络，可在 UI 线程调用。
/// 无法确认时返回 `false`，由调用方转到后台处理。
pub(crate) fn is_on_local_disk(path: &Path) -> bool {
    #[cfg(test)]
    if SHARE.with(|share| share.borrow().as_ref().is_some_and(|root| path.starts_with(root))) {
        return false;
    }
    let Ok(full) = std::path::absolute(path) else { return false };
    let text = full.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let [letter, b':', ..] = *text.as_bytes() else { return false };
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryDosDeviceW(name: *const u16, target: *mut u16, len: u32) -> u32;
        }
        let name = [u16::from(letter), u16::from(b':'), 0];
        let mut target = [0u16; 512];
        // SAFETY: the name ends with a null, and the length is that of the output buffer.
        let len = unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
        String::from_utf16_lossy(&target[..len as usize]).starts_with(r"\Device\HarddiskVolume")
    }
    #[cfg(not(windows))]
    {
        let _ = letter;
        true
    }
}

/// 判断路径是否为网络路径（UNC 或 Windows 映射网络驱动器）。
///
/// **仅允许在后台工作线程调用**（`MetadataWorker` / `prune_missing_manual_async`），
/// 严禁在 UI 线程调用！对已知本地驱动器（`DRIVE_FIXED` 等）直接返回 `false`，绝不盲调 `WNetGetConnectionW`。
fn is_network_path(p: &Path) -> bool {
    let s_cow = p.to_string_lossy();
    let mut s = s_cow.as_ref();
    // 识别 Windows 扩展长度前缀：`\\?\UNC\...` 是网络路径；`\\?\C:\...` 剥除前缀后按盘符判定
    if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix("//?/")) {
        if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"UNC\\") || p.eq_ignore_ascii_case(b"UNC/"))
        {
            return true;
        }
        s = rest;
    } else if s.starts_with(r"\\") || s.starts_with("//") {
        return true;
    }
    #[cfg(windows)]
    {
        // 识别 Windows 映射网络驱动器（例如 Z:\report.xlsx），含暂时断线/不可达的持久化映射盘，
        // 避免手动清理最近文件时把网络盘条目误删。
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let letter = bytes[0].to_ascii_uppercase() as u16;
            let root_w = [letter, b':' as u16, b'\\' as u16, 0u16];
            let local_w = [letter, b':' as u16, 0u16];
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
            }
            const DRIVE_UNKNOWN: u32 = 0;
            const DRIVE_NO_ROOT_DIR: u32 = 1;
            const DRIVE_REMOTE: u32 = 4;
            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype == DRIVE_REMOTE {
                return true;
            }
            // 对本地盘（DRIVE_FIXED / DRIVE_REMOVABLE / DRIVE_CDROM / DRIVE_RAMDISK）直接返回 false，
            // 仅在驱动器未挂载/断线（DRIVE_NO_ROOT_DIR / DRIVE_UNKNOWN）时向 MPR 查询持久映射表。
            if dtype != DRIVE_NO_ROOT_DIR && dtype != DRIVE_UNKNOWN {
                return false;
            }
            #[link(name = "mpr")]
            unsafe extern "system" {
                fn WNetGetConnectionW(
                    lp_local_name: *const u16,
                    lp_remote_name: *mut u16,
                    lpn_length: *mut u32,
                ) -> u32;
            }
            const NO_ERROR: u32 = 0;
            const ERROR_MORE_DATA: u32 = 234;
            const ERROR_CONNECTION_UNAVAIL: u32 = 1201;
            let mut buf = [0u16; 260];
            let mut len = buf.len() as u32;
            let rc = unsafe { WNetGetConnectionW(local_w.as_ptr(), buf.as_mut_ptr(), &mut len) };
            if matches!(rc, NO_ERROR | ERROR_MORE_DATA | ERROR_CONNECTION_UNAVAIL) {
                return true;
            }
        }
    }
    false
}

/// 纯内存路径规范化（零系统调用、零 `canonicalize`、零 `WNetGetConnectionW`）：
/// - 统一斜杠方向；
/// - 剥除 Windows 扩展长度前缀 `\\?\` 与 `\\?\UNC\`；
/// - 折叠多余分隔符并词法消解 `.` / `..` 段；
/// - Windows 下统一小写归一化。
pub(crate) fn normalize_path_for_compare(p: &Path) -> String {
    path_key(p, true)
}

/// 最近列表仍按 NFC 合并显示。将标签或数据源绑定到实际文件时，
/// Windows 上必须区分目录项的组合与分解拼写，不能把另一份工作簿当成本文件。
pub(crate) fn same_spelling(a: &Path, b: &Path) -> bool {
    a == b || spelling_key(a) == spelling_key(b)
}

pub(crate) fn spelling_key(path: &Path) -> String {
    path_key(path, false)
}

fn path_key(p: &Path, compose: bool) -> String {
    #[cfg(windows)]
    {
        let raw_lossy = p.to_string_lossy();
        let mut raw = if compose {
            sheetcore::path_norm::normalize_nfc(&raw_lossy).replace('/', "\\")
        } else {
            raw_lossy.replace('/', "\\")
        };
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            if rest
                .as_bytes()
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"UNC\\"))
            {
                raw = format!(r"\\{}", &rest[4..]);
            } else {
                raw = rest.to_string();
            }
        }
        let is_unc = raw.starts_with(r"\\");
        let is_rooted = !is_unc && raw.starts_with('\\');
        let body = if is_unc {
            &raw[2..]
        } else if is_rooted {
            &raw[1..]
        } else {
            raw.as_str()
        };
        let mut parts: Vec<&str> = Vec::new();
        for seg in body.split('\\') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                let has_drive = !is_unc
                    && !is_rooted
                    && parts.first().is_some_and(|s| {
                        s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':'
                    });
                let min_root = if is_unc {
                    2
                } else if has_drive {
                    1
                } else {
                    0
                };
                if parts.len() > min_root && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !is_unc && !is_rooted && !has_drive {
                    parts.push(seg);
                }
            } else {
                parts.push(seg);
            }
        }
        let mut out = String::with_capacity(raw.len());
        if is_unc {
            out.push_str(r"\\");
        } else if is_rooted {
            out.push('\\');
        }
        out.push_str(&parts.join("\\"));
        if !is_unc
            && !is_rooted
            && out.len() == 2
            && out.as_bytes()[0].is_ascii_alphabetic()
            && out.as_bytes()[1] == b':'
        {
            out.push('\\');
        }
        out.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let raw_lossy = p.to_string_lossy();
        let raw = sheetcore::path_norm::normalize_nfc(&raw_lossy);
        let abs = raw.starts_with('/');
        let mut parts: Vec<&str> = Vec::new();
        for seg in raw.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !abs {
                    parts.push(seg);
                }
            } else {
                parts.push(seg);
            }
        }
        let joined = if abs {
            format!("/{}", parts.join("/"))
        } else {
            parts.join("/")
        };
        if cfg!(target_os = "macos") {
            joined.to_lowercase()
        } else {
            joined
        }
    }
}

/// 纯内存路径等价判定：绝不调用 `canonicalize` 或任何网络/文件 I/O，确保 UI 线程零阻塞。
pub(crate) fn same(a: &Path, b: &Path) -> bool {
    a == b || normalize_path_for_compare(a) == normalize_path_for_compare(b)
}

fn serialize_entries(list: &[RecentEntry]) -> String {
    let mut body = String::new();
    for e in list {
        if e.pinned {
            body.push('*');
        }
        body.push_str(&e.path.display().to_string());
        body.push('\n');
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn home_displays_offline_drive_before_its_metadata_worker_replies() {
        let _env = TestEnv::new("home-mapped-drive");
        let path = PathBuf::from(r"Z:\finance\closed.xlsx");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        std::fs::write(store(), format!("{}\n", path.display())).unwrap();
        let (requests, pending) = std::sync::mpsc::sync_channel(1);
        let (answer, results) = std::sync::mpsc::channel();
        app.app.recent_metadata.channels = Some((requests,results));
        let rows = app.ensure_recent_cache();
        assert_eq!(rows[0].path, path);
        assert_eq!(rows[0].size_txt, "—");
        assert_eq!(pending.try_recv().unwrap(), path);
        answer.send((path, "共享盘".into(), None)).unwrap();
        app.app.recent_metadata.poll(app.app.recent_cache.as_mut());
        assert_eq!(app.ensure_recent_cache()[0].size_txt, "共享盘");
    }

    /// QA-03.1：LOCALAPPDATA 由守卫指向本次运行专用目录，测试结束自动恢复原值。
    #[test]
    fn touch_moves_to_front_and_dedupes() {
        let env = TestEnv::new("recent");
        let d = env.path("files");
        std::fs::create_dir_all(&d).unwrap();
        let a = d.join("a.xlsx");
        let b = d.join("b.xlsx");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();

        touch(&a);
        touch(&b);
        touch(&a);
        let list = load();
        assert_eq!(list.len(), 2, "同一文件不该重复出现");
        assert!(list[0].ends_with("a.xlsx"), "最近打开的排最前");
    }

    #[test]
    fn recent_store_lives_under_isolated_profile() {
        let env = TestEnv::new("recent-store");
        let d = env.path("files");
        std::fs::create_dir_all(&d).unwrap();
        let a = d.join("a.xlsx");
        std::fs::write(&a, b"x").unwrap();
        touch(&a);
        let store = env.profile().join("CELLAN").join("recent.txt");
        assert!(
            store.is_file(),
            "recent.txt 必须落在本次运行目录：{}",
            store.display()
        );
        let text = std::fs::read_to_string(&store).unwrap();
        assert!(text.contains("a.xlsx"));
    }

    #[test]
    fn relink_preserves_order_pins_and_files_and_rejects_conflicts() {
        use std::io::ErrorKind;

        let env = TestEnv::new("recent-relink");
        let first = env.path("首页.xlsx");
        let old = env.path("原表.xlsx");
        let new = env.path("迁移后的报表.xlsx");
        let other = env.path("other.xlsx");
        std::fs::write(&old, b"original").unwrap();
        std::fs::write(&new, b"replacement").unwrap();
        touch(&other);
        assert!(toggle_pin(&old));
        assert!(toggle_pin(&first));
        let mut expected = load_entries();
        assert_eq!(expected[1].path, old);
        assert!(expected[1].pinned);
        let before = std::fs::read(store()).unwrap();
        assert!(!relink(&old, &env.path("docs/../原表.xlsx")).unwrap());
        assert_eq!(
            relink(&old, &other).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            relink(&old, &env.path("a\nb.xlsx")).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(std::fs::read(store()).unwrap(), before);

        assert!(relink(&old, &new).unwrap());
        expected[1].path = new.clone();
        assert_eq!(load_entries(), expected);
        assert_eq!(
            relink(&old, &first).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let offline = PathBuf::from(r"\\offline-nas\finance\report.xlsx");
        assert!(relink(&other, &offline).unwrap());
        expected[2].path = offline;
        assert_eq!(load_entries(), expected);
        assert_eq!(std::fs::read(old).unwrap(), b"original");
        assert_eq!(std::fs::read(new).unwrap(), b"replacement");
    }

    #[test]
    fn relink_reports_store_errors_without_losing_history() {
        let env = TestEnv::new("recent-relink-failure");
        let old = env.path("old.xls");
        let new = env.path("new.xls");
        touch(&old);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            // 允许读取，拒绝替换，模拟另一个进程占用 recent.txt。
            let _lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(store())
                .unwrap();
            assert!(relink(&old, &new).is_err());
            assert_eq!(load(), vec![old.clone()]);
        }
        std::fs::write(store(), [0xff]).unwrap();
        assert_eq!(
            relink(&old, &new).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(std::fs::read(store()).unwrap(), [0xff]);
    }

    #[test]
    fn offline_network_entries_survive_and_pin_works() {
        let _env = TestEnv::new("recent-pin-network");
        let net_path = PathBuf::from(r"\\offline-nas\finance\report.xlsx");
        let local_a = PathBuf::from(r"C:\nonexistent\local_a.xlsx");
        touch(&local_a);
        touch(&net_path);
        assert!(prune_missing_async(None).is_none());
        assert_eq!(load().len(), 2);

        assert!(toggle_pin(&local_a));
        assert!(is_pinned(&local_a));
        let entries = load_entries();
        assert!(entries[0].pinned && entries[0].path == local_a);
        assert!(!entries[1].pinned && entries[1].path == net_path);

        // Manual prune keeps pinned & UNC network paths.
        assert_eq!(
            prune_missing_manual(stat_is_file, || {}),
            PruneReport { removed: 0, pinned: 1, unknown: 1, failure: None }
        );
        assert_eq!(load().len(), 2);

        // Manual forget removes explicitly.
        forget(&net_path);
        assert_eq!(load().len(), 1);
    }

    #[test]
    fn thumbnail_extension_allowlist_and_cloud_placeholder_attrs_filter() {
        // 1. 扩展名白名单校验（忽略大小写）
        for allowed in [
            "report.xlsx",
            "REPORT.XLSX",
            "macro.xlsm",
            "template.xltx",
            "macro_tpl.XLTM",
        ] {
            assert!(
                is_thumbnail_supported_ext(Path::new(allowed)),
                "{allowed} 应允许提取 OOXML 缩略图"
            );
        }
        for rejected in ["legacy.xls", "data.csv", "DATA.CSV", "readme.txt", "noext"] {
            assert!(
                !is_thumbnail_supported_ext(Path::new(rejected)),
                "{rejected} 必须直接跳过，不得触发 File::open"
            );
        }

        // 2. Windows 云占位/脱机标志位识别（拦截占位文件，放行本地已下载的普通 OneDrive 文件）
        assert!(is_cloud_placeholder_attrs(FILE_ATTRIBUTE_OFFLINE));
        assert!(is_cloud_placeholder_attrs(FILE_ATTRIBUTE_RECALL_ON_OPEN));
        assert!(is_cloud_placeholder_attrs(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS));
        assert!(is_cloud_placeholder_attrs(
            0x0000_0400 | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | 0x20
        ));
        // 本地已下载的 OneDrive 文件可能带 REPARSE_POINT(0x400) + PINNED(0x80000) + ARCHIVE(0x20)，不含占位位
        assert!(!is_cloud_placeholder_attrs(0x0000_0020));
        assert!(!is_cloud_placeholder_attrs(0x0000_0080));
        assert!(!is_cloud_placeholder_attrs(0x0000_0400 | 0x0008_0000 | 0x0000_0020));

        // 3. 非白名单扩展名提交到 ThumbnailWorker 时直接写入 None，绝不启动后台线程
        let env = TestEnv::new("recent-thumb-filter");
        let ctx = eframe::egui::Context::default();
        let mut thumbs = std::collections::HashMap::new();
        let mut worker = ThumbnailWorker::default();
        let csv_path = env.path("ledger.csv");
        let xls_path = env.path("old.xls");
        std::fs::write(&csv_path, b"a,b\n1,2\n").unwrap();
        std::fs::write(&xls_path, b"not-a-zip").unwrap();
        worker.request(&ctx, &csv_path, &mut thumbs);
        worker.request(&ctx, &xls_path, &mut thumbs);
        assert!(
            !worker.has_worker_thread(),
            ".csv/.xls 命中扩展名白名单过滤后不应启动缩略图后台线程"
        );
        assert_eq!(thumbs.get(&csv_path).map(|v| v.is_none()), Some(true));
        assert_eq!(thumbs.get(&xls_path).map(|v| v.is_none()), Some(true));

        // 4. Windows 真实文件系统上测试 FILE_ATTRIBUTE_OFFLINE 拦截与清除后恢复出图
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use std::os::windows::fs::MetadataExt;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetFileAttributesW(lp_file_name: *const u16, dw_file_attributes: u32) -> i32;
            }
            let xlsx = env.path("cloud_placeholder.xlsx");
            write_synthetic_xlsx_with_thumbnail(&xlsx);
            let wide: Vec<u16> = xlsx
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let orig_attrs = std::fs::symlink_metadata(&xlsx).unwrap().file_attributes();
            let set_ok = unsafe {
                SetFileAttributesW(wide.as_ptr(), orig_attrs | FILE_ATTRIBUTE_OFFLINE) != 0
            };
            if set_ok
                && is_cloud_placeholder_attrs(
                    std::fs::symlink_metadata(&xlsx).unwrap().file_attributes(),
                )
            {
                assert!(
                    load_thumbnail_rgba(&xlsx).is_none(),
                    "带 FILE_ATTRIBUTE_OFFLINE 的文件必须跳过读取，绝不打开"
                );
                let _ = unsafe { SetFileAttributesW(wide.as_ptr(), orig_attrs & !FILE_ATTRIBUTE_OFFLINE) };
            }
            let decoded = load_thumbnail_rgba(&xlsx)
                .expect("本地普通 .xlsx（无云占位属性）应正常提取并缩放缩略图");
            assert_eq!(decoded.size, [160, 120]);
            assert_eq!(decoded.rgba.len(), 160 * 120 * 4);
        }
    }

    #[test]
    fn thumbnail_worker_decodes_synthetic_xlsx_async_respects_budget_and_drops_cleanly() {
        let env = TestEnv::new("recent-thumb-async-worker");
        let ctx = eframe::egui::Context::default();
        let mut thumbs = std::collections::HashMap::new();
        let mut worker = ThumbnailWorker::default();

        let mut xlsx_paths = Vec::new();
        for i in 0..6 {
            let p = env.path(&format!("book_{i}.xlsx"));
            write_synthetic_xlsx_with_thumbnail(&p);
            xlsx_paths.push(p);
        }
        let csv_path = env.path("notes.csv");
        std::fs::write(&csv_path, b"k,v\n").unwrap();

        // 提交全部请求：UI 线程仅入队，不阻塞解码；重复提交应去重。
        worker.request(&ctx, &csv_path, &mut thumbs);
        for p in &xlsx_paths {
            worker.request(&ctx, p, &mut thumbs);
            worker.request(&ctx, p, &mut thumbs);
        }
        assert!(worker.has_worker_thread());
        assert_eq!(thumbs.get(&csv_path).map(|v| v.is_none()), Some(true));
        for p in &xlsx_paths {
            assert!(
                !thumbs.contains_key(p),
                "request() 必须非阻塞，不得在调用线程同步生成纹理"
            );
        }
        assert_eq!(worker.in_flight_len(), 6, "重复请求应去重，仅 6 个在途任务");

        // 等待后台线程把 6 张全部解码完毕，再验证每帧预算=2 严格分 3 帧上传。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while worker.ready_len() < 6 && std::time::Instant::now() < deadline {
            worker.drain_decoded_without_upload();
            if worker.ready_len() < 6 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert_eq!(worker.ready_len(), 6, "后台线程应在超时前解码完 6 张合成缩略图");
        assert_eq!(worker.in_flight_len(), 0);

        assert_eq!(worker.poll_uploads(&ctx, &mut thumbs, 2), 2);
        assert_eq!(worker.ready_len(), 4);
        assert_eq!(worker.poll_uploads(&ctx, &mut thumbs, 2), 2);
        assert_eq!(worker.ready_len(), 2);
        assert_eq!(worker.poll_uploads(&ctx, &mut thumbs, 2), 2);
        assert_eq!(worker.ready_len(), 0);
        assert_eq!(worker.poll_uploads(&ctx, &mut thumbs, 2), 0);
        for p in &xlsx_paths {
            let tex = thumbs
                .get(p)
                .and_then(|v| v.as_ref())
                .expect("所有合成 .xlsx 缩略图都应成功上传为纹理");
            assert_eq!(tex.size(), [160, 120]);
        }

        // 显式 Drop：发取消信号并立即返回，不在 UI 线程阻塞等待。
        let t_drop = std::time::Instant::now();
        drop(worker);
        assert!(
            t_drop.elapsed() < std::time::Duration::from_secs(2),
            "ThumbnailWorker::drop 应非阻塞立即退出"
        );
    }

    #[test]
    fn thumbnail_worker_never_resubmits_decoded_items_waiting_in_ready_queue() {
        let env = TestEnv::new("recent-thumb-no-ready-resubmit");
        let ctx = eframe::egui::Context::default();
        let mut thumbs = std::collections::HashMap::new();
        let mut worker = ThumbnailWorker::default();

        let mut xlsx_paths = Vec::new();
        for i in 0..8 {
            let p = env.path(&format!("ready_book_{i}.xlsx"));
            write_synthetic_xlsx_with_thumbnail(&p);
            xlsx_paths.push(p);
        }

        // Frame 1: request all 8 visible thumbnails once.
        for p in &xlsx_paths {
            worker.request(&ctx, p, &mut thumbs);
        }
        assert_eq!(worker.submitted_count(), 8);

        // Wait until all 8 finish decoding into `self.ready`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while worker.ready_len() < 8 && std::time::Instant::now() < deadline {
            worker.drain_decoded_without_upload();
            if worker.ready_len() < 8 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert_eq!(worker.ready_len(), 8);
        assert_eq!(worker.in_flight_len(), 0);

        // Frame 2: upload budget (4/frame) uploads items #0..#3, leaving #4..#7 in `self.ready`.
        // Re-running paint's `request()` for all 8 rows must NOT re-submit #4..#7!
        assert_eq!(
            worker.poll_uploads(&ctx, &mut thumbs, THUMB_UPLOAD_BUDGET_PER_FRAME),
            4
        );
        assert_eq!(worker.ready_len(), 4);
        for p in &xlsx_paths {
            worker.request(&ctx, p, &mut thumbs);
        }
        assert_eq!(
            worker.in_flight_len(),
            0,
            "items #5..#8 sitting in `ready` must never be re-submitted to the decode worker"
        );
        assert_eq!(
            worker.submitted_count(),
            8,
            "total worker submissions must remain exactly 8 with zero duplicate decodes"
        );

        // Frame 3: remaining 4 items upload cleanly and `ready` empties.
        assert_eq!(
            worker.poll_uploads(&ctx, &mut thumbs, THUMB_UPLOAD_BUDGET_PER_FRAME),
            4
        );
        assert_eq!(worker.ready_len(), 0);
        assert_eq!(thumbs.len(), 8);

        // Verify cancel flag is signaled on Drop without blocking.
        let cancel_flag = worker.cancel.as_ref().expect("cancel flag exists").clone();
        drop(worker);
        assert!(
            cancel_flag.load(std::sync::atomic::Ordering::Acquire),
            "Drop must signal the atomic cancel flag"
        );
    }

    #[test]
    fn same_path_pure_memory_normalization_handles_case_slashes_and_verbatim_prefixes() {
        #[cfg(windows)]
        {
            assert!(same(
                Path::new(r"C:\Finance\Q1\Report.xlsx"),
                Path::new(r"c:/finance/q1/report.xlsx"),
            ));
            assert!(same(
                Path::new(r"\\?\C:\Finance\Q1\Report.xlsx"),
                Path::new(r"C:\Finance\Q1\Report.xlsx"),
            ));
            assert!(same(
                Path::new(r"\\?\UNC\nas-srv\Share\Budget.xlsx"),
                Path::new(r"\\NAS-SRV\share\budget.xlsx"),
            ));
            assert!(same(
                Path::new(r"//nas-srv/share/Budget.xlsx"),
                Path::new(r"\\?\UNC\nas-srv\share\.\Budget.xlsx"),
            ));
            assert!(same(
                Path::new(r"C:\Finance\sub\..\Report.xlsx"),
                Path::new(r"C:\Finance\Report.xlsx"),
            ));
            assert!(same(
                Path::new(r"C:\..\Report.xlsx"),
                Path::new(r"c:/Report.xlsx"),
            ));
            // Multi-byte UTF-8 immediately after \\?\ must not panic on byte slice boundaries
            assert!(same(
                Path::new(r"\\?\中文.xlsx"),
                Path::new(r"中文.xlsx"),
            ));
            assert!(!is_network_path(Path::new(r"\\?\中文.xlsx")));
            // Rooted drive-relative path \a\b.xlsx must not collide with relative a\b.xlsx
            assert!(!same(
                Path::new(r"\a\b.xlsx"),
                Path::new(r"a\b.xlsx"),
            ));
            assert!(same(
                Path::new(r"\..\a\b.xlsx"),
                Path::new(r"/a/b.xlsx"),
            ));
            assert!(same(
                Path::new(r"Z:\offline_share\closed.xlsx"),
                Path::new(r"z:/offline_share/closed.xlsx"),
            ));
            assert!(!same(
                Path::new(r"\\offline-nas\finance\a.xlsx"),
                Path::new(r"\\offline-nas\finance\b.xlsx"),
            ));

            // Verbatim prefix classification: \\?\UNC\... is network, \\?\C:\... is local
            assert!(is_network_path(Path::new(r"\\?\UNC\offline-nas\finance\a.xlsx")));
            assert!(is_network_path(Path::new(r"\\offline-nas\finance\a.xlsx")));
            assert!(!is_network_path(Path::new(r"\\?\C:\nonexistent\local.xlsx")));
            assert!(!is_network_path(Path::new(r"C:\nonexistent\local.xlsx")));
        }

        // toggle_pin & forget match across verbatim/slash/case variants without touching SMB/disk
        let _env = TestEnv::new("recent-same-variants");
        let p_unc = PathBuf::from(r"\\offline-nas\finance\Report.xlsx");
        let p_unc_verbatim = PathBuf::from(r"\\?\UNC\OFFLINE-NAS\Finance\report.xlsx");
        touch(&p_unc);
        assert!(toggle_pin(&p_unc_verbatim));
        assert!(is_pinned(&p_unc));
        assert_eq!(load().len(), 1);
        forget(&p_unc_verbatim);
        assert!(load().is_empty());
    }

    #[test]
    fn prune_missing_manual_does_not_hold_io_lock_during_probe_and_async_updates_app() {
        let env = TestEnv::new("recent-prune-nonblocking");
        let existing = env.path("keep.xlsx");
        std::fs::write(&existing, b"ok").unwrap();
        let gone_a = env.path("gone_a.xlsx");
        let gone_b = env.path("gone_b.xlsx");
        let net_p = PathBuf::from(r"\\offline-nas\share\remote.xlsx");

        touch(&existing);
        touch(&gone_a);
        touch(&gone_b);
        touch(&net_p);

        // 1. Hold probe blocked in background; UI-thread load/toggle_pin/touch must NOT block on RECENT_IO_LOCK
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let existing_for_probe = existing.clone();
        let handle = std::thread::spawn(move || {
            let mut signaled = false;
            prune_missing_manual_with(|p| {
                if !signaled {
                    signaled = true;
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
                }
                Some(if same(p, &existing_for_probe) {
                    Presence::Exists
                } else if is_network_path(p) {
                    Presence::Unknown
                } else {
                    Presence::Missing
                })
            })
        });

        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("probe started");

        // While probe is stalled, load_entries / toggle_pin / touch must return immediately!
        let t0 = std::time::Instant::now();
        let entries_mid = load_entries();
        assert_eq!(entries_mid.len(), 4);
        assert!(toggle_pin(&gone_b), "pinning concurrently during slow probe must not deadlock");
        let newly_opened = env.path("opened_mid_prune.xlsx");
        touch(&newly_opened);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "UI recent ops must not stall while prune probes filesystem"
        );

        let _ = release_tx.send(());
        let removed = handle.join().expect("prune worker joined").removed;
        assert_eq!(removed, 1, "only unpinned missing gone_a should be removed");
        let after = load();
        assert!(!after.iter().any(|p| same(p, &gone_a)));
        assert!(after.iter().any(|p| same(p, &gone_b)), "concurrently pinned entry must survive");
        assert!(after.iter().any(|p| same(p, &newly_opened)), "concurrently touched entry must survive");
        assert!(after.iter().any(|p| same(p, &net_p)), "network path must survive");

        // 2. Async prune via SheetApp updates tree & status without blocking UI
        let gone_c = env.path("gone_c.xlsx");
        touch(&gone_c);
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.start_prune_missing_recent(&ctx);
        assert!(app.app.recent_manual_prune_rx.is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.app.recent_manual_prune_rx.is_some() {
            poll_manual_prune(&mut app.app.recent_manual_prune_rx, &mut app.status, &ctx);
            assert!(std::time::Instant::now() < deadline, "async recent prune timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.status.contains("已清理"), "status={}", app.status);
        assert!(app.status.contains("暂时无法访问"), "status={}", app.status);
        // 首页没有状态栏，结果必须同时出现在浮动提示里。
        let toast = crate::frame_pipeline::floating_toast_text(&ctx);
        assert_eq!(toast.as_deref(), Some(app.status.as_str()));
        assert!(!load().iter().any(|p| same(p, &gone_c)));
        assert!(load().iter().any(|p| same(p, &net_p)));
    }

    #[test]
    fn prune_skips_a_reopened_path_even_when_recent_bytes_have_not_changed() {
        let env = TestEnv::new("recent-prune-reopen");
        let restored = env.path("restored.xlsx");
        let missing = env.path("missing.xlsx");
        touch(&missing);
        touch(&restored);
        let before = std::fs::read(store()).unwrap();
        let mut seen = false;
        let report = prune_missing_manual_with(|p| {
            if p == restored {
                seen = true;
                assert!(!p.exists());
            } else {
                assert!(seen && p == missing);
                std::fs::write(&restored, b"new").unwrap();
                touch(&restored);
                assert_eq!(std::fs::read(store()).unwrap(), before);
            }
            Some(Presence::Missing)
        });
        assert_eq!(report.removed, 1);
        assert!(report.failure.is_none());
        assert_eq!(load(), [restored]);
    }

    #[test]
    fn prune_retains_a_path_reopened_by_another_process() {
        const CHILD: &str = "CELLAN_TEST_RECENT_REOPEN";
        if let Some(path) = std::env::var_os(CHILD) {
            // The child inherits the parent's isolated TestEnv. Refuse any other profile.
            let path = PathBuf::from(path);
            let root = crate::test_env::run_root();
            assert!(path.starts_with(&root) && store().starts_with(&root));
            assert_eq!(load().first(), Some(&path));
            std::fs::write(&path, b"reopened").unwrap();
            touch(&path);
            return;
        }
        let env = TestEnv::new("recent-second-instance");
        let file = env.path("first.xlsx");
        let other = env.path("missing.xlsx");
        touch(&other);
        touch(&file);
        let before = std::fs::read(store()).unwrap();
        let report = prune_missing_manual_with(|p| {
            assert!(!p.exists());
            if p == other {
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "recent::tests::prune_retains_a_path_reopened_by_another_process"])
                    .env(CHILD, &file)
                    .output()
                    .unwrap();
                assert!(result.status.success(), "{result:?}");
                assert!(file.is_file());
                assert_eq!(std::fs::read(store()).unwrap(), before);
                // A local update after the foreign one must not hide the conflict.
                touch(&file);
            }
            Some(Presence::Missing)
        });
        assert_eq!(report.removed, 0);
        assert_eq!(report.failure, Some(PruneFailure::Changed));
        assert_eq!(std::fs::read(store()).unwrap(), before);
        assert_eq!(prune_missing_manual(stat_is_file, || {}).removed, 1);
        assert_eq!(load(), [file]);
    }

    #[test]
    fn prune_preserves_entries_relinked_or_unpinned_during_the_probe() {
        let env = TestEnv::new("recent-prune-rename");
        let file = env.path("gone.xlsx");
        let moved = env.path("moved.xlsx");
        touch(&file);
        for transition in 0..3 {
            let report = prune_missing_manual_with(|p| {
                assert_eq!(p, file);
                match transition {
                    0 => { forget(p); touch(p); }
                    1 => { assert!(toggle_pin(p)); assert!(!toggle_pin(p)); }
                    _ => { assert!(relink(p, &moved).unwrap()); assert!(relink(&moved, p).unwrap()); }
                }
                Some(Presence::Missing)
            });
            assert_eq!(report.removed, 0);
            assert_eq!(load(), [file.clone()]);
        }
        assert_eq!(prune_missing_manual_with(|_| Some(Presence::Missing)).removed, 1);
        assert!(load().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn prune_write_failure_leaves_history_intact_and_reports_no_removal() {
        use std::os::windows::fs::OpenOptionsExt;
        let env = TestEnv::new("recent-prune-locked");
        let file = env.path("missing.xlsx");
        touch(&file);
        let before = std::fs::read(store()).unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(store()).unwrap();
        let report = prune_missing_manual(stat_is_file, || panic!("uncommitted deletion"));
        assert_eq!(report.removed, 0);
        assert!(matches!(report.failure, Some(PruneFailure::Write(_))));
        assert_eq!(std::fs::read(store()).unwrap(), before);
        assert_eq!(load(), [file]);
        let ctx = eframe::egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut job = Some(rx);
        let mut status = String::new();
        tx.send(PruneStep::Done(report)).unwrap();
        assert!(!poll_manual_prune(&mut job, &mut status, &ctx));
        assert!(job.is_none());
        assert!(status.contains("无法保存最近文件列表") && !status.contains("已清理"), "{status}");
        assert_eq!(crate::frame_pipeline::floating_toast_text(&ctx), Some(status));
        drop(lock);
        let retry = prune_missing_manual(stat_is_file, || {});
        assert_eq!(retry.removed, 1);
        assert!(retry.failure.is_none() && load().is_empty());
    }

    #[test]
    fn manual_prune_removes_deleted_share_files_and_keeps_unreachable_ones() {
        let env = TestEnv::new("recent-prune-share");
        let local_gone = env.path("local_gone.xlsx");
        let gone = PathBuf::from(r"\\nas\finance\gone.xlsx");
        let gone_dir = PathBuf::from(r"\\?\UNC\nas\finance\old\gone.xlsx");
        let kept = PathBuf::from(r"\\nas\finance\kept.xlsx");
        let denied = PathBuf::from(r"\\nas\finance\denied.xlsx");
        let pinned = PathBuf::from(r"\\nas\finance\pinned.xlsx");
        let off_a = PathBuf::from(r"\\offline\share\a.xlsx");
        let off_b = PathBuf::from(r"\\offline\share\b.xlsx");
        for p in [&local_gone, &gone, &gone_dir, &kept, &denied, &off_a, &off_b] {
            touch(p);
        }
        assert!(toggle_pin(&pinned));

        let mut offline_calls = 0;
        let mut after_local = Vec::new();
        let report = prune_missing_manual(
            |p| {
                let text = display_path(p);
                if local_gone.ancestors().last() == Some(p) {
                    return Ok(false);
                }
                let code = if text.starts_with(r"\\offline\") {
                    offline_calls += 1;
                    // 断线的映射盘也报“找不到路径”，不能据此认定文件已删除。
                    3
                } else if text == r"\\nas\finance\" {
                    return Ok(false);
                } else if text.ends_with("kept.xlsx") {
                    return Ok(true);
                } else if text.ends_with("denied.xlsx") {
                    5
                } else if text.contains(r"\old\") {
                    3
                } else {
                    2
                };
                Err(std::io::Error::from_raw_os_error(code))
            },
            || after_local = load(),
        );
        assert_eq!(report, PruneReport { removed: 3, pinned: 1, unknown: 3, failure: None });
        assert_eq!(offline_calls, 1, "同一断线共享盘只应等待一次");
        assert!(!after_local.contains(&local_gone), "本地记录应先清理，不等共享盘");
        assert!(after_local.contains(&gone));
        assert_eq!(load(), [pinned, off_b, off_a, denied, kept]);
        let text = report.message();
        for part in ["已清理 3 条", "1 条已失效但被固定", "3 条暂时无法访问"] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn share_probe_keeps_entries_when_the_share_drops_midway() {
        let file = Path::new(r"\\nas\finance\report.xlsx");
        let run = |answers: &[Result<bool, i32>]| {
            let mut answers = answers.iter();
            let mut offline = Default::default();
            probe_share(file, &mut offline, &mut |_| {
                answers.next().expect("unexpected probe").map_err(std::io::Error::from_raw_os_error)
            })
        };
        assert_eq!(run(&[Ok(false), Err(2), Ok(false)]), Presence::Missing);
        assert_eq!(run(&[Err(5), Err(2), Err(5)]), Presence::Missing);
        assert_eq!(run(&[Ok(false), Err(3), Err(3)]), Presence::Unknown);
        // 53、67 在标准库里也归为 NotFound，但含义是网络不通。
        assert_eq!(run(&[Ok(false), Err(53), Ok(false)]), Presence::Unknown);
        assert_eq!(run(&[Err(67)]), Presence::Unknown);
    }

    #[test]
    fn same_path_pure_memory_unifies_macos_nfd_and_windows_nfc() {
        let nfc = Path::new("/Users/chronicat/Documents/レポート_が_Café.xlsx");
        let nfd = Path::new("/Users/chronicat/Documents/レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx");
        assert!(same(nfc, nfd));

        let _env = TestEnv::new("recent-nfc-nfd-dedup");
        touch(nfd);
        touch(nfc);
        assert_eq!(load().len(), 1, "NFC and NFD recent entries must deduplicate");
        assert!(toggle_pin(nfd));
        assert!(is_pinned(nfc));
        forget(nfc);
        assert!(load().is_empty());
    }
}

#[cfg(test)]
mod recent_version_tests {
    use super::*;

    #[test]
    fn a_replaced_file_invalidates_positive_negative_and_ready_thumbnail_results() {
        let env = crate::test_env::TestEnv::new("recent-same-path-preview");
        let _display_guard = env.chinese_controls();

        let ctx = eframe::egui::Context::default();
        for first in [true, false] {
            for delayed in [false, true] {
                let path = env.path(&format!("thumb-{first}-{delayed}.xlsx"));
                let mut thumbs = std::collections::HashMap::new();
                let mut worker = ThumbnailWorker::default();
                let write = |has_thumbnail| {
                    if has_thumbnail {
                        write_synthetic_xlsx_with_thumbnail(&path);
                    } else {
                        sheetcore::xlsx::save_atomic(&path, &sheetcore::Workbook::new_blank())
                            .unwrap();
                    }
                    touch(&path);
                    assert_eq!(load_thumbnail_rgba(&path).is_some(), has_thumbnail);
                    std::fs::metadata(&path).unwrap().len()
                };
                let size = write(first);
                worker.request(&ctx, &path, &mut thumbs);
                worker.request(&ctx, &path, &mut thumbs);
                assert_eq!(worker.submitted_count, 1);
                let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while worker.ready_len() != 1 {
                    worker.drain_decoded_without_upload();
                    assert!(std::time::Instant::now() < limit);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                if !delayed {
                    worker.poll_uploads(&ctx, &mut thumbs, 2);
                    assert_eq!(thumbs[&path].is_some(), first);
                    worker.request(&ctx, &path, &mut thumbs);
                    assert_eq!(worker.submitted_count, 1);
                }
                let new_size = write(!first);
                assert_ne!(size, new_size);
                let item = crate::HomeRecentEntry {
                    path: path.clone(),
                    lower_haystack: String::new(),
                    name: String::new(),
                    short_dir: String::new(),
                    size_txt: new_size.to_string(),
                    modified_ms: None,
                    pinned: false,
                };
                crate::app_state::prune_home_thumbs(&mut thumbs, &[item]);
                let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    worker.request(&ctx, &path, &mut thumbs);
                    worker.poll_uploads(&ctx, &mut thumbs, 2);
                    if worker.in_flight_len() == 0
                        && worker.ready_len() == 0
                        && thumbs.contains_key(&path)
                    {
                        break;
                    }
                    assert!(std::time::Instant::now() < limit);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                assert_eq!(
                    thumbs[&path].is_some(),
                    !first,
                    "ready not uploaded={delayed}"
                );
                assert_eq!(worker.submitted_count, 2);
                worker.request(&ctx, &path, &mut thumbs);
                assert_eq!(worker.submitted_count, 2);
            }
        }
    }
}

// All stat replies are synthetic. Only the TestEnv recent-file list is touched.
#[cfg(test)]
#[cfg(windows)]
mod m3_recent_volume {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn recent_778_needs_a_reachable_root_before_pruning_a_path_error() {
        let env = TestEnv::new("m3-778");
        let document = env.path("folder/amounts.xlsx");
        let root = document.ancestors().last().unwrap();
        assert!(root.is_absolute() && document != root);
        for pinned in [false, true] {
            touch(&document);
            if pinned {
                assert!(toggle_pin(&document));
            }
            let original = std::fs::read(store()).unwrap();
            for code in [3, 21, 5] {
                let mut checked_path = false;
                let mut checked_root = false;
                let reply = prune_missing_manual(
                    |p| {
                        if p == document {
                            checked_path = true;
                            Err(std::io::Error::from_raw_os_error(3))
                        } else {
                            assert_eq!(p, root);
                            checked_root = true;
                            Err(std::io::Error::from_raw_os_error(code))
                        }
                    },
                    || panic!("nothing was proven missing"),
                );
                assert!(checked_path && checked_root, "the item alone is ambiguous");
                assert_eq!((reply.removed, reply.unknown), (0, 1));
                assert!(reply.failure.is_none());
                assert_eq!(std::fs::read(store()).unwrap(), original);
            }
            let mut notified = false;
            let result = prune_missing_manual(
                |p| {
                    if p == document {
                        Err(std::io::Error::from_raw_os_error(3))
                    } else {
                        assert_eq!(p, root);
                        Ok(false) // stat_is_file reports a reachable directory as Ok(false).
                    }
                },
                || notified = true,
            );
            assert!(result.failure.is_none());
            assert_eq!(result.unknown, 0);
            assert_eq!(
                (result.removed, result.pinned),
                if pinned { (0, 1) } else { (1, 0) }
            );
            assert_eq!(notified, !pinned);
            assert_eq!(load_entries().len(), usize::from(pinned));
            if pinned {
                assert!(is_pinned(&document));
            }
        }
    }

    #[test]
    fn recent_778_never_treats_transport_or_metadata_errors_as_local_deletion() {
        let env = TestEnv::new("m3-778-unknown");
        let p = env.path("value.xlsx");
        let root = p.ancestors().last().unwrap();
        for code in [2, 3] {
            for online in [true, false] {
                let outcome = probe_local(&p, &mut |q| {
                    if q == root && online {
                        Ok(false)
                    } else {
                        Err(std::io::Error::from_raw_os_error(code))
                    }
                });
                assert!(matches!(
                    (online, outcome),
                    (true, Presence::Missing) | (false, Presence::Unknown)
                ));
            }
        }
        for code in [5, 21, 53, 67] {
            let outcome = probe_local(&p, &mut |_| Err(std::io::Error::from_raw_os_error(code)));
            assert!(matches!(outcome, Presence::Unknown), "{code}");
        }
        assert!(matches!(probe_local(&p, &mut |_| Ok(true)), Presence::Exists));
        assert!(matches!(probe_local(&p, &mut |_| Ok(false)), Presence::Missing));
    }
}
