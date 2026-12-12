//! 多标签文档停放/激活/切换/重排/关闭、重启会话恢复、窗口标题与单实例状态同步（M2-4b）。

use std::path::PathBuf;

use eframe::egui;
use sheetcore::Workbook;

use crate::debug_flags;
use crate::doc_session::{DocCore, DocSession, DocState, TabSlot};
use crate::document_tasks::DocumentTasks;
use crate::recent;
use crate::single_instance;
use crate::templates;
use crate::update;
use crate::{
    HomeRecentEntry, NoticeAction, NoticeBanner, NoticeLevel, UpdateWorkerMsg,
    drop_large_workbook_and_collect, is_headless_probe_env, next_doc_uid,
};

use super::{DocIoHost, open, save, xlinks};

/// 窗口标题：文件名 + 未保存 + 谁在编辑。
pub(crate) fn update_window_title(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let (c, a) = host.io_mut();
    if c.workspace.show_start {
        let t = update::APP_NAME.to_string();
        if t != *a.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(t.clone()));
            *a.last_title = t;
        }
        return;
    }
    let en = crate::i18n::is_en();
    let name = c
        .wb
        .path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .or_else(|| {
            c.net
                .as_ref()
                .filter(|n| !n.hosting)
                .and_then(|n| n.connected_doc_title())
                .filter(|t| t != "未命名" && t != "Untitled")
        })
        .unwrap_or_else(|| crate::i18n::pick("未命名.xlsx", "Untitled.xlsx").into());
    let mut title = name;
    if c.wb.dirty || c.tasks.saving.is_some() {
        title.push_str(" *");
    }
    let hosting = c.net.as_ref().map(|n| n.hosting).unwrap_or(false);
    let connected = c.net.is_some();
    if connected {
        let total = c.doc.collab.peers_list.len().max(1);
        // 同一台机器上两个进程名字一样，按站点号区分才靠得住
        let my_site = c.net.as_ref().map(|n| n.site).unwrap_or(0);
        let names: Vec<String> = c
            .doc
            .collab
            .peers_list
            .iter()
            .filter(|(site, _, _)| *site != my_site)
            .map(|(_, n, _)| n.clone())
            .collect();
        if total > 1 {
            if en {
                title.push_str(&format!(" · {} collaborating ({})", total, names.join(", ")));
            } else {
                title.push_str(&format!(" · {} 人协作（{}）", total, names.join("、")));
            }
        } else if hosting {
            title.push_str(crate::i18n::pick(
                " · 已共享，等待其他用户加入",
                " · Shared, waiting for peers",
            ));
        } else {
            title.push_str(crate::i18n::pick(
                " · 已加入协作会话",
                " · Connected to shared session",
            ));
        }
    } else if let Some(who) = &c.doc.collab.remote_editor {
        if en {
            title.push_str(&format!(" · {who} is editing"));
        } else {
            title.push_str(&format!(" · {who} 正在编辑"));
        }
    } else {
        let bg_collab = c
            .workspace
            .tabs
            .iter()
            .filter(|tab| matches!(tab, TabSlot::Parked(d) if d.core.net.is_some()))
            .count();
        if bg_collab > 0 {
            if en {
                title.push_str(&format!(" · {bg_collab} background collab"));
            } else {
                title.push_str(&format!(" · 后台 {bg_collab} 个标签协作中"));
            }
        }
    }
    title.push_str(" - CELLAN");
    if title != *a.last_title {
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
        eprintln!("[title] {title}");
        *a.last_title = title;
    }
}

pub(crate) fn sync_instance_state(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let (c, a) = host.io_mut();
    let Some(shared) = a.shared_instance_state else {
        return;
    };
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    a.allow_instance_handoff.hash(&mut h);
    c.wb.path.hash(&mut h);
    c.tasks.open_path.hash(&mut h);
    c.workspace.tabs.len().hash(&mut h);
    for tab in &c.workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            doc.core.wb.path.hash(&mut h);
            doc.core.tasks.open_path.hash(&mut h);
        }
    }
    let fp = h.finish();
    if *a.last_instance_fp == Some(fp) {
        return;
    }
    *a.last_instance_fp = Some(fp);
    let mut files = Vec::new();
    if let Some(p) = &c.wb.path {
        files.push(p.clone());
    }
    if let Some(p) = &c.tasks.open_path {
        files.push(p.clone());
    }
    for tab in &c.workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            if let Some(p) = &doc.core.wb.path {
                files.push(p.clone());
            }
            if let Some(p) = &doc.core.tasks.open_path {
                files.push(p.clone());
            }
        }
    }
    if let Ok(mut st) = shared.lock() {
        st.open_files = files;
        st.accept_new_tab = a.allow_instance_handoff;
        st.wake_ctx = Some(ctx.clone());
    }
}

