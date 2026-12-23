//! 存为模板、重命名和删除确认弹窗。

use eframe::egui::{self, RichText};

use super::{MyTemplates, store};
use crate::doc_io::tabs::validate_workbook_tab_name;
use crate::i18n::{is_en, pick};
use crate::ui_kit;

pub(super) enum Dialog {
    Save { doc_uid: u64, name: String },
    Rename { file: String, old: String, name: String },
    Delete { file: String, name: String },
}

/// 用户确认后的保存要求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SaveRequest {
    pub(crate) name: String,
    /// 用户已看到同名提示并选择替换。
    pub(crate) replace: bool,
}

enum Choice {
    None,
    Cancel,
    Confirm,
}

impl MyTemplates {
    pub(crate) fn ask_save(&mut self, ctx: &egui::Context, doc_uid: u64, suggested: &str) {
        self.ensure_listed(ctx);
        self.dialog = Some(Dialog::Save { doc_uid, name: suggested.to_owned() });
    }

    pub(crate) fn ask_rename(&mut self, file: &str) {
        if let Some(item) = self.items.iter().find(|i| i.file == file) {
            self.dialog =
                Some(Dialog::Rename { file: file.to_owned(), old: item.name.clone(), name: item.name.clone() });
        }
    }

    pub(crate) fn ask_delete(&mut self, file: &str) {
        if let Some(item) = self.items.iter().find(|i| i.file == file) {
            self.dialog = Some(Dialog::Delete { file: file.to_owned(), name: item.name.clone() });
        }
    }

    fn name_taken(&self, name: &str, except: Option<&str>) -> bool {
        self.items.iter().any(|i| Some(i.file.as_str()) != except && store::same_name(&i.name, name))
    }

    /// 绘制当前弹窗。确认存为模板时返回要求，由调用方提供工作簿快照。
    pub(crate) fn show_dialog(&mut self, ctx: &egui::Context, doc_uid: u64) -> Option<SaveRequest> {
        let mut dialog = self.dialog.take()?;
        let choice = match &mut dialog {
            // 弹窗打开期间切换了工作簿，不能把别的内容存进去。
            Dialog::Save { doc_uid: owner, .. } if *owner != doc_uid => return None,
            Dialog::Save { name, .. } => {
                let taken = self.name_taken(name.trim(), None);
                name_dialog(
                    ctx,
                    pick("存为模板", "Save as Template"),
                    name,
                    Some(pick(
                        "表格里现有的数据会一起存进模板，修改记录不会。模板只保存在这台电脑上。",
                        "Existing data is stored in the template. Edit history is not. Templates stay on this computer.",
                    )),
                    taken.then_some(pick(
                        "已有同名模板，继续会替换它",
                        "A template with this name exists and will be replaced",
                    )),
                    if taken { pick("替换", "Replace") } else { pick("存为模板", "Save") },
                    true,
                )
            }
            Dialog::Rename { file, old, name } => {
                let taken = self.name_taken(name.trim(), Some(file));
                let changed = name.trim() != old.as_str();
                name_dialog(
                    ctx,
                    pick("重命名模板", "Rename Template"),
                    name,
                    None,
                    taken.then_some(pick("已有同名模板", "A template with this name already exists")),
                    pick("重命名", "Rename"),
                    changed && !taken,
                )
            }
            Dialog::Delete { name, .. } => delete_dialog(ctx, name),
        };
        match choice {
            Choice::None => self.dialog = Some(dialog),
            Choice::Cancel => {}
            Choice::Confirm => match dialog {
                Dialog::Save { name, .. } => {
                    let replace = self.name_taken(name.trim(), None);
                    return Some(SaveRequest { name: name.trim().to_owned(), replace });
                }
                Dialog::Rename { file, name, .. } => self.change(ctx, move |dir| {
                    let failed = store::rename(dir, &file, &name).err()?;
                    Some((format!("{}{failed}", pick("未重命名：", "Not renamed: ")), ui_kit::ToastLevel::Warn))
                }),
                Dialog::Delete { file, name } => self.change(ctx, move |dir| {
                    Some(match store::delete(dir, &file) {
                        Ok(()) if is_en() => (format!("Deleted template \"{name}\""), ui_kit::ToastLevel::Success),
                        Ok(()) => (format!("已删除模板「{name}」"), ui_kit::ToastLevel::Success),
                        Err(reason) => (reason, ui_kit::ToastLevel::Warn),
                    })
                }),
            },
        }
        None
    }
}

fn name_dialog(
    ctx: &egui::Context,
    title: &str,
    name: &mut String,
    note: Option<&str>,
    warning: Option<&str>,
    confirm: &str,
    allowed: bool,
) -> Choice {
    let pal = crate::theme::palette();
    let (mut open, mut choice) = (true, Choice::None);
    ui_kit::window(ctx, title, 380.0).collapsible(false).open(&mut open).show(ctx, |ui| {
        let mut submitted = false;
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let field = ui_kit::text_input(ui, name, pick("模板名称", "Template name"));
            ui_kit::a11y_role(&field, pick("模板名称", "Template name"), egui::accesskit::Role::TextInput, None);
            ui_kit::autofocus(ui, &field);
            submitted = ui_kit::text_edit_enter_submitted(ui, &field);
            let invalid = validate_workbook_tab_name(name).err().filter(|_| !name.trim().is_empty());
            if let Some(text) = invalid {
                ui.add_space(4.0);
                ui.label(RichText::new(text).size(12.0).color(pal.err_fg));
            } else if let Some(text) = warning {
                ui.add_space(4.0);
                ui.label(RichText::new(text).size(12.0).color(pal.warn_fg));
            }
            if let Some(text) = note {
                ui.add_space(6.0);
                ui.label(RichText::new(text).size(12.0).color(pal.text_weak));
            }
        });
        let ready = allowed && validate_workbook_tab_name(name).is_ok();
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, confirm, ready, pick("取消", "Cancel"));
        if ready && (ok || submitted) {
            choice = Choice::Confirm;
        } else if cancel {
            choice = Choice::Cancel;
        }
    });
    if open || matches!(choice, Choice::Confirm) { choice } else { Choice::Cancel }
}

fn delete_dialog(ctx: &egui::Context, name: &str) -> Choice {
    let pal = crate::theme::palette();
    let (mut open, mut choice) = (true, Choice::None);
    ui_kit::window(ctx, pick("删除模板", "Delete Template"), 360.0).collapsible(false).open(&mut open).show(
        ctx,
        |ui| {
            let text = if is_en() {
                format!("Delete \"{name}\"? This can't be undone. Workbooks created from it are not affected.")
            } else {
                format!("删除「{name}」？删除后无法恢复，已经用它新建的表格不受影响。")
            };
            ui.label(RichText::new(text).size(13.0).color(pal.text));
            ui_kit::footer_split(ui, |_| {}, |ui| {
                if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                    choice = Choice::Cancel;
                }
                if ui_kit::danger_button(ui, pick("删除", "Delete"), true).clicked() {
                    choice = Choice::Confirm;
                }
            });
        },
    );
    if open || matches!(choice, Choice::Confirm) { choice } else { Choice::Cancel }
}
