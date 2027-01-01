//! 「我的模板」：用户自己的表格模板。
//!
//! 界面线程只持有列表和弹窗状态，读写都在后台线程（见 [`store`]），结果经通道送回。
//! 从模板新建得到的是没有路径的副本，保存时必须另选位置，不会改动模板。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui;
use sheetcore::model::Workbook;

use crate::frame_pipeline::push_floating_toast;
use crate::i18n::{is_en, pick};
use crate::ui_kit::ToastLevel;

mod dialogs;
pub(crate) mod store;
#[cfg(test)]
mod tests;
mod view;

pub(crate) use dialogs::SaveRequest;
pub(crate) use store::Item;
pub(crate) use store::presets::{PresetCommand, PresetVisibility};
pub(crate) use view::{Event, HOME_ROW_H, HomeEvent, cards, home_row};

/// 打开超过这个时长才提示，避免小文件一闪而过的消息。
const SLOW_OPEN: Duration = Duration::from_millis(400);

enum Msg {
    Presets(Result<PresetVisibility, String>),
    Listed { refresh_gen: Option<u64>, items: Vec<Item> },
    Toast(String, ToastLevel),
    Converted,
    Opened { file: String, name: String, book: Result<Box<Workbook>, String> },
    /// 一项后台改动结束。
    Done,
}

pub(crate) struct Opened {
    pub(crate) name: String,
    pub(crate) book: Box<Workbook>,
}

struct Opening {
    file: String,
    name: String,
    since: Instant,
    told: bool,
}

pub(crate) struct MyTemplates {
    items: Vec<Item>,
    listed: bool,
    #[allow(dead_code)]
    list_requested_gen: u64,
    #[allow(dead_code)]
    list_completed_gen: u64,
    #[allow(dead_code)]
    list_in_flight: usize,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// 正在打开的模板。连点两次也只新建一份。
    opening: Option<Opening>,
    ready: Option<Opened>,
    /// 正在进行的添加、保存、重命名和删除。
    pending: usize,
    /// 有改动失败或只完成一部分，等待中的关窗要停下来让人看到。
    failed: bool,
    new_recent: bool,
    dialog: Option<dialogs::Dialog>,
}

impl Default for MyTemplates {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self {
            items: Vec::new(),
            listed: false,
            list_requested_gen: 0,
            list_completed_gen: 0,
            list_in_flight: 0,
            tx,
            rx,
            opening: None,
            ready: None,
            pending: 0,
            failed: false,
            new_recent: false,
            dialog: None,
        }
    }
}

// 同一窗口的「模板库」和「新建」只读共享此快照。后台结果只由 poll 在 UI 线程发布。
impl PresetVisibility {
    fn view_id() -> egui::Id {
        egui::Id::new("my_templates_preset_visibility")
    }

    fn publish(self, ctx: &egui::Context) {
        ctx.data_mut(|d| d.insert_temp(Self::view_id(), self));
        ctx.request_repaint();
    }

    pub(crate) fn current(ctx: &egui::Context) -> Self {
        ctx.data(|d| d.get_temp::<Self>(Self::view_id()).unwrap_or_default())
    }
}

impl MyTemplates {
    fn begin_list_refresh(&mut self) -> u64 {
        self.list_requested_gen = self.list_requested_gen.wrapping_add(1);
        self.list_in_flight = self.list_in_flight.saturating_add(1);
        self.list_requested_gen
    }

    fn finish_list_refresh(&mut self, refresh_gen: u64) {
        self.list_in_flight = self.list_in_flight.saturating_sub(1);
        if self.list_completed_gen < refresh_gen {
            self.list_completed_gen = refresh_gen;
        }
    }

    #[cfg(test)]
    pub(super) fn list_refresh_settled(&self) -> bool {
        self.listed
            && self.list_in_flight == 0
            && self.list_completed_gen >= self.list_requested_gen
            && !self.busy()
    }

    #[cfg(test)]
    pub(super) fn list_requested_gen(&self) -> u64 {
        self.list_requested_gen
    }

    #[cfg(test)]
    pub(super) fn list_completed_gen(&self) -> u64 {
        self.list_completed_gen
    }

