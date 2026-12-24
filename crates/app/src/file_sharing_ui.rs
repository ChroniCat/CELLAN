//! 修改密码与建议只读设置弹窗（OOXML `<fileSharing>` / BIFF8 `FILESHARING` 写保护配置，零 `SheetApp` 耦合）。
//!
//! 区分「打开密码（整文件加密，无密码无法查看）」与「修改密码（允许查看，保存原件需口令）」，
//! 复用 `sheetcore::file_sharing::FileSharing` 的 SHA-512 哈希（100,000 次迭代）与验证能力。

use crate::i18n::{is_en, pick};
use crate::{theme, ui_kit};
use eframe::egui;
use sheetcore::file_sharing::FileSharing;

/// Excel / OOXML 修改密码最大 UTF-16 长度上限。
const MAX_MODIFY_PASSWORD_UTF16: usize = 255;

/// 弹窗内部针对修改密码的操作选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PasswordMode {
    /// 保持现有修改密码不变（仅修改建议只读开关或设置人名称）
    Keep,
    /// 设置或更改为新的 SHA-512 修改密码
    SetOrChange,
    /// 清除修改密码
    Clear,
}

/// 弹窗向宿主发出的动作事件。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FileSharingEvent {
    None,
    Close,
    /// 应用新的 `<fileSharing>` 策略（`None` 表示同时关闭建议只读与修改密码）。
    Apply {
        doc_uid: u64,
        sharing: Option<FileSharing>,
        status_message: String,
    },
}

/// 修改密码 / 建议只读设置对话框状态。
pub(crate) struct FileSharingDialog {
    pub(crate) doc_uid: u64,
    initial: Option<FileSharing>,
    pub(crate) read_only_recommended: bool,
    pub(crate) user_name: String,
    pw_mode: PasswordMode,
    current_pw: String,
    new_pw: String,
    confirm_pw: String,
    error: String,
    focused_once: bool,
}

