//! 文档 I/O 与更新相关弹窗（加载诊断、打开/修改密码、加密设置、未保存关闭确认、CSV 导入导出、软件更新）（M2-4b）。

use std::path::PathBuf;

use eframe::egui::{self, Stroke};

use crate::doc_session::TabSlot;
use crate::recovery;
use crate::theme;
use crate::ui_kit;
use crate::update;

use super::pictures::PictureState;
use super::{DocIoHost, open, save, tabs};

/// 工作簿读取问题及原格式保存限制。
pub(crate) fn load_diag_ui<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    let (diag, preserved_refs, seamless_biff8, compat_inplace, was_open) = {
        let (c, _) = host.io_mut();
        let Some(diag) = c.doc.load.load_diag.clone() else {
            c.doc.load.show_load_diag = false;
            return;
        };
        if diag.is_complete() {
            c.doc.load.show_load_diag = false;
            return;
        }
        if !c.doc.load.show_load_diag {
            return;
        }
        let preserved_refs = sheetcore::xlsx::is_preserved_biff_reference_warning(c.wb, &diag);
        let seamless_biff8 = open::is_biff8_seamless_open(c.wb, &diag);
        let compat_inplace = open::is_compat_inplace_load(c.wb, &diag);
        (
            diag,
            preserved_refs,
            seamless_biff8,
            compat_inplace,
            c.doc.load.show_load_diag,
        )
    };
    let mut open_win = was_open;
    let mut close = false;
    let mut do_save_as = false;
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let fatal = diag.problems.iter().filter(|p| p.fatal).count();
    ui_kit::window(ctx, tr("工作簿加载诊断", "Workbook Load Diagnostics"), 560.0)
        .open(&mut open_win)
        .resizable(true)
        .default_width(560.0)
        .show(ctx, |ui| {
            // UI-29.3：统一状态条（错误红 / 警告琥珀），不再各写一个 colored_label
            if preserved_refs && seamless_biff8 {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    tr(
                        "原文件已保留（支持直接保存）",
                        "Original .xls preserved (direct save supported)",
                    ),
                    tr(
                        "打开时保持外部引用和加载项离线。如果缺少计算所需的来源值，公式显示上次保存的结果。普通工作表的数值、文本、公式、样式、行列布局、合并单元格、批注及未保护表整行增删均可直接原位保存；仅在添加旧版 .xls 不支持的现代特性或特殊结构变更时需另存为 .xlsx 副本。",
                        "External links and add-ins stay offline on open. Formulas display cached values when sources are unavailable. Values, text, formulas, styles, row/column layout, merges, notes, and unlocked whole-row insert/delete save directly in place; use Save As .xlsx only for unsupported modern features or structural changes.",
                    ),
                );
            } else if preserved_refs {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    tr(
                        "原文件已保留，部分编辑需另存为",
                        "Original file preserved; some edits require Save As",
                    ),
                    tr(
                        "打开时保持外部引用和加载项离线。如果缺少计算所需的来源值，公式显示上次保存的结果。部分对象或定义名称仅保留在原文件中。普通工作表中的常量、任意长度文本编辑及未保护表整行增删可直接原位保存，其他复杂改动请另存为副本。",
                        "External links and add-ins stay offline on open. Formulas display cached values when sources are unavailable. Constant/text edits and unlocked whole-row insert/delete can be saved in place; use Save As for other complex edits.",
                    ),
                );
            } else if seamless_biff8 {
                let unmodeled_note = {
                    let (c, _) = host.io_ref();
                    if c.wb.has_biff8_unmodeled_objects() {
                        let objs = c.wb.biff8_unmodeled_objects.join("、");
                        if en {
                            format!(
                                " Preserved in original .xls container ({objs}); Save / Save As .xls keeps them intact, whereas Save As .xlsx exports only modeled grid, formula, and style data."
                            )
                        } else {
                            format!(
                                " 原包容器内保留了{objs}；直接保存或另存为 .xls 可完整保留，若另存为 .xlsx 则仅导出已建模的单元格、公式与样式。"
                            )
                        }
                    } else {
                        String::new()
                    }
                };
                let msg = if en {
                    format!(
                        "{} format compatibility note(s); original .xls preserved with direct in-place save (values, text, formulas, styles, row/column layout, merges, notes, and unlocked whole-row insert/delete). Use Save As .xlsx only for unsupported modern features or structural changes.{unmodeled_note}",
                        diag.problems.len()
                    )
                } else {
                    format!(
                        "{} 处格式兼容说明；已保留原 .xls 文件并支持直接原位保存（涵盖数值、文本、公式、样式、行列布局、合并单元格、批注及未保护表整行增删）。仅在需要旧版 .xls 不支持的现代特性或特殊结构变更时，请使用「另存为」导出 .xlsx 副本。{unmodeled_note}",
                        diag.problems.len()
                    )
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    tr(
                        "原文件已保留（支持直接保存）",
                        "Original .xls preserved (direct save supported)",
                    ),
                    &msg,
                );
            } else if fatal > 0 && compat_inplace {
                let msg = if en {
                    format!(
                        "{} diagnostic(s) ({fatal} native write restriction(s)); original file preserved with limited in-place save (constants, arbitrary-length text, and unlocked whole-row insert/delete). Use Save As to export an XLSX copy for other complex edits.",
                        diag.problems.len()
                    )
                } else {
                    format!(
                        "{} 处诊断（其中 {fatal} 处原生写入受限）；已保留原文件并支持受限原位保存（含常量、任意长度文本及未保护表整行增删），其他复杂编辑请用「另存为」导出 XLSX 副本",
                        diag.problems.len()
                    )
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    tr(
                        "工作簿以原格式受限兼容模式打开",
                        "Opened in limited compatibility mode",
                    ),
                    &msg,
                );
            } else if fatal > 0 {
                let msg = if en {
                    format!(
                        "{} issue(s), including {fatal} data-loss risk(s). Overwrite save is blocked; use Save Rescue Copy to keep current contents.",
                        diag.problems.len()
                    )
                } else {
                    format!(
                        "{} 处问题，其中 {fatal} 处会丢数据；已禁止覆盖保存，需要保留当前内容请用「另存抢救副本」",
                        diag.problems.len()
                    )
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    tr("工作簿未能完整读取", "This workbook was not loaded completely"),
                    &msg,
                );
            } else {
                let msg = if en {
                    format!("{} item(s)", diag.problems.len())
                } else {
                    format!("{} 处", diag.problems.len())
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    tr(
                        "打开时有读取问题（不影响保存）",
                        "Minor load warnings (saving is unaffected)",
                    ),
                    &msg,
                );
            }
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height(260.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for p in &diag.problems {
                        let qualifier = if !p.fatal {
                            ""
                        } else if seamless_biff8 {
                            tr("（原格式保留项）", " (preserved in original)")
                        } else if preserved_refs || compat_inplace {
                            tr("（原格式保存限制）", " (in-place save limit)")
                        } else {
                            tr("（致命）", " (fatal)")
                        };
                        let head = format!(
                            "{}{}{}",
                            p.sheet.as_deref().map(|s| format!("[{s}] ")).unwrap_or_default(),
                            p.what,
                            qualifier
                        );
                        ui.label(egui::RichText::new(head).strong());
                        ui.label(if en {
                            format!("Part: {}", p.part)
                        } else {
                            format!("部件：{}", p.part)
                        });
                        ui.label(if en {
                            format!("Detail: {}", p.detail)
                        } else {
                            format!("详情：{}", p.detail)
                        });
                        ui.add_space(6.0);
                    }
                });
            let save_label = if preserved_refs || seamless_biff8 || compat_inplace {
                tr("另存为副本…", "Save As Copy…")
            } else {
                tr("另存抢救副本…", "Save Rescue Copy…")
            };
            let mut close_left = false;
            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui_kit::secondary_button(ui, save_label).clicked() {
                        do_save_as = true;
                        close_left = true;
                    }
                },
                |ui| {
                    if ui_kit::primary_button(ui, tr("关闭", "Close")).clicked() {
                        close = true;
                    }
                },
            );
            close |= close_left;
        });
    if do_save_as {
        host.io_mut().0.doc.load.show_load_diag = false;
        save::save(host, true);
    }
    let now_open = {
        let (c, _) = host.io_mut();
        c.doc.load.show_load_diag = open_win && !close;
        c.doc.load.show_load_diag
    };
    if was_open && !now_open {
        ctx.memory_mut(|m| m.set_modal_layer(egui::LayerId::background()));
    }
}