/// 别的进程双击文件转交给已有窗口：同一文件切到对应标签页，新文件并在新标签打开并唤醒窗口。
pub(crate) fn poll_open_requests(host: &mut impl DocIoHost, ctx: &egui::Context) {
    sync_instance_state(host, ctx);
    let forwarded = {
        let (_, a) = host.io_mut();
        let Some(rx) = a.open_requests else {
            return;
        };
        let mut list = Vec::new();
        while let Ok(path) = rx.try_recv() {
            list.push(path);
        }
        list
    };
    if forwarded.is_empty() {
        return;
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    open::open_multiple_paths(host, forwarded);
    eprintln!("[single] 已将外部打开文件并入多标签页");
    sync_instance_state(host, ctx);
}

/// 注册文件关联（当前用户）。
pub(crate) fn register_file_association(host: &mut impl DocIoHost, make_default: bool) {
    let Ok(exe) = std::env::current_exe() else {
        *host.io_mut().0.status = "无法获取程序路径，注册文件关联失败".into();
        return;
    };
    let res = if make_default {
        single_instance::set_default(&exe)
    } else {
        single_instance::register_association(&exe)
    };
    let msg = match res {
        Ok(_) if make_default => {
            "已登记为 .xlsx/.xlsm/.xls/.csv 的默认打开方式；Windows 可能还会问你一次是否允许".into()
        }
        Ok(_) => "已加入 .xlsx/.xlsm/.xls/.csv 的“打开方式”列表，右键即可选本程序".into(),
        Err(e) => format!("注册关联失败：{e}"),
    };
    eprintln!("[assoc] {msg}");
    *host.io_mut().0.status = msg;
}

/// 若尚未缓存最近文件列表，加载并填充之，并异步触发元信息探测。
pub(crate) fn populate_recent_cache_if_needed(host: &mut impl DocIoHost) {
    if host.io_ref().1.recent_cache.is_some() {
        return;
    }
    let mut paths_to_request = Vec::new();
    let entries: Vec<HomeRecentEntry> = recent::load_entries()
        .into_iter()
        .map(|rec| {
            let path = rec.path;
            let pinned = rec.pinned;
            let raw = path.to_string_lossy();
            let lower_haystack = raw.to_lowercase();
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let short_dir = path
                .parent()
                .map(|d| {
                    let comps: Vec<String> = d
                        .components()
                        .filter(|c| !matches!(c, std::path::Component::RootDir))
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .collect();
                    let n = comps.len();
                    if n > 2 {
                        format!("…/{}/{}", comps[n - 2], comps[n - 1])
                    } else {
                        d.display().to_string()
                    }
                })
                .unwrap_or_default();
            paths_to_request.push(path.clone());
            HomeRecentEntry {
                path,
                lower_haystack,
                name,
                short_dir,
                size_txt: "—".into(),
                mtime_txt: String::new(),
                pinned,
            }
        })
        .collect();
    for p in &paths_to_request {
        host.request_recent_metadata(p);
    }
    *host.io_mut().1.recent_cache = Some(entries);
}

/// 从内置模板（0 = 空白工作簿）创建文档：若当前已有工作簿且非空，则自动挂起并开新标签，绝不覆盖用户已开文件。
pub(crate) fn create_from_template(host: &mut impl DocIoHost, k: usize) {
    if k >= templates::ALL.len() {
        return;
    }
    let has_open = host.io_ref().0.workspace.has_open_workbook;
    if has_open {
        if !host.finish_pending_edit() {
            return;
        }
        host.drop_merge_confirmation();
        host.cancel_bg_recalc_on_switch();
        let is_editing = host.is_editing();
        let untouched_blank = {
            let (c, _) = host.io_ref();
            c.workspace.tabs.len() == 1
                && c.wb.path.is_none()
                && !c.wb.dirty
                && !is_editing
                && c.net.is_none()
                && c.wb.sheets.len() == 1
                && c.wb.sheet(0).used_bounds().is_none()
        };
        if !untouched_blank {
            host.release_lock();
            let parked = park_current(host);
            let (c, _) = host.io_mut();
            let cur = c.workspace.active_tab;
            c.workspace.tabs[cur] = TabSlot::Parked(parked);
            c.workspace.tabs.push(TabSlot::Active);
            c.workspace.active_tab = c.workspace.tabs.len() - 1;
        } else {
            host.detach_session_for_navigation();
        }
    } else {
        host.detach_session_for_navigation();
        let (c, _) = host.io_mut();
        c.workspace.tabs = vec![TabSlot::Active];
        c.workspace.active_tab = 0;
    }
    install_blank_doc_state(host, templates::build(k));
    host.reset_editor_state();
    let deps = {
        let (c, _) = host.io_mut();
        if k > 0 && std::env::var("SC_SEL").is_err() {
            *c.sel = (6, 0);
            *c.sel_end = (6, 0);
        }
        sheetcore::formula::deps::Deps::build(c.wb).into()
    };
    host.set_deps(deps);
    let uid = {
        let (c, _) = host.io_mut();
        c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
        *c.doc_uid = next_doc_uid();
        c.workspace.has_open_workbook = true;
        c.workspace.show_start = false;
        *c.status = if k == 0 {
            "已新建空白工作簿".into()
        } else {
            format!("已从模板新建：{}", templates::ALL[k].name)
        };
        *c.doc_uid
    };
    host.ai_sync_sandbox_mounts(uid);
}

/// 检查更新（手动点击入口）：零弹窗选目录，后台异步探测发版源，发现签名新版则打开一键更新面板。
pub(crate) fn check_update(host: &mut impl DocIoHost) {
    let reopen_dialog = {
        let (c, a) = host.io_mut();
        if a.update_ui.installed_ready_version.is_some()
            || a.update_ui.downloading
            || a.update_ui.available.is_some()
        {
            a.update_ui.dialog_open = true;
            true
        } else if a.update_ui.checking {
            *c.status = "正在检查更新…".into();
            return;
        } else {
            *c.status = "正在检查更新…".into();
            false
        }
    };
    if reopen_dialog {
        host.clear_notice_tag("update_available");
        host.clear_notice_tag("update_downloading");
        host.clear_notice_tag("update_check_result");
        host.clear_notice_tag("update_failed");
        return;
    }
    spawn_update_check(host, true, None);
}

pub(crate) fn spawn_update_check(
    host: &mut impl DocIoHost,
    manual: bool,
    wake: Option<egui::Context>,
) {
    let (_, a) = host.io_mut();
    a.update_ui.checking = true;
    a.update_ui.error = None;
    let (tx, rx) = std::sync::mpsc::channel();
    a.update_ui.rx = Some(rx);
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            update::probe_all_sources,
        ))
        .unwrap_or_else(|_| Err("检查更新后台线程异常退出".into()));
        let _ = tx.send(UpdateWorkerMsg::CheckDone { manual, result });
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
    });
}

pub(crate) fn start_update_install(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let (c, a) = host.io_mut();
    if a.update_ui.downloading {
        return;
    }
    let Some(avail) = a.update_ui.available.clone() else {
        return;
    };
    if !avail.can_auto_install() {
        return;
    }
    a.update_ui.error = None;
    a.update_ui.downloading = true;
    a.update_ui.progress = Some((0, avail.manifest.size.max(1)));

    if let update::UpdateSource::CollabPeer { peer_site, .. } = &avail.source {
        let Some(net) = &*c.net else {
            a.update_ui.downloading = false;
            a.update_ui.error = Some("当前已离开协作会话，无法从协作成员拉取更新".into());
            return;
        };
        if let Err(e) = net.request_peer_update(*peer_site, &avail.manifest) {
            a.update_ui.downloading = false;
            a.update_ui.error = Some(e);
        } else {
            *c.status = format!("正在从协作成员同步 v{} 更新包…", avail.manifest.version);
        }
        return;
    }

    let (tx, rx) = std::sync::mpsc::channel();
    a.update_ui.rx = Some(rx);
    let wake = ctx.clone();
    let ver = avail.manifest.version.clone();
    *c.status = format!("正在下载并校验 v{ver} 更新包…");
    std::thread::spawn(move || {
        let tx_prog = tx.clone();
        let wake_prog = wake.clone();
        let mut last_pct = 0u64;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            update::download_and_verify(&avail, |done, total| {
                let pct = (done.saturating_mul(100)) / total.max(1);
                if done == total || pct >= last_pct.saturating_add(2) {
                    last_pct = pct;
                    let _ = tx_prog.send(UpdateWorkerMsg::Progress {
                        received: done,
                        total,
                    });
                    wake_prog.request_repaint();
                }
            })
            .and_then(|verified_path| update::install_in_place(&verified_path))
        }))
        .unwrap_or_else(|_| Err("安装更新后台线程异常退出".into()));

        match res {
            Ok(_) => {
                let _ = tx.send(UpdateWorkerMsg::InstalledInPlace { version: ver });
            }
            Err(e) => {
                let _ = tx.send(UpdateWorkerMsg::Failed(e));
            }
        }
        wake.request_repaint();
    });
}

pub(crate) fn safe_to_restart_after_update(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    !host.is_editing()
        && c.doc.collab.pending_edit.is_none()
        && c.doc.collab.delegated_save_pending.is_none()
        && !host.editor_has_dv_alert()
        && !save::has_pending_save(host)
        && c.net.is_none()
        && c.workspace.tabs.len() <= 1
        && !host.ai_is_busy()
        && (!c.workspace.has_open_workbook
            || (!c.wb.dirty
                && !c.workspace.tabs.iter().any(|t| {
                    matches!(
                        t,
                        TabSlot::Parked(d)
                            if d.core.wb.dirty
                                || d.state.collab.delegated_save_pending.is_some()
                                || d.state.collab.pending_edit.is_some()
                    )
                })))
}

pub(crate) fn can_manual_restart_after_update(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    !host.is_editing()
        && c.doc.collab.pending_edit.is_none()
        && c.doc.collab.delegated_save_pending.is_none()
        && !host.editor_has_dv_alert()
        && !save::has_pending_save(host)
        && (!c.workspace.has_open_workbook
            || (!c.wb.dirty
                && !c.workspace.tabs.iter().any(|t| {
                    matches!(
                        t,
                        TabSlot::Parked(d)
                            if d.core.wb.dirty
                                || d.state.collab.delegated_save_pending.is_some()
                                || d.state.collab.pending_edit.is_some()
                    )
                })))
}

