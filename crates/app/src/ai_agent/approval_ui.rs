//! Approval-card details live in a single vertical viewport. The two decision
//! buttons and the risk header stay outside even in a short workbook window.
use super::*;
use crate::ai_runtime::protocol::{ApprovalDecision, ApprovalRequest};

pub(super) fn deny_reason(ui: &mut egui::Ui, draft: &mut String) {
    ui_kit::compact_text_input(
        ui,
        Some(egui::Id::new("ai_deny_reason_input")),
        draft,
        crate::i18n::pick(
            "可选：填写拒绝原因（AI 将据此调整方案继续）…",
            "Optional deny reason (AI will adapt and continue)…",
        ),
    );
}

pub(super) fn session_button(ui: &mut egui::Ui, req: &ApprovalRequest) -> Option<ApprovalDecision> {
    let rule = req.suggested_session_rule.as_ref()?;
    ui_kit::secondary_button(
        ui,
        crate::i18n::pick("本会话记住同类", "Remember for Session"),
    )
    .on_hover_text(crate::i18n::pick(
        "批准本次并在本会话内自动允许同类安全操作",
        "Approve and auto-allow similar actions in this session",
    ))
    .clicked()
    .then(|| ApprovalDecision::ApproveForSession { rule: rule.clone() })
}

pub(super) fn auto_button(ui: &mut egui::Ui) -> bool {
    let tip = crate::i18n::pick(
        "仅在本次会话切换为自动模式并立即执行常规表内操作（不改写已保存配置；高风险操作与批量覆盖 ≥50 格仍会确认，均支持一键撤销）",
        "Switch to Auto mode for this session and run standard edits (saved config unchanged; high-risk edits and ≥50-cell overwrites still ask, all undoable)",
    );
    ui.horizontal(|ui| {
        ui_kit::secondary_button(
            ui,
            crate::i18n::pick("本次会话切至自动继续", "Switch to Auto for Session"),
        )
        .on_hover_text(tip)
        .clicked()
    })
    .inner
}

