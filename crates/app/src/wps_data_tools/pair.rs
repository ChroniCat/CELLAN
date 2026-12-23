//! 「查找录入」和「两表核对」共用：选两张表、认表头、配匹配列。第二张表可以来自另一个文件。

use super::split::{SplitJob, SplitView, column_caption, header_spin};
use crate::file_password::Asker;
use crate::i18n::pick;
use crate::ui_kit;
use eframe::egui;
use sheetcore::lookup_fill::{self, MAX_KEYS};
use sheetcore::model::{Sheet, Workbook};
use sheetcore::other_book::{self, OtherSheet, Snapshot};
use sheetcore::sheet_split::{self, SplitColumn, SplitLayout};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 自动挑选另一张表时最多看这么多张，打开弹窗不随表的数量变慢。
const GUESS_SHEETS: usize = 50;

/// 匹配列下拉框的宽度。一行还要放下“移除”和“再加一列”，英文更长。
const KEY_WIDTH: f32 = 132.0;

/// 一张表的表头和列名，内容没变就不重新识别。
struct Table {
    stamp: (u64, u64, Option<Option<u32>>),
    auto: SplitLayout,
    layout: SplitLayout,
    columns: Vec<SplitColumn>,
}

/// 每张表的 (身份, 内容版本, 样式版本, 隐藏行版本)
pub(super) type SheetStamps = [(u64, u64, u64, u64); 2];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Refresh {
    Same,
    /// 只是内容或表头变了，保留用户的选择
    Changed,
    /// 换了表，重新给默认值
    Fresh,
}

/// 从哪里读另一个文件。
pub(super) enum OtherSource {
    Disk(PathBuf),
    /// 已经在别的标签里打开，直接用那边的内容，没保存的改动也算
    Open { path: PathBuf, book: Box<Workbook>, recalc: bool },
}

impl OtherSource {
    fn path(&self) -> &Path {
        match self {
            Self::Disk(path) | Self::Open { path, .. } => path,
        }
    }

    fn load(
        self,
        cancelled: &(dyn Fn() -> bool + Sync),
        asker: &Asker,
    ) -> anyhow::Result<OtherFile> {
        let (path, book) = match self {
            Self::Disk(path) => {
                let book = other_book::load(&path, cancelled, &|path, wrong| asker.ask(path, wrong))?;
                (path, book)
            }
            Self::Open { path, book, recalc } => (path, other_book::from_open(*book, recalc)),
        };
        Ok(OtherFile { path, book: Arc::new(book) })
    }
}

/// 读进来的另一个文件，只读。
struct OtherFile {
    path: PathBuf,
    book: Arc<Workbook>,
}

impl Drop for OtherFile {
    fn drop(&mut self) {
        // 大工作簿放到后台释放，关弹窗时不卡界面。
        let book = std::mem::replace(&mut self.book, Arc::new(Workbook::new_blank()));
        if let Some(book) = Arc::into_inner(book) {
            crate::recalc_sched::drop_large_workbook_and_collect(book);
        }
    }
}

impl OtherFile {
    fn visible(&self) -> impl Iterator<Item = &Sheet> {
        self.book.sheets.iter().filter(|s| !s.hidden)
    }

    fn label(&self, sheet: &Sheet) -> String {
        let file = file_name(&self.path);
        let text = |ext: &str| self.path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext));
        if text("csv") || text("tsv") { file } else { format!("{}（{file}）", sheet.name) }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

/// 用户要换文件时，由宿主打开选择框。
pub(super) enum FileRequest {
    Pick,
    Reload(PathBuf),
}

/// 按身份找表：先找当前工作簿，再找另一个文件。
fn find<'a>(
    file: &'a Option<OtherFile>,
    view: &'a SplitView<'_>,
    id: u64,
) -> Option<(&'a Workbook, &'a Sheet)> {
    if let Some((_, sh)) = view.sheet(id) {
        return Some((view.book, sh));
    }
    let file = file.as_ref()?;
    Some((&file.book, file.visible().find(|s| s.identity == id)?))
}

pub(super) struct SheetPair {
    salt: &'static str,
    file: Option<OtherFile>,
    loading: Option<(String, SplitJob<OtherFile>)>,
    file_error: String,
    pub ids: [u64; 2],
    /// 打开弹窗时的表和活动单元格，用来认出用户指的是哪块数据
    origin: (u64, (u32, u32)),
    tables: [Option<Table>; 2],
    /// 手动指定的表头行；`None` 自动识别，`Some(None)` 没有表头
    pub headers: [Option<Option<u32>>; 2],
    /// 默认选项对应的两张表
    defaults_for: Option<[u64; 2]>,
    /// (第一张表的列, 第二张表的列)
    pub keys: Vec<(u32, u32)>,
}