/// 读取并删除一次性更新重启会话清单，恢复全部标签页与活动标签状态。
pub(crate) fn restore_restart_session(host: &mut impl DocIoHost) -> bool {
    let sess_path = debug_flags::app_dir().join("restart-session.txt");
    let Ok(raw) = std::fs::read_to_string(&sess_path) else {
        return false;
    };
    let _ = std::fs::remove_file(&sess_path);
    let mut active_idx = 0usize;
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("active=") {
            if let Ok(idx) = v.trim().parse::<usize>() {
                active_idx = idx;
            }
        } else if let Some(v) = line.strip_prefix("tab=") {
            let p = PathBuf::from(v.trim());
            if p.exists() && !paths.iter().any(|x| x == &p) {
                paths.push(p);
            }
        }
    }
    if paths.is_empty() {
        return false;
    }
    {
        let (c, _) = host.io_mut();
        c.workspace.has_open_workbook = true;
        c.workspace.show_start = false;
    }
    for (i, p) in paths.iter().enumerate() {
        if i == 0 {
            open::open_path(host, p.clone());
        } else {
            open_in_new_tab(host, p.clone());
        }
    }
    let (tabs_len, cur_active) = {
        let (c, _) = host.io_ref();
        (c.workspace.tabs.len(), c.workspace.active_tab)
    };
    if active_idx < tabs_len && active_idx != cur_active {
        switch_tab(host, active_idx);
    }
    true
}

pub(crate) fn save_restart_session(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    if !c.workspace.has_open_workbook {
        return false;
    }
    let mut lines = Vec::new();
    lines.push(format!("active={}", c.workspace.active_tab));
    for tab in &c.workspace.tabs {
        let path = match tab {
            TabSlot::Active => c.wb.path.as_ref(),
            TabSlot::Parked(d) => d.core.wb.path.as_ref(),
        };
        if let Some(p) = path {
            lines.push(format!("tab={}", p.display()));
        }
    }
    if lines.len() > 1 {
        let p = debug_flags::app_dir().join("restart-session.txt");
        return std::fs::write(p, lines.join("\n")).is_ok();
    }
    false
}

pub(crate) fn restart_for_update_now<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    if !can_manual_restart_after_update(host) {
        *host.io_mut().0.status = "请先保存未保存的工作簿后再重启更新".into();
        return;
    }
    // 若成功写出会话清单，重启进程时不额外再传单文件命令行参数，避免只打开当前文件并遗留未消费的会话文件。
    let saved_session = save_restart_session(host);
    let reopen_path = if saved_session {
        None
    } else {
        host.io_ref().0.wb.path.clone()
    };
    match update::spawn_restarted_process(reopen_path.as_deref()) {
        Ok(()) => {
            // 重启更新前先优雅停止活动与后台标签页的宿主心跳并撤下 `.lock`/`.elect`，
            // 避免新启动进程撞上旧进程的残留卡片或端口占锁。
            host.io_mut().0.doc.collab.pending_exit_reason =
                Some(crate::collab_outbox::SessionExitReason::CloseWindow);
            host.detach_session_for_navigation();
            {
                let (c, _) = host.io_mut();
                for tab in &mut c.workspace.tabs {
                    if let TabSlot::Parked(doc) = tab {
                        doc.state.collab.pending_exit_reason =
                            Some(crate::collab_outbox::SessionExitReason::CloseWindow);
                        H::stop_parked_doc_session(doc);
                        if let Some(report) = doc.state.collab.last_exit_report.take() {
                            c.doc.collab.last_exit_report = Some(report);
                        }
                    }
                }
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        Err(e) => {
            host.io_mut().1.update_ui.error = Some(format!(
                "自动重启失败（{e}）。新版本已完成替换，请手动关闭并重新打开 CELLAN 即可生效。"
            ));
        }
    }
}

pub(crate) fn trigger_restart_into_updated_exe<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    if !safe_to_restart_after_update(host) {
        return;
    }
    restart_for_update_now(host, ctx);
}

/// 清理超过 24 小时的孤立宏执行临时副本（`%TEMP%\sc_macro_run_*`），避免残留又不误删当次结果。
pub(crate) fn cleanup_stale_macro_temp_files() {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(24 * 3600))
        .unwrap_or(std::time::UNIX_EPOCH);
    let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("sc_macro_run_") {
            continue;
        }
        let is_stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if is_stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 启动后后台静默检查一次更新（绝不阻塞首帧、离线静默不报错）并轮询更新任务结果。
