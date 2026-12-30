//! 左侧文件树：快速访问 + 最近文件 + 异步目录浏览。
//!
//! 约束（踩过）：断开的网络盘 `exists()` 会把主线程卡住，窗口出来了却白屏。
//! 所以这里只在后台线程里读目录，主线程只管画已经拿到的内容。

use crate::ui_kit;
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Response, Sense, Stroke, Vec2};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

const ROW_H: f32 = 22.0;
const INDENT: f32 = 13.0;

/// 目录里最多列这么多项，再多就提示用过滤框
const MAX_ROWS: usize = 600;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub name_lower: String,
    pub path: PathBuf,
    pub is_dir: bool,
}

enum Act {
    Open,
    Reveal,
    CopyPath,
    Refresh,
    AddRoot,
}

pub struct FileTree {
    roots: Vec<PathBuf>,
    children: HashMap<PathBuf, Arc<Vec<Entry>>>,
    expanded: HashSet<PathBuf>,
    loading: HashSet<PathBuf>,
    requests: Option<Sender<PathBuf>>,
    pending_location: Option<PathBuf>,
    roots_to_probe: Vec<PathBuf>,
    probes: HashSet<PathBuf>,
    tx: Sender<(PathBuf, Option<Arc<Vec<Entry>>>)>,
    rx: Receiver<(PathBuf, Option<Arc<Vec<Entry>>>)>,
    quick_rx: Option<Receiver<Vec<(String, PathBuf)>>>,
    pub error: Option<String>,
    /// 用户手动输入的 UNC / 路径
    pub manual: String,
    /// 过滤框内容
    pub filter: String,
    /// 当前打开的文档（高亮 + 快速访问里给个入口）
    pub current: Option<PathBuf>,
    /// 最近打开（由 app 灌进来，避免每帧读盘）
    pub recent: Vec<PathBuf>,
    /// 快速访问（桌面/文档/下载）
    quick: Vec<(String, PathBuf)>,
    selected: Option<PathBuf>,
    started: bool,
}

fn read_dir_entries(path: &Path) -> Option<Arc<Vec<Entry>>> {
    let mut out = Vec::new();
    {
        let rd = std::fs::read_dir(path).ok()?;
        for e in rd.flatten() {
            let p = e.path();
            let name = sheetcore::path_norm::normalize_nfc_owned(&e.file_name().to_string_lossy());
            if name.starts_with('$')
                || name.starts_with(".~")
                || name.starts_with("~$")
                || name == ".cellan-share"
                || name == "System Volume Information"
            {
                continue;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name_lower = name.to_lowercase();
            out.push(Entry {
                name,
                name_lower,
                path: p,
                is_dir,
            });
        }
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name_lower.cmp(&b.name_lower))
    });
    Some(Arc::new(out))
}

fn roots_store() -> PathBuf {
    crate::update::app_dir().join("roots.txt")
}