impl SheetPair {
    /// `first` 是当前表，另一张自动挑选。
    pub(super) fn new(
        salt: &'static str,
        first: u64,
        active: (u32, u32),
        view: &SplitView<'_>,
    ) -> Self {
        let own = view.sheet(first).map(|(_, sh)| columns_of(view.book, sh, active));
        let others = || view.book.sheets.iter().filter(|s| !s.hidden && s.identity != first);
        let other = guess(&own.unwrap_or_default(), view.book, others);
        Self {
            salt,
            file: None,
            loading: None,
            file_error: String::new(),
            ids: [first, other.unwrap_or(first)],
            origin: (first, active),
            tables: [None, None],
            headers: [None, None],
            defaults_for: None,
            keys: Vec::new(),
        }
    }

    /// 开始读另一个文件。正在读的那个作废。
    pub(super) fn load(&mut self, source: Result<OtherSource, String>, asker: Asker) {
        self.file_error.clear();
        match source {
            Ok(source) => {
                let name = file_name(source.path());
                let job = SplitJob::spawn(move |ctl| source.load(&|| ctl.is_cancelled(), &asker));
                self.loading = Some((name, job));
            }
            Err(e) => self.file_error = e,
        }
    }

    pub(super) fn loading(&self) -> bool {
        self.loading.is_some()
    }

    /// 第二张表来自另一个文件。
    pub(super) fn on_file(&self) -> bool {
        self.file.as_ref().is_some_and(|f| f.visible().any(|s| s.identity == self.ids[1]))
    }

    fn poll_file(&mut self, view: &SplitView<'_>) {
        let Some(result) = self.loading.as_ref().and_then(|(_, job)| job.poll()) else { return };
        self.loading = None;
        match result {
            Ok(file) => self.install(file, view),
            Err(e) => self.file_error = e,
        }
    }

    fn install(&mut self, file: OtherFile, view: &SplitView<'_>) {
        // 重新读取同一个文件时，保留选好的表和列。
        let kept = self
            .file
            .as_ref()
            .filter(|old| old.path == file.path)
            .and_then(|old| old.visible().find(|s| s.identity == self.ids[1]))
            .and_then(|old| file.visible().find(|s| s.name == old.name))
            .map(|s| s.identity);
        if let Some(id) = kept {
            self.ids[1] = id;
            if let Some(ids) = &mut self.defaults_for {
                ids[1] = id;
            }
        } else {
            let (first, active) = self.origin;
            let active = if self.ids[0] == first { active } else { (0, 0) };
            let own = match (self.columns(0), view.sheet(self.ids[0])) {
                ([], Some((_, sh))) => columns_of(view.book, sh, active),
                (columns, _) => columns.to_vec(),
            };
            let Some(id) = guess(&own, &file.book, || file.visible()) else {
                self.file_error = pick_owned("文件里没有可用的工作表", "The file has no visible sheets");
                return;
            };
            self.ids[1] = id;
            self.headers[1] = None;
        }
        self.file = Some(file);
    }

    /// 两张表在快照里的下标。另一个文件的表接在最后。
    pub(super) fn indices(&self, view: &SplitView<'_>) -> Option<[usize; 2]> {
        let second = match view.sheet(self.ids[1]) {
            Some((i, _)) => i,
            None => {
                find(&self.file, view, self.ids[1])?;
                view.book.sheets.len()
            }
        };
        Some([view.sheet(self.ids[0])?.0, second])
    }

    /// 后台计算用的快照。内容按页共享，不复制单元格。
    pub(super) fn snapshot(&self, view: &SplitView<'_>) -> Option<(Snapshot, [usize; 2])> {
        let indices = self.indices(view)?;
        let other = if indices[1] == view.book.sheets.len() {
            let file = self.file.as_ref()?;
            let index = file.book.sheets.iter().position(|s| s.identity == self.ids[1])?;
            let name = file.label(&file.book.sheets[index]);
            Some(OtherSheet { book: file.book.clone(), index, name })
        } else {
            None
        };
        Some((Snapshot { book: view.book.clone(), recalc: view.recalc, other }, indices))
    }

    pub(super) fn columns(&self, side: usize) -> &[SplitColumn] {
        self.tables[side].as_ref().map_or(&[], |t| &t.columns)
    }

    /// 两张表都有数据时的位置。
    pub(super) fn layouts(&self) -> Option<[SplitLayout; 2]> {
        let [Some(a), Some(b)] = &self.tables else { return None };
        Some([a.layout, b.layout])
    }

    pub(super) fn is_key(&self, side: usize, col: u32) -> bool {
        self.keys.iter().any(|k| [k.0, k.1][side] == col)
    }

    pub(super) fn has_column(&self, side: usize, col: u32) -> bool {
        self.columns(side).iter().any(|c| c.col == col)
    }