    /// 首次需要显示时在后台读取列表。
    pub(crate) fn ensure_listed(&mut self, ctx: &egui::Context) {
        if !std::mem::replace(&mut self.listed, true) {
            self.refresh(ctx);
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        let refresh_gen = self.begin_list_refresh();
        let Some(dir) = store::dir() else {
            self.finish_list_refresh(refresh_gen);
            PresetVisibility::default().publish(ctx);
            return;
        };
        // 初次读取结束前只展示不可删除的空白，避免已删除卡片闪现并被误点。
        PresetVisibility::loading().publish(ctx);
        if !self.spawn(ctx, move |tx| {
            let _guard = store::lock();
            let presets = store::presets::read(&dir);
            let items = store::list(&dir);
            let _ = tx.send(Msg::Presets(presets));
            let _ = tx.send(Msg::Listed { refresh_gen: Some(refresh_gen), items });
        }) {
            self.finish_list_refresh(refresh_gen);
            PresetVisibility::default().publish(ctx);
        }
    }

    fn change_preset(&mut self, ctx: &egui::Context, command: PresetCommand) {
        if self.busy() || !PresetVisibility::current(ctx).permits(command) {
            return;
        }
        if store::dir().is_none() {
            let text = pick("无法使用模板文件夹", "The template folder is unavailable");
            let _ = self.tx.send(Msg::Toast(text.into(), ToastLevel::Warn));
            return;
        }
        let text = match command {
            PresetCommand::Remove(_) => pick("已删除预设，可在模板库恢复", "Preset removed. Restore it in Templates."),
            PresetCommand::Restore => pick("已恢复预设", "Presets restored"),
        };
        let tx = self.tx.clone();
        self.change(ctx, move |dir| {
            Some(match store::presets::update(dir, command) {
                Ok(view) => {
                    let _ = tx.send(Msg::Presets(Ok(view)));
                    (text.into(), ToastLevel::Success)
                }
                Err(reason) => (reason, ToastLevel::Warn),
            })
        });
    }

    pub(crate) fn items(&self) -> &[Item] {
        &self.items
    }

    pub(crate) fn busy(&self) -> bool {
        self.pending > 0
    }

    pub(crate) fn take_failure(&mut self) -> bool {
        std::mem::take(&mut self.failed)
    }

    pub(crate) fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// 解析大文件需要较深的栈，与打开文件的线程一致。
    fn spawn(&self, ctx: &egui::Context, job: impl FnOnce(&Sender<Msg>) + Send + 'static) -> bool {
        let (tx, wake) = (self.tx.clone(), ctx.clone());
        let started = std::thread::Builder::new()
            .name("cellan-templates".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                job(&tx);
                wake.request_repaint();
            })
            .is_ok();
        if !started {
            self.not_started();
        }
        started
    }

    fn not_started(&self) {
        let text = pick("无法启动后台任务，请重试", "Could not start a background task. Try again");
        let _ = self.tx.send(Msg::Toast(text.into(), ToastLevel::Warn));
    }

    /// 在后台改动模板文件夹，然后送回提示和最新列表。
    fn change(
        &mut self,
        ctx: &egui::Context,
        job: impl FnOnce(&Path) -> Option<(String, ToastLevel)> + Send + 'static,
    ) {
        let Some(dir) = store::dir() else { return };
        if self.spawn(ctx, move |tx| run_change(&dir, tx, job)) {
            self.pending += 1;
        }
    }

    pub(crate) fn take_new_recent(&mut self) -> bool {
        std::mem::take(&mut self.new_recent)
    }

    pub(crate) fn convert_template(&mut self, ctx: &egui::Context, file: &str) {
        let Some(version) = self.items.iter().find(|i| i.file == file).and_then(|i| i.version.clone()) else {
            self.refresh(ctx);
            let msg = pick("模板已更改，请刷新后重试", "Template changed. Refresh and try again.");
            let _ = self.tx.send(Msg::Toast(msg.into(), ToastLevel::Warn));
            return;
        };
        let file = file.to_owned();
        self.change(ctx, move |dir| {
            Some(conversion_result(store::convert_xls(&dir.join(file), Some(&version))))
        });
    }