/// A parked open retains its own request. Show it only after its tab is active.
pub(super) fn sync_open_password_prompt(host: &mut impl DocIoHost) {
    let tasks = host.io_ref().0.tasks;
    let request = tasks.open_path.as_ref().zip(tasks.pending_open_password.as_ref())
        .map(|(path, error)| (path.clone(), error.clone()));
    let prompt = host.security_dialogs_mut().1;
    match request {
        Some((path, error)) if prompt.as_ref().is_none_or(|(shown, _, _)| shown != &path) => {
            *prompt = Some((path, String::new(), error));
        }
        None => *prompt = None,
        _ => {}
    }
}

fn finish_open_password_prompt(host: &mut impl DocIoHost, confirm: bool) {
    let Some((path, password, _)) = host.security_dialogs_mut().1.take() else { return };
    let (c, _) = host.io_ref();
    // The tab may have switched, closed or been reused since the prompt was drawn.
    if c.tasks.pending_open_password.is_none() || c.tasks.open_path.as_ref() != Some(&path)
        || c.tasks.open_rx.is_some()
    {
        return;
    }
    let ready = !c.wb.dirty && c.net.is_none()
        && c.tasks.saving.is_none() && c.tasks.csv_export.is_none()
        && (c.wb.path.as_ref() == Some(&path)
            || (c.wb.path.is_none() && c.wb.sheets.len() == 1 && c.wb.sheets[0].is_empty()))
        && !host.is_editing() && !host.tab_has_queued_edits(c.workspace.active_tab)
        && host.workbook_draft_window(Some(c.doc_uid)).is_none();
    let (c, _) = host.io_mut();
    c.tasks.pending_open_password = None;
    c.tasks.open_path = None;
    if !confirm {
        *c.status = crate::i18n::pick("已取消打开", "Open cancelled").into();
    } else if !ready {
        *c.status = crate::i18n::pick(
            "当前标签已更改，已保留其内容。请重新打开文件。",
            "This tab changed. Its contents were kept. Please reopen the file.",
        ).into();
    } else {
        open::open_path_with_password_inner(host, path, password, true);
    }
}

/// 打开密码框 / 修改密码框：验证后走解密加载或授权保存。
pub(crate) fn password_prompt_ui<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    let cur_uid = host.io_ref().0.doc_uid;
    if host
        .security_dialogs_mut()
        .0
        .as_ref()
        .is_some_and(|p| p.0 != cur_uid)
    {
        *host.security_dialogs_mut().0 = None;
    }
    if host.security_dialogs_mut().0.is_some() {
        let mut submit = false;
        let mut copy = false;
        let mut cancel = false;
        let mut open_win = true;
        let tr = crate::i18n::pick;
        if let Some((_, password, wrong)) = host.security_dialogs_mut().0 {
            ui_kit::window(ctx, tr("输入工作簿修改密码", "Enter Modify Password"), 380.0)
                .open(&mut open_win)
                .show(ctx, |ui| {
                    ui.label(tr(
                        "原文件设置了修改密码。也可以将改动另存为副本。",
                        "This file requires a modify password. You can also save your changes as a copy.",
                    ));
                    ui.add_space(6.0);
                    let field = ui_kit::password_input(
                        ui,
                        "modify_pw_input",
                        password,
                        tr("请输入修改密码", "Enter modify password"),
                    );
                    if *wrong {
                        ui.add_space(6.0);
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Error,
                            tr("修改密码不正确", "Incorrect modify password"),
                            tr(
                                "请重新输入，或选择「另存为副本」。",
                                "Try again, or choose Save As Copy.",
                            ),
                        );
                    }
                    submit = ui_kit::text_edit_enter_submitted(ui, &field);
                    ui_kit::footer_split(
                        ui,
                        |ui| {
                            if ui_kit::secondary_button(ui, tr("另存为副本", "Save As Copy"))
                                .clicked()
                            {
                                copy = true;
                            }
                        },
                        |ui| {
                            if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                                cancel = true;
                            }
                            if ui_kit::primary_button(ui, tr("验证并保存", "Verify & Save"))
                                .clicked()
                            {
                                submit = true;
                            }
                        },
                    );
                });
        }
        if cancel || !open_win || copy {
            *host.security_dialogs_mut().0 = None;
            if copy && open_win && !cancel {
                save::save(host, true);
            }
        } else if submit {
            let pw = host
                .security_dialogs_mut()
                .0
                .as_ref()
                .map(|p| p.1.clone())
                .unwrap_or_default();
            let authorized = host
                .io_mut()
                .0
                .wb
                .file_sharing
                .as_mut()
                .is_some_and(|f| f.authorize(&pw));
            if authorized {
                *host.security_dialogs_mut().0 = None;
                save::save(host, false);
            } else if let Some((_, _, wrong)) = host.security_dialogs_mut().0 {
                *wrong = true;
            }
        }
        return;
    }

    if host.security_dialogs_mut().1.is_none() {
        return;
    }
    let mut open_win = true;
    let mut go = false;
    let mut close = false;
    let (path_name, err) = {
        let pw_prompt = host.security_dialogs_mut().1;
        let path_name = pw_prompt
            .as_ref()
            .and_then(|(p, _, _)| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let err = pw_prompt
            .as_ref()
            .map(|v| v.2.clone())
            .unwrap_or_default();
        (path_name, err)
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if let Some((_, pw_buf, _)) = host.security_dialogs_mut().1 {
        ui_kit::window(ctx, tr("需要打开密码", "Password Required"), 360.0)
            .open(&mut open_win)
            .show(ctx, |ui| {
                ui.label(if en {
                    format!("{path_name} is password-protected.")
                } else {
                    format!("{path_name} 设置了打开密码。")
                });
                ui.add_space(6.0);
                let r = ui_kit::password_input(
                    ui,
                    "open_pw_input",
                    pw_buf,
                    tr("请输入打开密码", "Enter password"),
                );
                if !err.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(&err)
                            .color(theme::palette().err_fg)
                            .size(12.0),
                    );
                }
                go = ui_kit::text_edit_enter_submitted(ui, &r);
                let (ok, cancel) =
                    ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
                if ok {
                    go = true;
                }
                if cancel {
                    close = true;
                }
            });
    }
    if go || close || !open_win {
        finish_open_password_prompt(host, go && !close && open_win);
    }
}

/// 打开密码对话框正在做什么。
enum EncryptTask {
    /// 设置或修改
    Set,
    Remove,
    /// 受邀者把主持人的加密工作簿另存到本机，位置已经选好
    GuestCopy {
        keep_source: bool,
        force_dialog: bool,
        target: sheetcore::xlsx::SaveTarget,
        picture_copy: Option<Box<crate::document_tasks::PictureCopy>>,
    },
}

/// 设置、修改、取消打开密码，以及给协作副本设密码。
pub(crate) struct EncryptDialog {
    doc_uid: u64,
    task: EncryptTask,
    password: String,
    confirm: String,
    error: String,
}

impl EncryptDialog {
    fn new(doc_uid: u64, task: EncryptTask) -> Self {
        Self {
            doc_uid,
            task,
            password: String::new(),
            confirm: String::new(),
            error: String::new(),
        }
    }

    pub(crate) fn set(doc_uid: u64) -> Self {
        Self::new(doc_uid, EncryptTask::Set)
    }

    pub(crate) fn remove(doc_uid: u64) -> Self {
        Self::new(doc_uid, EncryptTask::Remove)
    }

    pub(crate) fn guest_copy(
        doc_uid: u64,
        force_dialog: bool,
        target: sheetcore::xlsx::SaveTarget,
        picture_copy: Option<Box<crate::document_tasks::PictureCopy>>,
    ) -> Self {
        Self::new(doc_uid, EncryptTask::GuestCopy { keep_source: false, force_dialog, target, picture_copy })
    }

    pub(super) fn export_copy(doc_uid: u64, target: sheetcore::xlsx::SaveTarget) -> Self {
        Self::new(doc_uid, EncryptTask::GuestCopy {
            keep_source: true, force_dialog: true, target, picture_copy: None,
        })
    }
}

/// WPS 打不开密码更长的 `.xls`。
const MAX_WPS_XLS_PASSWORD: usize = 15;

/// 新密码能不能用。不能用时返回原因。
fn check_open_password(password: &str, confirm: &str) -> Result<(), &'static str> {
    let tr = crate::i18n::pick;
    if password.is_empty() {
        Err(tr("密码不能为空", "Password cannot be empty"))
    } else if password != confirm {
        Err(tr("两次输入的密码不一致", "Passwords do not match"))
    } else if !sheetcore::sync::open_password_length_ok(password) {
        Err(tr(
            "密码最长 255 个字符，再长 Excel 就打不开了",
            "Passwords can have up to 255 characters",
        ))
    } else if sheetcore::crypto::EncryptionSettings::new(password).is_default() {
        Err(tr(
            "这是 Office 的内置密码，设了也等于没设，请换一个",
            "This is Office's built-in password and protects nothing. Choose another one",
        ))
    } else {
        Ok(())
    }
}

