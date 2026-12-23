//! 导入、合并、对比时读到带打开密码的文件：后台线程在这里提问并等答复，界面弹一个密码框作答。
//!
//! 各功能的读取流程不变，不需要「失败后重来」。提问归属于发起它的标签页，换到别的标签时先不弹；
//! 标签关了，或发起它的操作取消了，读取线程会收到「没有密码」并结束。

use crate::i18n::pick;
use crate::ui_kit;
use eframe::egui;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// 是哪个功能在读文件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reader {
    Import,
    Compare,
    Consolidate,
    /// 合并多表、查找录入、两表核对
    DataTool,
}

struct Request {
    doc_uid: u64,
    reader: Reader,
    path: PathBuf,
    /// 刚才输入的不对
    wrong: bool,
    input: String,
    reply: Sender<String>,
}

struct Known {
    password: String,
    /// 刚输入，还没用它打开过文件
    untested: bool,
}

#[derive(Default)]
struct Desk {
    requests: Vec<Request>,
    /// 输对过的密码，标签关闭前同一个文件不再问
    known: HashMap<(u64, PathBuf), Known>,
}

fn lock(desk: &Mutex<Desk>) -> MutexGuard<'_, Desk> {
    desk.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
pub(crate) struct FilePasswords(Arc<Mutex<Desk>>);

/// 交给后台线程的提问口。
pub(crate) struct Asker {
    desk: Weak<Mutex<Desk>>,
    doc_uid: u64,
    reader: Reader,
    wake: Option<egui::Context>,
}

impl Asker {
    /// 等到用户作答为止，只能在后台线程里调用。用户取消时返回 `None`。
    pub(crate) fn ask(&self, path: &Path, wrong: bool) -> Option<String> {
        let answer = {
            let desk = self.desk.upgrade()?;
            let mut desk = lock(&desk);
            let key = (self.doc_uid, path.to_path_buf());
            let mut wrong = wrong;
            if wrong {
                // 记着的密码打不开了，说明文件换过密码，不是用户输错。
                wrong = desk.known.remove(&key).is_none_or(|k| k.untested);
            } else if let Some(known) = desk.known.get_mut(&key) {
                known.untested = false;
                return Some(known.password.clone());
            }
            let (reply, answer) = channel();
            desk.requests.push(Request {
                doc_uid: self.doc_uid,
                reader: self.reader,
                path: key.1,
                wrong,
                input: String::new(),
                reply,
            });
            answer
        };
        if let Some(ctx) = &self.wake {
            ctx.request_repaint();
        }
        answer.recv().ok()
    }
}

impl FilePasswords {
    pub(crate) fn asker(&self, doc_uid: u64, reader: Reader, wake: Option<egui::Context>) -> Asker {
        Asker { desk: Arc::downgrade(&self.0), doc_uid, reader, wake }
    }

    /// 这个标签页有没有在等密码。
    pub(crate) fn asking(&self, doc_uid: u64) -> bool {
        lock(&self.0).requests.iter().any(|r| r.doc_uid == doc_uid)
    }

    /// 丢掉不再需要答复的提问。`active` 说明当前标签里哪些读取还在进行。
    pub(crate) fn prune(
        &self,
        doc_uid: u64,
        active: impl Fn(Reader) -> bool,
        open: impl Fn(u64) -> bool,
    ) {
        let mut desk = lock(&self.0);
        if desk.requests.is_empty() && desk.known.is_empty() {
            return;
        }
        desk.requests.retain(|r| if r.doc_uid == doc_uid { active(r.reader) } else { open(r.doc_uid) });
        desk.known.retain(|(uid, _), _| *uid == doc_uid || open(*uid));
    }

    /// 作答。`None` 表示取消。
    fn answer(&self, mut request: Request, password: Option<String>) {
        let Some(password) = password else { return };
        let key = (request.doc_uid, std::mem::take(&mut request.path));
        let known = Known { password: password.clone(), untested: true };
        lock(&self.0).known.insert(key, known);
        let _ = request.reply.send(password);
    }

    /// 画当前标签页最早的那个提问。
    pub(crate) fn show(&self, ctx: &egui::Context, doc_uid: u64) {
        // 作答前一直留在队列里，别处随时能看到有弹窗。
        let (path, wrong, mut input) = {
            let desk = lock(&self.0);
            let Some(r) = desk.requests.iter().find(|r| r.doc_uid == doc_uid) else { return };
            (r.path.clone(), r.wrong, r.input.clone())
        };
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
        let (mut open, mut submit, mut cancel) = (true, false, false);
        ui_kit::window(ctx, pick("需要打开密码", "Password Required"), 380.0)
            .id_salt("file_password")
            .open(&mut open)
            .show(ctx, |ui| {
                let text = if crate::i18n::is_en() {
                    format!("{name} is password-protected. Enter its password to read it.")
                } else {
                    format!("「{name}」设置了打开密码，输入后继续读取。")
                };
                ui.label(text).on_hover_text(path.display().to_string());
                ui.add_space(6.0);
                let hint = pick("请输入打开密码", "Enter password");
                let field = ui_kit::password_input(ui, "file_password_input", &mut input, hint);
                ui_kit::autofocus(ui, &field);
                if wrong {
                    ui.add_space(6.0);
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Error,
                        pick("打开密码不正确", "Incorrect password"),
                        pick("请重新输入。注意区分大小写。", "Try again. Passwords are case-sensitive."),
                    );
                }
                submit = ui_kit::text_edit_enter_submitted(ui, &field);
                let (ok, no) = ui_kit::footer_ok_cancel(
                    ui,
                    pick("确定", "OK"),
                    !input.is_empty(),
                    pick("取消", "Cancel"),
                );
                submit |= ok;
                cancel = no;
            });
        cancel |= !open;
        submit &= !input.is_empty();
        let request = {
            let mut desk = lock(&self.0);
            let Some(i) = desk.requests.iter().position(|r| r.doc_uid == doc_uid) else { return };
            if !cancel && !submit {
                desk.requests[i].input = input;
                return;
            }
            desk.requests.remove(i)
        };
        self.answer(request, (!cancel).then_some(input));
        ctx.request_repaint();
    }

    /// 测试里代替用户作答，等到真有提问为止。
    #[cfg(test)]
    pub(crate) fn reply(&self, doc_uid: u64, password: Option<&str>) -> (PathBuf, bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let mut desk = lock(&self.0);
            if let Some(i) = desk.requests.iter().position(|r| r.doc_uid == doc_uid) {
                let request = desk.requests.remove(i);
                drop(desk);
                let seen = (request.path.clone(), request.wrong);
                self.answer(request, password.map(str::to_owned));
                return seen;
            }
            drop(desk);
            assert!(std::time::Instant::now() < deadline, "后台读取应当来要密码");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}
