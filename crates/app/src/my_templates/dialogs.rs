//! 存为模板、重命名和删除确认弹窗。

use eframe::egui::{self, RichText};

use super::{MyTemplates, PresetCommand, PresetVisibility, store};
use crate::confirmation::PendingConfirmation;
use crate::i18n::{is_en, pick};
use crate::ui_kit;

pub(super) enum Dialog {
    Save { doc_uid: u64, name: String, shown: PendingConfirmation<SaveRequest> },
    Rename { file: String, old: String, name: String },
    Delete { file: String, name: String },
    Preset(PresetCommand),
}

/// 用户确认后的保存要求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SaveRequest {
    pub(crate) name: String,
    /// 用户已看到同名提示并选择替换的文件。空列表只允许新建。
    pub(crate) replace: Vec<store::TemplateVersion>,
}

struct NameOptions {
    confirm: &'static str,
    warning: Option<&'static str>,
    allowed: bool,
}

enum Choice {
    None,
    Cancel,
    Confirm,
}

impl MyTemplates {
    pub(crate) fn ask_save(&mut self, ctx: &egui::Context, doc_uid: u64, suggested: &str) {
        self.ensure_listed(ctx);
        self.dialog = Some(Dialog::Save {
            doc_uid, name: suggested.to_owned(), shown: PendingConfirmation::default(),
        });
    }

    pub(crate) fn ask_rename(&mut self, file: &str) {
        if let Some(item) = self.items.iter().find(|i| i.file == file) {
            self.dialog =
                Some(Dialog::Rename { file: file.to_owned(), old: item.name.clone(), name: item.name.clone() });
        }
    }

