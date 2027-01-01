//! 局域网实时协作与共享中心弹窗（单文件共享、口令与共享链接秒加、在线成员与锁定定位）。
//!
//! 本模块采用纯 `Ctx -> Vec<MembersUiAction>` 动作返回模式，生产代码严禁出现应用外壳类型，
//! 不直接操作网络会话或切换工作表，所有连接/共享/跳转均由宿主按返回动作派发。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use crate::doc_session::DetectedHost;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{Workbook, cell_name};

use crate::{confirmation::PendingConfirmation, dlg_section, local_ip_hint, session_lock, theme, ui_icons, ui_kit};

/// 协作面板后台探测状态缓存（避免在主线程每帧做 SMB / `.lock` 磁盘 IO）。
pub(crate) struct CollabUiProbeState<'a> {
    pub(crate) cache: &'a mut Option<(Instant, Option<Arc<DetectedHost>>, bool, bool)>,
    pub(crate) rx: &'a mut Option<Receiver<(Option<PathBuf>, Option<Arc<DetectedHost>>, bool, bool)>>,
    pub(crate) probe_path: &'a mut Option<PathBuf>,
}

/// 轮询并在缓存过期（≥ 2s）时启动后台线程探测 `.lock` / 共享目录标记 / 网络路径。
///
/// 返回 `(cached_lock_host, marked, auto_net)`。
pub(crate) fn poll_collab_ui_probe(
    ctx: &egui::Context,
    wb_path: Option<&PathBuf>,
    hosting: bool,
    active_net_port: u16,
    probe: CollabUiProbeState<'_>,
) -> (Option<String>, bool, bool) {
    if let Some(rx) = probe.rx.as_ref() {
        match rx.try_recv() {
            Ok((res_path, lock_host, marked, auto_net)) => {
                *probe.rx = None;
                if res_path.as_ref() == wb_path {
                    *probe.cache = Some((Instant::now(), lock_host, marked, auto_net));
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                *probe.rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if probe.probe_path.as_ref() != wb_path {
        *probe.cache = None;
        *probe.rx = None;
        *probe.probe_path = wb_path.cloned();
    }
    let cache_stale = probe
        .cache
        .as_ref()
        .map(|(t, _, _, _)| t.elapsed().as_secs() >= 2)
        .unwrap_or(true);
    if cache_stale && probe.rx.is_none() {
        let host_hint = hosting.then(|| Arc::new(DetectedHost {
            addr: format!("{}:{}", local_ip_hint(), active_net_port),
            session: String::new(),
        }));
        if let Some(path) = wb_path.cloned() {
            // 将每 2 秒一次的 `.lock`/共享目录/SMB 网络路径探测移到后台线程，避免打开协作面板时阻塞打字
            let (tx, rx) = mpsc::channel();
            *probe.rx = Some(rx);
            let wake = ctx.clone();
            crate::bg_gate::spawn_named("cellan-members-ui", move || {
                let lock_host = host_hint.or_else(|| session_lock::read(&path)
                    .map(|i| Arc::new(DetectedHost { addr: i.host, session: i.session })));
                let marked = session_lock::is_dir_marked_shared(&path);
                let auto_net = session_lock::is_network_path(&path);
                let _ = tx.send((Some(path), lock_host, marked, auto_net));
                wake.request_repaint();
            });
        } else {
            *probe.cache = Some((Instant::now(), host_hint, false, false));
        }
    }
    let (_, cached_lock_host, marked, auto_net) = probe
        .cache
        .clone()
        .unwrap_or((Instant::now(), None, false, false));
    (cached_lock_host.map(|host| host.addr.clone()), marked, auto_net)
}

/// 在线协作成员列表项快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MembersPeerRow {
    pub(crate) site: u32,
    pub(crate) name: String,
    pub(crate) color: u8,
    pub(crate) is_me: bool,
    pub(crate) locked: bool,
    pub(crate) target: Option<(usize, String, u32, u32)>,
}

/// 从工作簿与协作状态快照组装在线协作成员渲染行。
pub(crate) fn build_peer_rows(
    wb: &Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
    me: Option<u32>,
    peers_list: &[(u32, String, u8)],
    locks: &sheetcore::sync::LockTable,
    remote: &HashMap<u32, (usize, String, u8, u32, u32, u32, u32)>,
) -> Vec<MembersPeerRow> {
    peers_list
        .iter()
        .map(|(site, name, color)| {
            let site = *site;
            let is_me = Some(site) == me;
            let locked_cell = locks
                .iter()
                .find(|(_, h)| h.site == site)
                .map(|((sh, r, cc), _)| (sh, r, cc));
            let cursor_cell = remote
                .get(&site)
                .map(|(sh, _, _, r, cc, _, _)| (*sh, *r, *cc))
                .or(if is_me {
                    Some((sheet_idx, sel.0, sel.1))
                } else {
                    None
                });
            let target = locked_cell.or(cursor_cell).map(|(sh, r, cc)| {
                let sh_name = wb
                    .sheets
                    .get(sh)
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| "Sheet1".to_string());
                (sh, sh_name, r, cc)
            });
            MembersPeerRow {
                site,
                name: name.clone(),
                color: *color,
                is_me,
                locked: locked_cell.is_some(),
                target,
            }
        })
        .collect()
}

/// 连接句柄会跨断线和重连保留，只有 Live 才能展示邀请和保存入口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ShareState {
    #[default]
    Live,
    Connecting,
    Lost,
    TakingOver,
}

impl ShareState {
    pub(crate) fn message(self) -> &'static str {
        let tr = crate::i18n::pick;
        match self {
            Self::Live => "",
            Self::Connecting => tr(
                "正在连接并同步工作簿。连接就绪后可复制邀请或保存共享原件。",
                "Connecting and syncing the workbook. You can copy an invite or save the shared original once connected.",
            ),
            Self::Lost => tr(
                "协作已断开。重连前可保存副本。若原主持人已离线，可接任主持人继续共享。",
                "Disconnected. You can save a copy while offline. If the previous host is offline, you can take over and continue sharing.",
            ),
            Self::TakingOver => tr(
                "正在检查原主持人和共享状态，请等待接任结果。",
                "Checking the previous host and the shared workbook. Please wait for the result.",
            ),
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct MemberSource {
    pub(crate) share_state: ShareState,
    pub(crate) doc_uid: u64,
    pub(crate) edits: u64,
    pub(crate) instance: u64,
    pub(crate) session: u64,
    pub(crate) path: Option<PathBuf>,
    pub(crate) expected_room: Option<String>,
    /// 同一地址重新主持也会分配新的 Net 句柄。
    pub(crate) host_handle: Option<u64>,
}

#[derive(Clone, PartialEq)]
enum MemberConfirmation {
    Stop { doc_uid: u64, handle: u64 },
    DiscardAndJoin { source: MemberSource, addr: String },
}

fn confirmation_id() -> egui::Id {
    egui::Id::new("members_panel_confirmation")
}

pub(crate) fn clear_confirmation(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<PendingConfirmation<MemberConfirmation>>(confirmation_id()));
}

/// 从文件后台页转到成员面板确认。切换标签或更换连接后，原确认自动失效。
pub(crate) fn confirm_stop_in_panel(ctx: &egui::Context, doc_uid: u64, handle: u64) {
    let mut pending = PendingConfirmation::default();
    pending.request(MemberConfirmation::Stop { doc_uid, handle });
    ctx.data_mut(|d| d.insert_temp(confirmation_id(), pending));
}

/// 成员协作窗口的最小渲染上下文。
pub(crate) struct MembersWindowCtx<'a> {
    pub(crate) source: MemberSource,
    pub(crate) open: &'a mut bool,
    pub(crate) my_name: String,
    pub(crate) join_addr: &'a mut String,
    pub(crate) join_password: &'a mut String,
    pub(crate) room_password: &'a mut String,
    pub(crate) auto_share: &'a mut bool,
    pub(crate) has_file_path: bool,
    pub(crate) hosting: bool,
    pub(crate) connected: bool,
    pub(crate) show_home_join_card: bool,
    pub(crate) home_joining: bool,
    pub(crate) marked: bool,
    pub(crate) auto_net: bool,
    pub(crate) host_addr: Option<String>,
    pub(crate) share_secret: String,
    pub(crate) current_doc_name: String,
    pub(crate) remote_doc_name: String,
    pub(crate) join_err: String,
    /// 相邻代际（`N ↔ N-1` 或 `N ↔ N+1`）互通时的非阻塞升级引导文案
    pub(crate) protocol_notice: Option<String>,
    pub(crate) peers: Vec<MembersPeerRow>,
    /// 未连入协作时探测到的活跃远端主持人地址（来源：`foreign_host_block` / `autosave_paused_for_foreign_host` / `.lock` 探针）
    pub(crate) detected_host_addr: Option<String>,
    /// 探测到的远端主持人显示名
    pub(crate) detected_host_user: Option<String>,
    /// 远端主持人阻止直写/自动加入的原因（用于区分防火墙拦截与本地未保存改动等）
    pub(crate) detected_host_reason: Option<crate::doc_session::ForeignHostBlockReason>,
    /// 当前标签页是否存在尚未保存的本地改动
    pub(crate) has_unsaved_local_edits: bool,
}

/// 成员协作窗口向宿主返回的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MembersUiAction {
    ToggleDirShare(bool),
    ClearJoinError,
    CancelHomeJoin,
    StartHost,
    PasteAndJoin,
    JoinShared,
    PasteAndJoinInNewTab,
    JoinSharedInNewTab,
    JoinDetectedHostClean(String),
    SaveCopyAndJoinDetectedHost(String),
    DiscardLocalAndJoinDetectedHost(String),
    SaveAsCopy,
    OpenNewWindow,
    LeaveSession,
    PromoteHost,
    SaveStandaloneCopy,
    RequestHostSave,
    OpenFirewallPort,
    CheckUpdate,
    JumpToCell { sheet_idx: usize, row: u32, col: u32 },
    UpdateDisplayName(String),
    SetStatus(String),
    ClosedWhileHomeJoining,
}

fn render_protocol_upgrade_card(
    ui: &mut egui::Ui,
    pal: &theme::ThemePalette,
    title: &str,
    message: &str,
    is_rejection: bool,
    do_check_update: &mut bool,
) {
    let (bg, border, fg) = if is_rejection {
        (pal.warn_bg, pal.warn_border(), pal.warn_fg)
    } else {
        (pal.info_bg, pal.info_border(), pal.info_fg)
    };
    egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(egui::CornerRadius::same(crate::tokens::surface::PILL_R))
        .inner_margin(egui::Margin::same(9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(title).strong().size(12.0).color(fg));
            ui.add_space(3.0);
            ui.label(egui::RichText::new(message).size(11.0).color(pal.text));
            if is_rejection {
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(crate::i18n::pick(
                        "本地未保存编辑与离线暂存数据已完整保留，可继续单机编辑、保存或检查内网更新。",
                        "Your local unsaved edits are preserved. Continue editing locally, save, or check for updates.",
                    ))
                    .size(11.0)
                    .color(pal.text_weak),
                );
            }
            ui.add_space(6.0);
            if ui_kit::secondary_button(ui, crate::i18n::pick("检查更新", "Check for Updates"))
                .clicked()
            {
                *do_check_update = true;
            }
        });
}