pub(crate) fn update_probe<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    let need_spawn_force = {
        let (_, a) = host.io_mut();
        if !*a.update_done {
            let force_probe = debug_flags::is_set("SC_UPDATE_CHECK");
            if force_probe || (!is_headless_probe_env() && !cfg!(test)) {
                *a.update_done = true;
                std::thread::spawn(|| {
                    update::cleanup_old_exe();
                    sheetcore::xlsx::cleanup_stale_workbook_temp_dirs();
                    cleanup_stale_macro_temp_files();
                });
                if force_probe
                    || !update::candidate_http_urls().is_empty()
                    || update::dir().is_some()
                {
                    Some(force_probe)
                } else {
                    None
                }
            } else {
                *a.update_done = true;
                None
            }
        } else {
            None
        }
    };
    if let Some(force_probe) = need_spawn_force {
        spawn_update_check(host, force_probe, Some(ctx.clone()));
    }

    let msgs = {
        let (_, a) = host.io_mut();
        let mut msgs = Vec::new();
        let mut update_rx_disconnected = false;
        if let Some(rx) = &a.update_ui.rx {
            loop {
                match rx.try_recv() {
                    Ok(m) => msgs.push(m),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        update_rx_disconnected = true;
                        break;
                    }
                }
            }
        }
        if update_rx_disconnected {
            a.update_ui.rx = None;
            if msgs.is_empty() && (a.update_ui.checking || a.update_ui.downloading) {
                a.update_ui.checking = false;
                a.update_ui.downloading = false;
                a.update_ui.progress = None;
                a.update_ui.error = Some("检查或下载更新意外中断，请重试".into());
            }
        }
        msgs
    };

    for msg in msgs {
        match msg {
            UpdateWorkerMsg::CheckDone { manual, result } => {
                let mut notice_to_push: Option<NoticeBanner> = None;
                let mut clear_old_update_notices = false;
                {
                    let (c, a) = host.io_mut();
                    a.update_ui.checking = false;
                    match result {
                        Ok(None) => {
                            if manual {
                                let msg_txt = format!("当前已是最新版本 v{}", update::VERSION);
                                *c.status = msg_txt.clone();
                                notice_to_push = Some(NoticeBanner {
                                    level: NoticeLevel::Info,
                                    title: msg_txt,
                                    detail: "已核对所有内网与协作更新源，当前无需升级。".into(),
                                    actions: vec![],
                                    tag: Some("update_check_result"),
                                    target_doc_uid: None,
                                });
                            }
                        }
                        Ok(Some(avail)) => match &avail.source {
                            update::UpdateSource::LegacyNoticeOnly { exe_path } => {
                                let detail = format!(
                                    "发现新版本 {}，但安装包缺少安全签名，请联系管理员重新发布（{}）",
                                    avail.manifest.version,
                                    exe_path.display()
                                );
                                *c.status = detail.clone();
                                if manual {
                                    notice_to_push = Some(NoticeBanner {
                                        level: NoticeLevel::Warn,
                                        title: format!("发现未签名安装包 v{}", avail.manifest.version),
                                        detail,
                                        actions: vec![],
                                        tag: Some("update_check_result"),
                                        target_doc_uid: None,
                                    });
                                }
                            }
                            _ => {
                                let now_secs = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0);
                                let snoozed = a.prefs.update_snoozed_version == avail.manifest.version
                                    && now_secs < a.prefs.update_snoozed_until;
                                let dismissed = snoozed
                                    || a.update_ui.dismissed_version.as_deref()
                                        == Some(avail.manifest.version.as_str());
                                let ver = avail.manifest.version.clone();
                                *c.status = format!(
                                    "发现新版本 v{ver}，可在「检查更新」中一键升级"
                                );
                                a.update_ui.available = Some(avail);
                                if manual || !dismissed {
                                    a.update_ui.dialog_open = true;
                                    clear_old_update_notices = true;
                                }
                            }
                        },
                        Err(e) => {
                            if manual {
                                *c.status = format!("暂未发现可用更新（{e}）");
                                notice_to_push = Some(NoticeBanner {
                                    level: NoticeLevel::Warn,
                                    title: "暂未发现可用更新".into(),
                                    detail: e,
                                    actions: vec![("重试检查".into(), NoticeAction::CheckUpdate)],
                                    tag: Some("update_check_result"),
                                    target_doc_uid: None,
                                });
                            }
                        }
                    }
                }
                if clear_old_update_notices {
                    host.clear_notice_tag("update_available");
                    host.clear_notice_tag("update_check_result");
                }
                if let Some(banner) = notice_to_push {
                    host.set_notice(banner);
                }
            }
            UpdateWorkerMsg::Progress { received, total } => {
                host.io_mut().1.update_ui.progress = Some((received, total));
            }
            UpdateWorkerMsg::InstalledInPlace { version } => {
                {
                    let (_, a) = host.io_mut();
                    a.update_ui.downloading = false;
                    a.update_ui.progress = None;
                    a.update_ui.installed_ready_version = Some(version.clone());
                    *a.update_ready_restart = true;
                }
                host.clear_notice_tag("update_downloading");
                host.clear_notice_tag("update_available");
                if safe_to_restart_after_update(host) && !is_headless_probe_env() {
                    *host.io_mut().0.status = format!("v{version} 更新已完成，正在自动重启…");
                    trigger_restart_into_updated_exe(host, ctx);
                } else {
                    host.set_notice(NoticeBanner {
                        level: NoticeLevel::Info,
                        title: format!("新版本 v{version} 已就地安装完成"),
                        detail: "检测到多个标签页、未保存改动或协作会话，不会强制打断。准备好后点击立即重启生效（自动恢复所有标签页）。".into(),
                        actions: vec![
                            ("立即重启生效".into(), NoticeAction::RestartForUpdate),
                            ("查看更新".into(), NoticeAction::CheckUpdate),
                        ],
                        tag: Some("update_ready"),
                        target_doc_uid: None,
                    });
                    if !is_headless_probe_env() {
                        host.io_mut().1.update_ui.dialog_open = true;
                    }
                }
            }
            UpdateWorkerMsg::Failed(err) => {
                {
                    let (c, a) = host.io_mut();
                    a.update_ui.downloading = false;
                    a.update_ui.progress = None;
                    *c.status = format!("更新失败：{err}");
                    a.update_ui.error = Some(err);
                    a.update_ui.dialog_open = true;
                }
                host.clear_notice_tag("update_downloading");
                host.clear_notice_tag("update_failed");
            }
        }
    }
}

fn retire_discarded_workbook(
    wb: Workbook,
    undo: sheetcore::undo::UndoStack,
    deps: std::sync::Arc<sheetcore::formula::deps::Deps>,
) {
    // Only the three owned payloads are retired. Session teardown and any save or
    // collaboration bookkeeping stay on the UI thread. Parking never comes here.
    crate::recalc_sched::drop_large_deps_and_collect(deps);
    // Even an empty sheet can retain a large paste or deletion in either history stack.
    if undo.depth() != (0, 0) {
        crate::recalc_sched::dispose_large_value(undo);
    }
    drop_large_workbook_and_collect(wb);
}

/// 用全新空白文档状态替换活动工作簿，保留跨标签全局通知（`target_doc_uid == None`）。
pub(crate) fn install_blank_doc_state(host: &mut impl DocIoHost, wb: Workbook) {
    let (c, _) = host.io_mut();
    let carry_global_notice = c
        .doc
        .load
        .notice
        .take()
        .filter(|n| n.target_doc_uid.is_none());
    c.tasks.discard_open_results();
    crate::recalc_sched::cancel_document_recalc(&mut c.doc.calc);
    let old_wb = std::mem::replace(c.wb, wb);
    retire_discarded_workbook(
        old_wb,
        std::mem::take(c.undo),
        std::mem::take(&mut c.doc.calc.deps),
    );
    *c.tasks = DocumentTasks::default();
    *c.net = None;
    *c.doc = DocState::new_for_blank(c.wb);
    c.doc.load.notice = carry_global_notice;
}

/// 在新标签页打开脱离原路径的只读/副本工作簿（供本地备份中心「在新标签打开」复用）。
pub(crate) fn open_detached_workbook_in_new_tab(
    host: &mut impl DocIoHost,
    loaded: Workbook,
    status_msg: String,
    notice: Option<NoticeBanner>,
) {
    let has_open = host.io_ref().0.workspace.has_open_workbook;
    if has_open {
        if !host.finish_pending_edit() {
            return;
        }
        host.drop_merge_confirmation();
        host.cancel_bg_recalc_on_switch();
        let is_editing = host.is_editing();
        let untouched_blank = {
            let (c, _) = host.io_ref();
            c.workspace.tabs.len() == 1
                && c.wb.path.is_none()
                && !c.wb.dirty
                && !is_editing
                && c.net.is_none()
                && c.wb.sheets.len() == 1
                && c.wb.sheet(0).used_bounds().is_none()
        };
        if !untouched_blank {
            host.release_lock();
            let parked = park_current(host);
            let (c, _) = host.io_mut();
            let cur = c.workspace.active_tab;
            c.workspace.tabs[cur] = TabSlot::Parked(parked);
            c.workspace.tabs.push(TabSlot::Active);
            c.workspace.active_tab = c.workspace.tabs.len() - 1;
        } else {
            host.detach_session_for_navigation();
        }
    } else {
        host.detach_session_for_navigation();
        let (c, _) = host.io_mut();
        c.workspace.tabs = vec![TabSlot::Active];
        c.workspace.active_tab = 0;
    }
    install_blank_doc_state(host, loaded);
    host.reset_editor_state();
    let deps = sheetcore::formula::deps::Deps::build(host.io_ref().0.wb).into();
    host.set_deps(deps);
    let (uid, need_recalc) = {
        let (c, _) = host.io_mut();
        c.doc.calc.deps_built = true;
        let has_formulas = !c.doc.calc.manual_calc
            && c.wb.sheets.iter().any(|s| s.has_formulas());
        if has_formulas {
            c.tasks.needs_full = true;
        }
        c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
        *c.doc_uid = next_doc_uid();
        c.workspace.has_open_workbook = true;
        c.workspace.show_start = false;
        *c.status = status_msg;
        (*c.doc_uid, has_formulas)
    };
    if need_recalc {
        host.request_silent_bg_recalc();
    }
    if let Some(mut banner) = notice {
        banner.target_doc_uid = Some(uid);
        host.set_notice(banner);
    }
    host.ai_sync_sandbox_mounts(uid);
}