impl AiState {
    pub(super) fn python_review(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        eff_out: Option<(std::path::PathBuf, bool)>,
        wb_has_path: bool,
        accent_fg: Color32,
        is_high_risk: bool,
    ) {
        let pal = crate::theme::palette();
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.add(egui::Label::new(egui::RichText::new(label).size(12.0).color(pal.text)).wrap());
        if let Some(detail) = self
            .pending_approval
            .as_ref()
            .and_then(|r| r.detail.as_deref())
            .filter(|d| !d.trim().is_empty())
        {
            ui.add(
                egui::Label::new(egui::RichText::new(detail).size(11.0).color(pal.text_weak))
                    .wrap(),
            );
        }
        let is_os_python_confirm = self
            .pending_approval
            .as_ref()
            .and_then(|r| r.detail.as_deref())
            .is_some_and(|d| d.contains("本机隔离 Python"))
            || (self.pending_approval.is_none()
                && self.cfg.code_backend
                    == crate::ai_runtime::traits::SandboxBackendKind::OsPython);
        if let Some(py) = self.pending_python.as_mut() {
            let en = crate::i18n::is_en();
            // 授权目录范围提示（仅展示友好名称，绝不展示宿主机绝对路径）
            let ro_scope = if self.sandbox_mounts.is_empty() {
                crate::i18n::pick(
                    "只读附带：无（仅访问当前工作簿）",
                    "Read-only attachments: None (active workbook only)",
                )
                .to_owned()
            } else {
                let items: Vec<String> = self
                    .sandbox_mounts
                    .iter()
                    .map(|p| folder_display_name(p))
                    .collect();
                if en {
                    format!(
                        "Read-only attachments: {} (read-only; original files cannot be modified)",
                        items.join(", ")
                    )
                } else {
                    format!("只读附带：{}（只读，严禁修改原文件）", items.join("、"))
                }
            };
            let (out_scope, out_highlight) = match &eff_out {
                Some((dir, true)) => (
                    if en {
                        format!(
                            "Export folder: {} (custom; create new files only, never overwrite or delete)",
                            folder_display_name(dir)
                        )
                    } else {
                        format!(
                            "导出目录：{}（自定义，仅新建文件，严禁覆盖或删除）",
                            folder_display_name(dir)
                        )
                    },
                    true,
                ),
                Some((_, false)) => (
                    if wb_has_path {
                        crate::i18n::pick(
                            "导出目录：工作簿同级 CELLAN_导出（首次导出自动创建，仅新建不覆盖）",
                            "Export folder: workbook sibling export folder (created on first export; create-only, no overwrite)",
                        )
                        .to_owned()
                    } else {
                        crate::i18n::pick(
                            "导出目录：默认文档 CELLAN_导出（首次导出自动创建，仅新建不覆盖）",
                            "Export folder: default Documents export folder (created on first export; create-only, no overwrite)",
                        )
                        .to_owned()
                    },
                    false,
                ),
                None => (
                    crate::i18n::pick(
                        "导出目录：未就绪（无法向磁盘新建文件）",
                        "Export folder: Not ready (cannot create files on disk)",
                    )
                    .to_owned(),
                    false,
                ),
            };
            egui::Frame::NONE
                .fill(pal.card_bg)
                .stroke(Stroke::new(1.0_f32, pal.card_border))
                .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_width((ui.available_width() - 2.0).max(60.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(
                        egui::Label::new(egui::RichText::new(ro_scope).size(11.0).color(pal.text))
                            .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(out_scope)
                                .size(11.0)
                                .color(if out_highlight || is_high_risk {
                                    accent_fg
                                } else {
                                    pal.text_weak
                                }),
                        )
                        .wrap(),
                    );
                    let isolation_boundary_txt = if is_os_python_confirm {
                        crate::i18n::pick(
                            "隔离边界：Windows AppContainer 零网络能力沙箱 + Job Object + PEP 578 审计钩子 + 宿主 IPC 边界（仅可访问隔离临时目录，AppContainer 不可用时拒绝以非受限进程运行）；成功后原子写入工作簿并支持一键撤销。",
                            "Isolation boundary: Windows AppContainer zero-network sandbox + Job Object + PEP 578 audit hook + host IPC boundary (isolated temp dir only; refuses unrestricted fallback); writes apply atomically with one-click undo.",
                        )
                    } else {
                        crate::i18n::pick(
                            "隔离边界：内置 Monty 子进程沙箱（无网络/宿主机直读与环境变量权限，仅通过宿主 IPC 访问工作簿与已授权目录）；成功后原子写入工作簿并支持一键撤销。",
                            "Isolation boundary: built-in Monty subprocess sandbox (no network, direct host file, or env-var access; accesses workbook and authorized folders only via host IPC); writes apply atomically with one-click undo.",
                        )
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(isolation_boundary_txt)
                                .size(11.0)
                                .color(pal.text_weak),
                        )
                        .wrap(),
                    );
                });

            // 可折叠等宽 Python 脚本源码预览
            let line_count = py.code.lines().count().max(1);
            let (chdr, cresp) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::click());
            if cresp.hovered() {
                ui.painter().rect_filled(chdr, 4.0, pal.hover);
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if py.code_open {
                ui_kit::caret(
                    ui,
                    egui::pos2(chdr.left() + 6.0, chdr.center().y),
                    pal.text_weak,
                );
            } else {
                ui_kit::caret_right(
                    ui,
                    egui::pos2(chdr.left() + 6.0, chdr.center().y),
                    pal.text_weak,
                );
            }
            let code_hdr = if en {
                format!(
                    "Python Script Source ({line_count} lines) · {}",
                    if py.code_open {
                        "Collapse"
                    } else {
                        "Expand to review"
                    }
                )
            } else {
                format!(
                    "Python 脚本源码（{line_count} 行）· {}",
                    if py.code_open {
                        "收起"
                    } else {
                        "展开审阅"
                    }
                )
            };
            ui.painter().text(
                egui::pos2(chdr.left() + 16.0, chdr.center().y),
                Align2::LEFT_CENTER,
                code_hdr,
                FontId::proportional(12.0),
                pal.text,
            );
            if cresp.clicked() {
                py.code_open = !py.code_open;
            }
            if py.code_open {
                egui::Frame::NONE
                    .fill(pal.grid_bg)
                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_width((ui.available_width() - 2.0).max(60.0));
                        egui::ScrollArea::horizontal()
                            .id_salt("ai_python_code_preview")
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&py.code)
                                            .font(FontId::monospace(12.0))
                                            .color(pal.text),
                                    )
                                    .selectable(true),
                                );
                            });
                    });
            }
        }
    }
}