    pub(crate) fn convert_recent(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.spawn(ctx, move |tx| {
            let _finish = Finish(tx);
            let result = store::convert_xls(&path, None);
            if let Ok(copy) = &result {
                crate::recent::touch(copy);
                let _ = tx.send(Msg::Converted);
            }
            let (message, level) = conversion_result(result);
            let _ = tx.send(Msg::Toast(message, level));
        }) {
            self.pending += 1;
        }
    }

    pub(crate) fn add_files(&mut self, ctx: &egui::Context, sources: Vec<PathBuf>) {
        if sources.is_empty() {
            return;
        }
        self.change(ctx, move |dir| {
            let mut added = Vec::new();
            let mut failed = Vec::new();
            for source in &sources {
                match store::add_file(dir, source) {
                    Ok(name) => added.push(name),
                    Err(reason) => {
                        let file = source.file_name().unwrap_or_default().to_string_lossy();
                        failed.push(if is_en() { format!("{file}: {reason}") } else { format!("「{file}」{reason}") });
                    }
                }
            }
            Some(added_message(&added, &failed))
        });
    }

    /// 从模板新建。结果由 [`Self::poll`] 交给调用方。
    pub(crate) fn create(&mut self, ctx: &egui::Context, file: &str) {
        let Some(item) = self.items.iter().find(|i| i.file == file) else { return };
        if self.opening.is_some() || self.ready.is_some() {
            return;
        }
        let Some(dir) = store::dir() else { return };
        let (file, name) = (item.file.clone(), item.name.clone());
        let opening = Opening { file: file.clone(), name: name.clone(), since: Instant::now(), told: false };
        let refresh_gen = self.begin_list_refresh();
        let started = self.spawn(ctx, move |tx| {
            let guard = store::lock();
            // 读取异常也要回话，否则「正在打开」会一直挡住下一次新建。
            let book = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store::load(&dir, &file)))
                .unwrap_or_else(|_| Err(pick("读取时出错", "The file could not be read").into()));
            if let Ok(book) = &book {
                store::touch(&dir, &file, store::preview(book));
            }
            let _ = tx.send(Msg::Opened { file, name, book });
            let _ = tx.send(Msg::Listed { refresh_gen: Some(refresh_gen), items: store::list(&dir) });
            drop(guard);
        });
        if !started {
            self.finish_list_refresh(refresh_gen);
        }
        self.opening = started.then_some(opening);
    }

    /// 存为模板。快照由调用方在界面线程取好。
    pub(crate) fn save(&mut self, ctx: &egui::Context, book: Workbook, request: SaveRequest) {
        let Some(dir) = store::dir() else { return };
        let (tx, wake) = (self.tx.clone(), ctx.clone());
        let job = move || {
            run_change(&dir, &tx, |dir| {
                let SaveRequest { name, replace } = request;
                let saved = store::save_workbook(dir, &book, &name, &replace);
                crate::recalc_sched::drop_large_workbook_and_collect(book);
                Some(save_message(&name, saved))
            });
            wake.request_repaint();
        };
        match crate::recalc_sched::save_worker_pool().submit(job) {
            Ok(()) => self.pending += 1,
            Err(_) => self.not_started(),
        }
    }

    /// 每帧收取后台结果。`can_open` 为假时先留着已读好的副本，不打断正在进行的编辑或弹窗。
    pub(crate) fn poll(&mut self, ctx: &egui::Context, can_open: bool) -> Option<Opened> {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Presets(Ok(view)) => view.publish(ctx),
                Msg::Presets(Err(reason)) => {
                    PresetVisibility::default().publish(ctx);
                    push_floating_toast(ctx, reason, ToastLevel::Warn, 6.0);
                }
                Msg::Listed { refresh_gen, items } => {
                    self.items = items;
                    if let Some(refresh_gen) = refresh_gen {
                        self.finish_list_refresh(refresh_gen);
                    }
                }
                Msg::Converted => self.new_recent = true,
                Msg::Toast(text, level) => {
                    self.failed |= matches!(level, ToastLevel::Warn);
                    let secs = if matches!(level, ToastLevel::Warn) { 6.0 } else { 2.5 };
                    push_floating_toast(ctx, text, level, secs);
                }
                Msg::Done => self.pending = self.pending.saturating_sub(1),
                Msg::Opened { file, name, book } => {
                    if self.opening.as_ref().is_some_and(|o| o.file == file) {
                        self.opening = None;
                    }
                    match book {
                        Ok(book) => self.ready = Some(Opened { name, book }),
                        Err(reason) => {
                            let text = if is_en() {
                                format!("Could not create from \"{name}\": {reason}")
                            } else {
                                format!("无法从「{name}」新建：{reason}")
                            };
                            push_floating_toast(ctx, text, ToastLevel::Warn, 6.0);
                        }
                    }
                }
            }
        }
        if let Some(opening) = self.opening.as_mut().filter(|o| !o.told) {
            match SLOW_OPEN.checked_sub(opening.since.elapsed()) {
                Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
                _ => {
                    opening.told = true;
                    let text = if is_en() {
                        format!("Opening template \"{}\"…", opening.name)
                    } else {
                        format!("正在打开模板「{}」…", opening.name)
                    };
                    push_floating_toast(ctx, text, ToastLevel::Info, 3.0);
                }
            }
        }
        if can_open { self.ready.take() } else { None }
    }
}