/// 设密码前要让用户知道的事。
struct PasswordNotes {
    legacy_xls: bool,
    /// 设置后会断开协作
    shared: bool,
    /// 本机可能留着没有这个密码的旧备份
    old_backups: bool,
    changing: bool,
}

impl PasswordNotes {
    fn show(&self, ui: &mut egui::Ui, password: &str) {
        let tr = crate::i18n::pick;
        if self.legacy_xls {
            let long = password.encode_utf16().count() > MAX_WPS_XLS_PASSWORD;
            ui.add_space(6.0);
            if long {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    tr("WPS 可能打不开", "WPS may not open this file"),
                    tr(
                        ".xls 的密码超过 15 个字符时，WPS 打不开。请缩短密码，或另存为 .xlsx。",
                        "WPS cannot open .xls files with passwords over 15 characters. Shorten it or save as .xlsx.",
                    ),
                );
            } else {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    tr(".xls 的加密较弱", ".xls encryption is weak"),
                    tr(
                        "重要内容建议先另存为 .xlsx，再设密码。",
                        "For important data, save as .xlsx first, then set a password.",
                    ),
                );
            }
        }
        let mut lines = Vec::new();
        if self.shared {
            lines.push(tr("确定后会断开当前协作。", "This disconnects the current shared session."));
        }
        if self.old_backups {
            lines.push(if self.changing {
                tr(
                    "以前的本地备份仍要用旧密码打开。",
                    "Existing local backups still use the old password.",
                )
            } else {
                tr(
                    "以前的本地备份没有这个密码，在这台电脑上仍能直接查看。不需要的可在「备份中心」删除。",
                    "Existing local backups have no password and stay viewable on this PC. Delete them in Backup Center if needed.",
                )
            });
        }
        if !lines.is_empty() {
            ui.add_space(6.0);
            let text = egui::RichText::new(lines.join("\n"));
            ui.label(text.size(ui_kit::T_SMALL).color(theme::palette().text_weak));
        }
    }
}

/// 文件→信息：设置、修改或取消打开密码。
pub(crate) fn encrypt_dialog_ui(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let Some(mut dlg) = host.security_dialogs_mut().2.take() else { return };
    if dlg.doc_uid != host.io_ref().0.doc_uid {
        return;
    }
    match dlg.task {
        EncryptTask::Remove => remove_password_ui(host, ctx, dlg),
        EncryptTask::Set | EncryptTask::GuestCopy { .. } => {
            let notes = {
                let (c, a) = host.io_mut();
                let target = match &dlg.task {
                    EncryptTask::GuestCopy { target, .. } => Some(target.path()),
                    _ => c.wb.path.as_deref(),
                };
                let ext = target.and_then(|p| p.extension()).unwrap_or_default();
                let own = matches!(dlg.task, EncryptTask::Set);
                PasswordNotes {
                    legacy_xls: ["xls", "et", "ett"].iter().any(|e| ext.eq_ignore_ascii_case(e)),
                    shared: own && c.net.is_some(),
                    old_backups: own
                        && c.wb.path.is_some()
                        && (a.prefs.backup_enabled || a.prefs.local_history),
                    changing: c.wb.has_open_password(),
                }
            };
            match set_password_ui(ctx, &mut dlg, &notes) {
                SetChoice::Wait => *host.security_dialogs_mut().2 = Some(dlg),
                SetChoice::Cancel => {
                    if matches!(dlg.task, EncryptTask::GuestCopy { .. }) {
                        *host.io_mut().0.status = crate::i18n::pick("已取消保存", "Save cancelled").into();
                    }
                }
                SetChoice::Plain => finish_password_dialog(host, dlg.task, None),
                SetChoice::Password => finish_password_dialog(host, dlg.task, Some(dlg.password)),
            }
        }
    }
}

enum SetChoice {
    Wait,
    Cancel,
    /// 副本不加密
    Plain,
    Password,
}

fn finish_password_dialog(host: &mut impl DocIoHost, task: EncryptTask, password: Option<String>) {
    match (task, password) {
        (EncryptTask::GuestCopy { keep_source, force_dialog, target, picture_copy }, password) => {
            if keep_source {
                save::export_snapshot(host, target, password);
            } else if picture_copy.is_some() {
                save::save_guest_copy_with_pictures(host, force_dialog, target, password, picture_copy);
            } else {
                save::save_guest_copy(host, force_dialog, target, password);
            }
        }
        (_, Some(password)) => {
            host.set_workbook_open_password(password);
            *host.io_mut().1.backstage = false;
        }
        (_, None) => {}
    }
}

fn set_password_ui(ctx: &egui::Context, dlg: &mut EncryptDialog, notes: &PasswordNotes) -> SetChoice {
    let tr = crate::i18n::pick;
    let guest = matches!(dlg.task, EncryptTask::GuestCopy { .. });
    let (title, intro) = if guest {
        (
            tr("原文件设置了打开密码", "The Original Is Password-Protected"),
            tr(
                "另存到本机的副本不会自动带上这个密码。请给副本设一个打开密码。",
                "The local copy does not inherit that password. Set one for the copy.",
            ),
        )
    } else if notes.changing {
        (
            tr("修改打开密码", "Change Password"),
            tr(
                "输入新的打开密码，保存后生效。保存前原密码仍然有效。",
                "Enter a new password. It takes effect when you save.",
            ),
        )
    } else {
        (
            tr("用密码加密", "Encrypt with Password"),
            tr(
                "打开这个工作簿时需要输入密码；保存时写成 Office 加密文件。密码忘了无法找回。",
                "A password will be required to open this workbook. A forgotten password cannot be recovered.",
            ),
        )
    };
    let (mut open, mut apply, mut cancel, mut plain) = (true, false, false, false);
    ui_kit::window(ctx, title, 400.0).id_salt("open_password").open(&mut open).show(ctx, |ui| {
        ui.label(intro);
        ui.add_space(6.0);
        ui.label(if notes.changing { tr("新密码", "New password") } else { tr("密码", "Password") });
        let hint = tr("请输入密码", "Enter password");
        ui_kit::password_input(ui, "enc_pw_input", &mut dlg.password, hint);
        ui.add_space(4.0);
        ui.label(tr("确认密码", "Confirm password"));
        let hint = tr("请再次输入密码", "Re-enter password");
        let field = ui_kit::password_input(ui, "enc_pw_confirm", &mut dlg.confirm, hint);
        if !dlg.error.is_empty() {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(&dlg.error).color(theme::palette().err_fg).size(12.0));
        }
        notes.show(ui, &dlg.password);
        apply = ui_kit::text_edit_enter_submitted(ui, &field);
        if guest {
            ui_kit::footer_split(
                ui,
                |ui| plain = ui_kit::secondary_button(ui, tr("不加密", "Don't Encrypt")).clicked(),
                |ui| {
                    cancel = ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked();
                    apply |= ui_kit::primary_button(ui, tr("加密并保存", "Encrypt & Save")).clicked();
                },
            );
        } else {
            let (ok, no) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            apply |= ok;
            cancel = no;
        }
    });
    if cancel || !open {
        SetChoice::Cancel
    } else if plain {
        SetChoice::Plain
    } else if apply {
        match check_open_password(&dlg.password, &dlg.confirm) {
            Ok(()) => SetChoice::Password,
            Err(reason) => {
                dlg.error = reason.into();
                SetChoice::Wait
            }
        }
    } else {
        SetChoice::Wait
    }
}

fn remove_password_ui(host: &mut impl DocIoHost, ctx: &egui::Context, dlg: EncryptDialog) {
    let tr = crate::i18n::pick;
    let (mut open, mut remove, mut keep) = (true, false, false);
    ui_kit::window(ctx, tr("取消打开密码？", "Remove Password?"), 380.0)
        .id_salt("remove_open_password")
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(tr(
                "下次保存后，拿到这个文件的人不用密码就能打开。",
                "After the next save, anyone with this file can open it without a password.",
            ));
            ui.add_space(4.0);
            ui.label(tr(
                "如果只想换一个密码，请用「修改密码」。",
                "To use a different password, choose Change Password instead.",
            ));
            ui_kit::footer(ui, |ui| {
                keep = ui_kit::secondary_button(ui, tr("保留密码", "Keep Password")).clicked();
                remove = ui_kit::danger_button(ui, tr("取消打开密码", "Remove Password"), true).clicked();
            });
        });
    if remove && open && !keep {
        host.clear_workbook_open_password();
    } else if open && !keep {
        *host.security_dialogs_mut().2 = Some(dlg);
    }
}