/// 将已验证的恢复工作簿原地替换到当前活动标签页（保留 `doc_uid` 以便未命名文档延续备份谱系）。
pub(crate) fn replace_active_workbook_with_restored(
    host: &mut impl DocIoHost,
    loaded: Workbook,
    status_msg: String,
    notice: Option<NoticeBanner>,
) {
    host.release_lock();
    host.finish_pivot_refreshes_before_park();
    host.clear_transient_on_doc_switch(false);
    host.invalidate_caches_on_doc_switch();
    host.drop_merge_confirmation();
    host.cancel_bg_recalc_on_switch();
    install_blank_doc_state(host, loaded);
    host.reset_editor_state();
    let deps = sheetcore::formula::deps::Deps::build(host.io_ref().0.wb).into();
    host.set_deps(deps);
    let uid = {
        let (c, _) = host.io_mut();
        c.doc.calc.deps_built = true;
        c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
        c.workspace.has_open_workbook = true;
        c.workspace.show_start = false;
        *c.status = status_msg;
        *c.doc_uid
    };
    if let Some(mut banner) = notice {
        banner.target_doc_uid = Some(uid);
        host.set_notice(banner);
    }
    host.ai_sync_sandbox_mounts(uid);
}

/// 把当前文档从活动槽位“取下来”，打包为统一 `DocSession`。
pub(crate) fn park_current(host: &mut impl DocIoHost) -> Box<DocSession> {
    park_current_inner(host, false)
}

pub(crate) fn park_current_inner(host: &mut impl DocIoHost, preserve_edit: bool) -> Box<DocSession> {
    host.park_pivot_refreshes();
    host.clear_transient_on_doc_switch(preserve_edit);
    host.invalidate_caches_on_doc_switch();
    let deps_built_before = host.io_ref().0.doc.calc.deps_built;
    // Never park a tab with unflushed `pending_dep_updates` marked `deps_built = true`.
    let parked_deps_built = if deps_built_before && !host.flush_pending_dep_updates() {
        host.io_mut().0.doc.calc.pending_dep_updates.clear();
        false
    } else {
        deps_built_before
    };
    let (c, _) = host.io_mut();
    let title = crate::collab_session::doc_title_with_remote(
        c.wb,
        c.tasks.open_path.as_ref(),
        c.net.as_ref(),
        false,
    );
    c.doc.calc.deps_built = parked_deps_built;
    c.tasks.schedule.park(c.workspace.wb_epoch);
    if c.tasks.open_rx.is_some()
        && (!c.doc.calc.open_edited_keys.is_empty() || c.doc.calc.open_edited_keys_overflow)
    {
        c.tasks.open_tracked_revs.clear();
        c.tasks.open_baseline_fp = None;
    }
    c.doc.calc.open_edited_keys.clear();
    c.doc.calc.open_edited_keys_overflow = false;
    c.doc.compact_transient_on_park();
    c.tasks.compact_transient_buffers();
    if c.workspace
        .pending_home_join_doc
        .is_some_and(|(uid, _, _)| uid == *c.doc_uid)
    {
        c.workspace.pending_home_join_doc = None;
    }
    let carry_global_notice = if c
        .doc
        .load
        .notice
        .as_ref()
        .is_some_and(|n| n.target_doc_uid.is_none())
    {
        c.doc.load.notice.take()
    } else {
        if c.doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.target_doc_uid != Some(*c.doc_uid))
        {
            c.doc.load.notice = None;
        }
        None
    };
    let core = DocCore {
        wb: std::mem::replace(c.wb, Workbook::new_blank()),
        undo: std::mem::replace(c.undo, sheetcore::undo::UndoStack::new()),
        sheet_idx: std::mem::replace(c.sheet_idx, 0),
        sel: std::mem::replace(c.sel, (0, 0)),
        sel_end: std::mem::replace(c.sel_end, (0, 0)),
        doc_gen: std::mem::replace(c.doc_gen, 0),
        doc_uid: *c.doc_uid,
        tasks: std::mem::take(c.tasks),
        net: c.net.take(),
    };
    let mut fresh_state = DocState::new_for_blank(c.wb);
    fresh_state.load.notice = carry_global_notice;
    let state = std::mem::replace(c.doc, fresh_state);
    Box::new(DocSession { title, core, state })
}

/// 把一份挂起的文档装到活动槽位上。
pub(crate) fn activate_parked(host: &mut impl DocIoHost, doc: Box<DocSession>) {
    activate_parked_inner(host, doc, false);
}

pub(crate) fn activate_parked_inner(
    host: &mut impl DocIoHost,
    doc: Box<DocSession>,
    preserve_edit: bool,
) {
    host.clear_transient_on_doc_switch(preserve_edit);
    host.invalidate_caches_on_doc_switch();
    let (doc_uid, net_is_none) = {
        let (c, _) = host.io_mut();
        let carry_global_notice = c
            .doc
            .load
            .notice
            .take()
            .filter(|n| n.target_doc_uid.is_none());
        let DocSession {
            title: _,
            core,
            mut state,
        } = *doc;
        let DocCore {
            wb,
            undo,
            sheet_idx,
            sel,
            sel_end,
            doc_gen,
            doc_uid,
            tasks,
            net,
        } = core;
        state.calc.manual_calc = wb.calc_manual;
        state.calc.open_edited_keys.clear();
        state.calc.open_edited_keys_overflow = false;
        state.view.zoom = state.view.zoom.clamp(0.1, 4.0);
        state.collab.clear_transient_on_park();
        if state.load.notice.is_none() {
            state.load.notice = carry_global_notice;
        }
        *c.wb = wb;
        *c.undo = undo;
        *c.sheet_idx = sheet_idx;
        *c.sel = sel;
        *c.sel_end = sel_end;
        *c.doc_gen = doc_gen;
        *c.doc_uid = doc_uid;
        *c.tasks = tasks;
        *c.net = net;
        *c.doc = state;
        c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
        c.tasks.schedule.activate(c.workspace.wb_epoch);
        if let Some(pending) = c.doc.collab.pending_host_start.as_mut() {
            if pending.doc_uid == *c.doc_uid && pending.path == c.wb.path {
                pending.wb_epoch = c.workspace.wb_epoch;
            }
        }
        c.doc.collab.history_last_epoch = c.workspace.wb_epoch;
        c.doc.calc.last_seen_coord_epoch = c.wb.coord_epoch();
        c.workspace.confirm_close_target = None;
        (*c.doc_uid, c.net.is_none())
    };
    host.restore_pivot_refreshes();
    host.ai_sync_sandbox_mounts(doc_uid);
    if !preserve_edit {
        host.cancel_edit();
    }
    if !preserve_edit && net_is_none {
        host.try_auto_join();
    }
}