impl FileSharingDialog {
    pub(crate) fn new(
        doc_uid: u64,
        current: Option<&FileSharing>,
        default_user_name: &str,
    ) -> Self {
        let initial = current.cloned();
        let has_pw = initial.as_ref().is_some_and(FileSharing::has_password);
        let read_only_recommended = initial
            .as_ref()
            .is_some_and(|f| f.read_only_recommended);
        let user_name = initial
            .as_ref()
            .map(|f| f.user_name.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(default_user_name.trim())
            .to_owned();
        Self {
            doc_uid,
            initial,
            read_only_recommended,
            user_name,
            pw_mode: if has_pw {
                PasswordMode::Keep
            } else {
                PasswordMode::SetOrChange
            },
            current_pw: String::new(),
            new_pw: String::new(),
            confirm_pw: String::new(),
            error: String::new(),
            focused_once: false,
        }
    }

    #[inline]
    fn has_existing_password(&self) -> bool {
        self.initial.as_ref().is_some_and(FileSharing::has_password)
    }

    #[inline]
    fn requires_current_password(&self) -> bool {
        self.initial
            .as_ref()
            .is_some_and(FileSharing::requires_password)
    }

    fn clean_user_name(&self) -> String {
        let trimmed = self.user_name.trim();
        let max_bytes = sheetcore::sync::MAX_SHORT_TEXT;
        let mut out = String::new();
        for ch in trimmed.chars() {
            if ch.is_control() {
                continue;
            }
            if out.len() + ch.len_utf8() > max_bytes {
                break;
            }
            out.push(ch);
        }
        out
    }

    /// 校验当前表单并构造目标 `Option<FileSharing>`；若策略实质无变化返回 `Ok(None)` 表示无需写脏。
    fn validate_and_build(&self) -> Result<Option<(Option<FileSharing>, String)>, String> {
        let has_pw = self.has_existing_password();
        let user_name = self.clean_user_name();

        let wants_pw_change = match self.pw_mode {
            PasswordMode::Keep => false,
            PasswordMode::Clear => has_pw,
            PasswordMode::SetOrChange => has_pw || !self.new_pw.is_empty() || !self.confirm_pw.is_empty(),
        };

        let policy_meta_changed = match &self.initial {
            Some(prev) => {
                prev.read_only_recommended != self.read_only_recommended
                    || prev.user_name != user_name
            }
            None => self.read_only_recommended,
        };

        if !wants_pw_change && !policy_meta_changed {
            return Ok(None);
        }

        // 若原文件已有未授权的修改密码，任意变更保护策略前均须核验原口令，防止绕过写保护。
        if self.requires_current_password() {
            if self.current_pw.is_empty() {
                return Err(pick(
                    "请先输入当前的修改密码以验证权限",
                    "Enter the current modify password to verify permission",
                )
                .to_owned());
            }
            let ok = self
                .initial
                .as_ref()
                .is_some_and(|f| f.verify_password(&self.current_pw));
            if !ok {
                return Err(pick(
                    "当前修改密码不正确，请重试",
                    "Current modify password is incorrect",
                )
                .to_owned());
            }
        }

        if wants_pw_change && self.pw_mode == PasswordMode::SetOrChange {
            if self.new_pw.is_empty() {
                return Err(pick(
                    "请输入新的修改密码",
                    "Enter a new modify password",
                )
                .to_owned());
            }
            if self.new_pw != self.confirm_pw {
                return Err(pick(
                    "两次输入的修改密码不一致",
                    "Modify passwords do not match",
                )
                .to_owned());
            }
            if self.new_pw.encode_utf16().count() > MAX_MODIFY_PASSWORD_UTF16 {
                return Err(pick(
                    "修改密码最长 255 个字符",
                    "Modify passwords can have up to 255 characters",
                )
                .to_owned());
            }
        }

        let next: Option<FileSharing> = match self.pw_mode {
            PasswordMode::SetOrChange if wants_pw_change => Some(FileSharing::with_sha512_password(
                self.read_only_recommended,
                user_name,
                &self.new_pw,
            )),
            PasswordMode::Clear => {
                if self.read_only_recommended {
                    let mut fs = FileSharing::new(true, user_name, None);
                    fs.clear_password();
                    Some(fs)
                } else {
                    None
                }
            }
            PasswordMode::Keep | PasswordMode::SetOrChange => {
                if let Some(mut prev) = self.initial.clone() {
                    if prev.requires_password() {
                        let _ = prev.authorize(&self.current_pw);
                    }
                    prev.read_only_recommended = self.read_only_recommended;
                    prev.user_name = user_name;
                    if prev.has_password() || prev.read_only_recommended {
                        Some(prev)
                    } else {
                        None
                    }
                } else if self.read_only_recommended {
                    let mut fs = FileSharing::new(true, user_name, None);
                    fs.clear_password();
                    Some(fs)
                } else {
                    None
                }
            }
        };

        let same = match (&self.initial, &next) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_policy(b),
            _ => false,
        };
        if same {
            return Ok(None);
        }

        let msg = build_status_message(next.as_ref());
        Ok(Some((next, msg)))
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context) -> FileSharingEvent {
        let mut open = true;
        let mut submit = false;
        let mut cancel = false;
        let en = is_en();
        let pal = theme::palette();

        ui_kit::window(
            ctx,
            pick("修改密码与建议只读", "Modify Password & Read-Only"),
            if en { 520.0_f32 } else { 480.0_f32 },
        )
        .id_salt("file_sharing_dialog")
        .open(&mut open)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0_f32;
            let chrome_h = 176.0_f32 + if self.error.is_empty() { 0.0_f32 } else { 72.0_f32 };
            let body_max_h = (ui.ctx().screen_rect().height() - chrome_h).clamp(150.0_f32, 520.0_f32);
            let label_w = if en { 132.0_f32 } else { 88.0_f32 };

            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("file_sharing_body_scroll")
                .max_height(body_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0_f32;

                    // 1. 说明横幅：区分「打开密码」与「修改密码」
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Info,
                        pick(
                            "区别于「打开密码（整文件加密）」",
                            "Different from Open Password (Full Encryption)",
                        ),
                        pick(
                            "打开密码会加密整个文件、无密码无法打开；修改密码允许他人直接查看，但覆盖保存原文件时需要输入此口令（仍可另存为副本）。",
                            "An open password encrypts the whole file. A modify password allows viewing while requiring the password to overwrite the original file.",
                        ),
                    );

                    // 2. 当前状态卡片
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0_f32;
                        ui_kit::dialog_section_title(ui, pick("当前保护状态", "Current Status"));

                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 6.0_f32);
                            if self.has_existing_password() {
                                if self.requires_current_password() {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("已设修改密码（需验证）", "Modify Password (Locked)"),
                                        pal.warn_bg,
                                        pal.warn_border(),
                                        pal.warn_fg,
                                        false,
                                    )
                                    .show(ui);
                                } else {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("已设修改密码（已授权）", "Modify Password (Authorized)"),
                                        pal.accent_tint,
                                        pal.accent,
                                        pal.brand_ink(),
                                        false,
                                    )
                                    .show(ui);
                                }
                            } else {
                                ui_kit::StatusBadge::new(
                                    ui,
                                    pick("未设置修改密码", "No Modify Password"),
                                    pal.surface_subtle(),
                                    pal.card_border,
                                    pal.text_weak,
                                    false,
                                )
                                .show(ui);
                            }

                            if self
                                .initial
                                .as_ref()
                                .is_some_and(|f| f.read_only_recommended)
                            {
                                ui_kit::StatusBadge::new(
                                    ui,
                                    pick("建议只读已开启", "Read-Only Recommended"),
                                    pal.info_bg,
                                    pal.info_border(),
                                    pal.info_fg,
                                    false,
                                )
                                .show(ui);
                            }
                        });

                        if let Some(owner) = self
                            .initial
                            .as_ref()
                            .map(|f| f.user_name.trim())
                            .filter(|s| !s.is_empty())
                        {
                            let owner_txt = if en {
                                format!("Set by: {owner}")
                            } else {
                                format!("当前设置人：{owner}")
                            };
                            ui.label(
                                egui::RichText::new(owner_txt)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                        }
                    });

                    // 3. 只读建议与设置人卡片
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0_f32;
                        ui_kit::dialog_section_title(ui, pick("打开方式与署名", "Open Policy & Owner"));
                        if ui_kit::checkbox(
                            ui,
                            &mut self.read_only_recommended,
                            pick(
                                "打开时建议以只读方式打开（Read-Only Recommended）",
                                "Recommend opening as read-only (readOnlyRecommended)",
                            ),
                        )
                        .changed()
                        {
                            self.error.clear();
                        }
                        ui_kit::field_with_label_width(
                            ui,
                            pick("设置人名称", "Author / Owner"),
                            label_w,
                            |ui| {
                                if ui_kit::text_input(
                                    ui,
                                    &mut self.user_name,
                                    pick("可选，例如：财务部", "Optional, e.g. Finance"),
                                )
                                .changed()
                                {
                                    self.error.clear();
                                }
                            },
                        );
                    });

                    // 4. 修改密码设置卡片
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0_f32;
                        ui_kit::dialog_section_title(
                            ui,
                            pick("修改密码（写保护口令）", "Modify Password (Write Reservation)"),
                        );

                        if self.has_existing_password() {
                            if let Some(next_mode) = ui_kit::dialog_segmented_pills(
                                ui,
                                Some(self.pw_mode),
                                &[
                                    (PasswordMode::Keep, pick("保持不变", "Keep Current")),
                                    (PasswordMode::SetOrChange, pick("更改密码", "Change")),
                                    (PasswordMode::Clear, pick("清除密码", "Remove")),
                                ],
                            ) {
                                self.pw_mode = next_mode;
                                self.error.clear();
                            }
                        }

                        if self.requires_current_password() {
                            ui_kit::field_with_label_width(
                                ui,
                                pick("当前修改密码", "Current password"),
                                label_w,
                                |ui| {
                                    let resp = ui_kit::password_input(
                                        ui,
                                        "fs_current_pw",
                                        &mut self.current_pw,
                                        pick("输入原修改密码以验证", "Enter current modify password"),
                                    );
                                    if !std::mem::replace(&mut self.focused_once, true) {
                                        resp.request_focus();
                                    }
                                    if resp.changed() {
                                        self.error.clear();
                                    }
                                    if self.pw_mode != PasswordMode::SetOrChange
                                        && ui_kit::text_edit_enter_submitted(ui, &resp)
                                    {
                                        submit = true;
                                    }
                                },
                            );
                        }

                        match self.pw_mode {
                            PasswordMode::Keep => {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(pick(
                                            "将保留现有的修改密码不变。",
                                            "The existing modify password will remain unchanged.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    )
                                    .wrap(),
                                );
                            }
                            PasswordMode::Clear => {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(pick(
                                            "确认后将移除修改密码；保存后他人可直接编辑并保存该文件。",
                                            "Removes the modify password; after saving, users can overwrite the file without a password.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.warn_fg),
                                    )
                                    .wrap(),
                                );
                            }
                            PasswordMode::SetOrChange => {
                                let new_label = if self.has_existing_password() {
                                    pick("新修改密码", "New password")
                                } else {
                                    pick("修改密码", "Modify password")
                                };
                                let new_hint = if self.has_existing_password() {
                                    pick("请输入新的修改密码", "Enter new modify password")
                                } else {
                                    pick("留空表示不设修改密码", "Leave blank for no modify password")
                                };
                                ui_kit::field_with_label_width(ui, new_label, label_w, |ui| {
                                    let resp = ui_kit::password_input(
                                        ui,
                                        "fs_new_pw",
                                        &mut self.new_pw,
                                        new_hint,
                                    );
                                    if !self.requires_current_password()
                                        && !std::mem::replace(&mut self.focused_once, true)
                                    {
                                        resp.request_focus();
                                    }
                                    if resp.changed() {
                                        self.error.clear();
                                    }
                                });
                                ui_kit::field_with_label_width(
                                    ui,
                                    pick("确认密码", "Confirm password"),
                                    label_w,
                                    |ui| {
                                        let resp = ui_kit::password_input(
                                            ui,
                                            "fs_confirm_pw",
                                            &mut self.confirm_pw,
                                            pick("再次输入修改密码", "Re-enter modify password"),
                                        );
                                        if resp.changed() {
                                            self.error.clear();
                                        }
                                        if ui_kit::text_edit_enter_submitted(ui, &resp) {
                                            submit = true;
                                        }
                                    },
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(pick(
                                            "使用与 Excel 兼容的 SHA-512（100,000 次迭代）口令校验，保存工作簿后生效。",
                                            "Uses Excel-compatible SHA-512 (100,000 spins) verification; takes effect when saved.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                    });
                });

            if !self.error.is_empty() {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    pick("无法应用设置", "Cannot Apply Settings"),
                    &self.error,
                );
            }

            let ok_lbl = if self.pw_mode == PasswordMode::Clear && self.has_existing_password() {
                pick("应用更改", "Apply")
            } else {
                pick("确定", "OK")
            };
            let (ok_clicked, cancel_clicked) =
                ui_kit::footer_ok_cancel(ui, ok_lbl, true, pick("取消", "Cancel"));
            submit |= ok_clicked;
            cancel |= cancel_clicked;
        });

        if cancel || !open {
            return FileSharingEvent::Close;
        }
        if submit {
            match self.validate_and_build() {
                Ok(Some((sharing, status_message))) => {
                    return FileSharingEvent::Apply {
                        doc_uid: self.doc_uid,
                        sharing,
                        status_message,
                    };
                }
                Ok(None) => return FileSharingEvent::Close,
                Err(err) => {
                    self.error = err;
                }
            }
        }
        FileSharingEvent::None
    }
}