fn conversion_result(result: Result<PathBuf, String>) -> (String, ToastLevel) {
    match result {
        Ok(path) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            (format!("{} {name}", pick("已生成副本", "Copy created")), ToastLevel::Success)
        }
        Err(e) => (format!("{} {e}", pick("未能转换为 XLSX", "Could not convert to XLSX")), ToastLevel::Warn),
    }
}

/// 任务异常退出也要把「进行中」清掉。
struct Finish<'a>(&'a Sender<Msg>);
impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(Msg::Done);
    }
}

fn run_change(
    dir: &Path,
    tx: &Sender<Msg>,
    job: impl FnOnce(&Path) -> Option<(String, ToastLevel)>,
) {
    let _finish = Finish(tx);
    let _guard = store::lock();
    if let Some((text, level)) = job(dir) {
        let _ = tx.send(Msg::Toast(text, level));
    }
    let _ = tx.send(Msg::Listed { refresh_gen: None, items: store::list(dir) });
}

fn save_message(name: &str, result: Result<store::TemplateSave, String>) -> (String, ToastLevel) {
    match result {
        Ok(store::TemplateSave::Complete) if is_en() => (format!("Saved as template \"{name}\""), ToastLevel::Success),
        Ok(store::TemplateSave::Complete) => (format!("已存为模板「{name}」，可在首页的模板库找到"), ToastLevel::Success),
        Ok(store::TemplateSave::Partial { written, unremoved }) => {
            let names = unremoved.join(pick("、", ", "));
            let message = if is_en() {
                format!("Saved {written}. Could not remove these other templates. Check {names}.")
            } else {
                format!("已写入「{written}」。以下同名模板未能清理，请核对「{names}」。")
            };
            (message, ToastLevel::Warn)
        }
        Err(reason) => (format!("{}{reason}", pick("未存为模板：", "Template not saved: ")), ToastLevel::Warn),
    }
}

fn added_message(added: &[String], failed: &[String]) -> (String, ToastLevel) {
    let done = match added {
        [] => String::new(),
        [name] if is_en() => format!("Added template \"{name}\""),
        [name] => format!("已添加模板「{name}」"),
        many if is_en() => format!("Added {} templates", many.len()),
        many => format!("已添加 {} 个模板", many.len()),
    };
    let Some(first) = failed.first() else { return (done, ToastLevel::Success) };
    let mut text = if is_en() {
        format!("{} not added. {first}", failed.len())
    } else {
        format!("{} 个文件未添加：{first}", failed.len())
    };
    if !done.is_empty() {
        text = format!("{done}{}{text}", pick("，", ". "));
    }
    (text, ToastLevel::Warn)
}