/// Wait in the existing close flow. A user choice is not a successful
/// retirement, and a late result cannot authorize closing a changed book.
fn advance_discard(
    host: &mut impl DocIoHost,
    uid: u64,
    idx: usize,
    ctx: &egui::Context,
    waiting: bool,
) {
    let cancelled = waiting && (ctx.input(|i| i.key_pressed(egui::Key::Escape))
        || host.is_editing() || host.is_note_editing()
        || host.workbook_draft_window(Some(uid)).is_some()
        || host.tab_has_queued_edits(idx));
    let progress = {
        let (c, a) = host.io_mut();
        let (tasks, generation) = match &mut c.workspace.tabs[idx] {
            TabSlot::Active => (c.tasks.as_mut(), *c.doc_gen),
            TabSlot::Parked(doc) => (doc.core.tasks.as_mut(), doc.core.doc_gen),
        };
        // A cancelled close needs a fresh checkpoint even if its old one
        // happened to be acknowledged before this request.
        a.recovery_inflight_gen.remove(&uid);
        a.recovery_saved_gen.remove(&uid);
        if cancelled {
            tasks.pending_discard = None;
            Err(crate::i18n::pick("已取消关闭", "Close cancelled").into())
        } else {
            recovery::discard_before_close(
                a.recovery_worker,
                &mut tasks.pending_discard,
                (uid, generation, tasks.recovery_name_revision),
            )
        }
    };
    match progress {
        Ok(false) => {
            *host.io_mut().0.status = crate::i18n::pick(
                "正在清理恢复草稿，按 Esc 取消关闭", "Removing recovery draft. Press Esc to cancel closing.",
            ).into();
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
        }
        Err(detail) => {
            save::stop_closing(host, uid);
            let (c, _) = host.io_mut();
            c.workspace.batch_close_queue.clear();
            *c.status = crate::i18n::format_ui!(
                "工作簿仍保持打开。{detail}", "The workbook is still open. {detail}"
            );
            ctx.request_repaint();
        }
        Ok(true) => {
            {
                let (c, _) = host.io_mut();
                c.workspace.save_all_before_exit = std::mem::take(&mut c.workspace.resume_exit_after_close_choice);
                c.workspace.tab_close_confirm = None;
                c.workspace.close_save_error = None;
                c.workspace.close_confirmed_uids.remove(&uid);
            }
            tabs::discard_confirmed_tab(host, idx);
            ctx.request_repaint();
        }
    }
}

/// 关闭含未保存改动工作簿时的「保存 / 另存为 / 不保存 / 取消」确认对话框。
pub(crate) fn tab_close_confirm_dialog<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    let Some(uid) = host.io_ref().0.workspace.tab_close_confirm else {
        return;
    };
    let Some(idx) = tabs::find_tab_by_uid(host, uid) else {
        let (c, _) = host.io_mut();
        c.workspace.tab_close_confirm = None;
        c.workspace.save_all_before_exit =
            std::mem::take(&mut c.workspace.resume_exit_after_close_choice);
        c.workspace.close_save_error = None;
        return;
    };
    let mut open_win = true;
    let mut action = 0;
    if super::conflict_close::show_if_needed(host, idx, ctx) {
        return;
    }
    let waiting = {
        let (c, _) = host.io_ref();
        match &c.workspace.tabs[idx] {
            TabSlot::Active => c.tasks.pending_discard.is_some(),
            TabSlot::Parked(doc) => doc.core.tasks.pending_discard.is_some(),
        }
    };
    if waiting {
        advance_discard(host, uid, idx, ctx, true);
        return;
    }
    let title = tabs::tab_title(host, idx);
    let (retry, has_saveable_path, retry_copy, close_save_error, detached_pictures) = {
        let (c, _) = host.io_mut();
        let retry = c.workspace.close_save_error.is_some();
        let (has_saveable_path, retry_copy, detached_pictures) = match &mut c.workspace.tabs[idx] {
            TabSlot::Active => (
                crate::collab_session::saves_room_original(
                    *c.doc_uid, c.wb.path.as_ref(), c.net.as_ref(), &c.doc.collab,
                ) || c.tasks.can_save_original(c.wb),
                c.tasks.close_save_as_uid == Some(uid),
                c.net.is_none()
                    .then(|| save::shown_media_state(c.wb, c.tasks, &c.doc.collab.media)),
            ),
            TabSlot::Parked(doc) => (
                crate::collab_session::saves_room_original(
                    doc.core.doc_uid, doc.core.wb.path.as_ref(), doc.core.net.as_ref(), &doc.state.collab,
                ) || doc.core.tasks.can_save_original(&doc.core.wb),
                doc.core.tasks.close_save_as_uid == Some(uid),
                doc.core.net.is_none().then(|| {
                    save::shown_media_state(
                        &doc.core.wb,
                        &mut doc.core.tasks,
                        &doc.state.collab.media,
                    )
                }),
            ),
        };
        (
            retry,
            has_saveable_path,
            retry_copy,
            c.workspace.close_save_error.clone(),
            detached_pictures,
        )
    };
    let missing_media_detached = detached_pictures == Some(PictureState::Missing);
    // Choosing a place for a copy waits for the answer, so it is not refused afterwards.
    let checking_pictures = detached_pictures == Some(PictureState::Checking);
    if checking_pictures {
        ctx.request_repaint_after(save::PICTURE_POLL);
    }
    let save_picks_path = retry_copy || (!retry && !has_saveable_path);
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        action = 3;
    } else if ctx
        .input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift && !i.modifiers.alt)
        && !(checking_pictures && save_picks_path)
    {
        action = 1;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let default_detail = if has_saveable_path {
        tr(
            "点击「保存」将写回原文件；点击「不保存」将放弃未保存修改并关闭。",
            "Click Save to update the file, or Don't Save to discard unsaved changes and close.",
        )
    } else {
        tr(
            "请选择此工作簿的保存位置，或点击「不保存」直接关闭。",
            "Choose where to save this workbook, or click Don't Save to close without saving.",
        )
    };
    // A detached workbook may offer five actions, including the longer copy option.
    let width = if missing_media_detached {
        if en { 660.0 } else { 560.0 }
    } else {
        460.0
    };
    ui_kit::window(ctx, tr("保存更改", "Save Changes"), width)
        .open(&mut open_win)
        .resizable(false)
        .show(ctx, |ui| {
            let prompt_title = if en {
                format!("Save changes to \"{title}\"?")
            } else {
                format!("是否保存对「{title}」的更改？")
            };
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                &prompt_title,
                close_save_error.as_deref().unwrap_or(default_detail),
            );
            if checking_pictures {
                ui.add_space(6.0);
                ui.label(tr("正在核对工作簿中的图片…", "Checking the pictures in this workbook…"));
            }
            ui.add_space(12.0);
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                    action = 3;
                }
                if ui_kit::secondary_button(ui, tr("不保存", "Don't Save")).clicked() {
                    action = 2;
                }
                if missing_media_detached {
                    let label = tr("不含缺失图片另存", "Save without missing pictures");
                    let short = en && ui.available_width() < 240.0;
                    if ui_kit::secondary_button(ui, if short { "Save (skip missing)" } else { label })
                        .on_hover_text(label)
                        .clicked()
                    {
                        action = 5;
                    }
                }
                if (retry || has_saveable_path)
                    && ui_kit::footer_button_scope(ui, !checking_pictures, |ui| {
                        ui_kit::secondary_button(ui, tr("另存为", "Save As")).clicked()
                    })
                {
                    action = 4;
                }
                if ui_kit::footer_button_scope(ui, !(checking_pictures && save_picks_path), |ui| {
                    ui_kit::primary_button(
                        ui,
                        if retry {
                            tr("重试", "Retry")
                        } else {
                            tr("保存", "Save")
                        },
                    )
                    .clicked()
                }) {
                    action = 1;
                }
            });
        });
    if !open_win {
        action = 3;
    }
    if action == 0 {
        return;
    }
    if action == 3 {
        save::stop_closing(host, uid);
        host.io_mut().0.workspace.batch_close_queue.clear();
        return;
    }
    if action == 2 {
        advance_discard(host, uid, idx, ctx, false);
        return;
    }
    let exiting = {
        let (c, _) = host.io_mut();
        let exiting = std::mem::take(&mut c.workspace.resume_exit_after_close_choice);
        c.workspace.tab_close_confirm = None;
        c.workspace.close_save_error = None;
        c.workspace.save_all_before_exit = exiting;
        exiting
    };
    if action == 5 {
        save::stop_closing(host, uid);
        if idx != host.io_ref().0.workspace.active_tab {
            tabs::switch_tab(host, idx);
        }
        if tabs::tab_uid(host, idx) == Some(host.io_ref().0.doc_uid) {
            save::save_copy_without_missing_pictures(host);
        }
        ctx.request_repaint();
        return;
    }
    {
        let (c, _) = host.io_mut();
        c.workspace.close_confirmed_uids.insert(uid);
        if !exiting && !c.workspace.pending_tab_closes.contains(&uid) {
            c.workspace.pending_tab_closes.push(uid);
        }
    }
    let choose_path = action == 4 || save_picks_path;
    save::save_closing_document(host, idx, choose_path);
    ctx.request_repaint();
}