fn load_roots_from(path: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(path)
        .map(|t| {
            t.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

fn load_roots() -> Vec<PathBuf> {
    load_roots_from(&roots_store())
}

fn is_drive_root(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.parent().is_none()
        && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn save_roots_to(path: &Path, roots: &[PathBuf]) {
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let text: String = roots
        .iter()
        // Drive letters are regenerated at launch. UNC shares also have no parent,
        // but they must be saved explicitly, including verbatim UNC paths.
        .filter(|r| !is_drive_root(r))
        .map(|r| format!("{}\n", r.display()))
        .collect();
    let _ = sheetcore::atomic_file::write(path, text.as_bytes());
}

fn save_roots(roots: &[PathBuf]) {
    save_roots_to(&roots_store(), roots);
}

/// 用户目录下的常用位置（只做字符串拼装，不在主线程碰网络路径）
fn home_quick() -> Vec<(String, PathBuf)> {
    let Ok(home) = std::env::var("USERPROFILE") else {
        return Vec::new();
    };
    let h = PathBuf::from(home);
    let mut out = Vec::new();
    for (label, sub) in [
        ("桌面", "Desktop"),
        ("文档", "Documents"),
        ("下载", "Downloads"),
    ] {
        let p = h.join(sub);
        if p.is_dir() {
            out.push((label.to_string(), p));
        }
    }
    out
}

impl FileTree {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        let (quick_tx, quick_rx) = channel();
        crate::bg_gate::spawn_named("cellan-files", move || {
            let _ = quick_tx.send(home_quick());
        });
        // 不能在这里探测盘符（断开的网络盘会卡住首帧），先列字母，读取全在后台
        let mut roots: Vec<PathBuf> = (b'A'..=b'Z')
            .map(|c| PathBuf::from(format!("{}:\\", c as char)))
            .collect();
        // 上次用过的 UNC 路径排在最前
        for r in load_roots().into_iter().rev() {
            roots.retain(|x| x != &r);
            roots.insert(0, r);
        }
        Self {
            roots,
            children: HashMap::new(),
            expanded: HashSet::new(),
            loading: HashSet::new(),
            requests: None,
            pending_location: None,
            roots_to_probe: Vec::new(),
            probes: HashSet::new(),
            tx,
            rx,
            quick_rx: Some(quick_rx),
            error: None,
            manual: String::new(),
            filter: String::new(),
            current: None,
            recent: Vec::new(),
            quick: Vec::new(),
            selected: None,
            started: false,
        }
    }

    pub fn set_current(&mut self, path: Option<PathBuf>) {
        self.current = path;
    }

    pub fn set_recent(&mut self, list: Vec<PathBuf>) {
        self.recent = list;
    }

    /// 只记录展开与选中状态。侧栏未显示时不扫描文件所在目录或其祖先。
    /// 读取由 ui 在显示已展开的节点时发起。
    pub fn locate(&mut self, path: &Path) {
        if crate::debug_flags::tree_log() {
            eprintln!("[tree] locate {}", path.display());
        }
        self.expanded
            .extend(path.ancestors().skip(1).map(Path::to_path_buf));
        self.pending_location = Some(path.to_path_buf());
        self.selected = Some(path.to_path_buf());
    }

    // Reuse readers for both startup drive discovery and interactive expansion.
    // Only recv holds the lock. A stalled share must not serialize all other reads.
    pub fn prepare_readers(&mut self, ctx: &egui::Context) {
        if self.requests.is_some() {
            return;
        }
        let (send, requests) = channel::<PathBuf>();
        let requests = Arc::new(std::sync::Mutex::new(requests));
        for _ in 0..4 {
            let requests = requests.clone();
            let results = self.tx.clone();
            let wake = ctx.clone();
            crate::bg_gate::spawn_named("cellan-files", move || loop {
                let next = requests.lock().unwrap().recv();
                let Ok(path) = next else { break };
                let entries = read_dir_entries(&path);
                if results.send((path, entries)).is_err() {
                    break;
                }
                wake.request_repaint();
            });
        }
        self.requests = Some(send);
    }

    fn request(&mut self, path: PathBuf) {
        if self.children.contains_key(&path) || self.loading.contains(&path) {
            return;
        }
        if let Some(requests) = &self.requests {
            if requests.send(path.clone()).is_ok() {
                self.loading.insert(path);
            }
        }
    }

    fn request_visible_directories(&mut self) {
        // Queue all ancestors before filtering, even when opening a second document.
        if let Some(path) = self.pending_location.take() {
            let parents: Vec<_> = path.ancestors().skip(1).collect();
            for dir in parents.into_iter().rev() {
                self.request(dir.to_path_buf());
            }
        }
        if !self.started {
            self.started = true;
            self.roots_to_probe = self.roots.iter().rev().cloned().collect();
        }
        // Leave two readers available for interactive navigation even if mapped
        // drives are offline. An explicit request can jump ahead of queued roots.
        while self.probes.len() < 2 {
            let Some(root) = self.roots_to_probe.pop() else { break };
            if !self.loading.contains(&root) && !self.children.contains_key(&root) {
                self.request(root.clone());
                self.probes.insert(root);
            }
        }
    }

    fn poll_quick(&mut self) {
        if let Some(rx) = &self.quick_rx {
            match rx.try_recv() {
                Ok(q) => {
                    self.quick = q;
                    self.quick_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.quick_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    pub fn pump(&mut self) {
        self.poll_quick();
        while let Ok((path, entries)) = self.rx.try_recv() {
            self.loading.remove(&path);
            self.probes.remove(&path);
            match entries {
                Some(list) => {
                    self.children.insert(path, list);
                }
                None => {
                    // Only remove unavailable auto-discovered drives. Keep saved
                    // shares visible when offline so Refresh can retry them.
                    if is_drive_root(&path) {
                        self.roots.retain(|r| r != &path);
                    } else {
                        self.children.insert(path, Arc::new(Vec::new()));
                    }
                }
            }
        }
    }

    pub fn add_root(&mut self, path: PathBuf) {
        self.expanded.insert(path.clone());
        if !self.roots.contains(&path) {
            self.roots.insert(0, path.clone());
            save_roots(&self.roots);
        }
        self.request(path);
    }

    // ---------------------------------------------------------------- 过滤

    fn openable(path: &Path) -> bool {
        matches!(ext_of(path).as_str(), "xlsx" | "xlsm" | "xltx" | "xltm" | "xls" | "xlsb" | "et" | "ett" | "ods" | "csv" | "tsv")
    }

    fn hit(&self, e: &Entry, filter_lower: &str) -> bool {
        if !e.is_dir && !Self::openable(&e.path) {
            return false;
        }
        if filter_lower.is_empty() {
            return true;
        }
        if e.name_lower.contains(filter_lower) {
            return true;
        }
        e.is_dir && self.subtree_hit(&e.path, filter_lower)
    }

    fn subtree_hit(&self, path: &Path, f: &str) -> bool {
        // Search only the cached tree. Never open a directory here.
        if !self.children.contains_key(path) {
            return false;
        }
        let mut pending = vec![path];
        let mut visited = HashSet::new();
        while let Some(dir) = pending.pop() {
            if !visited.insert(dir) {
                continue;
            }
            let Some(list) = self.children.get(dir) else { continue };
            for e in list.iter() {
                if e.name_lower.contains(f) && (e.is_dir || Self::openable(&e.path)) {
                    return true;
                }
                if e.is_dir && self.children.contains_key(&e.path) {
                    pending.push(&e.path);
                }
            }
        }
        false
    }

    fn filtering(&self) -> bool {
        !self.filter.trim().is_empty()
    }

    // ---------------------------------------------------------------- 绘制

    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        self.ui_in_card(ui, false).0
    }

    /// 悬浮卡片版左侧文件浏览器：带统一 42px 顶部卡片帽、搜索/路径卡片与树状列表卡片。
    pub fn ui_in_card(&mut self, ui: &mut egui::Ui, show_close: bool) -> (Option<PathBuf>, bool) {
        self.prepare_readers(ui.ctx());
        self.poll_quick();
        let pal = crate::theme::palette();
        let mut open: Option<PathBuf> = None;
        let mut close_clicked = false;
        let mut refresh_clicked = false;

        let panel_rect = ui.max_rect();
        ui.spacing_mut().item_spacing = Vec2::ZERO;

        let hdr_rect = ui_kit::side_panel_header(
            ui,
            crate::ui_icons::Icon::Open,
            pal.info_bg,
            pal.info_border(),
            pal.brand_ink(),
            crate::i18n::pick("文件", "Files"),
            None,
            |ui| {
                if show_close && ui_kit::close_icon_button(ui, crate::i18n::pick("关闭文件面板", "Close file panel")).clicked() {
                    close_clicked = true;
                }
                if ui_kit::pill(ui, crate::i18n::pick("刷新", "Refresh"), crate::i18n::pick("刷新已展开的目录", "Refresh expanded folders")).clicked() {
                    refresh_clicked = true;
                }
            },
        );
        if refresh_clicked {
            let keys: Vec<PathBuf> = self.children.keys().cloned().collect();
            for k in keys {
                self.children.remove(&k);
                if self.expanded.contains(&k) {
                    self.request(k);
                }
            }
        }

        let Some(mut body_ui) = ui_kit::side_panel_body(ui, panel_rect, hdr_rect) else {
            return (None, close_clicked);
        };

        // 顶部搜索与路径跳转子卡片
        egui::Frame::NONE
            .inner_margin(egui::Margin {
                left: 8,
                right: 8,
                top: 8,
                bottom: 4,
            })
            .show(&mut body_ui, |ui| {
                egui::Frame::NONE
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                    .corner_radius(8.0)
                    .shadow(ui_kit::card_shadow(pal, 4, 1))
                    .inner_margin(egui::Margin::symmetric(8, 8))
                    .show(ui, |ui| {
                        ui.set_width((ui.available_width() - 2.0).max(80.0));
                        ui.spacing_mut().item_spacing.y = 6.0;
                        let filter = ui_kit::text_input_sized(
                            ui, None, &mut self.filter, crate::i18n::pick("过滤文件名…", "Filter by file name…"), Vec2::new(f32::INFINITY, 28.0),
                        );
                        // 实时过滤不需确认，回车只结束输入，不能同时打开目录树中选中的文件。
                        let _ = ui_kit::text_edit_enter_submitted(ui, &filter);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let input_w = (ui.available_width() - 50.0).max(60.0);
                            let resp = ui_kit::text_input_sized(
                                ui, None, &mut self.manual, crate::i18n::pick("输入本地路径或局域网共享路径…", "Local or network folder path…"), Vec2::new(input_w, 28.0),
                            );
                            let submit = ui_kit::text_edit_enter_submitted(ui, &resp);
                            if ui_kit::pill(ui, crate::i18n::pick("转到", "Go"), crate::i18n::pick("加入网络共享或本地文件夹路径", "Add a local or shared folder")).clicked()
                                || submit
                            {
                                let p = PathBuf::from(self.manual.trim());
                                if p.as_os_str().is_empty() {
                                    self.error = Some(crate::i18n::pick("请输入路径", "Enter a path").into());
                                } else {
                                    self.error = None;
                                    // Explicit navigation must reveal the target even if an old search has no matches.
                                    self.filter.clear();
                                    self.add_root(p);
                                }
                            }
                        });
                        if let Some(e) = self.error.clone() {
                            ui.label(egui::RichText::new(e).size(11.0).color(pal.err_fg));
                        }
                    });
            });

        self.request_visible_directories();

        // 下方滚动卡片区（快速访问 + 最近 + 目录树）
        let filter_lower = sheetcore::path_norm::normalize_nfc(self.filter.trim()).to_lowercase();
        let mut flat: Vec<(PathBuf, bool)> = Vec::new();
        let scroll_avail = body_ui.available_rect_before_wrap();
        egui::Frame::NONE
            .inner_margin(egui::Margin {
                left: 8,
                right: 8,
                top: 4,
                bottom: 8,
            })
            .show(&mut body_ui, |ui| {
                let card_h = (scroll_avail.height() - 12.0).max(40.0);
                egui::Frame::NONE
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                    .corner_radius(8.0)
                    .shadow(ui_kit::card_shadow(pal, 4, 1))
                    .inner_margin(egui::Margin::symmetric(6, 6))
                    .show(ui, |ui| {
                        ui.set_width((ui.available_width() - 2.0).max(80.0));
                        egui::ScrollArea::vertical()
                            .id_salt("files_tree_card_scroll")
                            .max_height((card_h - 14.0).max(32.0))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;

                                // 快速访问
                                let mut quick_all = self.quick.clone();
                                if let Some(d) = self.current.as_ref().and_then(|p| p.parent()) {
                                    if !quick_all.iter().any(|(_, p)| p == d) {
                                        quick_all.insert(0, (crate::i18n::pick("当前文件", "Current folder").to_string(), d.to_path_buf()));
                                    }
                                }
                                if !quick_all.is_empty() {
                                    section(ui, crate::i18n::pick("快速访问", "Quick access"));
                                    for (label, path) in &quick_all {
                                        let mut act = None;
                                        let r = self.row(
                                            ui,
                                            0,
                                            RowKind::QuickFolder,
                                            match label.as_str() {
                                                "桌面" => crate::i18n::pick("桌面", "Desktop"),
                                                "文档" => crate::i18n::pick("文档", "Documents"),
                                                "下载" => crate::i18n::pick("下载", "Downloads"),
                                                other => other,
                                            },
                                            false,
                                            false,
                                            &mut act,
                                        );
                                        match act {
                                            Some(Act::Open) | Some(Act::AddRoot) => {
                                                self.add_root(path.clone())
                                            }
                                            Some(Act::Reveal) => reveal(path),
                                            Some(Act::CopyPath) => copy(ui, path),
                                            _ => {}
                                        }
                                        if r.clicked() {
                                            self.add_root(path.clone());
                                        }
                                        r.on_hover_text(path.display().to_string());
                                    }
                                }

                                // 最近文件
                                let recent = self.recent.clone();
                                if !recent.is_empty() && !self.filtering() {
                                    section(ui, crate::i18n::pick("最近", "Recent"));
                                    for p in recent.iter().take(6) {
                                        let name = sheetcore::path_norm::file_name_lossy_nfc(p)
                                            .unwrap_or_else(|| {
                                                sheetcore::path_norm::normalize_nfc_owned(
                                                    &p.to_string_lossy(),
                                                )
                                            });
                                        let is_cur = self.current.as_ref() == Some(p);
                                        let is_sel = self.selected.as_ref() == Some(p);
                                        let mut act = None;
                                        let r = self.row(
                                            ui,
                                            0,
                                            RowKind::File(ext_of(p)),
                                            &name,
                                            is_cur,
                                            is_sel,
                                            &mut act,
                                        );
                                        match act {
                                            Some(Act::Open) => open = Some(p.clone()),
                                            Some(Act::Reveal) => reveal(p),
                                            Some(Act::CopyPath) => copy(ui, p),
                                            _ => {}
                                        }
                                        if r.clicked() {
                                            self.selected = Some(p.clone());
                                        }
                                        if r.double_clicked() {
                                            open = Some(p.clone());
                                        }
                                        r.on_hover_text(p.display().to_string());
                                    }
                                }

                                section(ui, crate::i18n::pick("目录", "Folders"));
                                let roots = self.roots.clone();
                                for r in roots {
                                    let mut act = None;
                                    self.node_ui(ui, &r, true, 0, &filter_lower, &mut open, &mut act, &mut flat);
                                    self.apply(ui, &r, act, &mut open, true);
                                }
                                if self.filtering() && flat.is_empty() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick("没有匹配的文件（只搜已展开的目录）", "No matches in expanded folders"))
                                            .size(11.0)
                                            .color(pal.text_weak),
                                    );
                                }
                            });
                    });
            });

        // 键盘：上下移动、Enter 打开、左右折叠展开
        self.keys(&mut body_ui, &flat, &mut open);
        (open, close_clicked)
    }

    fn apply(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        act: Option<Act>,
        open: &mut Option<PathBuf>,
        is_dir: bool,
    ) {
        let Some(act) = act else { return };
        match act {
            Act::Open => {
                if is_dir {
                    self.toggle(path);
                } else {
                    *open = Some(path.to_path_buf());
                }
            }
            Act::Reveal => reveal(path),
            Act::CopyPath => copy(ui, path),
            Act::Refresh => {
                self.children.remove(path);
                if self.expanded.contains(path) {
                    self.request(path.to_path_buf());
                }
            }
            Act::AddRoot => self.add_root(path.to_path_buf()),
        }
    }

    fn toggle(&mut self, path: &Path) {
        if self.expanded.contains(path) {
            self.expanded.remove(path);
        } else {
            self.expanded.insert(path.to_path_buf());
            self.request(path.to_path_buf());
        }
    }

    fn keys(&mut self, ui: &mut egui::Ui, flat: &[(PathBuf, bool)], open: &mut Option<PathBuf>) {
        if !ui.ui_contains_pointer()
            || ui.ctx().wants_keyboard_input()
            || ui_kit::any_text_edit_context_menu_open(ui.ctx())
            || flat.is_empty()
        {
            return;
        }
        let mut index = self.selected.as_ref().and_then(|s| flat.iter().position(|(p, _)| p == s));
        ui.input_mut(|i| {
            // Keep non-tree events in place. An Enter before a direction key
            // opens the previous entry; after the key it opens the new one.
            use egui::Key::{ArrowDown, ArrowLeft, ArrowRight, ArrowUp, Enter};
            i.events.retain(|ev| {
                let egui::Event::Key { key, pressed: true, modifiers, .. } = ev else { return true };
                if !modifiers.matches_logically(egui::Modifiers::NONE) {
                    return true;
                }
                match *key {
                    ArrowDown | ArrowUp => {
                        let next = match (*key, index) {
                            (_, None) => 0,
                            (ArrowUp, Some(n)) => n.saturating_sub(1),
                            (_, Some(n)) => (n + 1).min(flat.len() - 1),
                        };
                        index = Some(next);
                        self.selected = Some(flat[next].0.clone());
                    }
                    Enter | ArrowRight | ArrowLeft => {
                        if let Some(n) = index {
                            let (path, dir) = &flat[n];
                            if *dir && (*key == Enter || (*key == ArrowLeft) == self.expanded.contains(path)) {
                                self.toggle(path);
                            } else if !dir && *key == Enter && open.is_none() {
                                *open = Some(path.clone());
                            }
                        }
                    }
                    _ => return true,
                }
                false
            });
        });
    }

    fn node_ui(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        is_dir: bool,
        depth: usize,
        filter_lower: &str,
        open: &mut Option<PathBuf>,
        act: &mut Option<Act>,
        flat: &mut Vec<(PathBuf, bool)>,
    ) {
        if depth == 0 && is_dir && !filter_lower.is_empty()
            && !self.loading.contains(path)
            && !self.subtree_hit(path, filter_lower)
        {
            return;
        }
        let label = if depth == 0 {
            path.display().to_string()
        } else {
            path.file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string())
        };

        if is_dir {
            let expanded = self.expanded.contains(path);
            if expanded && !self.children.contains_key(path) {
                self.request(path.to_path_buf());
            }
            let loading = self.loading.contains(path);
            let kind = if loading {
                RowKind::Loading
            } else {
                RowKind::Dir(expanded)
            };
            let cur = self.current.as_ref().and_then(|p| p.parent()) == Some(path);
            let is_sel = self.selected.as_deref() == Some(path);
            flat.push((path.to_path_buf(), true));
            let resp = self.row(ui, depth, kind, &label, cur, is_sel, act);
            if resp.clicked() || resp.double_clicked() {
                self.selected = Some(path.to_path_buf());
                self.toggle(path);
            }
            resp.on_hover_text(path.display().to_string());
            if expanded && crate::debug_flags::tree_log() {
                eprintln!(
                    "[tree] 展开 {} 子项={}",
                    path.display(),
                    self.children.get(path).map(|v| v.len()).unwrap_or(0)
                );
            }
            if expanded {
                if let Some(children) = self.children.get(path).map(Arc::clone) {
                    let mut shown = 0usize;
                    for c in children.iter() {
                        if !self.hit(c, filter_lower) {
                            continue;
                        }
                        if shown == MAX_ROWS {
                            let pal = crate::theme::palette();
                            let msg = if crate::i18n::is_en() {
                                format!(
                                    "{}… (first {} matches shown, filter to narrow)",
                                    "   ".repeat(depth + 1), MAX_ROWS
                                )
                            } else {
                                format!(
                                    "{}……（仅显示前 {} 个匹配项，请缩小范围）",
                                    "   ".repeat(depth + 1), MAX_ROWS
                                )
                            };
                            ui.label(
                                egui::RichText::new(msg)
                                    .size(11.0)
                                    .color(pal.text_weak),
                            );
                            break;
                        }
                        shown += 1;
                        let mut sub = None;
                        self.node_ui(
                            ui,
                            &c.path,
                            c.is_dir,
                            depth + 1,
                            filter_lower,
                            open,
                            &mut sub,
                            flat,
                        );
                        self.apply(ui, &c.path, sub, open, c.is_dir);
                    }
                }
            }
        } else {
            let ext = ext_of(path);
            let is_cur = self.current.as_deref() == Some(path);
            let is_sel = self.selected.as_deref() == Some(path);
            flat.push((path.to_path_buf(), false));
            let resp = self.row(ui, depth, RowKind::File(ext), &label, is_cur, is_sel, act);
            if resp.clicked() {
                self.selected = Some(path.to_path_buf());
            }
            if resp.double_clicked() {
                *open = Some(path.to_path_buf());
            }
            resp.on_hover_text(path.display().to_string());
        }
    }

    /// 一行：背景 + 缩进 + 箭头 + 图标 + 文字 + 右键菜单
    fn row(
        &self,
        ui: &mut egui::Ui,
        depth: usize,
        kind: RowKind,
        label: &str,
        active: bool,
        selected: bool,
        act: &mut Option<Act>,
    ) -> Response {
        let pal = crate::theme::palette();
        let w = ui.available_width().max(60.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, ROW_H), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if active && selected {
            ui.painter().rect(
                rect,
                4.0,
                pal.accent_tint,
                Stroke::new(1.0_f32, pal.accent),
                egui::StrokeKind::Inside,
            );
        } else if active {
            ui.painter().rect_filled(rect, 4.0, pal.accent_tint);
        } else if selected {
            ui.painter().rect(
                rect,
                4.0,
                pal.hover,
                Stroke::new(1.0_f32, pal.accent),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, 4.0, pal.hover);
        }
        let clip = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        let cy = rect.center().y;
        let mut x = rect.left() + 4.0 + depth as f32 * INDENT;

        match &kind {
            RowKind::Dir(open) => chevron(&clip, Pos2::new(x + 5.0, cy), *open, pal.text_weak),
            RowKind::Loading => {
                // 轻量三点加载态矢量指示
                for k in 0..3 {
                    clip.circle_filled(
                        Pos2::new(x + 1.5 + k as f32 * 3.5, cy),
                        1.1,
                        pal.text_weak,
                    );
                }
            }
            _ => {}
        }
        x += 15.0;

        match &kind {
            RowKind::Dir(_) => folder_icon(&clip, Pos2::new(x, cy), pal),
            RowKind::QuickFolder => {
                let ir = Rect::from_center_size(Pos2::new(x + 1.0, cy), Vec2::splat(14.0));
                crate::ui_icons::draw_excel(&clip, ir, crate::ui_icons::Icon::Open, pal.brand_ink(), true);
            }
            RowKind::File(ext) => file_icon(&clip, Pos2::new(x, cy), ext, pal),
            RowKind::Loading => {}
        }
        x += 20.0;

        let text_w = (rect.right() - x - 6.0).max(16.0);
        let text_col = if active { pal.accent } else { pal.text };
        let font = if active {
            ui_kit::medium_in(ui.ctx(), 12.0)
        } else {
            FontId::proportional(12.0)
        };
        let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, text_col);
        job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
        let galley = ui.painter().layout_job(job);
        let tpos = Align2::LEFT_CENTER
            .anchor_size(Pos2::new(x, cy), galley.size())
            .min;
        clip.galley(tpos, galley, text_col);
        if crate::debug_flags::tree_log() {
            let kind_tag = match &kind {
                RowKind::Dir(o) => {
                    if *o {
                        "dir+"
                    } else {
                        "dir"
                    }
                }
                RowKind::QuickFolder => "quick",
                RowKind::File(_) => "file",
                RowKind::Loading => "load",
            };
            eprintln!(
                "[tree] y={:.1} h={:.1} x={:.1} d={} {} {}",
                rect.top(),
                rect.height(),
                x,
                depth,
                kind_tag,
                label
            );
        }

        let is_dir = matches!(kind, RowKind::Dir(_) | RowKind::QuickFolder | RowKind::Loading);
        let is_quick = matches!(kind, RowKind::QuickFolder);
        let open_lbl = match kind {
            RowKind::Dir(true) => crate::i18n::pick("折叠", "Collapse"),
            RowKind::Dir(false) | RowKind::Loading => crate::i18n::pick("展开", "Expand"),
            RowKind::QuickFolder => crate::i18n::pick("加入目录树", "Add to Tree"),
            RowKind::File(_) => crate::i18n::pick("打开", "Open"),
        };
        let mut pending: Option<Act> = None;
        resp.clone().context_menu(|ui| {
            if ui_kit::popup_item(ui, open_lbl, true, 0.0).clicked() {
                pending = Some(Act::Open);
                ui.close_menu();
            }
            if ui_kit::popup_item(
                ui,
                crate::i18n::pick("在资源管理器中显示", "Reveal in Explorer"),
                true,
                0.0,
            )
            .clicked()
            {
                pending = Some(Act::Reveal);
                ui.close_menu();
            }
            if ui_kit::popup_item(ui, crate::i18n::pick("复制路径", "Copy Path"), true, 0.0).clicked() {
                pending = Some(Act::CopyPath);
                ui.close_menu();
            }
            if is_dir {
                ui.separator();
                if !is_quick
                    && ui_kit::popup_item(ui, crate::i18n::pick("刷新", "Refresh"), true, 0.0).clicked()
                {
                    pending = Some(Act::Refresh);
                    ui.close_menu();
                }
                if ui_kit::popup_item(
                    ui,
                    crate::i18n::pick("加入根目录", "Add as Root Folder"),
                    true,
                    0.0,
                )
                .clicked()
                {
                    pending = Some(Act::AddRoot);
                    ui.close_menu();
                }
            }
        });
        if pending.is_some() {
            *act = pending;
        }
        resp
    }
}