/// 跨工作簿公式点选 / 向导拾取期间切换活动文档槽位（不中断编辑态，并妥善保存/恢复源文档单元格协作锁）。
pub(crate) fn swap_active_tab_preserving_edit(host: &mut impl DocIoHost, idx: usize) -> bool {
    let (tabs_len, active_tab, cur_uid) = {
        let (c, _) = host.io_ref();
        (c.workspace.tabs.len(), c.workspace.active_tab, c.doc_uid)
    };
    if idx >= tabs_len {
        return false;
    }
    if idx == active_tab {
        return true;
    }
    if host.edit_doc_uid() == Some(cur_uid) {
        let (my_l, req_l) = {
            let (c, _) = host.io_mut();
            (c.doc.collab.my_lock.take(), c.doc.collab.requested_lock.take())
        };
        host.save_edit_origin_locks(my_l, req_l);
    }
    host.drop_merge_confirmation();
    host.cancel_bg_recalc_on_switch();
    let parked = park_current_inner(host, true);
    let target = {
        let (c, _) = host.io_mut();
        let cur = c.workspace.active_tab;
        c.workspace.tabs[cur] = TabSlot::Parked(parked);
        let target = std::mem::replace(&mut c.workspace.tabs[idx], TabSlot::Active);
        c.workspace.active_tab = idx;
        target
    };
    if let TabSlot::Parked(doc) = target {
        activate_parked_inner(host, doc, true);
    }
    let new_uid = host.io_ref().0.doc_uid;
    if host.edit_doc_uid() == Some(new_uid) {
        if let Some((my_l, req_l)) = host.take_edit_origin_locks() {
            let (c, _) = host.io_mut();
            c.doc.collab.my_lock = my_l;
            c.doc.collab.requested_lock = req_l;
        }
    }
    let (_, a) = host.io_mut();
    *a.xlink_bg_rx = None;
    *a.xlink_last_check = None;
    true
}

/// 顶部工作簿标签点击与 `Ctrl+Tab` 入口：
/// 公式编辑中（以 `=` 开头）或函数向导区域拾取中切换标签页时保持编辑态，进入跨工作簿点选引用模式。
pub(crate) fn switch_tab_for_ref(host: &mut impl DocIoHost, idx: usize) {
    let (active_tab, tabs_len) = {
        let (c, _) = host.io_ref();
        (c.workspace.active_tab, c.workspace.tabs.len())
    };
    if idx == active_tab || idx >= tabs_len {
        return;
    }
    let formula_edit = host.editing_is_formula();
    let wiz_picking = host.wiz_pick_active();
    if !formula_edit && !wiz_picking {
        switch_tab(host, idx);
        return;
    }
    if formula_edit {
        let (uid, sheet, sel) = {
            let (c, _) = host.io_mut();
            (*c.doc_uid, *c.sheet_idx, *c.sel)
        };
        host.get_or_insert_edit_origin(uid, sheet, sel);
    }
    if !swap_active_tab_preserving_edit(host, idx) {
        return;
    }
    host.clear_formula_pick_state();
    if formula_edit {
        let show_fb = host.io_mut().1.show_formula_bar;
        let move_to_fx = show_fb && !host.is_on_edit_origin();
        host.focus_editing_for_cross_book_ref(move_to_fx);
        let title = tab_title(host, idx);
        let status = if host.is_on_edit_origin_doc() {
            format!("已切回 {title}（继续编辑公式）")
        } else {
            let back = host.edit_origin_label();
            format!("跨工作簿点选引用（回车写回 {back}）")
        };
        *host.io_mut().0.status = status;
    } else {
        let title = tab_title(host, idx);
        *host.io_mut().0.status = format!("已切到 {title}（拖选区域后松手填入参数）");
    }
}

/// 切到某个标签。
pub(crate) fn switch_tab(host: &mut impl DocIoHost, idx: usize) {
    let (active_tab, tabs_len) = {
        let (c, _) = host.io_ref();
        (c.workspace.active_tab, c.workspace.tabs.len())
    };
    if idx == active_tab || idx >= tabs_len {
        return;
    }
    if !host.finish_pending_edit() {
        return;
    }
    // 切文档标签时保留后台标签的局域网协作会话，仅释放本机当前单元格编辑锁
    host.release_lock();
    host.drop_merge_confirmation();
    host.cancel_bg_recalc_on_switch();
    let parked = park_current(host);
    let target = {
        let (c, _) = host.io_mut();
        let cur = c.workspace.active_tab;
        c.workspace.tabs[cur] = TabSlot::Parked(parked);
        let target = std::mem::replace(&mut c.workspace.tabs[idx], TabSlot::Active);
        c.workspace.active_tab = idx;
        target
    };
    if let TabSlot::Parked(doc) = target {
        activate_parked(host, doc);
    }
    let cancelled_update = {
        let (_, a) = host.io_mut();
        *a.xlink_last_check = None;
        a.xlink_bg_rx.take().is_some_and(|w| w.is_manual())
    };
    let synced = xlinks::sync_xlinks_from_open_tabs(host, None);
    let title = tab_title(host, idx);
    *host.io_mut().0.status = if cancelled_update {
        if crate::i18n::is_en() {
            format!("Switched to {title}. Previous workbook link update cancelled.")
        } else {
            format!("已切到 {title}，原工作簿的外部链接更新已取消")
        }
    } else if synced.is_empty() {
        format!("已切到 {title}")
    } else {
        format!("已切到 {title}（已实时同步外部链接：{}）", synced.join("、"))
    };
}

pub(crate) fn tab_title(host: &impl DocIoHost, idx: usize) -> String {
    let (c, _) = host.io_ref();
    match c.workspace.tabs.get(idx) {
        Some(TabSlot::Active) => c
            .wb
            .path
            .as_ref()
            .or(c.tasks.open_path.as_ref())
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .or_else(|| {
                c.net
                    .as_ref()
                    .filter(|n| !n.hosting)
                    .and_then(|n| n.connected_doc_title())
                    .filter(|t| t != "未命名" && t != "Untitled")
                    .map(|t| {
                        if crate::i18n::is_en() {
                            format!("{t} (Shared)")
                        } else {
                            format!("{t}（共享）")
                        }
                    })
            })
            .unwrap_or_else(|| crate::i18n::pick("未命名", "Untitled").into()),
        Some(TabSlot::Parked(p)) => {
            if p.core.wb.path.is_none()
                && p.core.tasks.open_path.is_none()
                && p.core
                    .net
                    .as_ref()
                    .is_some_and(|n| !n.hosting && n.connected_doc_title().is_some())
            {
                crate::collab_session::doc_title_with_remote(
                    &p.core.wb,
                    p.core.tasks.open_path.as_ref(),
                    p.core.net.as_ref(),
                    crate::i18n::is_en(),
                )
            } else if p.title == "未命名" && crate::i18n::is_en() {
                "Untitled".into()
            } else {
                p.title.clone()
            }
        }
        None => String::new(),
    }
}

pub(crate) fn tab_uid(host: &impl DocIoHost, idx: usize) -> Option<u64> {
    let (c, _) = host.io_ref();
    match c.workspace.tabs.get(idx)? {
        TabSlot::Active => Some(c.doc_uid),
        TabSlot::Parked(p) => Some(p.core.doc_uid),
    }
}

/// 拖拽重排顶部文档标签页（仅调整槽位顺序，不切换当前文档，也不触碰工作簿内容或撤销栈）。
pub(crate) fn move_tab(host: &mut impl DocIoHost, from: usize, to: usize) -> bool {
    let (c, _) = host.io_mut();
    if from == to || from >= c.workspace.tabs.len() || to >= c.workspace.tabs.len() {
        return false;
    }
    let slot = c.workspace.tabs.remove(from);
    c.workspace.tabs.insert(to, slot);
    if c.workspace.active_tab == from {
        c.workspace.active_tab = to;
    } else if from < c.workspace.active_tab && c.workspace.active_tab <= to {
        c.workspace.active_tab -= 1;
    } else if to <= c.workspace.active_tab && c.workspace.active_tab < from {
        c.workspace.active_tab += 1;
    }
    true
}