/// 导出 CSV / TSV（支持 UTF-8 BOM / UTF-8 / GB18030(GBK) / UTF-16LE 与自定义分隔符）。
pub(crate) fn csv_export_dialog(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let Some(mut d) = host.take_csv_export_dlg() else {
        return;
    };
    let mut open_win = true;
    let mut do_export = false;
    let mut cancel_export = false;
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let pal = theme::palette();
    ui_kit::window(ctx, tr("导出 CSV / 文本", "Export CSV / Text"), if en { 448.0 } else { 420.0 })
        .open(&mut open_win)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("文件编码", "File Encoding"));
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                for (code, zh, en_lbl) in [
                    (0u8, "UTF-8（带 BOM，Excel 默认推荐）", "UTF-8 (with BOM, Excel default)"),
                    (1, "UTF-8（无 BOM）", "UTF-8 (no BOM)"),
                    (2, "GB18030 / GBK", "GB18030 / GBK"),
                    (3, "UTF-16 LE", "UTF-16 LE"),
                ] {
                    ui.radio_value(&mut d.encoding, code, tr(zh, en_lbl));
                }
            });
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("字段分隔符", "Delimiter"));
                ui.add_space(4.0);
                if let Some(picked) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(d.delim),
                    &[
                        (0u8, tr("逗号 (,)", "Comma (,)")),
                        (1, tr("分号 (;)", "Semicolon (;)")),
                        (2, tr("制表符 (Tab)", "Tab")),
                        (3, tr("竖线 (|)", "Pipe (|)")),
                        (4, tr("自定义", "Custom")),
                    ],
                ) {
                    d.delim = picked;
                }
                if d.delim == 4 {
                    ui.add_space(6.0);
                    ui_kit::field(ui, tr("分隔字符", "Character"), |ui| {
                        let _ = ui_kit::singleline_edit(ui, &mut d.custom_delim, |te| {
                            te.desired_width(64.0)
                        });
                    });
                }
            });
            if !d.msg.is_empty() {
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.msg, "");
            }
            let (ok, cancel) = ui_kit::footer_ok_cancel(
                ui,
                tr("导出…", "Export…"),
                true,
                tr("取消", "Cancel"),
            );
            if ok {
                do_export = true;
            }
            if cancel {
                cancel_export = true;
            }
        });
    if cancel_export {
        open_win = false;
    }
    if do_export {
        let delim = match d.delim {
            0 => ',',
            1 => ';',
            2 => '\t',
            3 => '|',
            _ => d.custom_delim.chars().next().unwrap_or(','),
        };
        let (enc, bom) = match d.encoding {
            0 => (sheetcore::csv::Encoding::Utf8, true),
            1 => (sheetcore::csv::Encoding::Utf8, false),
            2 => (sheetcore::csv::Encoding::Gb18030, false),
            _ => (sheetcore::csv::Encoding::Utf16Le, false),
        };
        let default_ext = if delim == '\t' { "tsv" } else { "csv" };
        let sheet_name = {
            let (c, _) = host.io_mut();
            c.wb.sheet(*c.sheet_idx).name.clone()
        };
        let target = match std::env::var("SC_EXPORT_CSV") {
            Ok(p) if !p.trim().is_empty() => Some(PathBuf::from(p)),
            _ => crate::native_dialog::FileDialog::new()
                .add_filter("CSV 逗号分隔值", &["csv"])
                .add_filter("TSV 制表符分隔值", &["tsv", "txt"])
                .set_file_name(format!("{sheet_name}.{default_ext}"))
                .save_file(),
        };
        if let Some(path) = target {
            let approval = if std::env::var("SC_EXPORT_CSV").is_ok_and(|p| !p.is_empty()) {
                sheetcore::xlsx::SaveTarget::capture(&path).map(Some)
            } else {
                save::confirm_export_path(&path)
            };
            let target = match approval {
                Ok(Some(target)) => target,
                Ok(None) => {
                    host.put_csv_export_dlg(d);
                    return;
                }
                Err(e) => {
                    d.msg = format!("无法核验导出目标：{e:#}");
                    host.put_csv_export_dlg(d);
                    return;
                }
            };
            let others = save::other_document_paths(host, host.io_ref().0.workspace.active_tab);
            let (mut c, _) = host.io_mut();
            match save::start_csv_export(&mut c, target, &others, delim, enc, bom) {
                Ok(()) => {
                    ctx.request_repaint();
                    open_win = false;
                }
                Err(e) => {
                    d.msg = if en {
                        format!("Export failed: {e}")
                    } else {
                        format!("导出失败：{e}")
                    };
                }
            }
        }
    }
    if open_win {
        host.put_csv_export_dlg(d);
    }
}