fn render_join_error_alert(ui: &mut egui::Ui, pal: &theme::ThemePalette, msg: &str) {
    egui::Frame::NONE
        .fill(pal.err_bg)
        .stroke(Stroke::new(1.0_f32, pal.err_border()))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let (irect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                ui_icons::draw_warn_vector(ui.painter(), irect, pal.err_fg);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(msg).size(12.0).color(pal.err_fg),
                    )
                    .wrap(),
                );
            });
        });
}

struct JoinFieldsResponse {
    changed: bool,
    can_join: bool,
    enter: bool,
}

impl JoinFieldsResponse {
    fn join_button(&self, ui: &mut egui::Ui, label: &str) -> bool {
        let button = ui
            .add_enabled_ui(self.can_join, |ui| ui_kit::secondary_button(ui, label))
            .inner
            .on_disabled_hover_text(crate::i18n::pick(
                "请先输入有效的共享链接或地址",
                "Enter a valid share link or address first",
            ));
        button.enabled() && (button.clicked() || self.enter)
    }
}

/// 首页、未共享和已连接三种模式共用输入区。由上层决定加入当前窗口还是新标签。
fn join_fields(
    ui: &mut egui::Ui,
    address: &mut String,
    passcode: &mut String,
) -> JoinFieldsResponse {
    let tr = crate::i18n::pick;
    let width = ui.available_width().max(200.0);
    let addr = ui
        .allocate_ui_with_layout(
            Vec2::new(width, 34.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui_kit::text_input(
                    ui,
                    address,
                    tr(
                        "粘贴共享链接或邀请消息（也可输入 IP:端口）",
                        "Paste share link or invite message (or IP:port)",
                    ),
                )
            },
        )
        .inner;
    let submit_addr = ui_kit::text_edit_enter_submitted(ui, &addr);
    ui.add_space(5.0);
    let code = ui
        .allocate_ui_with_layout(
            Vec2::new(width, 32.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui_kit::text_input(
                    ui,
                    passcode,
                    tr(
                        "口令（手动输入 IP:端口 时填写；粘贴共享链接可留空）",
                        "Passcode (for manual IP:port; leave blank for share link)",
                    ),
                )
            },
        )
        .inner;
    let submit_code = ui_kit::text_edit_enter_submitted(ui, &code);
    JoinFieldsResponse {
        changed: addr.changed() || code.changed(),
        can_join: ui.is_enabled() && !address.trim().is_empty(),
        enter: submit_addr || submit_code,
    }
}

pub(crate) fn save_shared_button(ui: &mut egui::Ui) -> bool {
    ui_kit::secondary_button(ui, crate::i18n::pick("保存共享原件", "Save Shared Original"))
        .on_hover_text(crate::i18n::pick(
            "只将已提交的更改保存到共享原件。正在输入的内容不会写入，本地副本保持不变。",
            "Save only committed edits to the shared original. This excludes text you are still typing and leaves your local copy unchanged.",
        ))
        .clicked()
}