    pub(super) fn stamps(&self, view: &SplitView<'_>) -> Option<SheetStamps> {
        let stamp = |id| {
            find(&self.file, view, id).map(|(_, sh)| {
                (
                    sh.identity,
                    sh.cell_revision(),
                    sh.display_style_revision(),
                    sh.hidden_rows.revision(),
                )
            })
        };
        Some([stamp(self.ids[0])?, stamp(self.ids[1])?])
    }

    /// 重新识别变过的表，并整理匹配列。
    pub(super) fn refresh(&mut self, view: &SplitView<'_>) -> Refresh {
        self.poll_file(view);
        let mut changed = false;
        for (side, id) in self.ids.into_iter().enumerate() {
            let Some((book, sh)) = find(&self.file, view, id) else {
                changed |= self.tables[side].take().is_some();
                continue;
            };
            let stamp = (sh.identity, sh.cell_revision(), self.headers[side]);
            if self.tables[side].as_ref().is_some_and(|t| t.stamp == stamp) {
                continue;
            }
            let active = if id == self.origin.0 { self.origin.1 } else { (0, 0) };
            let had = self.tables[side].take().is_some();
            self.tables[side] = sheet_split::detect_layout(sh, active).map(|auto| {
                let layout = self.headers[side].map_or(auto, |h| auto.with_header(h));
                let columns = sheet_split::columns(sh, &book.styles, book.date_system, &layout);
                Table { stamp, auto, layout, columns }
            });
            changed |= had || self.tables[side].is_some();
        }
        if !changed {
            return Refresh::Same;
        }
        if self.layouts().is_none() {
            self.defaults_for = None;
            return Refresh::Changed;
        }
        let fresh = self.defaults_for != Some(self.ids);
        self.defaults_for = Some(self.ids);
        if fresh {
            self.keys.clear();
        }
        let mut keys = std::mem::take(&mut self.keys);
        keys.retain(|k| self.has_column(0, k.0) && self.has_column(1, k.1));
        if keys.is_empty() {
            let (own, theirs) = (self.columns(0), self.columns(1));
            let fallback = || {
                let own = own.iter().find(|c| c.col == self.origin.1.1).or(own.first())?;
                Some((own.col, theirs.first()?.col))
            };
            keys.extend(lookup_fill::suggest_key(own, theirs).or_else(fallback));
        }
        self.keys = keys;
        if fresh { Refresh::Fresh } else { Refresh::Changed }
    }

    /// 选表的下拉框，不列出 `except`。换了表返回真。
    pub(super) fn sheet_combo(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        side: usize,
        except: u64,
    ) -> bool {
        let id = self.ids[side];
        let file = self.file.as_ref().filter(|_| side == 1);
        let in_file = |f: &OtherFile| f.visible().find(|s| s.identity == id).map(|s| f.label(s));
        let current = match view.sheet(id) {
            _ if id == except => String::new(),
            Some((_, s)) => s.name.clone(),
            None => file.and_then(in_file).unwrap_or_default(),
        };
        let mut picked = None;
        let _ = ui_kit::combo_box_custom(ui, (self.salt, "sheet", side), &current, 250.0, |ui, close| {
            for s in view.book.sheets.iter().filter(|s| !s.hidden && s.identity != except) {
                if ui_kit::combo_option_row(ui, &s.name, s.identity == id, 238.0).clicked() {
                    picked = Some(s.identity);
                    *close = true;
                }
            }
            for (f, s) in file.into_iter().flat_map(|f| f.visible().map(move |s| (f, s))) {
                if ui_kit::combo_option_row(ui, &f.label(s), s.identity == id, 238.0).clicked() {
                    picked = Some(s.identity);
                    *close = true;
                }
            }
        });
        let Some(new) = picked.filter(|&new| new != id) else { return false };
        self.headers[side] = None;
        if new == self.ids[1 - side] {
            // 选到了另一边正用着的表，两边对调。
            self.ids[1 - side] = id;
            self.headers.swap(0, 1);
        }
        self.ids[side] = new;
        true
    }