/// C09：CSV 导入文本向导窗口。
pub(crate) fn csv_dlg_ui(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let Some(mut dlg) = host.take_csv_dlg() else {
        return;
    };
    if !host.csv_dlg_is_valid(&dlg) {
        *host.io_mut().0.status = "目标表已改变，已关闭 CSV 导入向导".into();
        return;
    }
    let loading = dlg.poll_loading();
    if loading {
        ctx.request_repaint_after(std::time::Duration::from_millis(50));
    }
    let mut win_open = true;
    let mut close = false;
    let mut import = false;
    let mut changed = false;
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let pal = theme::palette();
    let window = ui_kit::window(ctx, tr("导入 CSV 文本向导", "Import CSV Text Wizard"), 760.0)
        .open(&mut win_open)
        .collapsible(false)
        .resizable(true)
        .scrollable(false);
    window.show(ctx, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        ui_kit::body_above_footer(ui, |ui| {
            // 顶部文件信息卡（单行中间省略 + 悬停完整路径 + 右侧预览统计/加载态）
            let full_path = dlg.path.display().to_string();
            let short_path = crate::small_dialogs::elide_middle(&full_path, 56);
            let preview_rows = dlg.preview().len();
            let cols = dlg.cols;
            ui_kit::dialog_card_frame(pal)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        egui::Frame::NONE
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, pal.card_border))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(tr("文件", "File"))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                );
                            });
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&short_path)
                                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                                    .color(pal.text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&full_path);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if loading {
                                ui.label(
                                    egui::RichText::new(tr("正在读取 CSV…", "Reading CSV…"))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                );
                                ui.spinner();
                            } else if cols > 0 {
                                let summary = if en {
                                    format!("{preview_rows} rows × {cols} cols")
                                } else {
                                    format!("预览 {preview_rows} 行 × {cols} 列")
                                };
                                egui::Frame::NONE
                                    .fill(pal.accent_tint)
                                    .stroke(Stroke::new(1.0_f32, pal.accent_border()))
                                    .corner_radius(10.0)
                                    .inner_margin(egui::Margin::symmetric(8, 2))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(summary)
                                                .size(ui_kit::T_SMALL)
                                                .color(if pal.theme.is_dark() {
                                                    pal.text
                                                } else {
                                                    pal.accent
                                                }),
                                        );
                                    });
                            }
                        });
                    });
                });

            // 解析参数卡（编码 / 引号 / 首行表头）
            ui.add_enabled_ui(!loading, |ui| {
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                egui::RichText::new(tr("编码", "Encoding"))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let label = match dlg.enc {
                                None => tr("自动", "Auto").to_string(),
                                Some(e) => e.id().to_string(),
                            };
                            ui_kit::combo_box_custom(ui, "csv_enc", &label, 148.0, |ui, close| {
                                if ui_kit::combo_option_row(
                                    ui,
                                    tr("自动（BOM/UTF-8/GB18030）", "Auto (BOM/UTF-8/GB18030)"),
                                    dlg.enc.is_none(),
                                    184.0,
                                )
                                .clicked()
                                {
                                    dlg.enc = None;
                                    changed = true;
                                    *close = true;
                                }
                                for e in [
                                    sheetcore::csv::Encoding::Utf8,
                                    sheetcore::csv::Encoding::Utf16Le,
                                    sheetcore::csv::Encoding::Gb18030,
                                ] {
                                    if ui_kit::combo_option_row(
                                        ui,
                                        e.id(),
                                        dlg.enc == Some(e),
                                        184.0,
                                    )
                                    .clicked()
                                    {
                                        dlg.enc = Some(e);
                                        changed = true;
                                        *close = true;
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(tr("引号", "Quote"))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let mut q = dlg.quote.to_string();
                            if ui_kit::singleline_edit(ui, &mut q, |te| te.desired_width(32.0))
                                .changed()
                            {
                                if let Some(c) = q.chars().next() {
                                    dlg.quote = c;
                                    changed = true;
                                }
                            }
                            ui.label(
                                egui::RichText::new(tr("分隔符", "Delimiter"))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let options = [
                                (None, tr("自动", "Auto")),
                                (Some(','), tr("逗号", "Comma")),
                                (Some(';'), tr("分号", "Semicolon")),
                                (Some('\t'), tr("制表符", "Tab")),
                                (Some('|'), tr("竖线", "Pipe")),
                            ];
                            let label = options.iter().find(|o| o.0 == dlg.selected_delim)
                                .map(|o| o.1).unwrap_or(options[0].1);
                            ui_kit::combo_box_custom(ui, "csv_delim", label, 90.0, |ui, close| {
                                for (value, label) in options {
                                    if ui_kit::combo_option_row(ui, label, dlg.selected_delim == value, 108.0).clicked() {
                                        dlg.selected_delim = value;
                                        changed = true;
                                        *close = true;
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.checkbox(&mut dlg.header, tr("首行是表头", "First row is header"));
                        });
                    });
            });

            // 全宽带边框数据预览表格
            ui.label(
                egui::RichText::new(tr(
                    "勾选下方列标题将按「文本」导入（完整保留 00123、18 位账号等前导零与精度）：",
                    "Check column headers to import as text (preserves leading zeros like 00123 or 18-digit IDs):",
                ))
                .size(ui_kit::T_SMALL)
                .color(pal.text_weak),
            );
            ui_kit::dialog_list_frame(pal)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::both()
                        .id_salt("csv_preview_scroll")
                        .max_height(420.0)
                        .min_scrolled_height(96.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if cols == 0 {
                                ui.label(
                                    egui::RichText::new(tr(
                                        "暂无可预览的数据列。",
                                        "No columns available to preview.",
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_muted),
                                );
                            } else {
                                // 每列表头的两侧各含 6pt 内边距和 1pt 描边。
                                let gap = 10.0;
                                let col_min_w = ui_kit::preview_column_width(
                                    ui, cols, 24.0, gap + 14.0, 86.0, 260.0,
                                );
                                egui::Grid::new("csv_preview")
                                    .striped(true)
                                    .min_col_width(24.0)
                                    .spacing([gap, 5.0])
                                    .show(ui, |ui| {
                                        // 表头行：行号列 + 每列「按文本导入」勾选头
                                        ui.label(
                                            egui::RichText::new("#")
                                                .monospace()
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_muted),
                                        );
                                        for c in 0..cols {
                                            let mut on = dlg.text_cols.contains(&(c as u32));
                                            let col_lbl = if en {
                                                format!("Col {}", c + 1)
                                            } else {
                                                format!("第 {} 列", c + 1)
                                            };
                                            egui::Frame::NONE
                                                .fill(if on { pal.accent_tint } else { pal.card_bg })
                                                .stroke(Stroke::new(
                                                    1.0_f32,
                                                    if on { pal.accent_border() } else { pal.card_border },
                                                ))
                                                .corner_radius(4.0)
                                                .inner_margin(egui::Margin::symmetric(6, 3))
                                                .show(ui, |ui| {
                                                    ui.set_width(col_min_w);
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        if ui.checkbox(&mut on, col_lbl).changed() {
                                                            if on {
                                                                dlg.text_cols.insert(c as u32);
                                                            } else {
                                                                dlg.text_cols.remove(&(c as u32));
                                                            }
                                                        }
                                                        if on {
                                                            ui.label(
                                                                egui::RichText::new(tr("文本", "Text"))
                                                                    .size(10.0)
                                                                    .color(if pal.theme.is_dark() {
                                                                        pal.text
                                                                    } else {
                                                                        pal.accent
                                                                    }),
                                                            );
                                                        }
                                                    });
                                                });
                                        }
                                        ui.end_row();
                                        for (ri, row) in dlg.preview().iter().enumerate() {
                                            ui.label(
                                                egui::RichText::new(format!("{}", ri + 1))
                                                    .monospace()
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_muted),
                                            );
                                            let is_hdr = dlg.header && ri == 0;
                                            for c in 0..cols {
                                                let val = row.get(c).map_or("", String::as_str);
                                                let rt = if is_hdr {
                                                    egui::RichText::new(val)
                                                        .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                                                        .color(pal.text)
                                                } else {
                                                    egui::RichText::new(val).color(pal.text)
                                                };
                                                ui.horizontal(|ui| {
                                                    ui.set_width(col_min_w + 14.0);
                                                    ui.add(egui::Label::new(rt).truncate())
                                                        .on_hover_text(val);
                                                });
                                            }
                                            ui.end_row();
                                        }
                                    });
                            }
                        });
                });
            if let Some(e) = &dlg.err {
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, e, "");
            }
        });
        let can_import = !loading && !changed && dlg.err.is_none();
        let (ok, cancel) = ui_kit::footer_ok_cancel(
            ui,
            tr("导入", "Import"),
            can_import,
            tr("取消", "Cancel"),
        );
        if ok {
            import = true;
        }
        if cancel {
            close = true;
        }
    });
    if close || !win_open {
        return;
    }
    if import {
        host.confirm_csv(dlg);
    } else {
        if changed {
            dlg.reload();
        }
        host.put_csv_dlg(dlg);
    }
}