fn build_status_message(sharing: Option<&FileSharing>) -> String {
    let Some(fs) = sharing else {
        return pick(
            "已清除修改密码与只读建议（保存后生效）",
            "Cleared modify password and read-only recommendation (save to apply)",
        )
        .to_owned();
    };
    match (fs.has_password(), fs.read_only_recommended) {
        (true, true) => pick(
            "已设置修改密码并开启建议只读（保存后生效）",
            "Modify password and read-only recommendation set (save to apply)",
        )
        .to_owned(),
        (true, false) => pick(
            "已设置修改密码（保存后生效）",
            "Modify password set (save to apply)",
        )
        .to_owned(),
        (false, true) => pick(
            "已开启打开时建议只读（保存后生效）",
            "Read-only recommendation enabled (save to apply)",
        )
        .to_owned(),
        (false, false) => pick(
            "已清除修改密码与只读建议（保存后生效）",
            "Cleared modify password and read-only recommendation (save to apply)",
        )
        .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use eframe::egui::{Pos2, Rect, Vec2};

    fn collect_text_shapes(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(t) => {
                let rect = Rect::from_min_size(t.pos, t.galley.size());
                out.push((t.galley.text().to_owned(), rect.intersect(clip)));
            }
            egui::Shape::Vec(children) => {
                for child in children {
                    collect_text_shapes(child, clip, out);
                }
            }
            _ => {}
        }
    }

    fn render_dialog(
        ctx: &egui::Context,
        dlg: &mut FileSharingDialog,
        size: Vec2,
        events: Vec<egui::Event>,
    ) -> (FileSharingEvent, Vec<(String, Rect)>) {
        let mut ev = FileSharingEvent::None;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| {
                ev = dlg.show(ctx);
            },
        );
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_text_shapes(&cs.shape, cs.clip_rect, &mut texts);
        }
        (ev, texts)
    }

    #[test]
    fn set_read_only_recommended_without_password() {
        let mut dlg = FileSharingDialog::new(42, None, "张三");
        dlg.read_only_recommended = true;
        let (sharing, msg) = dlg.validate_and_build().unwrap().expect("should apply");
        let fs = sharing.expect("some FileSharing");
        assert!(fs.read_only_recommended);
        assert!(!fs.has_password());
        assert!(!fs.requires_password());
        assert_eq!(fs.user_name, "张三");
        assert!(fs.is_valid());
        assert!(!msg.is_empty());
    }

    #[test]
    fn set_verify_reject_wrong_and_clear_modify_password_with_xlsx_roundtrip() {
        let env = TestEnv::new("file-sharing-ui-roundtrip");

        // 1. Set SHA-512 modify password + read-only recommended.
        let mut dlg = FileSharingDialog::new(7, None, "财务主管");
        dlg.read_only_recommended = true;
        dlg.new_pw = "Audit#2026".into();
        dlg.confirm_pw = "Mismatch".into();
        assert!(dlg.validate_and_build().is_err(), "mismatched passwords must fail");

        dlg.confirm_pw = "Audit#2026".into();
        let (sharing, _) = dlg.validate_and_build().unwrap().expect("apply");
        let fs = sharing.expect("sharing set");
        assert!(fs.has_password());
        assert!(fs.is_authorized());
        assert!(fs.verify_password("Audit#2026"));
        assert!(!fs.verify_password("wrong"));

        // 2. Save to .xlsx and reopen -> policy persists and requires_password() is true.
        let path = env.path("protected_modify.xlsx");
        let mut wb = sheetcore::Workbook::new_blank();
        wb.file_sharing = Some(fs);
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

        let mut loaded = sheetcore::xlsx::load(&path).unwrap();
        let loaded_fs = loaded.file_sharing.as_ref().expect("fileSharing loaded");
        assert!(loaded_fs.read_only_recommended);
        assert_eq!(loaded_fs.user_name, "财务主管");
        assert!(loaded_fs.has_password());
        assert!(loaded_fs.requires_password());

        // 3. Dialog on locked file rejects missing or wrong current password.
        let mut locked_dlg = FileSharingDialog::new(8, loaded.file_sharing.as_ref(), "财务主管");
        locked_dlg.pw_mode = PasswordMode::Clear;
        locked_dlg.read_only_recommended = false;
        assert!(locked_dlg.validate_and_build().is_err());

        locked_dlg.current_pw = "bad-pw".into();
        assert!(locked_dlg.validate_and_build().is_err());

        // 4. Correct current password clears protection cleanly and round-trips to None.
        locked_dlg.current_pw = "Audit#2026".into();
        let (cleared, _) = locked_dlg.validate_and_build().unwrap().expect("clear apply");
        assert!(cleared.is_none());
        loaded.file_sharing = cleared;
        loaded.protection_dirty = true;

        let path2 = env.path("cleared_modify.xlsx");
        sheetcore::xlsx::save_atomic(&path2, &loaded).unwrap();
        let reloaded = sheetcore::xlsx::load(&path2).unwrap();
        assert!(reloaded.file_sharing.is_none());
    }

    #[test]
    fn headless_dialog_renders_cleanly_at_compact_and_standard_viewports() {
        let _env = TestEnv::new("file-sharing-ui-headless");
        let prev = theme::current_theme();
        for dark in [false, true] {
            let th = if dark {
                theme::AppTheme::Dark
            } else {
                theme::AppTheme::Light
            };
            theme::set_current_theme(th);
            for size in [Vec2::new(1092.0, 614.0), Vec2::new(853.0, 480.0)] {
                let ctx = egui::Context::default();
                crate::install_fonts(&ctx);
                theme::apply_app_theme(&ctx, th);
                let existing = FileSharing::with_sha512_password(true, "李四".into(), "pass123");
                let mut dlg = FileSharingDialog::new(1, Some(&existing), "李四");
                // Settle centered egui::Window auto-sizing across 3 passes.
                let _ = render_dialog(&ctx, &mut dlg, size, Vec::new());
                let _ = render_dialog(&ctx, &mut dlg, size, Vec::new());
                let (ev, texts) = render_dialog(&ctx, &mut dlg, size, Vec::new());
                assert_eq!(ev, FileSharingEvent::None);
                assert!(
                    texts
                        .iter()
                        .any(|(t, r)| (t.contains("确定") || t.contains("OK")) && r.max.y <= size.y),
                    "OK button must render within {size:?}: {texts:?}"
                );
                assert!(
                    texts
                        .iter()
                        .any(|(t, r)| (t.contains("取消") || t.contains("Cancel")) && r.max.y <= size.y),
                    "Cancel button must render within {size:?}: {texts:?}"
                );
            }
        }
        theme::set_current_theme(prev);
    }

    #[test]
    fn apply_workbook_file_sharing_undoes_clears_notice_and_restores_biff8_save() {
        let env = TestEnv::new("file-sharing-h5-undo-biff8-banner");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);

        // 准备一份真实原生 BIFF8 .xls 并装入应用工作簿
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let xls_path = env.path("ledger.xls");
        std::fs::copy(&fixture, &xls_path).unwrap();
        app.wb = sheetcore::xlsx::load(&xls_path).unwrap();
        assert!(app.wb.biff8_source.is_some());

        // 模拟打开时挂上的 file_sharing 横幅
        app.set_notice(crate::NoticeBanner {
            level: crate::NoticeLevel::Warn,
            title: "作者建议以只读方式打开".into(),
            detail: "可将改动另存为副本，保留原文件。".into(),
            actions: vec![],
            tag: Some("file_sharing"),
            target_doc_uid: Some(app.doc_uid),
        });
        assert!(
            app.doc
                .load
                .notice
                .as_ref()
                .is_some_and(|n| n.tag == Some("file_sharing"))
        );

        let ro = FileSharing::new(true, "审计".into(), None);
        app.apply_workbook_file_sharing(Some(ro.clone()), "已启用建议只读".into());
        assert_eq!(app.undo.depth().0, 1);
        assert!(app.wb.file_sharing_dirty);
        assert!(!app.wb.protection_dirty);
        assert!(sheetcore::xlsx::save_atomic(&xls_path, &app.wb).is_err());

        // 取消设置回 None：清除 file_sharing 横幅、不污染 protection_dirty、允许 .xls 原地保存
        app.apply_workbook_file_sharing(None, "已取消修改密码与建议只读".into());
        assert_eq!(app.undo.depth().0, 2);
        assert!(app.wb.file_sharing.is_none());
        assert!(app.wb.file_sharing_dirty);
        assert!(!app.wb.protection_dirty);
        assert!(
            app.doc.load.notice.is_none(),
            "策略已清除时必须同步清理 file_sharing 提示横幅"
        );
        sheetcore::xlsx::save_atomic(&xls_path, &app.wb).unwrap();

        // 撤销回到建议只读，再撤销回到无保护，再重做回到建议只读
        assert!(app.apply_undo(false));
        assert!(app.wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
        assert!(app.wb.file_sharing_dirty);
        assert!(!app.wb.protection_dirty);

        assert!(app.apply_undo(false));
        assert!(app.wb.file_sharing.is_none());
        assert!(app.wb.file_sharing_dirty);
        assert!(!app.wb.protection_dirty);
        sheetcore::xlsx::save_atomic(&xls_path, &app.wb).unwrap();

        assert!(app.apply_undo(true));
        assert!(app.wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
        assert!(app.wb.file_sharing_dirty);

        // 协作断连状态下禁止撤销 FileSharing 历史
        app.doc.collab.room_lost = true;
        assert!(!app.apply_undo(false));
        assert!(app.wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
    }

    #[test]
    fn file_sharing_dialog_closes_on_tab_switch_and_stale_doc_uid() {
        let _env = TestEnv::new("file-sharing-m8-tab-switch");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);

        // 1. 先创建第二张标签页，在标签 1 打开修改密码弹窗，再切回标签 0（经 switch_tab 触发 close_doc_bound_on_switch）
        app.new_document();
        assert_eq!(app.workspace.tabs.len(), 2);
        app.open_file_sharing_dialog();
        assert!(app.dialogs.security.file_sharing_dlg.is_some());
        let doc_b = app.doc_uid;
        app.switch_tab(0);
        assert_ne!(app.doc_uid, doc_b);
        assert!(
            app.dialogs.security.file_sharing_dlg.is_none(),
            "切换文档标签后必须立即关闭 FileSharingDialog，不得残留在其他标签上方"
        );

        // 2. 即便通过非切换路径残留了陈旧 doc_uid 的弹窗，draw_file_sharing_dialog 也必须当帧立即关闭
        app.dialogs.security.file_sharing_dlg = Some(Box::new(FileSharingDialog::new(
            app.doc_uid + 999,
            None,
            "测试",
        )));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.draw_file_sharing_dialog(ctx);
        });
        assert!(
            app.dialogs.security.file_sharing_dlg.is_none(),
            "doc_uid 不匹配时 draw_file_sharing_dialog 必须立即关闭陈旧弹窗"
        );
    }
}