#[derive(Clone)]
enum RowKind {
    Dir(bool),
    QuickFolder,
    File(String),
    Loading,
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn chevron(p: &egui::Painter, c: Pos2, open: bool, color: Color32) {
    let st = Stroke::new(1.15_f32, color);
    if open {
        p.line_segment([c + Vec2::new(-2.8, -1.5), c + Vec2::new(0.0, 1.5)], st);
        p.line_segment([c + Vec2::new(0.0, 1.5), c + Vec2::new(2.8, -1.5)], st);
    } else {
        p.line_segment([c + Vec2::new(-1.5, -2.8), c + Vec2::new(1.5, 0.0)], st);
        p.line_segment([c + Vec2::new(1.5, 0.0), c + Vec2::new(-1.5, 2.8)], st);
    }
}

fn folder_icon(p: &egui::Painter, c: Pos2, pal: crate::theme::ThemePalette) {
    let body = Rect::from_center_size(Pos2::new(c.x + 1.0, c.y + 1.5), Vec2::new(14.0, 10.0));
    let tab = Rect::from_min_size(Pos2::new(body.left(), body.top() - 2.5), Vec2::new(6.0, 3.0));
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let tab_fill = if is_hc { pal.warn_fg } else { Color32::from_rgb(229, 176, 74) };
    let body_fill = if is_hc { pal.card_bg } else { Color32::from_rgb(240, 190, 96) };
    let stroke_col = if is_hc { pal.warn_fg } else { Color32::from_rgb(198, 148, 58) };
    p.rect_filled(tab, 1.0, tab_fill);
    p.rect_filled(body, 2.0, body_fill);
    p.rect_stroke(
        body,
        2.0,
        Stroke::new(if is_hc { 1.25_f32 } else { 1.0_f32 }, stroke_col),
        egui::StrokeKind::Inside,
    );
}

fn file_icon(p: &egui::Painter, c: Pos2, ext: &str, pal: crate::theme::ThemePalette) {
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let (fill, ink, letter) = match ext {
        "xlsx" | "xlsm" | "xltx" | "xltm" => (Color32::from_rgb(26, 108, 64), Color32::WHITE, "X"),
        "xls" | "xlsb" => (Color32::from_rgb(38, 118, 74), Color32::WHITE, "X"),
        "et" | "ett" => (Color32::from_rgb(20, 122, 90), Color32::WHITE, "E"),
        "ods" => (Color32::from_rgb(24, 108, 158), Color32::WHITE, "O"),
        "csv" | "tsv" => (Color32::from_rgb(58, 102, 82), Color32::WHITE, "C"),
        _ => (Color32::from_rgb(92, 100, 112), Color32::WHITE, "F"),
    };
    let r = Rect::from_center_size(c, Vec2::new(14.0, 16.0));
    let (badge_fill, badge_ink) = if is_hc {
        (pal.card_bg, pal.text)
    } else {
        (fill, ink)
    };
    p.rect_filled(r, 2.0, badge_fill);
    if is_hc {
        p.rect_stroke(r, 2.0, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
    }
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        letter,
        FontId::proportional(10.0),
        badge_ink,
    );
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(3.0);
    ui.label(
        egui::RichText::new(title)
            .size(11.0)
            .strong()
            .color(crate::theme::palette().text_weak),
    );
}

fn reveal(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
}

fn copy(ui: &egui::Ui, path: &Path) {
    ui.ctx().copy_text(path.display().to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_sidebar_enter_respects_ime_menu_and_selected_directory() {
        let env = crate::test_env::TestEnv::new("file-sidebar-enter");
        let root = env.path("fixture");
        let ctx = egui::Context::default();
        let mut tree = FileTree::new();
        // 仅展示已缓存的测试目录，不启动后台盘符扫描。
        tree.quick_rx = None;
        tree.roots = vec![root.clone()];
        tree.children.insert(root.clone(), Arc::new(Vec::new()));
        tree.requests = Some(channel().0);
        tree.selected = Some(root.clone());

        let draw = |tree: &mut FileTree, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 540.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        assert!(tree.ui(ui).is_none());
                    });
                },
            )
        };
        let _ = draw(&mut tree, vec![]);
        let output = draw(&mut tree, vec![]);
        let position = |hint: &str| {
            output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with(hint) => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            }).expect("应显示输入框提示")
        };
        let click = |tree: &mut FileTree, pos, button| {
            for pressed in [true, false] {
                let _ = draw(tree, vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE },
                ]);
            }
        };
        let key = |key| [true, false].map(|pressed| egui::Event::Key {
            key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
        });
        let filter = position("过滤文件名");
        click(&mut tree, filter, egui::PointerButton::Primary);
        let mut events = vec![egui::Event::Ime(egui::ImeEvent::Preedit("bao".into()))];
        events.extend(key(egui::Key::Enter));
        let _ = draw(&mut tree, events);
        assert!(ctx.wants_keyboard_input());
        let mut events = vec![egui::Event::Ime(egui::ImeEvent::Commit("报".into()))];
        events.extend(key(egui::Key::Enter));
        let _ = draw(&mut tree, events);
        assert_eq!(tree.filter, "报");
        assert!(ctx.wants_keyboard_input());
        click(&mut tree, filter, egui::PointerButton::Secondary);
        assert!(ui_kit::any_text_edit_context_menu_open(&ctx));
        let _ = draw(&mut tree, key(egui::Key::Enter).to_vec());
        assert!(ui_kit::any_text_edit_context_menu_open(&ctx));
        let _ = draw(&mut tree, key(egui::Key::Escape).to_vec());
        assert!(!ui_kit::any_text_edit_context_menu_open(&ctx));
        let _ = draw(&mut tree, key(egui::Key::Enter).to_vec());
        assert!(!tree.expanded.contains(&root), "过滤框回车不得展开目录");

        click(&mut tree, position("输入本地路径"), egui::PointerButton::Primary);
        let _ = draw(&mut tree, vec![egui::Event::Text(root.display().to_string())]);
        let _ = draw(&mut tree, key(egui::Key::Enter).to_vec());
        assert!(tree.expanded.contains(&root), "路径回车只应执行一次转到");
        let _ = draw(&mut tree, key(egui::Key::Enter).to_vec());
        assert!(!tree.expanded.contains(&root), "回到目录树后可继续用回车折叠目录");
        for arrow in [egui::Key::ArrowRight, egui::Key::ArrowLeft, egui::Key::ArrowDown, egui::Key::ArrowUp] {
            let _ = draw(&mut tree, key(arrow).to_vec());
            assert!(!ctx.input(|i| i.key_pressed(arrow)), "{arrow:?} must not reach the grid");
        }
    }

    #[test]
    fn locate_waits_for_sidebar_and_loads_new_ancestors_before_filtering() {
        let env = crate::test_env::TestEnv::new("tree-locate");
        let root = env.path("root");
        let dir = root.join("sub");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("report.xlsx");
        std::fs::write(&file, b"x").unwrap();
        let mut tree = FileTree::new();
        tree.roots = vec![root.clone()];
        // Never enumerate anything outside the test fixture.
        for parent in root.ancestors().skip(1) {
            tree.children.insert(parent.to_path_buf(), Arc::new(Vec::new()));
        }
        tree.prepare_readers(&egui::Context::default());
        tree.locate(&root.join("first.xlsx"));
        assert!(tree.loading.is_empty());
        tree.request_visible_directories();
        tree.filter = "report".into();
        tree.locate(&file);
        assert!(!tree.loading.contains(&dir));
        tree.request_visible_directories();
        assert!(tree.loading.contains(&dir));
        assert_eq!(tree.selected.as_ref(), Some(&file));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !tree.loading.is_empty() {
            tree.pump();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(tree.children[&dir][0].path, file);
        assert!(tree.hit(&tree.children[&root][0], &tree.filter));
    }

    #[test]
    fn root_discovery_reserves_capacity_for_navigation() {
        let env = crate::test_env::TestEnv::new("tree-probes");
        let mut tree = FileTree::new();
        tree.roots = (0..6).map(|n| env.path(&n.to_string())).collect();
        let (tx, rx) = channel();
        tree.requests = Some(tx);
        tree.request_visible_directories();
        tree.request(tree.roots[5].clone());
        tree.request_visible_directories();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![
            tree.roots[0].clone(), tree.roots[1].clone(), tree.roots[5].clone(),
        ]);
        tree.tx.send((tree.roots[0].clone(), Some(Arc::new(vec![])))).unwrap();
        tree.pump();
        tree.request_visible_directories();
        assert_eq!(rx.try_recv().unwrap(), tree.roots[2]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn lists_dirs_first_and_hides_system_entries() {
        let dir = crate::test_env::scratch("tree-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("b.xlsx"), b"x").unwrap();
        std::fs::write(dir.join("A.txt"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("$RECYCLE.BIN")).unwrap();

        let entries = read_dir_entries(&dir).expect("应该能读到目录");
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["sub", "A.txt", "b.xlsx"]);
        assert!(entries[0].is_dir);
        assert!(!entries[1].is_dir);
    }

    #[test]
    fn missing_path_returns_none() {
        let p = std::env::temp_dir().join("sheets_definitely_missing_dir_xyz");
        assert!(read_dir_entries(&p).is_none());
    }

    #[test]
    fn filter_matches_loaded_subtree() {
        let dir = crate::test_env::scratch("tree-filter");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("深/层")).unwrap();
        std::fs::write(dir.join("深/层/报表.xlsx"), b"x").unwrap();
        std::fs::write(dir.join("readme.txt"), b"x").unwrap();

        let mut t = FileTree::new();
        t.filter = "报表".into();
        t.children.insert(dir.clone(), read_dir_entries(&dir).unwrap());
        t.children
            .insert(dir.join("深"), read_dir_entries(&dir.join("深")).unwrap());
        t.children
            .insert(dir.join("深/层"), read_dir_entries(&dir.join("深/层")).unwrap());

        let deep = Entry {
            name: "深".into(),
            name_lower: "深".into(),
            path: dir.join("深"),
            is_dir: true,
        };
        assert!(t.hit(&deep, "报表"), "子孙里有命中，父目录要留着");
        let other = Entry {
            name: "readme.txt".into(),
            name_lower: "readme.txt".into(),
            path: dir.join("readme.txt"),
            is_dir: false,
        };
        assert!(!t.hit(&other, "报表"), "不匹配的文件要滤掉");
    }

    #[test]
    fn l6_save_roots_to_is_atomic_replaces_existing_and_leaves_no_temp_files() {
        let env = crate::test_env::TestEnv::new("save-ocr-l6-files-roots");
        let dir = env.path("roots_atomic");
        let file = dir.join("roots.txt");

        let r1 = vec![
            PathBuf::from(r"\\server\finance\2026"),
            PathBuf::from(r"C:\"),
        ];
        save_roots_to(&file, &r1);
        assert_eq!(
            load_roots_from(&file),
            vec![PathBuf::from(r"\\server\finance\2026")]
        );

        let r2 = vec![
            PathBuf::from(r"\\server\tax"),
            PathBuf::from(r"\\?\UNC\server\share"),
            PathBuf::from(r"\\server\tax\q1"),
            PathBuf::from(r"\\server\audit\2026"),
        ];
        save_roots_to(&file, &r2);
        assert_eq!(load_roots_from(&file), r2);
        let mut tree = FileTree::new();
        tree.roots = r2.clone();
        tree.tx.send((r2[0].clone(), None)).unwrap();
        tree.pump();
        assert_eq!(tree.roots, r2, "a temporarily offline share must stay visible");

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "L6: temp files leaked: {leftovers:?}");
    }
}

#[cfg(test)]
#[test]
fn file_tree_enter_uses_the_selection_at_the_key_in_event_order() {
    use eframe::egui::{Event, Key, Modifiers};
    use sheetcore::{Cell, Value, Workbook, xlsx};
    let env = crate::test_env::TestEnv::new("file-tree-enter-order");
    let dir = env.path("files");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, value) in [("A.xlsx", 14.), ("B.xlsx", 78.)] {
        let mut book = Workbook::new_blank();
        book.sheet_mut(0).set(0, 0, Cell { value: Value::Number(value), formula: None });
        xlsx::save_atomic(&dir.join(name), &book).unwrap();
    }
    let flat: Vec<_> = read_dir_entries(&dir).unwrap().iter()
        .map(|item| (item.path.clone(), item.is_dir)).collect();
    assert_eq!(flat, vec![(dir.join("A.xlsx"), false), (dir.join("B.xlsx"), false)]);
    let down = Key::ArrowDown;
    let enter = Key::Enter;
    for (case, from, steps, target) in [
        ("split", Some(0usize), vec![vec![down], vec![enter]], 1usize),
        ("reverse", Some(0), vec![vec![enter, down]], 0),
        ("together", Some(0), vec![vec![down, enter]], 1),
        ("empty", None, vec![vec![down, enter]], 0),
        ("up", Some(1), vec![vec![Key::ArrowUp, enter]], 0),
    ] {
        let ctx = egui::Context::default();
        // FileTree::new also enumerates the machine's quick-access folders.
        // Supply its in-memory state explicitly so only the two fixture files participate.
        let (tx, rx) = channel();
        let mut tree = FileTree {
            roots: vec![], children: HashMap::new(), expanded: HashSet::new(),
            loading: HashSet::new(), requests: None, pending_location: None,
            roots_to_probe: vec![], probes: HashSet::new(), tx, rx, quick_rx: None,
            error: None, manual: String::new(), filter: String::new(), current: None,
            recent: vec![], quick: vec![], selected: from.map(|i| flat[i].0.clone()), started: true,
        };
        let mut opened = None;
        for keys in std::iter::once(vec![]).chain(steps) {
            assert!(opened.is_none(), "{case}: opened before Enter");
            let mut events = vec![Event::PointerMoved(egui::pos2(80., 80.))];
            for key in keys {
                events.push(Event::Key {
                    key, physical_key: Some(key), pressed: true, repeat: false,
                    modifiers: Modifiers::NONE,
                });
            }
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| tree.keys(ui, &flat, &mut opened));
            });
        }
        assert_eq!(opened.as_ref(), Some(&flat[target].0), "{case}");
        if case != "reverse" {
            assert_eq!(tree.selected, opened, "{case}");
        }
        let book = xlsx::load(&opened.unwrap()).unwrap();
        assert_eq!(book.sheet(0).value(0, 0), Value::Number([14., 78.][target]), "{case}");
    }
}

#[cfg(test)]
mod m5p2c_n797;

#[cfg(test)]
mod m5p2c_n798;