/// 在新标签里打开文件（若文件已在某个标签打开则直接切过去保留未保存改动；冷启动尚未打开工作簿时直接复用首个槽位）。
pub(crate) fn open_in_new_tab(host: &mut impl DocIoHost, path: PathBuf) {
    if !path.as_os_str().is_empty() && open::focus_existing_tab_by_path(host, &path) {
        return;
    }
    open_in_new_tab_after_check(host, path);
}

pub(super) fn open_in_new_tab_after_check(host: &mut impl DocIoHost, path: PathBuf) {
    if !host.finish_pending_edit() {
        return;
    }
    host.release_lock();
    host.drop_merge_confirmation();
    host.cancel_bg_recalc_on_switch();
    let has_open = {
        let (c, _) = host.io_mut();
        c.workspace.show_start = false;
        c.workspace.has_open_workbook
    };
    if !has_open {
        host.detach_session_for_navigation();
        let (c, _) = host.io_mut();
        c.workspace.has_open_workbook = true;
        c.workspace.tabs = vec![TabSlot::Active];
        c.workspace.active_tab = 0;
    } else {
        let parked = park_current(host);
        let (c, _) = host.io_mut();
        let cur = c.workspace.active_tab;
        c.workspace.tabs[cur] = TabSlot::Parked(parked);
        c.workspace.tabs.push(TabSlot::Active);
        c.workspace.active_tab = c.workspace.tabs.len() - 1;
    }
    if path.as_os_str().is_empty() {
        install_blank_doc_state(host, Workbook::new_blank());
        host.reset_editor_state();
        let uid = {
            let (c, _) = host.io_mut();
            c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
            *c.doc_uid = next_doc_uid();
            *c.status = "已新建标签".into();
            *c.doc_uid
        };
        host.ai_sync_sandbox_mounts(uid);
    } else {
        host.reset_editor_state();
        // The old document keeps its uid while this placeholder is loading.
        // Give the placeholder its own identity before it can be parked/reordered.
        *host.io_mut().0.doc_uid = next_doc_uid();
        open::open_path_in_new_slot(host, path);
    }
}

pub(crate) fn find_tab_by_uid(host: &impl DocIoHost, uid: u64) -> Option<usize> {
    let (c, _) = host.io_ref();
    c.workspace.tabs.iter().position(|tab| match tab {
        TabSlot::Active => c.doc_uid == uid,
        TabSlot::Parked(doc) => doc.core.doc_uid == uid,
    })
}

/// UI 入口（顶栏文档标签 ×、Ctrl+W、文件菜单/功能区关闭）调用的标签关闭请求：
/// 存在未保存更改时弹出“保存 / 不保存 / 取消”确认（不静默覆盖原文件）；正在保存中的标签待落盘后关闭。
pub(crate) fn request_close_tab<H: DocIoHost>(host: &mut H, idx: usize) {
    if idx >= host.io_ref().0.workspace.tabs.len() {
        return;
    }
    let (c, _) = host.io_ref();
    let exporting = match &c.workspace.tabs[idx] {
        TabSlot::Active => c.tasks.csv_export.is_some(),
        TabSlot::Parked(doc) => doc.core.tasks.csv_export.is_some(),
    };
    if exporting {
        *host.io_mut().0.status = crate::i18n::pick(
            "正在导出 CSV，完成后可关闭此标签", "Wait for CSV export to finish before closing this tab.",
        ).into();
        return;
    }
    if host.workbook_draft_window(tab_uid(host, idx)).is_some() {
        *host.io_mut().0.status = "请先在独立窗口确认或取消正在编辑的单元格".into();
        return;
    }
    if host.tab_has_queued_edits(idx) {
        if idx != host.io_ref().0.workspace.active_tab {
            switch_tab(host, idx);
        }
        *host.io_mut().0.status =
            "此工作簿有待主持人确认的编辑，确认后可关闭，也可在状态栏处理排队的编辑".into();
        return;
    }
    let pivot_running = host.pivot_bg_running();
    let active_delegated = host.is_delegated_collab_client();
    let active_covers = host.host_receipt_covers_workbook();
    enum CloseDecision {
        Return,
        ForceClose,
        Pause(u64, Option<String>),
        SaveClosing,
    }
    let decision = {
        let (c, _) = host.io_mut();
        let (uid, dirty, saving, has_reorder, delegated, covers) = match &c.workspace.tabs[idx] {
            TabSlot::Active => (
                *c.doc_uid,
                c.wb.dirty,
                c.tasks.saving.is_some(),
                c.tasks.reorder.is_some() || pivot_running
                    || c.net.as_ref().is_some_and(|n| n.has_pending_host_writes()),
                active_delegated,
                active_covers,
            ),
            TabSlot::Parked(doc) => (
                doc.core.doc_uid,
                doc.core.wb.dirty,
                doc.core.tasks.saving.is_some(),
                doc.core.tasks.reorder.is_some() || doc.state.calc.parked_pivot.is_some()
                    || doc.core.net.as_ref().is_some_and(|n| n.has_pending_host_writes()),
                crate::collab_session::is_doc_delegated_collab_client(
                    doc.core.doc_uid,
                    doc.core.wb.path.as_ref(),
                    doc.core.net.as_ref(),
                    &doc.state.collab,
                ),
                crate::collab_session::doc_host_receipt_covers_workbook(
                    doc.core.doc_uid,
                    doc.core.doc_gen,
                    &doc.core.wb,
                    &doc.state.collab,
                ),
            ),
        };
        if c.workspace.tab_close_confirm == Some(uid) {
            CloseDecision::Return
        } else {
            if saving {
                c.workspace.close_confirmed_uids.insert(uid);
            }
            if !dirty && !saving && !has_reorder {
                CloseDecision::ForceClose
            } else if !saving
                && !c.workspace.close_confirmed_uids.contains(&uid)
                && std::env::var_os("SC_NO_CLOSE_PROMPT").is_none()
            {
                let err = if delegated && !covers {
                    Some("本地改动超出了主持人可确认的单元格内容，请另存副本。".into())
                } else {
                    None
                };
                CloseDecision::Pause(uid, err)
            } else {
                if !c.workspace.pending_tab_closes.contains(&uid) {
                    c.workspace.pending_tab_closes.push(uid);
                }
                if c.workspace.tab_close_confirm.is_none()
                    && c.workspace.pending_tab_closes.first() == Some(&uid)
                {
                    CloseDecision::SaveClosing
                } else {
                    CloseDecision::Return
                }
            }
        }
    };
    match decision {
        CloseDecision::Return => {}
        CloseDecision::ForceClose => force_close_tab(host, idx),
        CloseDecision::Pause(uid, err) => save::pause_close(host, uid, err),
        CloseDecision::SaveClosing => save::save_closing_document(host, idx, false),
    }
}