    /// 第二张表下面的一行：从别的文件选、重新读取。
    pub(super) fn file_row(&mut self, ui: &mut egui::Ui) -> Option<FileRequest> {
        let weak = crate::theme::palette().text_weak;
        let mut request = None;
        ui_kit::field(ui, "", |ui| {
            if let Some((name, _)) = &self.loading {
                ui.spinner();
                let text = format!("{} {name}…", pick("正在读取", "Reading"));
                ui.add(egui::Label::new(egui::RichText::new(text).color(weak)).truncate());
                return;
            }
            let file = self.file.as_ref().filter(|_| self.on_file());
            let Some(file) = file else {
                if ui_kit::small_action(ui, pick("从其他文件选…", "From Another File…")).clicked() {
                    request = Some(FileRequest::Pick);
                }
                return;
            };
            if ui_kit::small_action(ui, pick("换一个文件…", "Another File…")).clicked() {
                request = Some(FileRequest::Pick);
            }
            if ui_kit::small_action(ui, pick("重新读取", "Reload"))
                .on_hover_text(pick("那个文件改过以后，点这里取最新内容", "Read the file again"))
                .clicked()
            {
                request = Some(FileRequest::Reload(file.path.clone()));
            }
            let path = file.path.display().to_string();
            ui.add(egui::Label::new(egui::RichText::new(&path).color(weak)).truncate())
                .on_hover_text(path);
        });
        if !self.file_error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("没有读取这个文件", "The file was not read"),
                &self.file_error,
            );
        }
        request
    }

    pub(super) fn header_row(&mut self, ui: &mut egui::Ui, side: usize) {
        let Some(table) = &self.tables[side] else { return };
        ui.label(
            egui::RichText::new(pick("表头行", "Header row"))
                .color(crate::theme::palette().text_weak),
        );
        ui.push_id((self.salt, "header", side), |ui| {
            header_spin(ui, &table.layout, &table.auto, &mut self.headers[side]);
        });
    }

    pub(super) fn key_rows(&mut self, ui: &mut egui::Ui, hint: &str) {
        let mut remove = None;
        let count = self.keys.len();
        for i in 0..count {
            let label = if i == 0 { pick("匹配列", "Match") } else { pick("并且", "And") };
            ui_kit::field(ui, label, |ui| {
                let (own, theirs) = self.keys[i];
                if let Some(c) = column_combo(ui, (self.salt, "own", i), self.columns(0), own, KEY_WIDTH) {
                    self.keys[i].0 = c;
                }
                ui.label("=");
                if let Some(c) =
                    column_combo(ui, (self.salt, "theirs", i), self.columns(1), theirs, KEY_WIDTH)
                {
                    self.keys[i].1 = c;
                }
                if count > 1 && ui_kit::small_action(ui, pick("移除", "Remove")).clicked() {
                    remove = Some(i);
                }
                if i + 1 == count
                    && count < MAX_KEYS
                    && let Some(next) = self.spare_key()
                    && ui_kit::small_action(ui, pick("+ 再加一列", "+ Add Column"))
                        .on_hover_text(hint)
                        .clicked()
                {
                    self.keys.push(next);
                }
            });
        }
        if let Some(i) = remove {
            self.keys.remove(i);
        }
    }

    /// 还没用来匹配的一对列，优先同名。
    fn spare_key(&self) -> Option<(u32, u32)> {
        let free = |side: usize| self.columns(side).iter().filter(move |c| !self.is_key(side, c.col));
        free(0)
            .find_map(|t| {
                let s = lookup_fill::same_title(self.columns(1), &t.title)?;
                (!self.is_key(1, s)).then_some((t.col, s))
            })
            .or_else(|| Some((free(0).next()?.col, free(1).next()?.col)))
    }
}

pub(super) fn column_combo(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash,
    columns: &[SplitColumn],
    current: u32,
    width: f32,
) -> Option<u32> {
    let text = columns.iter().find(|c| c.col == current).map(column_caption).unwrap_or_default();
    let mut picked = None;
    let _ = ui_kit::combo_box_custom(ui, salt, &text, width, |ui, close| {
        for c in columns {
            if ui_kit::combo_option_row(ui, &column_caption(c), c.col == current, width - 12.0)
                .clicked()
            {
                picked = Some(c.col);
                *close = true;
            }
        }
    });
    picked
}

fn columns_of(book: &Workbook, sh: &Sheet, active: (u32, u32)) -> Vec<SplitColumn> {
    sheet_split::detect_layout(sh, active)
        .map(|l| sheet_split::columns(sh, &book.styles, book.date_system, &l))
        .unwrap_or_default()
}

/// 默认的另一张表：第一张和 `own` 有同名列的表，编号列优先；都没有就取第一张。
fn guess<'a, I: Iterator<Item = &'a Sheet>>(
    own: &[SplitColumn],
    book: &Workbook,
    sheets: impl Fn() -> I,
) -> Option<u64> {
    sheets()
        .take(GUESS_SHEETS)
        .find(|sh| lookup_fill::suggest_key(own, &columns_of(book, sh, (0, 0))).is_some())
        .or_else(|| sheets().next())
        .map(|s| s.identity)
}

fn pick_owned(zh: &str, en: &str) -> String {
    pick(zh, en).to_owned()
}

/// 「甲、乙 等」
pub(super) fn listed(samples: &[String], count: usize) -> String {
    let more = if count > samples.len() { pick(" 等", ", …") } else { "" };
    format!("{}{more}", samples.join(pick("、", ", ")))
}