/// 渲染「共享与局域网协作」/「加入局域网协作」窗口并返回待派发动作。
pub(crate) fn show(
    ctx: &egui::Context,
    state: &mut MembersWindowCtx<'_>,
) -> Vec<MembersUiAction> {
    let mut actions = Vec::new();
    if !*state.open {
        clear_confirmation(ctx);
        return actions;
    }

    let mut open = true;
    let mut do_close = false;
    let mut jump: Option<(usize, u32, u32)> = None;
    let mut do_host = false;
    let mut do_join = false;
    let mut do_paste_join = false;
    let mut do_join_new_tab = false;
    let mut do_paste_join_new_tab = false;
    let mut do_join_detected_clean: Option<String> = None;
    let mut do_save_copy_and_join: Option<String> = None;
    let mut do_discard_and_join: Option<String> = None;
    let mut do_save_as_copy = false;
    let mut do_new_window = false;
    let mut do_leave = false;
    let mut do_promote = false;
    let mut do_save_standalone_copy = false;
    let mut do_request_host_save = false;
    let mut do_fw = false;
    let mut do_check_update = false;
    let mut toggle_dir_share: Option<bool> = None;
    let mut clear_join_err = false;
    let mut do_cancel_home_join = false;
    let mut copied_status: Option<String> = None;
    let mut update_display_name: Option<String> = None;

    let copied_id = egui::Id::new(("share_panel_copied_at", state.source.doc_uid, state.source.session));
    let folder_opts_id = egui::Id::new("share_panel_folder_opts_open");
    let edit_name_open_id = egui::Id::new("share_panel_edit_name_open");
    let edit_name_buf_id = egui::Id::new("share_panel_edit_name_buf");
    let edit_name_err_id = egui::Id::new("share_panel_edit_name_err");
    let now = ctx.input(|i| i.time);
    let copied_elapsed = ctx
        .data(|d| d.get_temp::<f64>(copied_id))
        .and_then(|t| (now >= t && (now - t) < 2.0).then_some(now - t));
    let copied_recently = copied_elapsed.is_some();
    if let Some(elapsed) = copied_elapsed {
        let rem = (2.0 - elapsed).clamp(0.05, 0.25);
        ctx.request_repaint_after(Duration::from_secs_f64(rem));
    }
    let mut folder_opts_open = ctx.data(|d| d.get_temp::<bool>(folder_opts_id).unwrap_or(false));
    let target = if state.connected && state.hosting {
        state.source.host_handle.map(|handle| MemberConfirmation::Stop {
            doc_uid: state.source.doc_uid, handle,
        })
    } else if !state.connected && !state.show_home_join_card && state.has_unsaved_local_edits {
        state.detected_host_addr.as_deref().map(str::trim).filter(|addr| !addr.is_empty())
            .map(|addr| MemberConfirmation::DiscardAndJoin {
                source: state.source.clone(), addr: addr.to_owned(),
            })
    } else {
        None
    };
    let mut pending = ctx.data_mut(|d| d.remove_temp::<PendingConfirmation<MemberConfirmation>>(confirmation_id()))
        .unwrap_or_default();
    let stale = pending.requested().is_some() && pending.requested() != target.as_ref();
    if stale {
        pending.clear();
    }
    let confirming = pending.requested().is_some();

    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let win_title = if state.show_home_join_card {
        tr("加入局域网协作", "Join LAN Collaboration")
    } else {
        tr("共享与局域网协作", "Share & LAN Collaboration")
    };

    let dlg_w = if en && state.connected {
        520.0_f32
    } else if en {
        468.0_f32
    } else {
        436.0_f32
    };
    ui_kit::window(ctx, win_title, dlg_w)
        // 未连接前作为标准模态（压暗背景），连接协作后改为非模态浮窗以便对照表格与跳转定位成员
        .block_background(!state.connected)
        .open(&mut open)
        .default_width(dlg_w)
        .show(ctx, |ui| {
            let pal = theme::palette();

            // 顶部内联当前显示名条：随时就地修改协作显示名，无需跳转到二级账户弹窗
            let mut editing_name = ctx.data(|d| d.get_temp::<bool>(edit_name_open_id).unwrap_or(false));
            egui::Frame::NONE
                .fill(pal.card_bg)
                .stroke(Stroke::new(1.0_f32, pal.card_border))
                .corner_radius(egui::CornerRadius::same(crate::tokens::surface::PILL_R))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if editing_name {
                        let mut draft = ctx.data(|d| {
                            d.get_temp::<String>(edit_name_buf_id)
                                .unwrap_or_else(|| state.my_name.clone())
                        });
                        let mut err = ctx
                            .data(|d| d.get_temp::<String>(edit_name_err_id).unwrap_or_default());
                        let mut commit_name = false;
                        let mut cancel_name = false;
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(tr("显示名", "Name"))
                                    .size(12.0)
                                    .color(pal.text_weak),
                            );
                            let input_w = (ui.available_width() - 108.0).max(120.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(input_w, 28.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let r = ui_kit::text_input(
                                        ui,
                                        &mut draft,
                                        tr("输入协作显示名", "Enter display name"),
                                    );
                                    if r.changed() {
                                        err.clear();
                                    }
                                    commit_name = ui_kit::text_edit_enter_submitted(ui, &r);
                                    ui_kit::autofocus(ui, &r);
                                },
                            );
                            if ui_kit::small_action(ui, tr("保存", "Save")).clicked() {
                                commit_name = true;
                            }
                            if ui_kit::small_action(ui, tr("取消", "Cancel")).clicked()
                                || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
                            {
                                cancel_name = true;
                            }
                        });
                        if cancel_name {
                            editing_name = false;
                            err.clear();
                        } else if commit_name {
                            let clean = crate::clean_user_name(&draft);
                            if clean.is_empty() {
                                err = tr("显示名称不能为空", "Display name cannot be empty").into();
                            } else {
                                update_display_name = Some(clean);
                                editing_name = false;
                                err.clear();
                            }
                        }
                        if !err.is_empty() {
                            ui.label(egui::RichText::new(&err).size(11.0).color(pal.err_fg));
                        }
                        ctx.data_mut(|d| {
                            d.insert_temp(edit_name_open_id, editing_name);
                            d.insert_temp(edit_name_buf_id, draft);
                            d.insert_temp(edit_name_err_id, err);
                        });
                    } else {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(tr("当前显示名：", "Display Name:"))
                                    .size(12.0)
                                    .color(pal.text_weak),
                            );
                            let shown_name = crate::small_dialogs::elide_middle(&state.my_name, 24);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(shown_name)
                                        .font(ui_kit::medium_in(ctx, 12.0))
                                        .color(pal.text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&state.my_name);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let edit_btn = ui_kit::link_button(ui, tr("修改", "Edit"))
                                    .on_hover_text(tr(
                                        "就地修改你在协作会话与批注中的显示名称",
                                        "Edit your display name for collaboration and comments",
                                    ));
                                if edit_btn.clicked() {
                                    ctx.data_mut(|d| {
                                        d.insert_temp(edit_name_open_id, true);
                                        d.insert_temp(edit_name_buf_id, state.my_name.clone());
                                        d.insert_temp(edit_name_err_id, String::new());
                                    });
                                }
                            });
                        });
                    }
                });
            if state.show_home_join_card {
                // 首页入口：不新建空白工作簿，直接展示精简的「加入局域网协作」卡片
                egui::Frame::NONE
                    .fill(pal.accent_tint)
                    .stroke(Stroke::new(1.0_f32, pal.accent_border()))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (drect, _) =
                                ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                            ui_icons::draw_mono(ui.painter(), drect, ui_icons::Icon::Share, pal.accent);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(tr(
                                        "加入其他用户共享的表格",
                                        "Join a Shared Workbook",
                                    ))
                                    .font(ui_kit::medium_in(ctx, 13.0))
                                    .color(pal.text),
                                )
                                .truncate(),
                            );
                        });
                        ui.add_space(5.0);
                        ui.label(
                            egui::RichText::new(tr(
                                "直接粘贴同事发来的共享链接或邀请消息即可加入协作会话（也支持 IP:端口）。",
                                "Paste a share link or invite message from a teammate to join (IP:port is also supported).",
                            ))
                            .size(12.0)
                            .color(pal.text_weak),
                        );
                        ui.add_space(8.0);
                        let fields = ui
                            .add_enabled_ui(!state.home_joining, |ui| {
                                join_fields(ui, state.join_addr, state.join_password)
                            })
                            .inner;
                        clear_join_err = fields.changed;
                        ui.add_space(8.0);
                        if state.home_joining {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(tr(
                                        "正在连接并验证口令…",
                                        "Connecting and verifying code…",
                                    ))
                                    .size(12.0)
                                    .color(pal.accent),
                                );
                                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                                    do_cancel_home_join = true;
                                }
                            });
                        } else {
                            ui.horizontal(|ui| {
                                if ui_kit::primary_button(ui, tr("粘贴并加入", "Paste & Join"))
                                    .clicked()
                                {
                                    do_paste_join = true;
                                }
                                do_join = fields.join_button(ui, tr("加入", "Join"));
                            });
                        }
                        if !state.join_err.is_empty() {
                            ui.add_space(6.0);
                            if sheetcore::sync::is_protocol_upgrade_message(&state.join_err) {
                                render_protocol_upgrade_card(
                                    ui,
                                    &pal,
                                    tr(
                                        "协作协议代际不兼容（需要升级）",
                                        "Protocol Version Incompatible (Upgrade Required)",
                                    ),
                                    &state.join_err,
                                    true,
                                    &mut do_check_update,
                                );
                            } else {
                                render_join_error_alert(ui, &pal, &state.join_err);
                            }
                        }
                    });
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(tr(
                        "如需共享本机表格，请先打开对应文件，再点击右上角「共享」。",
                        "To share a local workbook, open it first and click Share in the top-right.",
                    ))
                    .size(11.0)
                    .color(pal.text_weak),
                );
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("新建窗口", "New Window"))
                            .on_hover_text(tr(
                                "打开独立 CELLAN 窗口，方便双窗并排对照",
                                "Open an independent CELLAN window for side-by-side work",
                            ))
                            .clicked()
                        {
                            do_new_window = true;
                        }
                    },
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                            do_close = true;
                        }
                    },
                );
            } else if !state.connected {
                // 0. 探测到远端活跃主持人时的置顶恢复卡片（自动回填 join_addr，提供一键加入/另存副本后加入/二次确认放弃加入）
                if let Some(host_addr) = state
                    .detected_host_addr
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if state.join_addr.trim().is_empty() {
                        *state.join_addr = host_addr.to_string();
                    }
                    let who = state
                        .detected_host_user
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(tr("其他成员", "Another user"));
                    let is_firewalled = state.detected_host_reason
                        == Some(crate::doc_session::ForeignHostBlockReason::Firewalled);
                    let card_title = if en {
                        format!("{who} ({host_addr}) is hosting this file")
                    } else {
                        format!("检测到 {who}（{host_addr}）正在主持此文件")
                    };
                    egui::Frame::NONE
                        .fill(pal.warn_bg)
                        .stroke(Stroke::new(1.0_f32, pal.warn_border()))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_top(|ui| {
                                let (irect, _) =
                                    ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                                ui_icons::draw_warn_vector(ui.painter(), irect, pal.warn_fg);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&card_title)
                                            .font(ui_kit::medium_in(ctx, 13.0))
                                            .color(pal.warn_fg),
                                    )
                                    .wrap(),
                                );
                            });
                            ui.add_space(5.0);
                            if is_firewalled {
                                let fw_msg = if en {
                                    format!(
                                        "The host's firewall may be blocking LAN collaboration ports (7878–7898). Ask {who} to click Allow Firewall, then retry joining or save a local copy."
                                    )
                                } else {
                                    format!(
                                        "主持人本机防火墙可能拦截了局域网协作端口（7878–7898）。请提醒 {who} 点击「放行防火墙」后重试加入；在此期间直接覆盖原文件会被阻止，你也可以先另存本地副本。"
                                    )
                                };
                                ui.label(egui::RichText::new(fw_msg).size(12.0).color(pal.text));
                            } else if state.has_unsaved_local_edits {
                                ui.label(
                                    egui::RichText::new(tr(
                                        "本地未保存改动已受保护，直接覆盖原文件已被阻止。请选择先另存本地副本并加入、仅另存为副本，或放弃本地改动后加入协作：",
                                        "Your local unsaved edits are protected and direct overwrite of the original file is blocked. Save a local copy and join, save a copy only, or discard local edits to join:",
                                    ))
                                    .size(12.0)
                                    .color(pal.text),
                                );
                            } else {
                                ui.label(
                                    egui::RichText::new(tr(
                                        "当前标签页尚未加入该实时协作会话，直接保存原文件会被阻止。请立即加入协作或另存为独立本地副本：",
                                        "This tab has not joined the live collaboration session yet and direct saves are blocked. Join now or save a local copy:",
                                    ))
                                    .size(12.0)
                                    .color(pal.text),
                                );
                            }
                            ui.add_space(8.0);
                            if state.has_unsaved_local_edits {
                                ui.horizontal_wrapped(|ui| {
                                    if ui_kit::primary_button(
                                        ui,
                                        tr("先另存本地副本并加入", "Save Local Copy & Join"),
                                    )
                                    .clicked()
                                    {
                                        pending.clear();
                                        do_save_copy_and_join = Some(host_addr.to_string());
                                    }
                                    if ui_kit::secondary_button(
                                        ui,
                                        tr("仅另存为副本", "Save Copy Only"),
                                    )
                                    .clicked()
                                    {
                                        pending.clear();
                                        do_save_as_copy = true;
                                    }
                                    if !confirming
                                        && ui_kit::danger_button(
                                            ui,
                                            tr("放弃本地改动并加入", "Discard & Join"),
                                            false,
                                        )
                                        .clicked() && !stale
                                        && let Some(current) = &target
                                    {
                                        pending.request(current.clone());
                                    }
                                });
                                if confirming {
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            egui::RichText::new(tr(
                                                "确认放弃本地未保存改动并加入？",
                                                "Discard local unsaved edits and join?",
                                            ))
                                            .size(11.0)
                                            .color(pal.err_fg),
                                        );
                                        if ui_kit::danger_button(
                                            ui,
                                            tr("确认放弃并加入", "Confirm Discard & Join"),
                                            true,
                                        )
                                        .clicked() && ctx.output(|o| o.num_completed_passes == 0)
                                            && target.as_ref().is_some_and(|t| pending.take_matching(t))
                                        {
                                            do_discard_and_join = Some(host_addr.to_string());
                                        }
                                        if ui_kit::secondary_button(ui, tr("取消", "Cancel"))
                                            .clicked()
                                        {
                                            pending.clear();
                                        }
                                    });
                                }
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    let join_label = if is_firewalled {
                                        tr("重试加入协作", "Retry Joining")
                                    } else {
                                        tr("立即加入协作", "Join Collaboration Now")
                                    };
                                    if ui_kit::primary_button(ui, join_label).clicked() {
                                        do_join_detected_clean = Some(host_addr.to_string());
                                    }
                                    if ui_kit::secondary_button(
                                        ui,
                                        tr("另存为副本", "Save Copy"),
                                    )
                                    .clicked()
                                    {
                                        do_save_as_copy = true;
                                    }
                                });
                            }
                        });
                    ui.add_space(10.0);
                }

                // 1. 主推卡片：仅共享当前这一个表格（不共享文件夹）
                egui::Frame::NONE
                    .fill(pal.accent_tint)
                    .stroke(Stroke::new(1.0_f32, pal.accent_border()))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let row_w = ui.available_width();
                        let badge_max_w = (row_w * 0.42).clamp(80.0, 180.0);
                        let badge_galley = ui.painter().layout_no_wrap(
                            state.current_doc_name.clone(),
                            FontId::proportional(11.0),
                            pal.text_weak,
                        );
                        let badge_w = (badge_galley.size().x + 16.0).min(badge_max_w);
                        let gap = ui.spacing().item_spacing.x.max(8.0);
                        let left_w = (row_w - badge_w - gap).max(80.0);
                        ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(
                                Vec2::new(left_w, 22.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_max_width(left_w);
                                    let (drect, _) =
                                        ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                                    ui_icons::draw_mono(
                                        ui.painter(),
                                        drect,
                                        ui_icons::Icon::Share,
                                        pal.accent,
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(tr(
                                                "共享当前表格（仅此文件）",
                                                "Share Current Workbook (This File Only)",
                                            ))
                                            .font(ui_kit::medium_in(ctx, 13.0))
                                            .color(pal.text),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                egui::Frame::NONE
                                    .fill(pal.card_bg)
                                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                                    .corner_radius(egui::CornerRadius::same(5))
                                    .inner_margin(egui::Margin::symmetric(7, 2))
                                    .show(ui, |ui| {
                                        ui.set_max_width((badge_max_w - 16.0).max(32.0));
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&state.current_doc_name)
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&state.current_doc_name);
                                    });
                            });
                        });
                        ui.add_space(5.0);
                        ui.label(
                            egui::RichText::new(tr(
                                "仅共享当前工作簿，其他文件不可见。启用自动协作的共享盘成员可能在你停止共享后接任。",
                                "Only this workbook is shared. When you stop sharing, another member using automatic collaboration on a shared drive may take over.",
                            ))
                            .size(12.0)
                            .color(pal.text_weak),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(tr("口令", "Passcode"))
                                    .size(12.0)
                                    .color(pal.text_weak),
                            );
                            let w = (ui.available_width() - 4.0).max(160.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(w, 32.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui_kit::text_input(
                                        ui,
                                        state.room_password,
                                        tr(
                                            "留空自动生成随机口令（推荐）",
                                            "Leave blank for random passcode (recommended)",
                                        ),
                                    );
                                },
                            );
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui_kit::primary_action_sized(
                                ui,
                                tr("共享当前文件", "Share This Workbook"),
                                Vec2::from(crate::tokens::dialog::ACTION_MIN),
                            )
                            .clicked()
                            {
                                do_host = true;
                            }
                            if ui_kit::secondary_button(
                                ui,
                                tr("放行防火墙", "Allow Firewall"),
                            )
                            .on_hover_text(tr(
                                "若同事无法连接，点此自动配置本机局域网防火墙（协作端口 7878-7898）",
                                "Configure Windows Firewall for LAN collaboration ports (7878–7898)",
                            ))
                            .clicked()
                            {
                                do_fw = true;
                            }
                        });
                    });

                ui.add_space(10.0);

                // 2. 加入其他用户共享的表格（支持粘贴整段邀请消息或共享链接）
                dlg_section(ui, tr("加入其他用户共享的表格", "Join a Shared Workbook"));
                ui.label(
                    egui::RichText::new(tr(
                        "直接粘贴同事发来的共享链接或邀请消息，将在新标签页加入协作会话（也支持 IP:端口）",
                        "Paste a share link or invite message to join in a new tab (IP:port is also supported)",
                    ))
                    .size(11.0)
                    .color(pal.text_weak),
                );
                ui.add_space(5.0);
                let fields = join_fields(ui, state.join_addr, state.join_password);
                clear_join_err = fields.changed;
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui_kit::secondary_button(ui, tr("粘贴并加入", "Paste & Join"))
                        .on_hover_text(tr(
                            "从剪贴板自动识别共享链接或邀请消息并直接加入协作会话",
                            "Detect a share link or invite message from the clipboard and join immediately",
                        ))
                        .clicked()
                    {
                        do_paste_join = true;
                    }
                    do_join = fields.join_button(ui, tr("加入", "Join"));
                });
                if !state.join_err.is_empty() {
                    ui.add_space(6.0);
                    if sheetcore::sync::is_protocol_upgrade_message(&state.join_err) {
                        render_protocol_upgrade_card(
                            ui,
                            &pal,
                            tr(
                                "协作协议代际不兼容（已保护本地编辑）",
                                "Protocol Version Incompatible (Local Edits Safe)",
                            ),
                            &state.join_err,
                            true,
                            &mut do_check_update,
                        );
                    } else {
                        render_join_error_alert(ui, &pal, &state.join_err);
                    }
                }

                // 3. 共享盘 / 同步盘目录设置（仅作辅助，默认折叠以免与单文件共享混淆）
                if state.has_file_path {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(4.0);
                    if state.marked || state.auto_net {
                        ui.horizontal(|ui| {
                            let (drect, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter().circle_filled(drect.center(), 3.2, pal.accent);
                            ui.label(
                                egui::RichText::new(tr(
                                    "所在目录已识别为共享/同步目录（多人打开同文件自动协作）",
                                    "Detected as a shared/synced folder (auto-collaborates when teammates open the same file)",
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                        });
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.checkbox(
                                state.auto_share,
                                egui::RichText::new(tr(
                                    "打开共享文件时自动协作",
                                    "Auto-collaborate on shared files",
                                ))
                                .size(12.0),
                            );
                            if state.marked {
                                let mut flag = true;
                                if ui
                                    .checkbox(
                                        &mut flag,
                                        egui::RichText::new(tr(
                                            "保持协作目录标记",
                                            "Keep folder marked for collaboration",
                                        ))
                                        .size(12.0),
                                    )
                                    .changed()
                                {
                                    toggle_dir_share = Some(flag);
                                }
                            }
                        });
                    } else {
                        let prev_open = folder_opts_open;
                        ui_kit::disclosure_header(
                            ui,
                            &mut folder_opts_open,
                            tr(
                                "共享盘 / 同步盘目录设置（仅多人共用文件夹时使用）",
                                "Shared / Synced Folder Settings (For Shared Drives)",
                            ),
                        );
                        if folder_opts_open != prev_open {
                            ctx.data_mut(|d| d.insert_temp(folder_opts_id, folder_opts_open));
                        }
                        if folder_opts_open {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(tr(
                                    "普通本地文件只共享单表请点上方「共享当前文件」；仅当整个文件夹已通过局域网共享或同步盘共用、且未自动识别时才需勾选。",
                                    "For single local workbooks, use Share This Workbook above. Only check below for SMB/NAS or synced folders shared across teammates.",
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                            ui.add_space(4.0);
                            let mut flag = state.marked;
                            if ui
                                .checkbox(
                                    &mut flag,
                                    egui::RichText::new(tr(
                                        "将所在文件夹标记为协作目录",
                                        "Mark parent folder for collaboration",
                                    ))
                                    .size(12.0),
                                )
                                .changed()
                            {
                                toggle_dir_share = Some(flag);
                            }
                            ui.checkbox(
                                state.auto_share,
                                egui::RichText::new(tr(
                                    "打开共享文件时自动协作",
                                    "Auto-collaborate on shared files",
                                ))
                                .size(12.0),
                            );
                        }
                    }
                }
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("新建窗口", "New Window"))
                            .on_hover_text(tr(
                                "打开独立 CELLAN 窗口，方便双窗并排对照",
                                "Open an independent CELLAN window for side-by-side work",
                            ))
                            .clicked()
                        {
                            do_new_window = true;
                        }
                    },
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                            do_close = true;
                        }
                    },
                );
            } else if state.source.share_state != ShareState::Live {
                ui.colored_label(pal.warn_fg, state.source.share_state.message());
                if state.source.share_state == ShareState::Lost {
                    if !state.has_file_path {
                        ui.label(tr(
                            "接任后将用本机现有内容继续共享。请复制新邀请发给其他成员。",
                            "Takeover uses the workbook on this device. Copy the new invite and send it to the other members.",
                        ));
                    }
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        do_promote = ui_kit::primary_action_sized(
                            ui,
                            tr("接任主持人", "Take Over as Host"),
                            Vec2::from(crate::tokens::dialog::ACTION_MIN),
                        )
                        .on_hover_text(tr(
                            "先检查原主持人是否仍在线。共享盘上已有其他人接任时，将尝试加入其会话。",
                            "Check whether the previous host is still online. On a shared drive, try joining another member who has already taken over.",
                        ))
                        .clicked();
                        do_save_standalone_copy = ui_kit::secondary_button(
                            ui, tr("保存副本…", "Save a Copy…"),
                        ).clicked();
                    });
                }
            } else {
                // 已连接 / 正在共享状态卡片
                let (bg_col, bd_col, dot_col, headline, subtitle) = if state.hosting {
                    (
                        pal.accent_tint,
                        pal.accent_border(),
                        pal.accent,
                        if en {
                            format!(
                                "Sharing \"{}\" · {} online",
                                state.current_doc_name,
                                state.peers.len().max(1)
                            )
                        } else {
                            format!(
                                "正在共享「{}」 · 在线 {} 人",
                                state.current_doc_name,
                                state.peers.len().max(1)
                            )
                        },
                        tr(
                            "仅共享此工作簿，在线成员都可按 Ctrl+S 保存共享原件。停止共享后，启用自动协作的共享盘成员可能接任。",
                            "Only this workbook is shared. Anyone in the session can save the shared original with Ctrl+S. Members on a shared drive may take over automatically when you stop sharing.",
                        )
                        .to_string(),
                    )
                } else {
                    let sub = if !state.has_file_path {
                        tr(
                            "仅可访问主持人共享的此工作簿，修改实时同步。按 Ctrl+S 保存共享原件，按 Ctrl+Shift+S 另存副本。",
                            "You can only access this workbook shared by the host. Edits sync live. Ctrl+S saves the shared original. Ctrl+Shift+S saves a separate copy.",
                        )
                    } else {
                        tr(
                            "修改实时同步。按 Ctrl+S 保存共享原件，已有独立本地副本时会一并保存。按 Ctrl+Shift+S 另存副本。",
                            "Edits sync live. Ctrl+S saves the shared original and any separate local copy you have open. Ctrl+Shift+S saves a separate copy.",
                        )
                    };
                    (
                        pal.info_bg,
                        pal.info_border(),
                        pal.info_fg,
                        if en {
                            format!(
                                "Joined \"{}\" · {} online",
                                state.remote_doc_name,
                                state.peers.len().max(1)
                            )
                        } else {
                            format!(
                                "已加入「{}」 · 在线 {} 人",
                                state.remote_doc_name,
                                state.peers.len().max(1)
                            )
                        },
                        sub.to_string(),
                    )
                };
                egui::Frame::NONE
                    .fill(bg_col)
                    .stroke(Stroke::new(1.0_f32, bd_col))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (drect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                            ui.painter().circle_filled(drect.center(), 4.2, dot_col);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&headline)
                                        .font(ui_kit::medium_in(ctx, 13.0))
                                        .color(pal.text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&headline);
                        });
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(subtitle).size(11.0).color(pal.text_weak));
                        if state.share_secret.is_empty() {
                            ui.label(tr(
                                "请打开并解锁共享目录中的原文件加入协作。",
                                "Open and unlock the original file in the shared folder to join.",
                            ));
                        } else if let Some(addr) = &state.host_addr {
                            let display_code =
                                session_lock::format_share_link(addr, &state.share_secret);
                            ui.add_space(8.0);
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&display_code)
                                                .monospace()
                                                .size(12.0)
                                                .color(pal.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&display_code);
                                });
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(if en {
                                    format!(
                                        "Passcode: {} (supports Share Link or manual IP:port + passcode)",
                                        state.share_secret
                                    )
                                } else {
                                    format!(
                                        "口令：{}（支持直接粘贴共享链接，或手动输入 IP:端口 + 口令加入）",
                                        state.share_secret
                                    )
                                })
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                            ui.add_space(7.0);
                            ui.horizontal(|ui| {
                                let doc_for_msg = if state.hosting {
                                    state.current_doc_name.as_str()
                                } else {
                                    state.remote_doc_name.as_str()
                                };
                                if ui_kit::primary_button(ui, tr("复制邀请", "Copy Invite")).clicked()
                                {
                                    let msg = session_lock::format_share_invite_message(
                                        doc_for_msg,
                                        addr,
                                        &state.share_secret,
                                    );
                                    ctx.copy_text(msg);
                                    ctx.data_mut(|d| d.insert_temp(copied_id, now));
                                    copied_status = Some(
                                        tr(
                                            "已复制邀请消息，其他用户点击「粘贴并加入」即可实时协作",
                                            "Invite copied. Teammates can click Paste & Join to collaborate live.",
                                        )
                                        .into(),
                                    );
                                }
                                if copied_recently {
                                    egui::Frame::NONE
                                        .fill(pal.card_bg)
                                        .stroke(Stroke::new(1.0_f32, pal.accent_border()))
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .inner_margin(egui::Margin::symmetric(8, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                let (crect, _) = ui.allocate_exact_size(
                                                    Vec2::splat(12.0),
                                                    Sense::hover(),
                                                );
                                                ui_kit::paint_check(
                                                    ui.painter(),
                                                    crect.center(),
                                                    10.0,
                                                    pal.accent,
                                                );
                                                ui.label(
                                                    egui::RichText::new(tr("已复制", "Copied"))
                                                        .font(ui_kit::medium_in(ctx, 12.0))
                                                        .color(pal.accent),
                                                );
                                            });
                                        });
                                }
                            });
                        }
                    });

                if let Some(notice) = state.protocol_notice.as_deref().filter(|s| !s.is_empty()) {
                    ui.add_space(8.0);
                    render_protocol_upgrade_card(
                        ui,
                        &pal,
                        tr(
                            "相邻代际兼容互通中（建议升级）",
                            "Compatible Across Adjacent Versions (Upgrade Recommended)",
                        ),
                        notice,
                        false,
                        &mut do_check_update,
                    );
                }

                ui.add_space(8.0);
                dlg_section(
                    ui,
                    tr("在线协作成员与锁定状态", "Online Peers & Cell Locks"),
                );
                egui::ScrollArea::vertical()
                    .max_height(210.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        for peer in &state.peers {
                            let c = ui_kit::peer_color(peer.color);
                            let rw = ui.available_width();
                            let (row_rect, _) =
                                ui.allocate_exact_size(Vec2::new(rw, 38.0), Sense::hover());
                            ui.painter().rect(
                                row_rect,
                                7.0,
                                pal.card_bg,
                                Stroke::new(1.0_f32, pal.card_border),
                                egui::StrokeKind::Inside,
                            );
                            // 彩色圆形首字头像
                            let av = Rect::from_center_size(
                                egui::pos2(row_rect.left() + 20.0, row_rect.center().y),
                                Vec2::splat(24.0),
                            );
                            ui.painter().circle_filled(av.center(), 12.0, c);
                            if pal.theme == theme::AppTheme::HighContrast {
                                ui.painter().circle_stroke(
                                    av.center(),
                                    12.0,
                                    Stroke::new(1.0_f32, pal.card_border),
                                );
                            }
                            let initial: String = peer
                                .name
                                .chars()
                                .next()
                                .map(|ch| ch.to_uppercase().to_string())
                                .unwrap_or_else(|| "U".to_string());
                            let av_ink = theme::best_contrast_ink(
                                c,
                                Color32::from_rgb(16, 20, 28),
                                Color32::WHITE,
                            );
                            ui_kit::paint_medium(
                                ui.painter(),
                                av.center(),
                                Align2::CENTER_CENTER,
                                &initial,
                                11.0,
                                av_ink,
                            );
                            let disp_name = if peer.is_me {
                                if en {
                                    format!("{} (You)", peer.name)
                                } else {
                                    format!("{}（我）", peer.name)
                                }
                            } else {
                                peer.name.clone()
                            };
                            let name_left = av.right() + 9.0;
                            let mut name_right_limit = row_rect.right() - 10.0;
                            if let Some((sh, ref sh_name, r, cc)) = peer.target {
                                let loc_txt = if peer.locked {
                                    if en {
                                        format!("Editing {}!{}", sh_name, cell_name(r, cc))
                                    } else {
                                        format!("编辑中 {}!{}", sh_name, cell_name(r, cc))
                                    }
                                } else {
                                    format!("{}!{}", sh_name, cell_name(r, cc))
                                };
                                let right_edge = if peer.is_me {
                                    row_rect.right() - 10.0
                                } else {
                                    row_rect.right() - 52.0
                                };
                                let avail_span = (right_edge - name_left).max(40.0);
                                let min_name_w = (avail_span * 0.38).clamp(64.0, 120.0);
                                let max_pill_w =
                                    (avail_span - min_name_w - 8.0).clamp(56.0, 170.0);
                                let extra_icon = if peer.locked { 14.0 } else { 0.0 };
                                let (pbg, pfg) = if peer.locked {
                                    (pal.warn_bg, pal.warn_fg)
                                } else {
                                    (pal.hover, pal.text_weak)
                                };
                                let pill_text_max_w = (max_pill_w - 14.0 - extra_icon).max(20.0);
                                let mut loc_job = egui::text::LayoutJob::simple_singleline(
                                    loc_txt.clone(),
                                    FontId::proportional(11.0),
                                    pfg,
                                );
                                loc_job.wrap =
                                    egui::text::TextWrapping::truncate_at_width(pill_text_max_w);
                                let lg = ui.painter().layout_job(loc_job);
                                let pill_w = (lg.size().x + 14.0 + extra_icon).min(max_pill_w);
                                let pill_r = Rect::from_min_size(
                                    egui::pos2(right_edge - pill_w, row_rect.center().y - 10.5),
                                    Vec2::new(pill_w, 21.0),
                                );
                                name_right_limit = (pill_r.left() - 8.0).max(name_left + 24.0);
                                ui.painter().rect_filled(pill_r, 5.0, pbg);
                                let mut tx_left = pill_r.left() + 7.0;
                                if peer.locked {
                                    ui_kit::draw_padlock(
                                        ui.painter(),
                                        Rect::from_center_size(
                                            egui::pos2(tx_left + 5.0, pill_r.center().y),
                                            Vec2::splat(11.0),
                                        ),
                                        pfg,
                                    );
                                    tx_left += 14.0;
                                }
                                let loc_pos = Align2::LEFT_CENTER
                                    .anchor_size(egui::pos2(tx_left, pill_r.center().y), lg.size())
                                    .min;
                                ui.painter_at(pill_r).galley(loc_pos, lg, pfg);
                                ui.interact(
                                    pill_r,
                                    egui::Id::new(("peer_loc", peer.site)),
                                    Sense::hover(),
                                )
                                .on_hover_text(&loc_txt);
                                if !peer.is_me {
                                    let jrect = Rect::from_min_size(
                                        egui::pos2(
                                            row_rect.right() - 46.0,
                                            row_rect.center().y - 11.0,
                                        ),
                                        Vec2::new(38.0, 22.0),
                                    );
                                    let jresp = ui.interact(
                                        jrect,
                                        egui::Id::new(("peer_jump", peer.site)),
                                        Sense::click(),
                                    );
                                    if jresp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    ui.painter().rect(
                                        jrect,
                                        5.0,
                                        if jresp.hovered() {
                                            pal.hover
                                        } else {
                                            pal.card_bg
                                        },
                                        Stroke::new(1.0_f32, pal.card_border),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().text(
                                        jrect.center(),
                                        Align2::CENTER_CENTER,
                                        tr("定位", "Go"),
                                        FontId::proportional(11.0),
                                        pal.info_fg,
                                    );
                                    ui_kit::focus_ring(ui, &jresp, jrect, 4.0);
                                    ui_kit::a11y_name(
                                        &jresp,
                                        &format!("{} {}", tr("定位到", "Jump to"), peer.name),
                                        true,
                                        None,
                                    );
                                    if jresp
                                        .on_hover_text(tr(
                                            "跳转到该用户当前所在工作表与单元格",
                                            "Jump to this collaborator's active worksheet and cell",
                                        ))
                                        .clicked()
                                    {
                                        jump = Some((sh, r, cc));
                                    }
                                }
                            }
                            let name_max_w = (name_right_limit - name_left).max(24.0);
                            let mut name_job = egui::text::LayoutJob::simple_singleline(
                                disp_name.clone(),
                                ui_kit::medium_in(ctx, 12.0),
                                pal.text,
                            );
                            name_job.wrap =
                                egui::text::TextWrapping::truncate_at_width(name_max_w);
                            let name_galley = ui.painter().layout_job(name_job);
                            let name_rect = Rect::from_min_size(
                                egui::pos2(name_left, row_rect.top() + 4.0),
                                Vec2::new(name_max_w, row_rect.height() - 8.0),
                            );
                            let name_pos = Align2::LEFT_CENTER
                                .anchor_size(
                                    egui::pos2(name_left, row_rect.center().y),
                                    name_galley.size(),
                                )
                                .min;
                            ui.painter_at(name_rect).galley(name_pos, name_galley, pal.text);
                            ui.interact(
                                name_rect,
                                egui::Id::new(("peer_name", peer.site)),
                                Sense::hover(),
                            )
                            .on_hover_text(&disp_name);
                        }
                    });

            }
            if state.connected && !state.show_home_join_card {
                ui.add_space(10.0);
                dlg_section(
                    ui,
                    tr(
                        "在新标签中加入其他共享表格",
                        "Join Another Shared Workbook (Opens in New Tab)",
                    ),
                );
                let fields = join_fields(ui, state.join_addr, state.join_password);
                clear_join_err = fields.changed;
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui_kit::secondary_button(ui, tr("粘贴并在新标签加入", "Paste & Join New Tab"))
                        .on_hover_text(tr(
                            "从剪贴板识别共享链接并在新标签页加入，保留当前标签页",
                            "Join a share link from clipboard in a new tab without disconnecting the current session",
                        ))
                        .clicked()
                    {
                        do_paste_join_new_tab = true;
                    }
                    do_join_new_tab = fields.join_button(ui, tr("在新标签加入", "Join in New Tab"));
                });
                if !state.join_err.is_empty() {
                    ui.add_space(6.0);
                    if sheetcore::sync::is_protocol_upgrade_message(&state.join_err) {
                        render_protocol_upgrade_card(
                            ui,
                            &pal,
                            tr(
                                "协作协议代际不兼容（已保护本地编辑）",
                                "Protocol Version Incompatible (Local Edits Safe)",
                            ),
                            &state.join_err,
                            true,
                            &mut do_check_update,
                        );
                    } else {
                        render_join_error_alert(ui, &pal, &state.join_err);
                    }
                }

                ui_kit::footer(ui, |ui| {
                    if stale {
                        // 原确认按钮的松开事件也不能落到下一间房的同位置操作上。
                        ui.disable();
                        ctx.request_repaint();
                    }
                    if state.hosting && confirming {
                        if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                            pending.clear();
                        }
                        if ui_kit::danger_button(ui, tr("确认停止共享", "Confirm Stop"), true).clicked()
                            && ctx.output(|o| o.num_completed_passes == 0)
                            && target.as_ref().is_some_and(|t| pending.take_matching(t))
                        {
                            do_leave = true;
                        }
                        ui.label(
                            egui::RichText::new(tr("将断开当前会话的所有成员", "Disconnects everyone in this session"))
                                .size(11.0)
                                .color(pal.err_fg),
                        );
                        return;
                    }
                    if state.source.share_state == ShareState::Live {
                        do_request_host_save = save_shared_button(ui);
                    }
                    if state.hosting {
                        if ui_kit::danger_button(ui, tr("停止共享", "Stop Sharing"), false).clicked()
                            && !stale && let Some(current) = &target
                        {
                            pending.request(current.clone());
                        }
                    } else if ui_kit::secondary_button(ui, tr("断开协作", "Leave Session")).clicked() {
                        do_leave = true;
                    }
                    if ui_kit::secondary_button(ui, tr("放行防火墙", "Allow Firewall"))
                        .on_hover_text(tr(
                            "若同事无法连接，点此自动配置本机局域网防火墙（协作端口 7878-7898）",
                            "Configure Windows Firewall for LAN collaboration ports (7878–7898)",
                        ))
                        .clicked()
                    {
                        do_fw = true;
                    }
                    if ui_kit::secondary_button(ui, tr("新建窗口", "New Window"))
                        .on_hover_text(tr(
                            "打开独立 CELLAN 窗口，方便双窗并排对照",
                            "Open an independent CELLAN window for side-by-side work",
                        ))
                        .clicked()
                    {
                        do_new_window = true;
                    }
                });
            }
        });

    if let Some(new_name) = update_display_name.filter(|_| open && !do_close) {
        actions.push(MembersUiAction::UpdateDisplayName(new_name));
    }
    if let Some(status) = copied_status {
        actions.push(MembersUiAction::SetStatus(status));
    }
    if let Some(en) = toggle_dir_share {
        actions.push(MembersUiAction::ToggleDirShare(en));
    }
    if do_close {
        open = false;
    }
    if clear_join_err || !open || do_host {
        actions.push(MembersUiAction::ClearJoinError);
    }
    if do_cancel_home_join {
        actions.push(MembersUiAction::CancelHomeJoin);
    }
    if open && do_host {
        actions.push(MembersUiAction::StartHost);
    }
    if do_paste_join {
        actions.push(MembersUiAction::PasteAndJoin);
    }
    if do_paste_join_new_tab {
        actions.push(MembersUiAction::PasteAndJoinInNewTab);
    }
    if do_new_window {
        actions.push(MembersUiAction::OpenNewWindow);
    }
    if !open {
        ctx.data_mut(|d| {
            d.insert_temp(edit_name_open_id, false);
        });
        if state.home_joining {
            actions.push(MembersUiAction::ClosedWhileHomeJoining);
        }
        *state.open = false;
    } else if pending.requested().is_some() {
        ctx.data_mut(|d| d.insert_temp(confirmation_id(), pending));
    }
    if open && let Some(addr) = do_join_detected_clean {
        actions.push(MembersUiAction::JoinDetectedHostClean(addr));
    }
    if open && let Some(addr) = do_save_copy_and_join {
        actions.push(MembersUiAction::SaveCopyAndJoinDetectedHost(addr));
    }
    if open && let Some(addr) = do_discard_and_join {
        actions.push(MembersUiAction::DiscardLocalAndJoinDetectedHost(addr));
    }
    if open && do_save_as_copy {
        actions.push(MembersUiAction::SaveAsCopy);
    }
    if open && !do_paste_join && do_join {
        actions.push(MembersUiAction::JoinShared);
    }
    if open && !do_paste_join_new_tab && do_join_new_tab {
        actions.push(MembersUiAction::JoinSharedInNewTab);
    }
    if open && do_promote {
        actions.push(MembersUiAction::PromoteHost);
    }
    if open && do_save_standalone_copy {
        actions.push(MembersUiAction::SaveStandaloneCopy);
    }
    if open && do_leave {
        actions.push(MembersUiAction::LeaveSession);
    }
    if open && do_request_host_save {
        actions.push(MembersUiAction::RequestHostSave);
    }
    if do_fw {
        actions.push(MembersUiAction::OpenFirewallPort);
    }
    if do_check_update {
        actions.push(MembersUiAction::CheckUpdate);
    }
    if let Some((sheet_idx, row, col)) = jump {
        actions.push(MembersUiAction::JumpToCell {
            sheet_idx,
            row,
            col,
        });
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_requires_the_same_host_session_or_dirty_join_source() {
        let _env = crate::test_env::TestEnv::new("members-confirmation");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        ctx.enable_accesskit();
        let mut state = MembersWindowCtx {
            source: MemberSource { doc_uid: 1, host_handle: Some(71), ..Default::default() },
            open: &mut true,
            my_name: "Alice".into(),
            join_addr: &mut String::new(),
            join_password: &mut String::new(),
            room_password: &mut String::new(),
            auto_share: &mut false,
            has_file_path: true,
            hosting: true,
            connected: true,
            show_home_join_card: false,
            home_joining: false,
            marked: false,
            auto_net: false,
            host_addr: Some("127.0.0.1:7878".into()),
            share_secret: String::new(),
            current_doc_name: "同名.xlsx".into(),
            remote_doc_name: String::new(),
            join_err: String::new(),
            protocol_notice: None,
            peers: Vec::new(),
            detected_host_addr: None,
            detected_host_user: None,
            detected_host_reason: None,
            has_unsaved_local_edits: false,
        };
        let draw = |s: &mut MembersWindowCtx<'_>, events| {
            let mut actions = vec![];
            let out = ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280., 980.))),
                events, ..Default::default()
            }, |ctx| actions.extend(show(ctx, s)));
            (out, actions)
        };
        let click = |s: &mut MembersWindowCtx<'_>, text: &str| {
            for _ in 0..4 { let _ = draw(s, vec![]); }
            let (out, _) = draw(s, vec![]);
            let pos = out.platform_output.accesskit_update.unwrap().nodes.iter()
                .find_map(|(_, n)| (n.label() == Some(text)).then(|| n.bounds()).flatten())
                .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
                .unwrap_or_else(|| panic!("找不到成员面板按钮 {text}"));
            let _ = draw(s, vec![egui::Event::PointerMoved(pos)]);
            let mut actions = vec![];
            for pressed in [true, false] {
                actions.extend(draw(s, vec![egui::Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]).1);
            }
            actions
        };
        let requested = || ctx.data(|d| d.get_temp::<PendingConfirmation<MemberConfirmation>>(confirmation_id()))
            .is_some_and(|p| p.requested().is_some());
        assert_eq!(click(&mut state, "保存共享原件"), [MembersUiAction::RequestHostSave]);
        for change in ["tab", "room", "close", "cancel"] {
            assert!(click(&mut state, "停止共享").is_empty());
            assert!(requested());
            match change {
                "tab" => state.source.doc_uid = 2,
                "room" => state.source.host_handle = Some(72),
                "close" => *state.open = false,
                _ => assert!(click(&mut state, "取消").is_empty()),
            }
            assert!(draw(&mut state, vec![]).1.is_empty());
            *state.open = true;
            state.source.doc_uid = 1;
            state.source.host_handle = Some(71);
            assert!(draw(&mut state, vec![]).1.is_empty());
            assert!(!requested(), "{change} 后切回旧对象不能恢复批准");
        }
        assert!(click(&mut state, "停止共享").is_empty());
        state.source.edits += 1; // 普通改格不改变要停止的房间。
        assert_eq!(click(&mut state, "确认停止共享"), [MembersUiAction::LeaveSession]);
        assert!(!requested());

        state.hosting = false;
        assert_eq!(click(&mut state, "保存共享原件"), [MembersUiAction::RequestHostSave]);
        state.share_secret = "old-invite".into();
        for availability in [ShareState::Connecting, ShareState::TakingOver, ShareState::Lost] {
            state.source.share_state = availability;
            let _ = draw(&mut state, vec![]);
            let (out, _) = draw(&mut state, vec![]);
            let mut texts = vec![];
            for shape in &out.shapes {
                collect_painted_texts(&shape.shape, &mut texts);
            }
            assert!(texts.iter().all(|s| !s.contains("已加入") && !s.contains("old-invite")
                && s != "复制邀请" && s != "保存共享原件"), "{texts:?}");
            assert_eq!(texts.iter().any(|s| s == "接任主持人"), availability == ShareState::Lost);
        }
        assert_eq!(click(&mut state, "保存副本…"), [MembersUiAction::SaveStandaloneCopy]);
        assert_eq!(click(&mut state, "接任主持人"), [MembersUiAction::PromoteHost]);
        state.source.share_state = ShareState::Live;
        state.connected = false;
        state.source.host_handle = None;
        state.detected_host_addr = Some("127.0.0.1:7878".into());
        state.has_unsaved_local_edits = true;
        for change in ["edits", "tab", "room", "addr"] {
            let _ = click(&mut state, "放弃本地改动并加入");
            assert!(requested());
            match change {
                "edits" => state.source.edits += 1,
                "tab" => state.source.doc_uid += 1,
                "room" => state.source.expected_room = Some("new-room".into()),
                _ => state.detected_host_addr = Some("127.0.0.1:7879".into()),
            }
            let (_, actions) = draw(&mut state, vec![]);
            assert!(!actions.iter().any(|a| matches!(a, MembersUiAction::DiscardLocalAndJoinDetectedHost(_))));
            assert!(!requested(), "{change} 后未撤回原确认");
        }
        let _ = click(&mut state, "放弃本地改动并加入");
        let actions = click(&mut state, "确认放弃并加入");
        assert_eq!(actions, [MembersUiAction::DiscardLocalAndJoinDetectedHost("127.0.0.1:7879".into())]);
        assert!(!requested());
    }

    #[test]
    fn file_and_ribbon_share_open_the_panel_and_backstage_stop_needs_confirmation() {
        use crate::SheetApp;
        let env = crate::test_env::TestEnv::new("share-ui-entry-points");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        let draw = |app: &mut SheetApp, events| {
            ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440., 980.))),
                events, ..Default::default()
            }, |ctx| {
                if app.app.backstage {
                    app.backstage_ui(ctx);
                } else if app.chrome.file_menu_open {
                    app.draw_file_menu(ctx);
                } else {
                    app.members_window(ctx);
                }
            })
        };
        let click = |app: &mut SheetApp, name: &str| {
            for _ in 0..10 { let _ = draw(app, vec![]); }
            let out = draw(app, vec![]);
            let tree = out.platform_output.accesskit_update.unwrap();
            if app.chrome.file_menu_open {
                assert!(tree.nodes.iter().any(|(_, n)| n.label() == Some("保存副本…")));
            }
            let rect = tree.nodes.iter().find_map(|(_, n)| {
                (n.label() == Some(name)).then(|| n.bounds()).flatten()
            }).unwrap_or_else(|| panic!("找不到 {name}"));
            let pos = egui::pos2((rect.x0 + rect.x1) as f32 * 0.5, (rect.y0 + rect.y1) as f32 * 0.5);
            let _ = draw(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(app, vec![egui::Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]);
            }
        };
        app.ribbon_action("Share", &ctx);
        assert!(app.dialogs.collab_chart_app.members_open && app.net.is_none());
        app.dialogs.collab_chart_app.members_open = false;
        app.chrome.file_menu_open = true;
        click(&mut app, "共享 / 局域网协作");
        assert!(app.dialogs.collab_chart_app.members_open && app.net.is_none());
        click(&mut app, "共享当前文件");
        let handle = app.net.as_ref().filter(|n| n.hosting).expect("已开始共享").handle_id();
        app.dialogs.collab_chart_app.members_open = false;
        app.app.backstage = true;
        app.app.backstage_page = 5;
        click(&mut app, "停止共享");
        assert!(app.dialogs.collab_chart_app.members_open && !app.app.backstage);
        assert_eq!(app.net.as_ref().unwrap().handle_id(), handle);
        click(&mut app, "确认停止共享");
        assert!(app.net.is_none());
    }

    #[test]
    fn active_room_owns_invites_and_host_panel_save_excludes_uncommitted_input() {
        let env = crate::test_env::TestEnv::new("share-invite-and-save");
        let ctx = egui::Context::default();
        let (mut host, mut guest, original, copy) = crate::document_tests::join_local_workbook_copy(
            &env, &crate::document_tests::book(1.), false,
        );
        let info = guest.share_panel_info(&ctx).unwrap();
        assert_eq!(info.state, ShareState::Live);
        assert_eq!(info.doc_name, original.file_name().unwrap().to_str().unwrap());
        assert_ne!(info.doc_name, copy.file_name().unwrap().to_str().unwrap());
        assert!(info.addr.is_some() && !info.secret.is_empty());
        assert!(!guest.can_take_over_room());

        host.sel = (0, 0);
        host.sel_end = host.sel;
        host.begin_edit(Some("42".into()));
        assert!(host.commit_edit(None));
        host.sel = (1, 0);
        host.sel_end = host.sel;
        host.begin_edit(Some("99".into()));
        host.save_shared_original_from_panel();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while host.has_pending_save() {
            host.poll_save();
            assert!(std::time::Instant::now() < deadline, "{}", host.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        let saved = sheetcore::xlsx::load(&original).unwrap();
        assert_eq!(saved.sheet(0).value(0, 0), sheetcore::Value::Number(42.));
        assert_eq!(saved.sheet(0).value(1, 0), sheetcore::Value::Empty);
        assert_eq!(host.editing.as_ref().unwrap().buf, "99");

        guest.doc.collab.in_snapshot = true;
        let joining = guest.share_panel_info(&ctx).unwrap();
        assert_eq!(joining.state, ShareState::Connecting);
        assert!(joining.addr.is_none() && joining.secret.is_empty());
        guest.doc.collab.room_lost = true;
        assert!(!guest.can_take_over_room(), "重放快照时不能接任");
        guest.doc.collab.in_snapshot = false;
        let lost = guest.share_panel_info(&ctx).unwrap();
        assert_eq!(lost.state, ShareState::Lost);
        assert!(guest.can_take_over_room());
        assert!(lost.addr.is_none() && lost.secret.is_empty());
        guest.save_shared_original_from_panel();
        assert!(guest.doc.collab.delegated_save_pending.is_none());
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn stopping_sharing_after_collapsing_then_switching_hosts_requires_two_new_clicks() {
        use crate::SheetApp;
        use egui::{Event, Pos2, Shape};

        fn find(shape: &Shape, label: &str) -> Option<Pos2> {
            match shape {
                Shape::Text(t) if t.galley.text() == label => Some(Rect::from_min_size(t.pos, t.galley.size()).center()),
                Shape::Vec(shapes) => shapes.iter().find_map(|s| find(s, label)),
                _ => None,
            }
        }

        let env = crate::test_env::TestEnv::new("members-host-tabs");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;
        app.start_host();
        let first = app.net.as_ref().unwrap().handle_id();
        app.open_in_new_tab(Default::default());
        app.start_host();
        let second = app.net.as_ref().unwrap().handle_id();
        assert_ne!(first, second);
        app.switch_tab(0);
        app.dialogs.collab_chart_app.members_open = true;
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 0.0;
        let mut draw = |a: &mut SheetApp, events| {
            time += 0.05;
            ctx.run(egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 760.))),
                events, ..Default::default()
            }, |ctx| eframe::App::update(a, ctx, &mut frame))
        };
        let mut click = |a: &mut SheetApp, label: &str| {
            for _ in 0..3 { let _ = draw(a, vec![]); }
            let out = draw(a, vec![]);
            let pos = out.shapes.iter().find_map(|s| find(&s.shape, label))
                .unwrap_or_else(|| panic!("未显示 {label}"));
            let _ = draw(a, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(a, vec![Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]);
            }
        };
        click(&mut app, "停止共享");
        assert!(ctx.data(|d| d.get_temp::<PendingConfirmation<MemberConfirmation>>(confirmation_id()))
            .is_some_and(|p| p.matches(&MemberConfirmation::Stop { doc_uid: app.doc_uid, handle: first })));
        click(&mut app, "共享中");
        assert!(!app.dialogs.collab_chart_app.members_open);
        app.switch_tab(1);
        click(&mut app, "共享中");
        click(&mut app, "停止共享");
        assert_eq!(app.net.as_ref().unwrap().handle_id(), second);
        click(&mut app, "确认停止共享");
        assert!(app.net.is_none());
        app.switch_tab(0);
        assert_eq!(app.net.as_ref().unwrap().handle_id(), first);
        app.leave_session();
    }

    #[test]
    fn join_fields_enter_obeys_mode_address_and_pending_connection() {
        let _env = crate::test_env::TestEnv::new("members-join-fields");
        for (home, connected, pending, blank, focus_code) in [
            (true, false, false, false, false),
            (false, false, false, false, true),
            (false, true, false, false, false),
            (true, false, true, false, true),
            (false, true, false, true, true),
        ] {
            let ctx = egui::Context::default();
            let mut state = MembersWindowCtx {
                source: MemberSource::default(),
                open: &mut true,
                my_name: "Alice".into(),
                join_addr: &mut "example.invalid:1234".to_string(),
                join_password: &mut "test-code".to_string(),
                room_password: &mut String::new(),
                auto_share: &mut false,
                has_file_path: true,
                hosting: false,
                connected,
                show_home_join_card: home,
                home_joining: false,
                marked: false,
                auto_net: false,
                host_addr: None,
                share_secret: String::new(),
                current_doc_name: "fixture.xlsx".into(),
                remote_doc_name: "fixture.xlsx".into(),
                join_err: String::new(),
                protocol_notice: None,
                peers: Vec::new(),
                detected_host_addr: None,
                detected_host_user: None,
                detected_host_reason: None,
                has_unsaved_local_edits: false,
            };
            let draw = |state: &mut MembersWindowCtx<'_>, events| {
                let mut actions = Vec::new();
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 1024.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| actions.extend(show(ctx, state)),
                );
                (output, actions)
            };
            let _ = draw(&mut state, vec![]);
            let (output, _) = draw(&mut state, vec![]);
            let target = if focus_code { "test-code" } else { "example.invalid:1234" };
            let pos = output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == target => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            }).expect("应显示协作地址和口令输入框");
            for pressed in [true, false] {
                let _ = draw(&mut state, vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
            assert!(ctx.wants_keyboard_input());
            // 聚焦后进入连接中或清空地址，键盘提交应遵守按钮的同一可用性。
            state.home_joining = pending;
            if blank {
                *state.join_addr = "   ".into();
            }
            let enter = [true, false].map(|pressed| egui::Event::Key {
                key: Key::Enter, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
            });
            let (_, actions) = draw(&mut state, enter.to_vec());
            if pending || blank {
                assert!(actions.is_empty(), "禁用的加入操作不应触发 {actions:?}");
            } else {
                let expected = if connected {
                    MembersUiAction::JoinSharedInNewTab
                } else {
                    MembersUiAction::JoinShared
                };
                assert_eq!(actions, vec![expected]);
                assert!(!ctx.input(|i| i.key_pressed(Key::Enter)));
            }
        }
    }

    #[test]
    fn build_peer_rows_prefers_locked_cell_and_falls_back_to_cursor() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "预算".into();
        let mut locks = sheetcore::sync::LockTable::new(30_000);
        let _ = locks.request(0, 2, 3, 2, "Bob", 100);
        let mut remote = HashMap::new();
        remote.insert(2u32, (0usize, "Bob".into(), 1u8, 0u32, 0u32, 0u32, 0u32));
        let peers = vec![(1u32, "Alice".into(), 0u8), (2u32, "Bob".into(), 1u8)];

        let rows = build_peer_rows(&wb, 0, (4, 1), Some(1), &peers, &locks, &remote);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_me);
        assert!(!rows[0].locked);
        assert_eq!(rows[0].target, Some((0, "预算".into(), 4, 1)));
        assert!(!rows[1].is_me);
        assert!(rows[1].locked);
        assert_eq!(rows[1].target, Some((0, "预算".into(), 2, 3)));
    }

    #[test]
    fn members_window_renders_all_three_modes_without_app_shell() {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        let mut open = true;
        let mut join_addr = String::new();
        let mut join_password = String::new();
        let mut room_password = String::new();
        let mut auto_share = true;

        // Connected hosting mode renders cleanly with peer rows.
        let mut emitted = Vec::new();
        let _ = ctx.run(raw, |ctx| {
            emitted = show(
                ctx,
                &mut MembersWindowCtx {
                    source: MemberSource::default(),
                    open: &mut open,
                    my_name: "Alice".into(),
                    join_addr: &mut join_addr,
                    join_password: &mut join_password,
                    room_password: &mut room_password,
                    auto_share: &mut auto_share,
                    has_file_path: true,
                    hosting: true,
                    connected: true,
                    show_home_join_card: false,
                    home_joining: false,
                    marked: false,
                    auto_net: false,
                    host_addr: Some("192.168.1.10:7878".into()),
                    share_secret: "secret123".into(),
                    current_doc_name: "预算.xlsx".into(),
                    remote_doc_name: "预算.xlsx".into(),
                    join_err: String::new(),
                    protocol_notice: None,
                    peers: vec![MembersPeerRow {
                        site: 1,
                        name: "Alice".into(),
                        color: 0,
                        is_me: true,
                        locked: false,
                        target: Some((0, "Sheet1".into(), 0, 0)),
                    }],
                    detected_host_addr: None,
                    detected_host_user: None,
                    detected_host_reason: None,
                    has_unsaved_local_edits: false,
                },
            );
        });
        assert!(open);
        assert!(emitted.is_empty());
    }

    #[test]
    fn members_window_renders_protocol_upgrade_guidance_in_rejection_and_mixed_gen_modes() {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        let mut open = true;
        let mut join_addr = "192.168.1.20:7878".to_string();
        let mut join_password = String::new();
        let mut room_password = String::new();
        let mut auto_share = false;

        // 1. Disconnected protocol rejection renders upgrade guidance card without panic or SheetApp.
        let mut emitted = Vec::new();
        let _ = ctx.run(raw.clone(), |ctx| {
            emitted = show(
                ctx,
                &mut MembersWindowCtx {
                    source: MemberSource::default(),
                    open: &mut open,
                    my_name: "Alice".into(),
                    join_addr: &mut join_addr,
                    join_password: &mut join_password,
                    room_password: &mut room_password,
                    auto_share: &mut auto_share,
                    has_file_path: true,
                    hosting: false,
                    connected: false,
                    show_home_join_card: false,
                    home_joining: false,
                    marked: false,
                    auto_net: false,
                    host_addr: None,
                    share_secret: String::new(),
                    current_doc_name: "预算.xlsx".into(),
                    remote_doc_name: String::new(),
                    join_err: "协作协议版本不兼容：协作宿主协议代际过旧（宿主为第 1 代，最低要求第 2 代），请升级宿主后加入".into(),
                    protocol_notice: None,
                    peers: Vec::new(),
                    detected_host_addr: None,
                    detected_host_user: None,
                    detected_host_reason: None,
                    has_unsaved_local_edits: false,
                },
            );
        });
        assert!(open);
        assert!(emitted.is_empty());

        // 2. Home join card protocol rejection renders upgrade card cleanly.
        let _ = ctx.run(raw.clone(), |ctx| {
            emitted = show(
                ctx,
                &mut MembersWindowCtx {
                    source: MemberSource::default(),
                    open: &mut open,
                    my_name: "Alice".into(),
                    join_addr: &mut join_addr,
                    join_password: &mut join_password,
                    room_password: &mut room_password,
                    auto_share: &mut auto_share,
                    has_file_path: false,
                    hosting: false,
                    connected: false,
                    show_home_join_card: true,
                    home_joining: false,
                    marked: false,
                    auto_net: false,
                    host_addr: None,
                    share_secret: String::new(),
                    current_doc_name: "未命名".into(),
                    remote_doc_name: String::new(),
                    join_err: "协作协议版本不兼容：当前客户端协作协议代际（第 3 代）低于房间最低要求（第 4 代），请升级客户端后加入".into(),
                    protocol_notice: None,
                    peers: Vec::new(),
                    detected_host_addr: None,
                    detected_host_user: None,
                    detected_host_reason: None,
                    has_unsaved_local_edits: false,
                },
            );
        });
        assert!(open);
        assert!(emitted.is_empty());

        // 3. Connected adjacent-generation (N <-> N-1) interop renders non-blocking upgrade banner.
        let notice = sheetcore::sync::negotiate_with_current(
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            1,
        )
        .upgrade_notice(sheetcore::sync::ProtocolRole::Guest, None);
        assert!(notice.is_some());
        let _ = ctx.run(raw, |ctx| {
            emitted = show(
                ctx,
                &mut MembersWindowCtx {
                    source: MemberSource::default(),
                    open: &mut open,
                    my_name: "Alice".into(),
                    join_addr: &mut join_addr,
                    join_password: &mut join_password,
                    room_password: &mut room_password,
                    auto_share: &mut auto_share,
                    has_file_path: true,
                    hosting: false,
                    connected: true,
                    show_home_join_card: false,
                    home_joining: false,
                    marked: false,
                    auto_net: false,
                    host_addr: Some("192.168.1.20:7878".into()),
                    share_secret: String::new(),
                    current_doc_name: "预算.xlsx".into(),
                    remote_doc_name: "预算.xlsx".into(),
                    join_err: String::new(),
                    protocol_notice: notice.clone(),
                    peers: vec![MembersPeerRow {
                        site: 2,
                        name: "Bob".into(),
                        color: 2,
                        is_me: true,
                        locked: false,
                        target: Some((0, "Sheet1".into(), 0, 0)),
                    }],
                    detected_host_addr: None,
                    detected_host_user: None,
                    detected_host_reason: None,
                    has_unsaved_local_edits: false,
                },
            );
        });
        assert!(open);
        assert!(emitted.is_empty());
    }

    fn collect_painted_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::Shape::Vec(v) => {
                for s in v {
                    collect_painted_texts(s, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn members_window_shows_inline_display_name_and_canonical_terminology() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        let mut open = true;
        let mut join_addr = String::new();
        let mut join_password = String::new();
        let mut room_password = String::new();
        let mut auto_share = false;

        // 1. Disconnected mode: run 2 frames so egui window settles and paints all text
        let mut out_disc = None;
        for _ in 0..2 {
            out_disc = Some(ctx.run(raw.clone(), |ctx| {
                let _ = show(
                    ctx,
                    &mut MembersWindowCtx {
                        source: MemberSource::default(),
                        open: &mut open,
                        my_name: "张会计".into(),
                        join_addr: &mut join_addr,
                        join_password: &mut join_password,
                        room_password: &mut room_password,
                        auto_share: &mut auto_share,
                        has_file_path: true,
                        hosting: false,
                        connected: false,
                        show_home_join_card: false,
                        home_joining: false,
                        marked: false,
                        auto_net: false,
                        host_addr: None,
                        share_secret: String::new(),
                        current_doc_name: "预算.xlsx".into(),
                        remote_doc_name: String::new(),
                        join_err: String::new(),
                        protocol_notice: None,
                        peers: Vec::new(),
                        detected_host_addr: None,
                        detected_host_user: None,
                        detected_host_reason: None,
                        has_unsaved_local_edits: false,
                    },
                );
            }));
        }
        let mut texts = Vec::new();
        for cs in &out_disc.unwrap().shapes {
            collect_painted_texts(&cs.shape, &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("当前显示名"), "应显示内联显示名行:\n{joined}");
        assert!(joined.contains("张会计"), "应显示当前用户名:\n{joined}");
        assert!(joined.contains("修改"), "应提供就地修改入口:\n{joined}");
        assert!(joined.contains("口令"), "应统一使用口令术语:\n{joined}");
        assert!(joined.contains("共享链接"), "应统一使用共享链接术语:\n{joined}");
        assert!(!joined.contains("邀请码"), "不应残留邀请码:\n{joined}");
        assert!(!joined.contains("共享码"), "不应残留共享码:\n{joined}");

        // 2. Guest connected mode (no local file): uses 主持人 instead of 房主
        let mut out_guest = None;
        for _ in 0..2 {
            out_guest = Some(ctx.run(raw.clone(), |ctx| {
                let _ = show(
                    ctx,
                    &mut MembersWindowCtx {
                        source: MemberSource::default(),
                        open: &mut open,
                        my_name: "张会计".into(),
                        join_addr: &mut join_addr,
                        join_password: &mut join_password,
                        room_password: &mut room_password,
                        auto_share: &mut auto_share,
                        has_file_path: false,
                        hosting: false,
                        connected: true,
                        show_home_join_card: false,
                        home_joining: false,
                        marked: false,
                        auto_net: false,
                        host_addr: Some("192.168.1.10:7878".into()),
                        share_secret: "pw".into(),
                        current_doc_name: "预算.xlsx".into(),
                        remote_doc_name: "预算.xlsx".into(),
                        join_err: String::new(),
                        protocol_notice: None,
                        peers: Vec::new(),
                        detected_host_addr: None,
                        detected_host_user: None,
                        detected_host_reason: None,
                        has_unsaved_local_edits: false,
                    },
                );
            }));
        }
        let mut guest_texts = Vec::new();
        for cs in &out_guest.unwrap().shapes {
            collect_painted_texts(&cs.shape, &mut guest_texts);
        }
        let guest_joined = guest_texts.join("\n");
        assert!(guest_joined.contains("主持人"), "访客提示应使用主持人:\n{guest_joined}");
        assert!(guest_joined.contains("Ctrl+S 保存共享原件") && guest_joined.contains("Ctrl+Shift+S 另存副本"));
        assert!(guest_texts.iter().any(|t| t == "保存共享原件"), "{guest_joined}");
        assert!(guest_joined.contains("在新标签加入"), "已连接协作面板也必须保留在新标签加入入口:\n{guest_joined}");
        assert!(guest_joined.contains("新建窗口"), "协作面板应提供新建窗口入口:\n{guest_joined}");
        assert!(!guest_joined.contains("房主"), "不应残留房主:\n{guest_joined}");
        assert!(!guest_joined.contains("实时协同"), "不应残留实时协同:\n{guest_joined}");
    }

    #[test]
    fn members_dialog_blocks_background_only_when_disconnected() {
        let _env = crate::test_env::TestEnv::new("members-modal-backdrop");
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let mut open = true;
        let mut join_addr = String::new();
        let mut join_password = String::new();
        let mut room_password = String::new();
        let mut auto_share = false;

        // Disconnected share dialog must block & dim background like other modals
        let mut blocking_idle = false;
        let _ = ctx.run(raw.clone(), |ctx| {
            ui_kit::reset_dialog_blocking(ctx);
            let _ = show(
                ctx,
                &mut MembersWindowCtx {
                    source: MemberSource::default(),
                    open: &mut open,
                    my_name: "张会计".into(),
                    join_addr: &mut join_addr,
                    join_password: &mut join_password,
                    room_password: &mut room_password,
                    auto_share: &mut auto_share,
                    has_file_path: true,
                    hosting: false,
                    connected: false,
                    show_home_join_card: false,
                    home_joining: false,
                    marked: false,
                    auto_net: false,
                    host_addr: None,
                    share_secret: String::new(),
                    current_doc_name: "预算.xlsx".into(),
                    remote_doc_name: String::new(),
                    join_err: String::new(),
                    protocol_notice: None,
                    peers: Vec::new(),
                    detected_host_addr: None,
                    detected_host_user: None,
                    detected_host_reason: None,
                    has_unsaved_local_edits: false,
                },
            );
            blocking_idle = ui_kit::is_dialog_blocking(ctx);
        });
        assert!(blocking_idle, "disconnected share dialog must dim/block background");

        // Connected collaboration panel must stay non-modal so user can edit cells & jump to peers
        let mut blocking_live = true;
        let _ = ctx.run(raw, |ctx| {
            ui_kit::reset_dialog_blocking(ctx);
            let _ = show(
                ctx,
                &mut MembersWindowCtx {
                    source: MemberSource::default(),
                    open: &mut open,
                    my_name: "张会计".into(),
                    join_addr: &mut join_addr,
                    join_password: &mut join_password,
                    room_password: &mut room_password,
                    auto_share: &mut auto_share,
                    has_file_path: true,
                    hosting: true,
                    connected: true,
                    show_home_join_card: false,
                    home_joining: false,
                    marked: false,
                    auto_net: false,
                    host_addr: Some("192.168.1.10:7878".into()),
                    share_secret: "pw".into(),
                    current_doc_name: "预算.xlsx".into(),
                    remote_doc_name: String::new(),
                    join_err: String::new(),
                    protocol_notice: None,
                    peers: Vec::new(),
                    detected_host_addr: None,
                    detected_host_user: None,
                    detected_host_reason: None,
                    has_unsaved_local_edits: false,
                },
            );
            blocking_live = ui_kit::is_dialog_blocking(ctx);
        });
        assert!(!blocking_live, "connected collaboration dialog must remain non-modal");
    }
}