/// 软件更新弹窗。
pub(crate) fn update_dialog<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    let can_restart = tabs::can_manual_restart_after_update(host);
    let (c, a) = host.io_mut();
    let state = &*a.update_ui;
    if !state.required() {
        return;
    }
    let downloading = state.downloading;
    let can_cancel_download = state.can_cancel_download();
    let dirty = c.workspace.tabs.iter().position(|tab| match tab {
        TabSlot::Active => c.workspace.has_open_workbook && c.wb.dirty,
        TabSlot::Parked(d) => d.core.wb.dirty,
    });
    let dirty_pictures = dirty.and_then(|idx| match &mut c.workspace.tabs[idx] {
        TabSlot::Active => c.net.is_none()
            .then(|| save::shown_media_state(c.wb, c.tasks, &c.doc.collab.media)),
        TabSlot::Parked(d) => d.core.net.is_none().then(|| {
            save::shown_media_state(&d.core.wb, &mut d.core.tasks, &d.state.collab.media)
        }),
    });
    let dirty_missing_media = dirty_pictures == Some(PictureState::Missing);
    if dirty_pictures == Some(PictureState::Checking) {
        ctx.request_repaint_after(save::PICTURE_POLL);
    }
    let mut save_copy = None;
    let mut save_without_missing = None;
    let mut do_install = false;
    let mut do_restart = false;
    let mut do_save = false;
    let mut do_recheck = false;
    let mut do_cancel_download = false;
    let mut do_switch_source = false;
    let mut do_retry_later = false;
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    ui_kit::window(ctx, tr("软件更新", "Software Update"), 456.0)
        .dismissible(false)
        .resizable(false)
        .show(ctx, |ui| {
            let pal = theme::palette();
            if let Some(idx) = dirty {
                ui_kit::state_banner(
                    ui, ui_kit::StateKind::Warn,
                    tr("工作簿有未保存的更改", "Unsaved changes"),
                    tr("重启前请保存所有工作簿。需要另存或确认的工作簿可逐个处理。",
                       "Save all workbooks before restarting. Some may need individual confirmation."),
                );
                ui.add_space(6.0);
                let wb = match &c.workspace.tabs[idx] {
                    TabSlot::Active => &*c.wb,
                    TabSlot::Parked(d) => &d.core.wb,
                };
                if let Some(name) = wb.path.as_ref().and_then(|p| p.file_name()) {
                    ui.label(name.to_string_lossy());
                }
                ui.add_enabled_ui(!c.workspace.save_all_before_exit, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        do_save = ui_kit::secondary_button(ui, tr("保存更改", "Save changes")).clicked();
                        if ui_kit::secondary_button(ui, tr("另存为副本", "Save a copy")).clicked() {
                            save_copy = Some(idx);
                        }
                        if dirty_missing_media
                            && ui_kit::secondary_button(
                                ui,
                                tr("不含缺失图片另存", "Save without missing pictures"),
                            )
                            .clicked()
                        {
                            save_without_missing = Some(idx);
                        }
                    });
                });
                ui.label(c.status.as_str());
                ui.add_space(10.0);
            }
            if let Some(ready_ver) = state.installed_ready_version.as_deref() {
                let ready_title = if en {
                    format!("{} v{ready_ver} is installed", update::APP_NAME)
                } else {
                    format!("{} v{ready_ver} 已安装", update::APP_NAME)
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    &ready_title,
                    tr(
                        "请重启后继续使用。保存和协作同步完成后，重启按钮将可用。",
                        "Restart to continue. The button will be available after saving and syncing finish.",
                    ),
                );
                if let Some(err) = state.error.as_deref() {
                    ui.add_space(8.0);
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Error,
                        tr("重启提示", "Restart Notice"),
                        err,
                    );
                }
                ui_kit::footer(ui, |ui| {
                    let restart_btn = ui.add_enabled_ui(can_restart, |ui| {
                        ui_kit::compact_primary_button(ui, tr("立即重启生效", "Restart Now"))
                    });
                    restart_btn.response.on_disabled_hover_text(tr(
                        "请先保存所有已修改的工作簿后再重启应用",
                        "Save all modified workbooks before restarting",
                    ));
                    if restart_btn.inner.clicked() {
                        do_restart = true;
                    }
                });
                return;
            }

            let Some(avail) = state.available.as_ref() else {
                return;
            };

            let detail = if en {
                format!(
                    "Current version: v{}   →   Latest version: v{}\nSource: {}\nSecurity: Verified with official ECDSA P-256 signature",
                    update::VERSION,
                    avail.manifest.version,
                    avail.source_label()
                )
            } else {
                format!(
                    "当前版本：v{}   →   最新版本：v{}\n更新来源：{}\n安全状态：已通过官方公钥数字签名校验",
                    update::VERSION,
                    avail.manifest.version,
                    avail.source_label()
                )
            };
            let found_title = if en {
                format!("Update required to continue · v{}", avail.manifest.version)
            } else {
                format!("需要更新到 v{} 才能继续使用", avail.manifest.version)
            };
            ui_kit::state_banner(ui, ui_kit::StateKind::Info, &found_title, &detail);

            let notes = update::channels::display_notes(&avail.manifest.notes);
            if !notes.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(tr("更新内容", "Release Notes"))
                        .font(ui_kit::medium_in(ctx, 13.0))
                        .color(pal.text),
                );
                ui.add_space(3.0);
                egui::Frame::NONE
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt("update_notes_scroll")
                            .max_height(160.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(notes)
                                            .size(12.0)
                                            .color(pal.text),
                                    )
                                    .wrap(),
                                );
                            });
                    });
            }

            if downloading {
                ui.add_space(10.0);
                let (done, total) = state.progress.unwrap_or((0, avail.manifest.size.max(1)));
                let frac = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                let mb_done = done as f64 / (1024.0 * 1024.0);
                let mb_total = total as f64 / (1024.0 * 1024.0);
                let prog_txt = if en {
                    format!(
                        "Downloading & verifying… {:.0}% ({:.1} / {:.1} MB)",
                        frac * 100.0,
                        mb_done,
                        mb_total
                    )
                } else {
                    format!(
                        "正在下载并校验… {:.0}%（{:.1} / {:.1} MB）",
                        frac * 100.0,
                        mb_done,
                        mb_total
                    )
                };
                ui_kit::progress_bar(ui, frac, &prog_txt);
            }

            if let Some(err) = state.error.as_deref() {
                ui.add_space(8.0);
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    tr("更新遇到问题", "Update Error"),
                    err,
                );
            }

            if state.checking && (state.error.is_some() || !avail.can_auto_install()) {
                ui.label(tr("正在检查更新源…", "Checking sources…"));
            } else if !avail.can_auto_install() {
                ui_kit::footer(ui, |ui| {
                    do_recheck = ui_kit::compact_primary_button(ui, tr("重新检查更新源", "Check sources")).clicked();
                });
            } else if !downloading {
                ui_kit::footer(ui, |ui| {
                    if state.can_retry_later() {
                        do_retry_later = ui_kit::secondary_button(ui, tr("稍后重试", "Try later")).clicked();
                    }
                    if state.error.is_some()
                        && ui_kit::secondary_button(ui, tr("重新检查更新源", "Check sources")).clicked()
                    {
                        do_recheck = true;
                    }
                    // No implicit Enter shortcut. A keystroke meant for a cell must not install software.
                    let label = if state.error.is_some() {
                        tr("重试更新", "Retry update")
                    } else {
                        tr("立即更新", "Update now")
                    };
                    if ui_kit::compact_primary_button(ui, label).clicked() {
                        do_install = true;
                    }
                });
            } else if can_cancel_download {
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, tr("切换更新源", "Switch source")).clicked() {
                        do_switch_source = true;
                    }
                    if ui_kit::secondary_button(ui, tr("取消下载", "Cancel download")).clicked() {
                        do_cancel_download = true;
                    }
                });
            }
        });

    if let Some(idx) = save_without_missing {
        let uid = tabs::tab_uid(host, idx);
        if idx != host.io_ref().0.workspace.active_tab {
            tabs::switch_tab(host, idx);
        }
        if uid == Some(host.io_ref().0.doc_uid) {
            save::save_copy_without_missing_pictures(host);
        }
    } else if let Some(idx) = save_copy {
        let uid = tabs::tab_uid(host, idx);
        if idx != host.io_ref().0.workspace.active_tab {
            tabs::switch_tab(host, idx);
        }
        if uid == Some(host.io_ref().0.doc_uid) {
            save::save(host, true);
        }
    } else if do_save {
        save::save_all_open_tabs(host);
    } else if do_install {
        tabs::start_update_install(host, ctx);
    } else if do_restart {
        tabs::restart_for_update_now(host, ctx);
    } else if do_retry_later {
        host.io_mut().1.update_ui.retry_unreachable_source_later(std::time::Instant::now());
    } else if do_recheck {
        tabs::spawn_update_check(host, true, Some(ctx.clone()));
    } else if do_cancel_download || do_switch_source {
        let was_http_or_shared = {
            let (c, a) = host.io_mut();
            let (cancelled_peer, was_http_or_shared) = a.update_ui.cancel_download(do_switch_source);
            if cancelled_peer.is_none() && !was_http_or_shared {
                // Installation won between rendering and handling the click.
                // Do not report a cancellation or replace the result receiver.
                ctx.request_repaint();
                return;
            }
            if let Some((attempt, owner)) = cancelled_peer {
                let peer_net = if owner == Some(*c.doc_uid) {
                    c.net.as_ref()
                } else {
                    c.workspace.tabs.iter().find_map(|tab| match tab {
                        TabSlot::Parked(doc) if Some(doc.core.doc_uid) == owner => {
                            doc.core.net.as_ref()
                        }
                        _ => None,
                    })
                };
                if let Some(net) = peer_net {
                    net.cancel_peer_update(attempt);
                }
            }
            *c.status = if do_switch_source {
                tr("已取消当前下载，正在检查其他更新源…", "Download cancelled; checking sources…")
                    .into()
            } else {
                tr("已取消更新下载", "Update download cancelled").into()
            };
            was_http_or_shared
        };
        if was_http_or_shared {
            update::request_cancel_http_download();
        }
        if do_switch_source {
            tabs::spawn_update_check(host, true, Some(ctx.clone()));
        }
    }
}

#[cfg(test)]
mod close_dialog_tests {
    use super::*;
    use crate::i18n::{self, AppLang, pick};
    use crate::{SheetApp, test_env::TestEnv};

    #[test]
    fn save_changes_actions_fit_wide_and_narrow_windows() {
        let _env = TestEnv::new("save-actions-layout");
        let original_lang = i18n::current_lang();
        for lang in [AppLang::ZhCn, AppLang::EnUs] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            ctx.enable_accesskit();
            i18n::set_current_lang(lang);
            app.wb.dirty = true;
            app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
                part: "xl/media/missing.png".into(),
                ..Default::default()
            });
            let title = pick("保存更改", "Save Changes");
            let area = egui::Id::new(("dlgwin", title)).with("area");
            for (width, height) in [(760.0, 420.0), (460.0, 420.0), (260.0, 580.0)] {
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
                app.workspace.tab_close_confirm = Some(app.doc_uid);
                app.workspace.close_save_error = Some("Missing picture".into());
                let draw = |app: &mut SheetApp, events| {
                    ctx.run(
                        egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
                        |ctx| tab_close_confirm_dialog(app, ctx),
                    )
                };
                for _ in 0..5 {
                    let _ = draw(&mut app, vec![]);
                }
                let out = draw(&mut app, vec![]);
                let dialog = ctx.memory(|m| m.area_rect(area)).unwrap();
                assert!(screen.expand(1.0).contains_rect(dialog), "{lang:?} {width} {dialog:?}");
                let tree = out.platform_output.accesskit_update.unwrap();
                let labels = [
                    pick("取消", "Cancel"),
                    pick("不保存", "Don't Save"),
                    pick("不含缺失图片另存", if width < 300.0 { "Save (skip missing)" } else { "Save without missing pictures" }),
                    pick("另存为", "Save As"),
                    pick("重试", "Retry"),
                ];
                let buttons = labels.map(|label| {
                    let b = tree.nodes.iter().find_map(|(_, n)| {
                        (n.role() == egui::accesskit::Role::Button && n.label() == Some(label))
                            .then(|| n.bounds()).flatten()
                    }).unwrap_or_else(|| panic!("missing {label} at {width}"));
                    let rect = egui::Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32),
                        egui::pos2(b.x1 as f32, b.y1 as f32),
                    );
                    assert!(dialog.shrink(16.0).contains_rect(rect), "{label} {rect:?} in {dialog:?}");
                    rect
                });
                for (i, button) in buttons.iter().enumerate() {
                    assert!(buttons[..i].iter().all(|b| !b.intersects(*button)));
                }
                let one_row = buttons.iter().all(|b| (b.top() - buttons[0].top()).abs() < 1.0);
                assert_eq!(one_row, width >= 760.0, "{lang:?} {width} {buttons:?}");
                let pos = buttons[0].center();
                for pressed in [true, false] {
                    let _ = draw(&mut app, vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                        },
                    ]);
                }
                assert!(app.workspace.tab_close_confirm.is_none());
                assert!(app.wb.dirty && app.tasks.saving.is_none());
            }
        }
        i18n::set_current_lang(original_lang);
    }
}