/// 关掉某个标签（供底层测试钩子与二次确认复用）。
#[cfg(test)]
pub(crate) fn close_tab<H: DocIoHost>(host: &mut H, idx: usize) {
    let (tabs_len, active_tab, saving) = {
        let (c, _) = host.io_ref();
        let tabs_len = c.workspace.tabs.len();
        if idx >= tabs_len {
            return;
        }
        let saving = if idx == c.workspace.active_tab {
            c.tasks.saving.is_some()
        } else {
            matches!(&c.workspace.tabs[idx], TabSlot::Parked(doc) if doc.core.tasks.saving.is_some())
        };
        (tabs_len, c.workspace.active_tab, saving)
    };
    let _ = tabs_len;
    if saving {
        *host.io_mut().0.status = "此文件仍在保存，完成后再关闭标签".into();
        return;
    }
    if idx == active_tab && !host.finish_pending_edit() {
        return;
    }
    let (dirty, generation) = {
        let (c, _) = host.io_mut();
        match &c.workspace.tabs[idx] {
            TabSlot::Active => (c.wb.dirty, *c.doc_gen),
            TabSlot::Parked(doc) => (doc.core.wb.dirty, doc.core.doc_gen),
        }
    };
    if dirty && !confirm_discard(host, idx, generation) {
        return;
    }
    force_close_tab(host, idx);
}

pub(crate) fn force_close_tab<H: DocIoHost>(host: &mut H, mut idx: usize) {
    let Some(closing_uid) = tab_uid(host, idx) else {
        return;
    };
    if host.workbook_draft_window(Some(closing_uid)).is_some() {
        *host.io_mut().0.status = "请先在独立窗口确认或取消正在编辑的单元格".into();
        return;
    }
    {
        if host.edit_doc_uid() == Some(closing_uid) {
            host.cancel_edit();
        } else if idx == host.io_ref().0.workspace.active_tab
            && host.is_editing()
            && !host.is_on_edit_origin_doc()
        {
            host.return_to_edit_origin();
            let (uid, sheet, sel) = {
                let (c, _) = host.io_mut();
                (*c.doc_uid, *c.sheet_idx, *c.sel)
            };
            host.set_edit_origin(uid, sheet, sel);
        }
        if host.fn_wizard_orig_doc_uid() == Some(closing_uid) {
            host.clear_fn_wizard();
        } else if idx == host.io_ref().0.workspace.active_tab
            && host.wiz_pick_active()
            && let Some(orig_uid) = host.fn_wizard_orig_doc_uid()
            && orig_uid != closing_uid
            && let Some(orig_ti) = find_tab_by_uid(host, orig_uid)
        {
            let _ = swap_active_tab_preserving_edit(host, orig_ti);
        }
        let Some(new_idx) = find_tab_by_uid(host, closing_uid) else {
            return;
        };
        idx = new_idx;
        let (c, a) = host.io_mut();
        c.workspace
            .split_grids
            .retain(|(doc, _), _| *doc != closing_uid);
        c.doc
            .collab
            .synced_tables
            .retain(|&(doc, _), _| doc != closing_uid);
        c.doc
            .collab
            .synced_validations
            .retain(|&(doc, _), _| doc != closing_uid);
        c.doc
            .collab
            .synced_cf
            .retain(|&(doc, _), _| doc != closing_uid);
        c.doc
            .collab
            .synced_record_metadata
            .retain(|&(doc, _), _| doc != closing_uid);
        c.doc
            .collab
            .synced_structural_meta
            .retain(|&(doc, _), _| doc != closing_uid);
        if c.doc
            .collab
            .synced_names
            .as_ref()
            .is_some_and(|(doc, _, _)| *doc == closing_uid)
        {
            c.doc.collab.synced_names = None;
        }
        c.doc
            .collab
            .rejoin_pivot_outbox
            .retain(|e| e.doc_uid != closing_uid);
        a.xlink_stamps.retain(|&(doc, _), _| doc != closing_uid);
        a.xlink_resolved.retain(|&(doc, _), _| doc != closing_uid);
        a.xlink_tab_gens
            .retain(|&(doc, _), stamp| doc != closing_uid && stamp.source_uid != closing_uid);
        a.xlink_tab_uids
            .retain(|&(doc, _), src| doc != closing_uid && *src != closing_uid);
        a.xlinks_trusted_docs.remove(&closing_uid);
    }
    let (is_active, only_one) = {
        let (c, _) = host.io_ref();
        (idx == c.workspace.active_tab, c.workspace.tabs.len() == 1)
    };
    if is_active {
        host.clear_cancelled_offline_drafts();
        host.io_mut().0.doc.collab.pending_exit_reason =
            Some(crate::collab_outbox::SessionExitReason::CloseActiveTab);
        host.detach_session_for_navigation();
    }
    if only_one {
        host.cancel_bg_recalc_on_switch();
        install_blank_doc_state(host, Workbook::new_blank());
        host.reset_editor_state();
        host.forget_closed_doc_caches(closing_uid);
        let uid = {
            let (c, _) = host.io_mut();
            c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
            *c.doc_uid = next_doc_uid();
            c.workspace.has_open_workbook = false;
            c.workspace.show_start = true;
            c.workspace.confirm_close_target = None;
            c.workspace.tab_close_confirm = None;
            c.workspace.pending_tab_closes.clear();
            *c.status = "已关闭工作簿".into();
            *c.doc_uid
        };
        host.ai_sync_sandbox_mounts(uid);
        return;
    }
    if is_active {
        let target = {
            let (c, _) = host.io_mut();
            c.tasks.discard_open_results();
            crate::recalc_sched::cancel_document_recalc(&mut c.doc.calc);
            let old_wb = std::mem::replace(c.wb, Workbook::new_blank());
            retire_discarded_workbook(
                old_wb,
                std::mem::take(c.undo),
                std::mem::take(&mut c.doc.calc.deps),
            );
            c.workspace.tabs.remove(idx);
            if c.workspace.active_tab > idx || c.workspace.active_tab >= c.workspace.tabs.len() {
                c.workspace.active_tab = c.workspace.active_tab.saturating_sub(1);
            }
            let cur = c.workspace.active_tab;
            std::mem::replace(&mut c.workspace.tabs[cur], TabSlot::Active)
        };
        if let TabSlot::Parked(doc) = target {
            activate_parked(host, doc);
        }
    } else {
        let (c, _) = host.io_mut();
        let removed = c.workspace.tabs.remove(idx);
        if let TabSlot::Parked(mut doc) = removed {
            doc.state.collab.pending_exit_reason =
                Some(crate::collab_outbox::SessionExitReason::CloseBackgroundTab);
            H::stop_parked_doc_session(&mut doc);
            if let Some(report) = doc.state.collab.last_exit_report.take() {
                c.doc.collab.last_exit_report = Some(report);
            }
            doc.core.tasks.discard_open_results();
            crate::recalc_sched::cancel_document_recalc(&mut doc.state.calc);
            retire_discarded_workbook(doc.core.wb, doc.core.undo, doc.state.calc.deps);
        }
        if c.workspace.active_tab > idx {
            c.workspace.active_tab -= 1;
        }
    }
    // Activating the next tab first stashes the outgoing sheet. Evict only after that handoff.
    host.forget_closed_doc_caches(closing_uid);
    host.io_mut().0.workspace.confirm_close_target = None;
}

/// 关标签前的未保存确认（暂时用状态栏提示 + 二次点击）。
#[cfg(test)]
pub(crate) fn confirm_discard(host: &mut impl DocIoHost, idx: usize, generation: u64) -> bool {
    let title = tab_title(host, idx);
    let (c, _) = host.io_mut();
    if c.workspace.confirm_close_target == Some((idx, generation)) {
        c.workspace.confirm_close_target = None;
        return true;
    }
    c.workspace.confirm_close_target = Some((idx, generation));
    *c.status = format!("{title} 有未保存的改动，再点一次此标签的 × 确认丢弃");
    false
}