    pub(crate) fn ask_preset(&mut self, ctx: &egui::Context, command: PresetCommand) {
        if !self.busy() && self.dialog.is_none() && PresetVisibility::current(ctx).permits(command) {
            self.dialog = Some(Dialog::Preset(command));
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
        let mut save = None;
        let choice = match &mut dialog {
            // 弹窗打开期间切换了工作簿，不能把别的内容存进去。
            Dialog::Save { doc_uid: owner, .. } if *owner != doc_uid => return None,
            Dialog::Save { name, shown, .. } => {
                name_dialog(
                    ctx,
                    pick("存为模板", "Save as Template"),
                    name,
                    Some(pick(
                        "表格里现有的数据会一起存进模板，修改记录不会。模板只保存在这台电脑上。",
                        "Existing data is stored in the template. Edit history is not. Templates stay on this computer.",
                    )),
                    |name, edited| {
                        let versions: Option<Vec<_>> = self.items.iter()
                            .filter(|i| store::same_name(&i.name, name))
                            .map(|i| i.version.clone()).collect();
                        let Some(replace) = versions else {
                            shown.clear();
                            return NameOptions {
                                confirm: pick("替换", "Replace"),
                                warning: Some(pick("无法核实同名模板，请刷新后重试", "Refresh to verify the existing template.")),
                                allowed: false,
                            };
                        };
                        let request = SaveRequest { name: name.to_owned(), replace };
                        if request.replace.is_empty() {
                            shown.clear();
                            save = Some(request);
                            return NameOptions {
                                confirm: pick("存为模板", "Save"), warning: None, allowed: true,
                            };
                        }
                        // 同帧粘贴和回车只能展示新目标，不能同时批准替换。
                        let multiple = request.replace.len() > 1;
                        let allowed = !edited && shown.matches(&request);
                        if allowed {
                            save = Some(request);
                        } else {
                            shown.request(request);
                            ctx.request_repaint();
                        }
                        NameOptions {
                            confirm: pick("替换", "Replace"),
                            warning: Some(if multiple {
                                pick("多个格式同名，继续会替换全部同名模板", "All templates with this name will be replaced")
                            } else {
                                pick("已有同名模板，继续会替换它", "A template with this name exists and will be replaced")
                            }),
                            allowed: allowed && ctx.output(|o| o.num_completed_passes == 0),
                        }
                    },
                )
            }
            Dialog::Rename { file, old, name } => {
                name_dialog(
                    ctx,
                    pick("重命名模板", "Rename Template"),
                    name,
                    None,
                    |name, _| {
                        let taken = self.name_taken(name, Some(file));
                        NameOptions {
                            confirm: pick("重命名", "Rename"),
                            warning: taken.then_some(pick("已有同名模板", "A template with this name already exists")),
                            allowed: name != old.as_str() && !taken,
                        }
                    },
                )
            }
            Dialog::Preset(command) => preset_dialog(ctx, *command),
            Dialog::Delete { name, .. } => delete_dialog(ctx, name),
        };
        match choice {
            Choice::None => self.dialog = Some(dialog),
            Choice::Cancel => {}
            Choice::Confirm => match dialog {
                Dialog::Save { mut shown, .. } => {
                    return save.filter(|r| r.replace.is_empty() || shown.take_matching(r));
                }
                Dialog::Rename { file, name, .. } => self.change(ctx, move |dir| {
                    let failed = store::rename(dir, &file, &name).err()?;
                    Some((format!("{}{failed}", pick("未重命名：", "Not renamed: ")), ui_kit::ToastLevel::Warn))
                }),
                Dialog::Preset(command) => self.change_preset(ctx, command),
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
    inspect: impl FnOnce(&str, bool) -> NameOptions,
) -> Choice {
    let pal = crate::theme::palette();
    let (mut open, mut choice) = (true, Choice::None);
    ui_kit::window(ctx, title, 380.0).collapsible(false).open(&mut open).show(ctx, |ui| {
        let (confirm, ready, submitted) = ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let field = ui_kit::text_input(ui, name, pick("模板名称", "Template name"));
            ui_kit::a11y_role(&field, pick("模板名称", "Template name"), egui::accesskit::Role::TextInput, None);
            ui_kit::autofocus(ui, &field);
            let fresh_enter = ui_kit::fresh_dialog_enter(ui);
            let submitted = ui_kit::text_edit_enter_submitted(ui, &field);
            let NameOptions { confirm, warning, allowed } = inspect(name.trim(), field.changed());
            let invalid = store::validate_template_name(name).err();
            let ready = allowed && invalid.is_none();
            if submitted && (!ready || !fresh_enter) {
                field.request_focus();
            }
            if let Some(text) = invalid.filter(|_| !name.trim().is_empty()) {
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
            (confirm, ready, submitted && fresh_enter)
        }).inner;
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, confirm, ready, pick("取消", "Cancel"));
        if cancel {
            choice = Choice::Cancel;
        } else if ready && (ok || submitted) {
            choice = Choice::Confirm;
        }
    });
    if open { choice } else { Choice::Cancel }
}

fn preset_dialog(ctx: &egui::Context, command: PresetCommand) -> Choice {
    let (title, text) = match command {
        PresetCommand::Remove(id) => {
            let Some(name) = crate::templates::ALL.iter()
                .find(|tpl| tpl.preset_id == Some(id)).map(|tpl| tpl.display_name()) else {
                return Choice::Cancel;
            };
            let text = if is_en() {
                format!("Remove “{name}” from Templates and New? You can restore it later. Your own templates and workbooks will stay unchanged.")
            } else {
                format!("从模板库和「新建」中删除预设「{name}」？可随时恢复，不影响「我的模板」和已有工作簿。")
            };
            (pick("删除预设模板", "Remove Preset"), text)
        }
        PresetCommand::Restore => (
            pick("恢复预设模板", "Restore Presets"),
            pick(
                "恢复所有已删除的预设？「我的模板」中的同名文件会保留。",
                "Restore all removed presets? Personal templates with the same names will be kept.",
            ).into(),
        ),
    };
    let (mut open, mut choice) = (true, Choice::None);
    ui_kit::window(ctx, title, 360.0).collapsible(false).open(&mut open).show(ctx, |ui| {
        ui.label(RichText::new(text).size(13.0).color(crate::theme::palette().text));
        ui_kit::footer_split(ui, |_| {}, |ui| {
            if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                choice = Choice::Cancel;
            }
            let confirmed = match command {
                PresetCommand::Remove(_) => ui_kit::danger_button(ui, pick("删除", "Remove"), true).clicked(),
                PresetCommand::Restore => ui_kit::primary_button(ui, pick("恢复", "Restore")).clicked(),
            };
            if confirmed {
                choice = Choice::Confirm;
            }
        });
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