#[cfg(test)]
mod password_tests {
    use super::*;
    use crate::{OpenMsg, SheetApp, test_env::TestEnv};
    use sheetcore::{Cell, Value, Workbook};
    use std::time::{Duration, Instant};

    #[test]
    fn picture_copy_password_prompt_keeps_placeholders_on_cancel_and_rechecks_the_source() {
        let env = TestEnv::new("picture-copy-password");
        let ctx = egui::Context::default();
        let out = env.path("guest-copy.xlsx");
        env.sc("SC_SAVE_AS", out.to_str().unwrap());
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.wb.host_has_open_password = true;
        app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            part: "xl/media/never_arrived.png".into(),
            ..Default::default()
        });
        let dirty = app.wb.dirty;
        let untouched = |app: &SheetApp| {
            assert!(app.tasks.saving.is_none() && !out.exists());
            assert!(app.wb.host_has_open_password && app.wb.encryption.is_none());
            assert_eq!(app.wb.dirty, dirty);
            assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        };

        save::save_copy_without_missing_pictures(&mut *app);
        assert!(app.dialogs.security.enc_dlg.is_some());
        let _ = ctx.run(egui::RawInput::default(), |ctx| encrypt_dialog_ui(&mut *app, ctx));
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| encrypt_dialog_ui(&mut *app, ctx));
        assert!(app.dialogs.security.enc_dlg.is_none());
        untouched(&app);

        save::save_copy_without_missing_pictures(&mut *app);
        let dlg = app.dialogs.security.enc_dlg.take().unwrap();
        app.doc.collab.media.set_conn_gen(1, true);
        finish_password_dialog(&mut *app, dlg.task, Some("fixture".into()));
        untouched(&app);
        assert!(app.tasks.next_save_encryption_override.is_none());

        app.doc.collab.media.set_conn_gen(2, false);
        save::save_copy_without_missing_pictures(&mut *app);
        let dlg = app.dialogs.security.enc_dlg.take().unwrap();
        finish_password_dialog(&mut *app, dlg.task, Some("fixture".into()));
        assert!(app.tasks.saving.is_some() && app.wb.encryption.is_none(), "{}", app.status);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.tasks.saving.is_some() {
            assert!(Instant::now() < deadline, "{}", app.status);
            app.poll_save();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sheetcore::crypto::needs_password(&out), "{}", app.status);
        assert!(app.wb.has_open_password() && app.wb.sheet(0).pictures.is_empty());
    }

    #[test]
    fn encryption_confirmation_cancel_wins_over_enter_in_the_same_frame() {
        let _env = TestEnv::new("encrypt-cancel-enter");
        for cancel in [true, false] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            let mut dlg = EncryptDialog::set(app.doc_uid);
            dlg.password = "fixture".into();
            app.dialogs.security.enc_dlg = Some(dlg);
            let dirty = app.wb.dirty;
            let draw = |app: &mut SheetApp, events| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO, egui::vec2(850.0, 600.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| encrypt_dialog_ui(app, ctx),
                )
            };
            let _ = draw(&mut app, vec![]);
            let out = draw(&mut app, vec![]);
            let hint = crate::i18n::pick("请再次输入密码", "Re-enter password");
            let pos = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == hint => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            }).expect("应显示再次输入密码的字段");
            for pressed in [true, false] {
                let _ = draw(&mut app, vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
            let _ = draw(&mut app, vec![egui::Event::Text("fixture".into())]);
            assert_eq!(app.dialogs.security.enc_dlg.as_ref().unwrap().confirm, "fixture");
            let mut events = vec![egui::Event::Key {
                key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false,
                modifiers: egui::Modifiers::NONE,
            }];
            if cancel {
                events.push(egui::Event::Key {
                    key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = draw(&mut app, events);
            assert!(app.dialogs.security.enc_dlg.is_none());
            if cancel {
                assert!(app.wb.encryption.is_none());
                assert_eq!(app.wb.dirty, dirty);
            } else {
                assert_eq!(app.wb.encryption.as_ref().unwrap().password, "fixture");
                assert!(app.wb.dirty);
            }
        }
    }

    fn drain(app: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            open::poll_open(app);
            if app.tasks.open_rx.is_none() && !app.workspace.tabs.iter().any(|tab| {
                matches!(tab, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
            }) {
                return;
            }
            assert!(Instant::now() < deadline, "{}", app.status);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn shared_path_parked_password_only_resumes_its_own_loading_tab() {
        let env = TestEnv::new("shared-path-password");
        let path = env.path("encrypted.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(17.0), formula: None });
        wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
            password: "fixture".into(), spin: 1000,
        });
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let mut app = SheetApp::new_with_context(&egui::Context::default(), Some(path.clone()));
        let owner = app.doc_uid;
        tabs::open_in_new_tab(&mut *app, PathBuf::new());
        let second = app.doc_uid;
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(91.0), formula: None });
        app.wb.dirty = true;
        drain(&mut app);
        assert!(app.dialogs.security.pw_prompt.is_none());
        assert_eq!(app.doc_uid, second);

        // Another spelling of the encrypted file must still find the parked owner.
        std::fs::create_dir_all(env.path("alias")).unwrap();
        open::open_any(&mut *app, env.path("alias").join("..").join("encrypted.xlsx"));
        drain(&mut app);
        assert_eq!(app.workspace.tabs.len(), 2);
        assert_eq!(app.doc_uid, owner);
        assert_eq!(app.dialogs.security.pw_prompt.as_ref().unwrap().0, path);

        // Switching between drawing and submitting the dialog cannot replace B.
        tabs::switch_tab(&mut *app, 1);
        finish_open_password_prompt(&mut *app, true);
        assert_eq!(app.doc_uid, second);
        assert!(app.tasks.open_rx.is_none() && app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(91.0));
        tabs::switch_tab(&mut *app, 0);
        open::poll_open(&mut *app);
        app.dialogs.security.pw_prompt.as_mut().unwrap().1 = "fixture".into();
        finish_open_password_prompt(&mut *app, true);
        drain(&mut app);
        assert_eq!(app.wb.path.as_ref(), Some(&path));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(17.0));
        assert!(app.tasks.pending_open_password.is_none());
        tabs::switch_tab(&mut *app, 1);
        assert_eq!(app.doc_uid, second);
        assert!(app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(91.0));
    }

    #[test]
    fn shared_path_password_retry_preserves_reused_tab_and_cancel_releases_path() {
        let env = TestEnv::new("shared-path-password-retry");
        let path = env.path("retry.xlsx");
        for confirm in [false, true] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            open::new_document(&mut *app);
            let owner = app.workspace.active_tab;
            let owner_uid = app.doc_uid;
            let (tx, rx) = std::sync::mpsc::channel();
            app.tasks.open_path = Some(path.clone());
            app.tasks.open_rx = Some(rx);
            tabs::open_in_new_tab(&mut *app, PathBuf::new());
            assert!(tx.send(OpenMsg::PasswordFailed(path.clone(), "retry".into())).is_ok());
            open::poll_open(&mut *app);
            assert!(app.dialogs.security.pw_prompt.is_none());
            assert_ne!(app.doc_uid, owner_uid);
            tabs::switch_tab(&mut *app, owner);
            assert_eq!(app.doc_uid, owner_uid);
            assert_eq!(app.tasks.pending_open_password.as_deref(), Some("retry"));
            assert_eq!(app.tasks.open_path.as_ref(), Some(&path));
            open::poll_open(&mut *app);
            assert_eq!(app.dialogs.security.pw_prompt.as_ref().unwrap().2, "retry");
            if confirm {
                app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
                app.wb.dirty = true;
            }
            finish_open_password_prompt(&mut *app, confirm);
            assert!(app.tasks.open_rx.is_none() && app.tasks.open_path.is_none());
            assert!(app.tasks.pending_open_password.is_none());
            assert!(app.dialogs.security.pw_prompt.is_none());
            if confirm {
                assert!(app.wb.dirty);
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(99.0));
            }
        }
    }
}

#[cfg(test)]
mod m5p2d_sync;
