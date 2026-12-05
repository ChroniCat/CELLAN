//! Collaboration session ownership, discovery, locks and heartbeat.

use crate::*;

impl SheetApp {
    pub(crate) fn active_net_port(&self) -> u16 {
        self.net
            .as_ref()
            .filter(|n| n.port > 0)
            .map(|n| n.port)
            .unwrap_or_else(net::port)
    }

    pub(crate) fn my_host_session(&self) -> Option<&str> {
        self.net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.as_str())
    }

    pub(crate) fn is_foreign_lock(&self, info: &session_lock::LockInfo) -> bool {
        !session_lock::is_owned_by_session(info, self.my_host_session())
    }

    /// 入房用的密钥：自己设了房间口令（或工作簿有打开密码）就用它；
    /// 否则用文件旁占用卡里宿主写下的随机房间密钥。
    pub(crate) fn join_secret_for(&self, lock: &session_lock::LockInfo) -> (String, bool) {
        let password = self.doc.collab.room_password.trim();
        if !password.is_empty() {
            return (password.to_string(), true);
        }
        let file_secret = self.workbook_open_password_secret();
        if !file_secret.is_empty() {
            // 原文件的打开凭据只用于此次握手，不能进入可转发邀请。
            return (file_secret, false);
        }
        (lock.secret.trim().to_string(), true)
    }

    pub(crate) fn workbook_open_password_secret(&self) -> String {
        if let Some(enc) = self.wb.encryption.as_ref().or(self.wb.source_encryption.as_ref()) {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"cellan-wb-open-pw-v1:");
            h.update(enc.password.as_bytes());
            return hex::encode(h.finalize());
        }
        String::new()
    }

    pub(crate) fn stop_host_heartbeat(&mut self) {
        if let Some(mut hb) = self.doc.collab.host_heartbeat.take() {
            hb.stop();
        }
    }

    pub(crate) fn stop_parked_doc_session(doc: &mut DocSession) {
        let source = doc.core.wb.path.clone();
        Self::stop_parked_doc_session_at(doc, source.as_deref());
    }

    pub(crate) fn stop_parked_doc_session_at(
        doc: &mut DocSession,
        source: Option<&std::path::Path>,
    ) {
        if let Some(mut hb) = doc.state.collab.host_heartbeat.take() {
            hb.stop();
        }
        let host_session = doc
            .core.net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone());
        if let Some(n) = doc.core.net.take() {
            n.shutdown_after_flush();
        }
        if let (Some(sess), Some(p)) = (host_session, source) {
            session_lock::remove_for_session(p, &sess);
            session_lock::release_election_for(p, &sess);
        }
        doc.state.collab.peer = None;
        doc.state.collab.remote.clear();
        doc.state.collab.peers_list.clear();
        doc.state.collab.locks = sheetcore::sync::LockTable::default();
        doc.state.collab.room_lost = false;
        doc.state.collab.joined_doc = false;
        doc.state.collab.in_snapshot = false;
        doc.state.collab.snapshot_is_delta = false;
        doc.state.collab.auto_share = false;
    }

    pub(crate) fn demote_parked_conflicting_host(
        doc: &mut DocSession,
        winner: &session_lock::LockInfo,
    ) {
        if let Some(mut hb) = doc.state.collab.host_heartbeat.take() {
            hb.stop();
        }
        let my_session = doc
            .core.net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone())
            .unwrap_or_default();
        if let Some(n) = doc.core.net.take() {
            n.shutdown();
        }
        if let Some(p) = doc.core.wb.path.as_deref() {
            if !my_session.is_empty() {
                session_lock::release_election_for(p, &my_session);
            }
        }
        doc.state.collab.peer = None;
        doc.state.collab.remote.clear();
        doc.state.collab.peers_list.clear();
        doc.state.collab.locks = sheetcore::sync::LockTable::default();
        doc.state.collab.room_lost = false;
        doc.state.collab.joined_doc = false;
        doc.state.collab.in_snapshot = false;
        doc.state.collab.snapshot_is_delta = false;
        if doc.core.wb.dirty {
            doc.state.collab.auto_share = false;
            let who = if winner.user.is_empty() {
                winner.machine.as_str()
            } else {
                winner.user.as_str()
            };
            if let Some(reason) = winner
                .negotiate_protocol()
                .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
            {
                doc.state.load.notice = Some(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: "后台标签页检测到不兼容协议宿主".into(),
                    detail: format!(
                        "{who}（{}）正在主持此工作簿，但{reason}。已停止本标签页重复共享并保留未保存改动。",
                        winner.host
                    ),
                    actions: vec![("检查更新".into(), NoticeAction::CheckUpdate)],
                    tag: Some("collab_protocol_upgrade"),
                    target_doc_uid: Some(doc.core.doc_uid),
                });
            } else {
                doc.state.load.notice = Some(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: "后台标签页检测到双宿主冲突".into(),
                    detail: format!(
                        "{who}（{}）已在主持此工作簿，已自动停止该标签页的重复共享以保护未保存改动。",
                        winner.host
                    ),
                    actions: Vec::new(),
                    tag: Some("collab_conflict"),
                    target_doc_uid: Some(doc.core.doc_uid),
                });
            }
        }
    }

    /// Finish committed edits while the original workbook and peer still match.
    /// Parking a tab keeps its network session alive and does not come through here.
    pub(crate) fn disconnect_active_session(&mut self) -> Option<String> {
        while self.drain_replace_broadcast() {}
        self.release_lock();
        let net = self.net.take()?;
        let host_session = net.hosting.then(|| net.session_id.clone());
        net.shutdown_after_flush();
        host_session
    }

    /// 切换标签、关闭标签或打开新工作簿时静默释放当前活动会话，但不关闭后续自动协作开关
    pub(crate) fn detach_session_for_navigation(&mut self) {
        if self.net.is_none() && self.doc.collab.host_heartbeat.is_none() {
            return;
        }
        // 先停并回收后台宿主心跳线程，杜绝 remove_for_session 后心跳线程“复活”旧 `.lock`/`.elect`
        self.stop_host_heartbeat();
        if let Some(net) = &self.net {
            self.tasks.autosave_after_detach = if net.hosting {
                (self.doc.collab.peers_list.len() > 1 && self.wb.dirty && self.tasks.shared_autosave.unwrap_or(self.app.autosave)).then_some(true)
            } else if self.guest_can_save_local_copy() {
                None
            } else {
                Some(false)
            };
        }
        self.tasks.shared_autosave = None;
        self.doc.collab.collab_ui_cache = None;
        let host_session = self.disconnect_active_session();
        if let Some(sess) = host_session {
            if let Some(p) = self.wb.path.clone() {
                session_lock::remove_for_session(&p, &sess);
                session_lock::release_election_for(&p, &sess);
            }
        }
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.reset_room_tracking();
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.fw_blocked_peer = None;
        self.doc.collab.lock_beat = None;
        self.doc.collab.bg_editor_rx = None;
        self.doc.calc.deps_pending = false;
        self.doc.collab.auto_join_tried = None;
    }

    pub(crate) fn demote_conflicting_host(&mut self, winner: &session_lock::LockInfo) {
        let can_auto_rejoin = self.doc.collab.auto_share && !self.wb.dirty;
        self.stop_host_heartbeat();
        self.tasks.shared_autosave = None;
        self.doc.collab.collab_ui_cache = None;
        self.release_lock();
        let my_session = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone())
            .unwrap_or_default();
        if let Some(n) = self.net.take() {
            n.shutdown();
        }
        if let Some(p) = self.wb.path.clone() {
            session_lock::release_election_for(&p, &my_session);
        }
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.reset_room_tracking();
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.fw_blocked_peer = None;
        self.doc.collab.lock_beat = None;
        self.dialogs.collab_chart_app.join_addr = winner.host.clone();
        let who = if winner.user.is_empty() {
            winner.machine.as_str()
        } else {
            winner.user.as_str()
        };
        if can_auto_rejoin {
            self.join_lock(winner);
            if self.net.is_some() {
                return;
            }
            if self.editing.is_some() || self.doc.collab.pending_edit.is_some() || self.editor.dv_alert.is_some() {
                self.status = format!(
                    "检测到 {who}（{}）正在主持此工作簿，已停止本机重复共享；完成当前输入后将自动加入",
                    winner.host
                );
                eprintln!("[net] {}", self.status);
                return;
            }
        }
        self.doc.collab.auto_share = false;
        self.dialogs.collab_chart_app.members_open = true;
        if let Some(reason) = winner
            .negotiate_protocol()
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            let err_msg = format!("协作协议版本不兼容：{reason}");
            self.dialogs.collab_chart_app.members_join_error = Some(err_msg.clone());
            self.set_notice(NoticeBanner {
                level: NoticeLevel::Warn,
                title: "检测到不兼容协议宿主，已保留本地未保存改动".into(),
                detail: format!(
                    "{who}（{}）已在主持此工作簿，但{reason}。已停止重复共享并保留本地未保存编辑，请检查更新。",
                    winner.host
                ),
                actions: vec![
                    ("检查更新".into(), NoticeAction::CheckUpdate),
                    ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                ],
                tag: Some("collab_protocol_upgrade"),
                target_doc_uid: Some(self.doc_uid),
            });
            self.status = err_msg;
        } else {
            self.status = format!(
                "检测到双宿主冲突：{who}（{}）已在主持此工作簿，已自动停止本机重复共享以保护数据完整性",
                winner.host
            );
        }
        eprintln!("[net] {}", self.status);
    }

    /// 协作协议代际不兼容时的统一安全降级处理：
    /// - 绝不丢弃当前工作簿未保存编辑与离线暂存队列（`rejoin_*_outbox`）；
    /// - 清理远端租约/光标/断线状态，确保用户立即可继续本地单机编辑；
    /// - 停止 `auto_share` 自动撞拒循环，同时保持内网自动更新通道完全畅通并展示清晰升级引导。
    pub(crate) fn handle_protocol_mismatch_rejection(&mut self, reason: String) {
        if self.doc.collab.joined_doc || self.doc.collab.room_lost {
            self.stash_own_ops_for_rejoin();
        }
        if let Some(n) = self.net.take() {
            n.shutdown();
        }
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.collab_ui_cache = None;
        self.reset_struct_history();
        self.doc.collab.shift_intro.baseline_struct_rev = 0;
        self.doc.collab.shift_intro.overlay = None;
        self.doc.collab.auto_share = false;
        let err_msg = format!("协作协议版本不兼容：{reason}");
        self.status = err_msg.clone();
        self.dialogs.collab_chart_app.members_join_error = Some(err_msg.clone());
        self.set_notice(NoticeBanner {
            level: NoticeLevel::Warn,
            title: "协作协议版本不兼容，已切换为本地单机编辑".into(),
            detail: format!(
                "{reason}。当前未保存编辑与离线暂存改动已完整保留，可继续本地编辑并通过「检查更新」完成升级。"
            ),
            actions: vec![
                ("检查更新".into(), NoticeAction::CheckUpdate),
                ("打开协作面板".into(), NoticeAction::ReconnectCollab),
            ],
            tag: Some("collab_protocol_upgrade"),
            target_doc_uid: Some(self.doc_uid),
        });
        self.revert_pending_home_join(Some(err_msg));
    }

    pub(crate) fn leave_session(&mut self) {
        let source = self.wb.path.clone();
        self.leave_session_at(source.as_deref());
    }

    pub(crate) fn leave_session_at(&mut self, source: Option<&std::path::Path>) {
        self.stop_host_heartbeat();
        self.tasks.shared_autosave = None;
        self.doc.collab.auto_share = false;
        self.doc.collab.collab_ui_cache = None;
        // 主动离开就不会再重连补发；本地表格里的修改仍在，按普通未保存修改处理
        self.clear_doc_rejoin_outboxes();
        self.reset_room_tracking();
        self.reset_struct_history();
        let host_session = self.disconnect_active_session();
        if let (Some(sess), Some(path)) = (host_session, source) {
            session_lock::remove_for_session(path, &sess);
            session_lock::release_election_for(path, &sess);
        }
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.fw_blocked_peer = None;
        self.doc.collab.lock_beat = None;
        self.doc.calc.deps_pending = false;
        self.status = "已退出局域网协作会话".into();
    }

    /// 宿主没了：通过原子选主以当前手里的数据接任，多人同时接任时只有一个升任宿主、其余自动转连赢家
    pub(crate) fn promote_to_host(&mut self) {
        if self.editing.is_some() || self.doc.collab.pending_edit.is_some() || self.editor.dv_alert.is_some() {
            self.status = "请完成或取消当前输入后再接任协作宿主".into();
            return;
        }
        if self.dialogs.collab_chart_app.join_addr.is_empty() && self.net.is_none() {
            return;
        }
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        let old_addr = self
            .net
            .as_ref()
            .map(|n| n.addr.clone())
            .unwrap_or_else(|| self.dialogs.collab_chart_app.join_addr.trim().to_string());
        if self.wb.path.is_none() && !old_addr.is_empty() && session_lock::probe_addr(&old_addr) {
            self.status = format!("原宿主 {old_addr} 仍在线，无需接任宿主（正在重连或请重新加入）");
            return;
        }
        let prev_session = self.net.as_ref().map(|n| n.connected_room_id())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.wb.path.as_ref().and_then(|p| session_lock::read(p))
                    .filter(|info| old_addr.is_empty() || info.host == old_addr)
                    .map(|info| info.session)
            });
        // 选主可能转为跟随已接任的宿主。成功取得宿主身份前保留原连接和待确认编辑。
        self.start_host_with_options(prev_session.as_deref(), true);
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            let port = self.active_net_port();
            self.status = format!(
                "已接任宿主，其他用户可通过此地址重新加入：{}:{}",
                local_ip_hint(),
                port
            );
            eprintln!("[net] {}{}", "接任宿主 ", self.status);
        }
    }

    pub(crate) fn finish_guest_promotion(&mut self) {
        self.stop_host_heartbeat();
        self.clear_doc_rejoin_outboxes();
        self.reset_room_tracking();
        self.reset_struct_history();
        if let Some(n) = self.net.take() {
            n.shutdown();
        }
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.fw_blocked_peer = None;
        self.doc.collab.lock_beat = None;
        self.doc.calc.deps_pending = false;
    }

    /// 放行协作端口：弹 UAC 让用户确认，成功后同事才连得进来。
    /// 只在用户点按钮时执行，不改任何安全设置里的其它项。
    pub(crate) fn open_firewall_port(&mut self) {
        let port = self.active_net_port();
        let rule = format!(
            "advfirewall firewall add rule name=\"CELLAN 协作\" dir=in action=allow protocol=TCP localport=7878-7898"
        );
        #[cfg(windows)]
        let res = hidden_console_cmd("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "Start-Process netsh -ArgumentList '{rule}' -Verb RunAs -WindowStyle Hidden -Wait"
                ),
            ])
            .status();
        #[cfg(not(windows))]
        let res: std::io::Result<std::process::ExitStatus> =
            Err(std::io::Error::new(std::io::ErrorKind::Other, "仅 Windows"));
        if res.as_ref().is_ok_and(|s| s.success()) {
            self.doc.collab.fw_blocked_peer = None;
            if let Some(p) = self.wb.path.clone() {
                std::thread::spawn(move || {
                    session_lock::clear_join_blocked_hint(&p);
                });
            }
        }
        self.status = match res {
            Ok(s) if s.success() => format!("已为协作端口段 7878-7898（当前 {port}）添加防火墙入站规则"),
            Ok(_) => "未添加防火墙规则（可能已取消管理员授权）".into(),
            Err(e) => format!("打开防火墙设置失败：{e}"),
        };
        eprintln!("[net] {}", self.status);
    }

    pub(crate) fn start_host(&mut self) {
        self.start_host_with_options(None, false);
    }

    pub(crate) fn defer_to_existing_host(&mut self, info: &session_lock::LockInfo, allow_auto_join: bool) {
        if allow_auto_join {
            self.join_lock(info);
            return;
        }
        if let Some(reason) = info
            .negotiate_protocol()
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            self.dialogs.collab_chart_app.join_addr = info.host.clone();
            self.dialogs.collab_chart_app.members_open = true;
            self.handle_protocol_mismatch_rejection(reason);
            return;
        }
        let who = if info.user.is_empty() {
            info.machine.as_str()
        } else {
            info.user.as_str()
        };
        self.dialogs.collab_chart_app.join_addr = info.host.clone();
        self.dialogs.collab_chart_app.members_open = true;
        self.status = format!(
            "检测到 {who}（{}）正在主持此文件的协作，已为你填入地址，请点击「加入」避免双宿主冲突",
            info.host
        );
    }

    pub(crate) fn start_host_with_options(&mut self, takeover_from: Option<&str>, allow_auto_join: bool) {
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        let session_id = session_lock::new_session_id();
        let started_ms = session_lock::now_ms();
        if let Some(path) = self.wb.path.clone() {
            let mut known_dead_session: Option<(String, String)> = None;
            if let Some(info) = session_lock::read(&path) {
                if self.is_foreign_lock(&info) {
                    let expected_dead = takeover_from
                        .filter(|s| !s.is_empty())
                        .is_some_and(|prev| info.session == prev);
                    // 任何异主占用卡（即便因跨机时钟偏差 `!is_fresh` 或携带 `expected_dead`）都必须先做并行 TCP + 文件时钟探活，
                    // 只要对方 TCP 可达或防火墙受阻且文件时钟仍新鲜，一律让位/提示，绝不开出第二个宿主房间。
                    match session_lock::probe_host_for_file(&path, &info) {
                        session_lock::HostLiveness::Reachable => {
                            self.defer_to_existing_host(&info, allow_auto_join);
                            return;
                        }
                        session_lock::HostLiveness::UnreachableButFresh if !expected_dead => {
                            let who = if info.user.is_empty() {
                                info.machine.as_str()
                            } else {
                                info.user.as_str()
                            };
                            self.dialogs.collab_chart_app.join_addr = info.host.clone();
                            if !allow_auto_join {
                                self.dialogs.collab_chart_app.members_open = true;
                            }
                            self.status = format!(
                                "检测到 {who}（{}）正在打开此文件（对方防火墙可能未放行协作端口）",
                                info.host
                            );
                            return;
                        }
                        session_lock::HostLiveness::Dead => {
                            known_dead_session = Some((info.session.clone(), info.join_spec()));
                        }
                        session_lock::HostLiveness::UnreachableButFresh => {}
                    }
                }
            }
            if !session_lock::claim_election_takeover(&path, &session_id, takeover_from) {
                if let Some(info) = session_lock::read(&path) {
                    let superseded = takeover_from
                        .filter(|s| !s.is_empty())
                        .map_or(true, |prev| info.session != prev);
                    let unchanged_dead = known_dead_session
                        .as_ref()
                        .is_some_and(|(s, spec)| *s == info.session && *spec == info.join_spec());
                    if self.is_foreign_lock(&info) && !unchanged_dead {
                        match session_lock::probe_host_for_file(&path, &info) {
                            session_lock::HostLiveness::Reachable => {
                                self.defer_to_existing_host(&info, allow_auto_join);
                                return;
                            }
                            session_lock::HostLiveness::UnreachableButFresh if superseded => {
                                self.defer_to_existing_host(&info, allow_auto_join);
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                if !allow_auto_join {
                    self.status = "另一个窗口正在建立共享会话，稍后将自动连入".into();
                }
                return;
            }
            if let Some(info) = session_lock::read(&path) {
                let superseded = takeover_from
                    .filter(|s| !s.is_empty())
                    .map_or(true, |prev| info.session != prev);
                let unchanged_dead = known_dead_session
                    .as_ref()
                    .is_some_and(|(s, spec)| *s == info.session && *spec == info.join_spec());
                if self.is_foreign_lock(&info) && !unchanged_dead {
                    match session_lock::probe_host_for_file(&path, &info) {
                        session_lock::HostLiveness::Reachable => {
                            session_lock::release_election_for(&path, &session_id);
                            self.defer_to_existing_host(&info, allow_auto_join);
                            return;
                        }
                        session_lock::HostLiveness::UnreachableButFresh if superseded => {
                            session_lock::release_election_for(&path, &session_id);
                            self.defer_to_existing_host(&info, allow_auto_join);
                            return;
                        }
                        _ => {}
                    }
                }
            }
        }

        let site = rand_site();
        // 优先使用用户显式设置的房间口令；
        // 手动点「共享当前文件」且未设口令时，无论文件是否加密，每次共享均独立生成 12 位随机邀请码（停止共享即失效，且加密文件绝不写入占用卡）；
        // 共享盘自动协作时：加密文件按文件打开密码派生（仅已解锁原文件的用户可自动连入），普通文件生成 256 位随机密钥写入占用卡。
        let user_room_pw = self.doc.collab.room_password.trim().to_string();
        let workbook_encrypted =
            self.wb.encryption.is_some() || self.wb.source_encryption.is_some();
        let (secret, lock_secret) = if !user_room_pw.is_empty() {
            (user_room_pw, String::new())
        } else if !allow_auto_join {
            match session_lock::new_invite_code() {
                Ok(code) => {
                    let ls = if self.wb.path.is_some() && !workbook_encrypted {
                        code.clone()
                    } else {
                        String::new()
                    };
                    (code, ls)
                }
                Err(e) => {
                    if let Some(p) = self.wb.path.as_ref() {
                        session_lock::release_election_for(p, &session_id);
                    }
                    self.status = format!("开启共享失败：{e}");
                    return;
                }
            }
        } else {
            let auto_open_pw = self.workbook_open_password_secret();
            if !auto_open_pw.is_empty() {
                (auto_open_pw, String::new())
            } else if self.wb.path.is_none() {
                self.status = "尚未保存的工作簿开启共享前，请先在协作面板设置房间口令".into();
                self.dialogs.collab_chart_app.members_open = true;
                return;
            } else {
                match session_lock::new_room_secret() {
                    Ok(s) => (s.clone(), s),
                    Err(e) => {
                        if let Some(p) = self.wb.path.as_ref() {
                            session_lock::release_election_for(p, &session_id);
                        }
                        self.status = format!("开启共享失败：{e}");
                        return;
                    }
                }
            }
        };
        let share_secret_for_net = if allow_auto_join && workbook_encrypted && self.doc.collab.room_password.trim().is_empty() {
            String::new()
        } else {
            secret.clone()
        };
        let mut peer = Peer::new(site);
        match net::host_auto_initialized(
            site,
            self.app.my_name.clone(),
            self.wb.title(),
            secret,
            session_id.clone(),
            started_ms,
            |n| {
                // O(页数) CoW 快照建立只读基准（零百万格逐格建树与零字符串深拷贝）
                peer.seed_workbook(&self.wb);
                n.seed_snapshot(
                    &peer,
                    &self.wb,
                    Cursor {
                        sheet: self.sheet_idx,
                        site,
                        name: self.app.my_name.clone(),
                        color: (site % 7) as u8,
                        row: self.sel.0,
                        col: self.sel.1,
                        end_row: Some(self.sel_end.0),
                        end_col: Some(self.sel_end.1),
                    },
                );
                if !self.wb.dirty && !self.doc.collab.wb_base_hash.is_empty() {
                    n.set_base_hash(self.doc.collab.wb_base_hash.clone());
                }
            },
        ) {
            Ok(mut n) => {
                if self.net.is_some() || self.doc.collab.room_lost {
                    self.finish_guest_promotion();
                }
                n.lock_secret = lock_secret.clone();
                n.share_secret = share_secret_for_net;
                let port = n.port;
                self.doc.collab.peers_list = vec![(site, self.app.my_name.clone(), (site % 7) as u8)];
                self.doc.collab.last_cursor = Some((self.sheet_idx, self.sel.0, self.sel.1, self.sel_end.0, self.sel_end.1));
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                self.doc.collab.fw_blocked_peer = None;
                self.doc.collab.collab_ui_cache = None;
                self.doc.collab.peer = Some(peer);
                let host_pivots_digest = sheetcore::pivot_sync::pivots_digest(&self.wb);
                self.doc.collab.shift_intro.synced_pivots_digest = Some(host_pivots_digest);
                self.doc.collab.shift_intro.last_known_pivots_digest = Some(host_pivots_digest);
                if let Ok(kp) = self.ensure_audit_keypair() {
                    n.announce_audit_identity(&self.app.my_name, &kp);
                    self.doc.audit.audit_state.peer_identities.insert(
                        site,
                        audit_store::current_author(&self.app.my_name, &kp),
                    );
                }
                if let Some(log) = self.wb.audit.log.as_ref() {
                    n.broadcast_audit_sync(log);
                }
                self.net = Some(n);
                self.undo.begin_host_history(site);
                let ips = session_lock::local_lan_ips();
                let primary_addr = format!("{}:{port}", ips[0]);
                // 在文件旁边放占用卡并拉起独立后台宿主心跳线程：
                // - 非 UNC 路径同步落盘首卡后由后台心跳线程每 5 秒续期；
                // - UNC 路径由可取消的后台心跳线程立即执行首轮落盘（避免阻塞 UI，且退出时同步回收绝不复活死卡）。
                if let Some(p) = self.wb.path.clone() {
                    let peer_count = self
                        .net
                        .as_ref()
                        .and_then(|net| net.host_peer_count())
                        .unwrap_or(1);
                    let peer_counter = self
                        .net
                        .as_ref()
                        .and_then(|net| net.host_peer_counter());
                    let net_alive = self.net.as_ref().map(|net| net.alive_flag());
                    let is_unc = session_lock::is_unc_path(&p);
                    if !is_unc {
                        let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{port}")).collect();
                        let _ = session_lock::write_session_full(
                            &p,
                            &primary_addr,
                            &hosts,
                            &self.app.my_name,
                            &session_id,
                            started_ms,
                            &lock_secret,
                            Some(peer_count),
                        );
                        session_lock::refresh_election(&p, &session_id);
                    }
                    self.stop_host_heartbeat();
                    self.doc.collab.host_heartbeat = Some(HostHeartbeat::start(
                        p,
                        port,
                        self.app.my_name.clone(),
                        session_id.clone(),
                        started_ms,
                        lock_secret.clone(),
                        peer_counter,
                        net_alive,
                        None,
                        is_unc,
                    ));
                    self.doc.collab.lock_beat = Some(std::time::Instant::now());
                }
                if !allow_auto_join {
                    let doc_label = self.tab_title(self.workspace.active_tab);
                    self.status = format!(
                        "已开启单文件共享「{doc_label}」（不共享本地文件夹），点「复制邀请」发给其他用户即可加入"
                    );
                }
                eprintln!("[net] 已开启共享 {primary_addr}");
            }
            Err(e) => {
                if let Some(p) = self.wb.path.as_ref() {
                    session_lock::release_election_for(p, &session_id);
                }
                self.status = format!("共享失败: {e}");
            }
        }
    }

    pub(crate) fn can_auto_share(&self, path: &std::path::Path) -> bool {
        self.doc.collab.auto_share
            && (debug_flags::auto_share_forced() || session_lock::is_network_path(path))
    }

    /// 周期发现与无感故障转移（每 3 秒）：
    /// 1. 即使文件从本机盘符打开，只要同目录出现同事的新鲜占用卡，也立即自动连入；
    /// 2. 共享盘/SMB 共享目录无卡时自动当选宿主；
    /// 3. 原宿主关闭文件或离线后，存活成员自动接任宿主或转连新宿主，全程静默无感。
    #[allow(dead_code)]
    pub(crate) fn auto_discovery_tick(&mut self) {
        if !self.doc.collab.auto_share {
            return;
        }
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        if self.net.is_some() && !self.doc.collab.room_lost {
            return;
        }
        let Some(path) = self.wb.path.clone() else { return };
        let due = self
            .doc.collab.auto_tick
            .map(|t| t.elapsed().as_secs() >= 3)
            .unwrap_or(true);
        if !due {
            return;
        }
        self.doc.collab.auto_tick = Some(std::time::Instant::now());

        // 若此前连接的宿主已退出（room_lost），检查占用卡是已消失/死亡还是已有新同事接任
        if self.doc.collab.room_lost && self.net.is_some() {
            match session_lock::read(&path) {
                None => {
                    if self.can_auto_share(&path) {
                        self.promote_to_host();
                    }
                    return;
                }
                Some(info) if self.is_foreign_lock(&info) => {
                    match session_lock::probe_host_for_file(&path, &info) {
                        session_lock::HostLiveness::Reachable => {
                            let cur_addr = self.net.as_ref().map(|n| n.addr.clone()).unwrap_or_default();
                            let cur_room = self
                                .net
                                .as_ref()
                                .map(|n| n.connected_room_id())
                                .unwrap_or_default();
                            let different_room = (!info.session.is_empty() && info.session != cur_room)
                                || !info.matches_addr(&cur_addr);
                            if different_room {
                                self.join_lock(&info);
                            }
                        }
                        session_lock::HostLiveness::Dead => {
                            if self.can_auto_share(&path) {
                                self.promote_to_host();
                            }
                        }
                        session_lock::HostLiveness::UnreachableButFresh => {}
                    }
                    return;
                }
                _ => return,
            }
        }

        // 同目录下只要发现同事的可达占用卡（含跨机时钟偏差 `!is_fresh`），立即加入；
        // 若对方心跳/文件时钟新鲜但端口超时则写防火墙提示，仅在无卡或确认 Dead 时才自动选主开房。
        if let Some(info) = session_lock::read(&path) {
            if self.is_foreign_lock(&info) {
                match session_lock::probe_host_for_file(&path, &info) {
                    session_lock::HostLiveness::Reachable => {
                        eprintln!("[net] 探测通过，加入 {}", info.host);
                        self.join_lock(&info);
                        return;
                    }
                    session_lock::HostLiveness::UnreachableButFresh => {
                        let spec = info.join_spec();
                        let disp = spec.split(',').next().unwrap_or(&spec);
                        let p_hint = path.clone();
                        let me_hint = self.app.my_name.clone();
                        std::thread::spawn(move || {
                            session_lock::write_join_blocked_hint(&p_hint, &me_hint);
                        });
                        self.status = format!(
                            "检测到其他用户正在打开此文件，但无法连接 {disp}（已在对方顶部提示一键放行防火墙）"
                        );
                        eprintln!("[net] 探测失败 {spec}");
                        return;
                    }
                    session_lock::HostLiveness::Dead => {}
                }
            }
        }
        // 没有卡（或卡确认已死亡）时，仅对共享盘/共享文件夹/同步盘自动选主开房
        if !self.can_auto_share(&path) {
            return;
        }
        self.start_host_with_options(None, true);
    }

    /// 打开文件后自动发现同编人：读文件旁边的占用卡，新鲜就在后台异步连入（0ms 阻塞）
    pub(crate) fn join_lock(&mut self, info: &session_lock::LockInfo) {
        // 自动发现不能用远端快照替换独立编辑或尚未提交的输入。断线访客的操作由重连队列保留。
        if (self.net.is_none() && self.wb.dirty)
            || self.editing.is_some() || self.doc.collab.pending_edit.is_some() || self.editor.dv_alert.is_some()
        {
            return;
        }
        if let Some(reason) = info
            .negotiate_protocol()
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            self.dialogs.collab_chart_app.join_addr = info.host.clone();
            self.handle_protocol_mismatch_rejection(reason);
            return;
        }
        let who = if info.user.is_empty() { info.machine.clone() } else { info.user.clone() };
        self.status = format!("发现 {} 正在查看/编辑此文件，正在自动同步…", who);
        eprintln!("[net] 发现占用卡：{} @ {}", who, info.host);
        let site = rand_site();
        let spec = info.join_spec();
        let (secret, forwardable) = self.join_secret_for(info);
        let base_hash = if !self.wb.dirty {
            self.doc.collab.wb_base_hash.clone()
        } else {
            String::new()
        };
        let expected_session = (!info.session.is_empty()).then(|| info.session.clone());
        match net::join_discovered_with_session(
            site,
            self.app.my_name.clone(),
            self.wb.title(),
            &spec,
            secret,
            base_hash,
            expected_session,
            self.wb.path.clone(),
        ) {
            Ok(mut n) => {
                if !forwardable {
                    n.share_secret.clear();
                }
                self.doc.collab.shared_client_source = self.wb.path.clone().map(|path| (self.doc_uid, path));
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                self.doc.collab.room_lost = false;
                self.doc.collab.collab_ui_cache = None;
                // 从断线的旧会话换到新会话：旧副本里自己的编辑先暂存，快照后补发
                self.stash_own_ops_for_rejoin();
                self.doc.collab.shift_intro.clear_peer_shift_tracking();
                self.doc.collab.peer = Some(Peer::new(site));
                self.doc.collab.peers_list = vec![(site, self.app.my_name.clone(), (site % 7) as u8)];
                n.enable_fast_snapshot_handoff_with_styles(&self.wb.styles);
                self.net = Some(n);
                self.dialogs.collab_chart_app.join_addr = info.host.clone();
                self.status = format!("正在与 {} 实时协同…", who);
                eprintln!("[net] {}", self.status);
            }
            Err(e) => {
                self.status = format!(
                    "{} 正在编辑，但连不上 {}（{}）",
                    who, info.host, e
                );
            }
        }
    }

    /// 自动当选宿主：先抢选主文件，避免两人同时打开时开出两个房间
    pub(crate) fn start_host_auto(&mut self, _path: &std::path::Path) {
        // 绝不按本地墙钟 `!is_fresh` 透传 `takeover_from` 绕过 `UnreachableButFresh` 保护；
        // 真正 Dead 的旧宿主会在 `claim_election_takeover(..., None)` 内按 `liveness == Dead` 原子回收。
        self.start_host_with_options(None, true);
    }

    pub(crate) fn try_auto_join(&mut self) {
        let Some(path) = self.wb.path.clone() else { return };
        if self.net.is_some()
            || !self.doc.collab.auto_share
            || self.wb.dirty
            || self.doc.collab.auto_join_tried.as_ref() == Some(&path)
        {
            return;
        }
        // 即使当前路径是本地盘符，只要目录里已有其他用户的在线占用卡（含跨机时钟偏差导致心跳看似过期但 TCP 可达或文件时钟仍新鲜的情况），
        // 优先加入或提示防火墙受阻，绝不误开第二个宿主。
        if let Some(info) = session_lock::read(&path) {
            if self.is_foreign_lock(&info) {
                if session_lock::is_fresh(&info) {
                    self.doc.collab.auto_join_tried = Some(path.clone());
                    self.join_lock(&info);
                    return;
                }
                match session_lock::probe_host_for_file(&path, &info) {
                    session_lock::HostLiveness::Reachable => {
                        self.doc.collab.auto_join_tried = Some(path.clone());
                        self.join_lock(&info);
                        return;
                    }
                    session_lock::HostLiveness::UnreachableButFresh => {
                        let who = if info.user.is_empty() {
                            info.machine.as_str()
                        } else {
                            info.user.as_str()
                        };
                        let spec = info.join_spec();
                        let disp = spec.split(',').next().unwrap_or(&spec).to_string();
                        let p_hint = path.clone();
                        let me_hint = self.app.my_name.clone();
                        std::thread::spawn(move || {
                            session_lock::write_join_blocked_hint(&p_hint, &me_hint);
                        });
                        self.dialogs.collab_chart_app.join_addr = info.host.clone();
                        self.status = format!(
                            "检测到 {who}（{disp}）正在打开此文件，但无法连接（已在对方顶部提示一键放行防火墙）"
                        );
                        self.doc.collab.auto_join_tried = Some(path.clone());
                        return;
                    }
                    session_lock::HostLiveness::Dead => {}
                }
            }
        }
        if !self.can_auto_share(&path) {
            return;
        }
        self.doc.collab.auto_join_tried = Some(path.clone());
        self.start_host_auto(&path);
    }

    /// 宿主同步心跳（供单测与同步路径调用）：每 5 秒刷新占用卡与选主文件，
    /// 并基于 TCP 探活 + 房间人数优先 + 确定性时间/会话号执行双宿主脑裂裁决。
    pub(crate) fn beat_lock(&mut self) {
        let Some((my_session, my_started_ms, port, lock_secret, my_peers)) = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| {
                let peers = n
                    .host_peer_count()
                    .unwrap_or_else(|| self.doc.collab.peers_list.len().max(1) as u32);
                (
                    n.session_id.clone(),
                    n.started_ms,
                    n.port,
                    n.lock_secret.clone(),
                    peers,
                )
            })
        else {
            return;
        };
        let Some(path) = self.wb.path.clone() else { return };
        let due = self.doc.collab.lock_beat.map(|t| t.elapsed().as_secs() >= 5).unwrap_or(true);
        if !due {
            return;
        }
        let observed = session_lock::read(&path);
        let mut won_tiebreak = false;
        if let Some(existing) = observed.as_ref() {
            if !session_lock::is_owned_by_session(existing, Some(&my_session))
                && session_lock::probe_host_for_file(&path, existing)
                    == session_lock::HostLiveness::Reachable
            {
                if !session_lock::wins_tiebreak_with_peers(
                    my_started_ms,
                    &my_session,
                    Some(my_peers),
                    existing,
                ) {
                    self.demote_conflicting_host(existing);
                    return;
                }
                won_tiebreak = true;
            }
        }
        let ips = session_lock::local_lan_ips();
        let addr = format!("{}:{port}", ips[0]);
        let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{port}")).collect();
        let _ = session_lock::publish_session_card(
            &path,
            &addr,
            &hosts,
            &self.app.my_name,
            &my_session,
            my_started_ms,
            &lock_secret,
            Some(my_peers),
            session_lock::DiscoveryWrite::Heartbeat { observed: observed.as_ref(), won_tiebreak },
        );
        session_lock::refresh_election(&path, &my_session);
        self.doc.collab.lock_beat = Some(std::time::Instant::now());
    }

    /// 轮询当前活动标签页及所有后台挂起标签页的独立宿主心跳线程状态：
    /// 及时更新防火墙受阻提示，并在脑裂裁决落败时立即安全降级（不丢失未保存改动）。
    pub(crate) fn poll_host_heartbeats(&mut self, ctx: &egui::Context) {
        // 1) 活动标签页宿主心跳
        let active_host_info = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .and_then(|n| {
                self.wb.path.clone().map(|path| {
                    (
                        path,
                        n.port,
                        n.session_id.clone(),
                        n.started_ms,
                        n.lock_secret.clone(),
                        n.host_peer_counter(),
                        Some(n.alive_flag()),
                    )
                })
            });
        if let Some((path, port, session_id, started_ms, lock_secret, peer_counter, net_alive)) =
            active_host_info
        {
            let matches_existing = self
                .doc.collab.host_heartbeat
                .as_ref()
                .is_some_and(|hb| hb.path == path && hb.session_id == session_id);
            if !matches_existing {
                self.stop_host_heartbeat();
                self.doc.collab.host_heartbeat = Some(HostHeartbeat::start(
                    path,
                    port,
                    self.app.my_name.clone(),
                    session_id,
                    started_ms,
                    lock_secret,
                    peer_counter,
                    net_alive,
                    Some(ctx.clone()),
                    false,
                ));
            }
            if let Some(hb) = self.doc.collab.host_heartbeat.as_ref() {
                hb.set_wake_ctx(ctx);
                let status = hb.take_status();
                if let Some(fw) = status.fw_blocked_update {
                    self.doc.collab.fw_blocked_peer = fw;
                }
                if let Some(winner) = status.conflict_winner {
                    self.demote_conflicting_host(&winner);
                }
            }
        } else if self.doc.collab.host_heartbeat.is_some() {
            self.stop_host_heartbeat();
        }

        // 2) 后台挂起标签页（TabSlot::Parked）宿主心跳：确保切标签后仍能及时响应脑裂降级
        for tab in &mut self.workspace.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            let parked_host_info = doc
                .core.net
                .as_ref()
                .filter(|n| n.hosting)
                .and_then(|n| {
                    doc.core.wb.path.clone().map(|path| {
                        (
                            path,
                            n.port,
                            n.session_id.clone(),
                            n.started_ms,
                            n.lock_secret.clone(),
                            n.host_peer_counter(),
                            Some(n.alive_flag()),
                        )
                    })
                });
            if let Some((path, port, session_id, started_ms, lock_secret, peer_counter, net_alive)) =
                parked_host_info
            {
                let matches_existing = doc
                    .state.collab.host_heartbeat
                    .as_ref()
                    .is_some_and(|hb| hb.path == path && hb.session_id == session_id);
                if !matches_existing {
                    if let Some(mut old) = doc.state.collab.host_heartbeat.take() {
                        old.stop();
                    }
                    doc.state.collab.host_heartbeat = Some(HostHeartbeat::start(
                        path,
                        port,
                        self.app.my_name.clone(),
                        session_id,
                        started_ms,
                        lock_secret,
                        peer_counter,
                        net_alive,
                        Some(ctx.clone()),
                        false,
                    ));
                }
                let winner = if let Some(hb) = doc.state.collab.host_heartbeat.as_ref() {
                    hb.set_wake_ctx(ctx);
                    hb.take_status().conflict_winner
                } else {
                    None
                };
                if let Some(winner) = winner {
                    Self::demote_parked_conflicting_host(doc, &winner);
                }
            } else if let Some(mut old) = doc.state.collab.host_heartbeat.take() {
                old.stop();
            }
        }
    }

    /// 每 2 秒做的事：宿主由独立后台心跳线程保活；未连网实例在后台线程低频检查"谁在编辑"（UI 线程零网盘 I/O）
    #[allow(dead_code)]
    pub(crate) fn tick_session(&mut self, ctx: &egui::Context) {
        self.poll_host_heartbeats(ctx);
        let hosting = self.net.as_ref().map(|n| n.hosting).unwrap_or(false);
        if hosting {
            self.doc.collab.remote_editor = None;
            return;
        }
        if self.net.is_some() {
            self.doc.collab.remote_editor = None;
            return;
        }
        if let Some(rx) = &self.doc.collab.bg_editor_rx {
            match rx.try_recv() {
                Ok(ed) => {
                    self.doc.collab.remote_editor = ed;
                    self.doc.collab.bg_editor_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.doc.collab.bg_editor_rx = None;
                }
            }
        }
        let due = self
            .doc.collab.lock_beat
            .map(|t| t.elapsed().as_secs() >= 2)
            .unwrap_or(true);
        if !due {
            return;
        }
        self.doc.collab.lock_beat = Some(std::time::Instant::now());
        let Some(path) = self.wb.path.clone() else {
            self.doc.collab.remote_editor = None;
            return;
        };
        let my_sess = self.my_host_session().map(|s| s.to_string());
        let (tx, rx) = std::sync::mpsc::channel();
        self.doc.collab.bg_editor_rx = Some(rx);
        std::thread::spawn(move || {
            let ed = session_lock::read(&path).and_then(|info| {
                if session_lock::is_owned_by_session(&info, my_sess.as_deref()) {
                    return None;
                }
                let live = session_lock::is_fresh(&info)
                    || session_lock::probe_host_for_file(&path, &info)
                        != session_lock::HostLiveness::Dead;
                if !live {
                    None
                } else if info.user.is_empty() {
                    Some(info.machine)
                } else {
                    Some(info.user)
                }
            });
            let _ = tx.send(ed);
        });
    }

    /// 常驻后台会话监控：轮询活动与后台挂起宿主的独立心跳结果，并将发现/故障转移收拢为单个轻量后台线程。
    pub(crate) fn tick_session_monitor(&mut self, ctx: &egui::Context) {
        self.poll_host_heartbeats(ctx);
        let hosting = self.net.as_ref().map(|n| n.hosting).unwrap_or(false);
        let connected = self.net.is_some();
        if hosting || connected || self.wb.path.is_none() {
            self.doc.collab.remote_editor = None;
        }

        let needs_monitor = self.wb.path.is_some() && (!connected || self.doc.collab.room_lost);
        let cur_room_id = self
            .net
            .as_ref()
            .map(|n| n.connected_room_id())
            .unwrap_or_default();
        if self.app.session_monitor.is_none() {
            if !needs_monitor {
                return;
            }
            let cfg = SessionMonitorConfig {
                doc_uid: self.doc_uid,
                path: self.wb.path.clone(),
                auto_share: self.doc.collab.auto_share,
                auto_share_forced: debug_flags::auto_share_forced(),
                connected,
                hosting,
                room_lost: self.doc.collab.room_lost,
                my_session: self.my_host_session().map(|s| s.to_string()),
                cur_addr: self.net.as_ref().map(|n| n.addr.clone()).unwrap_or_default(),
                cur_room_id,
                my_name: self.app.my_name.clone(),
            };
            self.app.session_monitor = Some(SessionMonitor::start(cfg, ctx.clone()));
            return;
        }

        let forced = debug_flags::auto_share_forced();
        let my_session = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.as_str());
        let cur_addr = self.net.as_ref().map(|n| n.addr.as_str()).unwrap_or("");
        let mut events = Vec::new();
        if let Some(mon) = self.app.session_monitor.as_mut() {
            let same_cfg = mon.last_cfg.doc_uid == self.doc_uid
                && mon.last_cfg.path.as_deref() == self.wb.path.as_deref()
                && mon.last_cfg.auto_share == self.doc.collab.auto_share
                && mon.last_cfg.auto_share_forced == forced
                && mon.last_cfg.connected == connected
                && mon.last_cfg.hosting == hosting
                && mon.last_cfg.room_lost == self.doc.collab.room_lost
                && mon.last_cfg.my_session.as_deref() == my_session
                && mon.last_cfg.cur_addr.as_str() == cur_addr
                && mon.last_cfg.cur_room_id.as_str() == cur_room_id.as_str()
                && mon.last_cfg.my_name.as_str() == self.app.my_name.as_str();
            if !same_cfg {
                let cfg = SessionMonitorConfig {
                    doc_uid: self.doc_uid,
                    path: self.wb.path.clone(),
                    auto_share: self.doc.collab.auto_share,
                    auto_share_forced: forced,
                    connected,
                    hosting,
                    room_lost: self.doc.collab.room_lost,
                    my_session: my_session.map(|s| s.to_string()),
                    cur_addr: cur_addr.to_string(),
                    cur_room_id: cur_room_id.clone(),
                    my_name: self.app.my_name.clone(),
                };
                let _ = mon.cmd_tx.send(SessionMonitorCmd::Update(cfg.clone()));
                mon.last_cfg = cfg;
            }
            while let Ok((source, ev)) = mon.evt_rx.try_recv() {
                if source.matches_session_context(&mon.last_cfg) {
                    events.push(ev);
                }
            }
        }
        for ev in events {
            match ev {
                SessionMonitorEvent::RemoteEditor(ed) => {
                    if self.net.is_none() {
                        self.doc.collab.remote_editor = ed;
                    }
                }
                SessionMonitorEvent::FailoverPromote => {
                    if self.doc.collab.room_lost && self.net.is_some() && self.doc.collab.auto_share {
                        self.promote_to_host();
                    }
                }
                SessionMonitorEvent::FailoverJoin(info) => {
                    if self.doc.collab.room_lost && self.net.is_some() && self.doc.collab.auto_share {
                        let cur_addr = self.net.as_ref().map(|n| n.addr.clone()).unwrap_or_default();
                        let cur_room = self
                            .net
                            .as_ref()
                            .map(|n| n.connected_room_id())
                            .unwrap_or_default();
                        let different_room = (!info.session.is_empty() && info.session != cur_room)
                            || !info.matches_addr(&cur_addr);
                        if different_room {
                            self.join_lock(&info);
                        }
                    }
                }
                SessionMonitorEvent::JoinDiscovered(info) => {
                    if self.net.is_none() && self.doc.collab.auto_share {
                        self.join_lock(&info);
                    }
                }
                SessionMonitorEvent::ProbeFailed { disp } => {
                    if self.net.is_none() {
                        self.status = format!(
                            "检测到其他用户正在打开此文件，但无法连接 {disp}（已在对方顶部提示一键放行防火墙）"
                        );
                    }
                }
                SessionMonitorEvent::AutoHost { prev_expired } => {
                    if self.net.is_none() && self.doc.collab.auto_share {
                        self.start_host_with_options(prev_expired.as_deref(), true);
                    }
                }
            }
        }
        // 若本轮事件刚刚通过 AutoHost / FailoverPromote 新建了 HostHeartbeat，立即绑定 wake_ctx 以便空闲窗口被及时唤醒
        if let Some(hb) = self.doc.collab.host_heartbeat.as_ref() {
            hb.set_wake_ctx(ctx);
        }
    }

    pub(crate) fn revert_pending_home_join(&mut self, err_msg: Option<String>) {
        if let Some(msg) = err_msg {
            self.dialogs.collab_chart_app.members_join_error = Some(msg);
        }
        if let Some((uid, created_new_tab, prev_has_open_workbook)) =
            self.workspace.pending_home_join_doc.take()
        {
            if uid == self.doc_uid {
                if created_new_tab && self.workspace.tabs.len() > 1 {
                    self.force_close_tab(self.workspace.active_tab);
                }
                // 恢复进入首页加入前的窗口状态；若仍有多个标签存在，绝不把窗口错标为“未打开工作簿”
                self.workspace.has_open_workbook = prev_has_open_workbook || self.workspace.tabs.len() > 1;
                self.workspace.show_start = true;
                self.dialogs.collab_chart_app.members_open = true;
            }
        }
    }

    pub(crate) fn join_shared(&mut self) {
        self.join_shared_with_mode(true);
    }

    pub(crate) fn join_shared_in_place(&mut self) {
        self.join_shared_with_mode(false);
    }

    pub(crate) fn join_shared_with_mode(&mut self, protect_unrelated_workbook: bool) {
        let raw_input = self.dialogs.collab_chart_app.join_addr.trim().to_string();
        let Some((addr, invite_secret)) = session_lock::parse_share_invite(&raw_input) else {
            let msg = "请粘贴其他用户发来的邀请消息 / cellan:// 邀请码，或填写宿主地址（如 192.168.1.20:7878）".to_string();
            self.status = msg.clone();
            self.dialogs.collab_chart_app.members_join_error = Some(msg);
            return;
        };
        if self.editing.is_some() && !self.finish_pending_edit() {
            return;
        }
        let prev_has_open_workbook = self.workspace.has_open_workbook;
        let started_from_home = self.workspace.show_start || !self.workspace.has_open_workbook;
        let is_invite_link =
            invite_secret.is_some() || raw_input.to_ascii_lowercase().contains("cellan://");
        let matching_lock = self.wb.path.as_ref()
            .filter(|_| !is_invite_link)
            .and_then(|p| session_lock::read(p).map(|info| (p, info)))
            .filter(|(p, info)| {
                info.matches_addr(&addr)
                    && (session_lock::is_fresh(info)
                        || session_lock::probe_host_for_file(p, info)
                            == session_lock::HostLiveness::Reachable)
            })
            .map(|(_, info)| info);
        if let Some(reason) = matching_lock
            .as_ref()
            .and_then(|info| info.negotiate_protocol())
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            self.dialogs.collab_chart_app.join_addr = addr;
            self.handle_protocol_mismatch_rejection(reason);
            return;
        }
        // 切换到新的访客标签之前记录原文件对应的身份和凭据；其他邀请只能使用显式传入的房间口令。
        let source = matching_lock.as_ref().map(|info| {
            (self.wb.title(), self.wb.path.clone(), info.session.clone(), self.join_secret_for(info))
        });
        // 仅当不是粘贴外部邀请链接、当前文件没有尚未同步的独立未保存改动，
        // 且文件旁存在匹配该地址的“新鲜”占用卡时才视为同文档就地接入；
        // 有未保存本地修改时保留原标签并在新标签接收快照，绝不覆盖用户编辑。
        let has_unsynced_local_edits = self.wb.dirty && self.net.is_none();
        let same_shared_doc = source.is_some() && !has_unsynced_local_edits;
        let reconnecting_guest =
            !is_invite_link && !self.workspace.show_start && self.net.as_ref().is_some_and(|n| !n.hosting);
        let current_is_empty_blank = !self.workspace.has_open_workbook
            || (self.wb.path.is_none()
                && !self.wb.dirty
                && self.net.is_none()
                && self.wb.sheets.iter().all(|s| s.used_bounds().is_none()));
        let mut pending_home_join: Option<(u64, bool, bool)> = None;
        if !self.workspace.has_open_workbook {
            let typed_pw = self.doc.collab.room_password.clone();
            self.new_document();
            self.doc.collab.room_password = typed_pw;
            // 鉴权（Welcome）完成前停留在首页与加入面板，避免口令错误或连接失败后把用户丢在空白表
            self.workspace.has_open_workbook = false;
            self.workspace.show_start = true;
            pending_home_join = Some((self.doc_uid, false, prev_has_open_workbook));
        } else if protect_unrelated_workbook
            && !same_shared_doc
            && !current_is_empty_blank
            && !reconnecting_guest
        {
            // 无论输入 cellan:// 邀请码还是普通 IP:端口，只要当前标签是无关工作簿就开新标签，绝不覆盖原表
            let typed_pw = self.doc.collab.room_password.clone();
            self.open_in_new_tab(PathBuf::new());
            self.doc.collab.room_password = typed_pw;
            if started_from_home {
                self.workspace.show_start = true;
                pending_home_join = Some((self.doc_uid, true, prev_has_open_workbook));
            }
        } else if started_from_home {
            self.workspace.show_start = true;
            pending_home_join = Some((self.doc_uid, false, prev_has_open_workbook));
        } else {
            self.workspace.show_start = false;
            self.workspace.has_open_workbook = true;
        }
        self.dialogs.collab_chart_app.join_addr = addr.clone();
        if let Some(sec) = invite_secret {
            self.doc.collab.room_password = sec;
        }
        let site = rand_site();
        let base_hash = if !self.wb.dirty {
            self.doc.collab.wb_base_hash.clone()
        } else {
            String::new()
        };
        let mut forwardable = true;
        let join_res = if let Some((title, path, session, (secret, may_forward))) = source {
            forwardable = may_forward;
            net::join_discovered_with_session(
                site,
                self.app.my_name.clone(),
                title,
                &addr,
                secret,
                base_hash,
                (!session.is_empty()).then_some(session),
                path,
            )
        } else {
            net::join_with_base(
                site,
                self.app.my_name.clone(),
                self.wb.title(),
                &addr,
                self.doc.collab.room_password.trim().to_owned(),
                base_hash,
            )
        };
        match join_res {
            Ok(mut n) => {
                self.dialogs.collab_chart_app.members_join_error = None;
                self.workspace.pending_home_join_doc = pending_home_join;
                if !forwardable {
                    n.share_secret.clear();
                }
                self.doc.collab.shared_client_source = self.wb.path.clone().filter(|_| same_shared_doc)
                    .map(|path| (self.doc_uid, path));
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                self.doc.collab.room_lost = false;
                self.doc.collab.collab_ui_cache = None;
                // 从断线的旧会话换到新会话：旧副本里自己的编辑先暂存，快照后补发
                self.stash_own_ops_for_rejoin();
                self.doc.collab.shift_intro.clear_peer_shift_tracking();
                self.doc.collab.peer = Some(Peer::new(site));
                self.doc.collab.peers_list = vec![(site, self.app.my_name.clone(), (site % 7) as u8)];
                n.enable_fast_snapshot_handoff_with_styles(&self.wb.styles);
                self.net = Some(n);
                self.status = format!("正在后台连接 {addr} …");
            }
            Err(e) => {
                let msg = format!("连接失败: {e}");
                self.status = msg.clone();
                self.workspace.pending_home_join_doc = pending_home_join;
                self.revert_pending_home_join(Some(msg));
            }
        }
    }
}
