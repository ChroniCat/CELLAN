//! 多标签文档停放/激活/切换/重排/关闭、重启会话恢复、窗口标题与单实例状态同步（M2-4b）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, atomic::AtomicBool};
use std::time::{Duration, Instant};

use eframe::egui;
use sheetcore::Workbook;

use crate::debug_flags;
use crate::doc_session::{DocCore, DocSession, DocState, TabSlot};
use crate::recent;
use crate::single_instance;
use crate::templates;
use crate::update;
use crate::{
    HomeRecentEntry, NoticeAction, NoticeBanner, NoticeLevel, UpdateWorkerMsg,
    drop_large_workbook_and_collect, is_headless_probe_env, next_doc_uid,
};

use super::{DocIoHost, open, save, xlinks};

pub(crate) mod recent_rename;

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
        .or_else(|| {
            c.wb.draft_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|_| c.wb.title())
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
    } else if let Some(who) = c
        .doc
        .collab
        .foreign_host_for_path(c.wb.path.as_ref())
        .map(|b| {
            if !b.user.trim().is_empty() {
                b.user.trim()
            } else {
                b.host.trim()
            }
        })
        .filter(|s| !s.is_empty())
        .or_else(|| {
            c.tasks
                .foreign_host_autosave_paused_for(c.wb.path.as_ref())
                .then(|| c.tasks.autosave_paused_for_foreign_host.as_deref())
                .flatten()
                .map(|p| {
                    if !p.user.trim().is_empty() {
                        p.user.trim()
                    } else {
                        p.host.trim()
                    }
                })
                .filter(|s| !s.is_empty())
        })
        .or(c.doc.collab.remote_editor.as_deref())
    {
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
    if make_default {
        register_default_in_background(host, move || single_instance::set_default(&exe));
    } else {
        register_in_background(host, false, move || {
            single_instance::register_association(&exe)
        });
    }
}

/// 每次登记要启动十几个 `reg.exe`，在后台执行，完成后由 [`poll_file_association`] 报告结果。
fn register_status_in_background(
    host: &mut impl DocIoHost,
    run_msg: impl FnOnce() -> String + Send + 'static,
) {
    let (c, _) = host.io_mut();
    if c.workspace.association_rx.is_some() {
        *c.status = "上一次文件关联登记还没完成，请稍候…".into();
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    c.workspace.association_rx = Some(rx);
    *c.status = "正在登记文件关联…".into();
    crate::bg_gate::spawn_named("cellan-file-association", move || {
        let msg = run_msg();
        eprintln!("[assoc] {msg}");
        let _ = tx.send(msg);
    });
}

pub(crate) fn register_default_in_background(
    host: &mut impl DocIoHost,
    register: impl FnOnce() -> std::io::Result<single_instance::DefaultAssociationReport>
        + Send
        + 'static,
) {
    register_status_in_background(host, move || match register() {
        Ok(report) => report.format_status_message(),
        Err(e) => format!("注册关联失败：{e}"),
    });
}

fn register_in_background(
    host: &mut impl DocIoHost,
    make_default: bool,
    register: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) {
    register_status_in_background(host, move || match register() {
        Ok(_) if make_default => {
            "已登记为 .xlsx/.xlsm/.xls/.csv 的默认打开方式；Windows 可能还会问你一次是否允许".into()
        }
        Ok(_) => "已加入 .xlsx/.xlsm/.xls/.csv 的“打开方式”列表，右键即可选本程序".into(),
        Err(e) => format!("注册关联失败：{e}"),
    });
}

pub(crate) fn poll_file_association(host: &mut impl DocIoHost, ctx: &egui::Context) {
    use std::sync::mpsc::TryRecvError;
    let (c, _) = host.io_mut();
    let Some(rx) = &c.workspace.association_rx else { return };
    let msg = match rx.try_recv() {
        Ok(msg) => msg,
        Err(TryRecvError::Empty) => {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        Err(TryRecvError::Disconnected) => "注册关联失败：后台任务意外中断".into(),
    };
    c.workspace.association_rx = None;
    *c.status = msg;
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
                .map(format_recent_short_dir)
                .unwrap_or_default();
            paths_to_request.push(path.clone());
            HomeRecentEntry {
                path,
                lower_haystack,
                name,
                short_dir,
                size_txt: "—".into(),
                modified_ms: None,
                pinned,
            }
        })
        .collect();
    for p in &paths_to_request {
        host.request_recent_metadata(p);
    }
    *host.io_mut().1.recent_cache = Some(entries);
}

/// 将最近文件的父目录格式化为 Windows 原生反斜杠的中间省略路径，
/// 保留盘符或 UNC 根并在悬停时由调用方展示完整路径（如 `D:\…\2026\Q1`、`\\nas\share\…\Q1`）。
pub(crate) fn format_recent_short_dir(dir: &std::path::Path) -> String {
    let raw = dir.to_string_lossy();
    let cleaned = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let normalized = cleaned.replace('/', r"\");
    let path = std::path::Path::new(&normalized);
    let mut prefix: Option<String> = None;
    let mut has_root = false;
    let mut normals: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_string_lossy().into_owned());
            }
            std::path::Component::RootDir => {
                has_root = true;
            }
            std::path::Component::Normal(s) => {
                normals.push(s.to_string_lossy().into_owned());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => normals.push("..".to_string()),
        }
    }
    let n = normals.len();
    if let Some(pre) = prefix {
        if n == 0 {
            return if has_root && !pre.starts_with(r"\\") {
                format!(r"{pre}\")
            } else {
                pre
            };
        }
        if n <= 2 {
            return format!(r"{pre}\{}", normals.join(r"\"));
        }
        return format!(r"{pre}\…\{}\{}", normals[n - 2], normals[n - 1]);
    }
    if n > 2 {
        format!(r"…\{}\{}", normals[n - 2], normals[n - 1])
    } else if has_root {
        format!(r"\{}", normals.join(r"\"))
    } else {
        normals.join(r"\")
    }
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
        if !is_untouched_blank(host) {
            host.release_lock();
            let parked = park_current(host);
            let (c, _) = host.io_mut();
            let cur = c.workspace.active_tab;
            c.workspace.tabs[cur] = TabSlot::Parked(parked);
            c.workspace.tabs.push(TabSlot::Active);
            c.workspace.active_tab = c.workspace.tabs.len() - 1;
        } else {
            let old_uid = host.io_ref().0.doc_uid;
            host.detach_session_for_navigation();
            host.invalidate_caches_on_doc_switch();
            host.forget_closed_doc_caches(old_uid);
        }
    } else {
        let old_uid = host.io_ref().0.doc_uid;
        host.detach_session_for_navigation();
        host.invalidate_caches_on_doc_switch();
        host.forget_closed_doc_caches(old_uid);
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
    if a.update_ui.checking || a.update_ui.downloading || a.update_ui.installed_ready_version.is_some() {
        return;
    }
    a.update_ui.checking = true;
    a.update_ui.next_check = Some(Instant::now() + Duration::from_secs(300));
    let (tx, rx) = std::sync::mpsc::channel();
    a.update_ui.rx = Some(rx);
    let (floor, avoid) = a.update_ui.probe_preferences(manual, Instant::now());
    let public_due = a.update_ui.channels.public_due(manual, Instant::now());
    crate::bg_gate::spawn_named("cellan-doc-io-tabs", move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || update::channels::probe(floor.as_deref(), avoid.as_ref(), public_due),
        ))
        .unwrap_or_else(|_| Err("检查更新后台线程异常退出".into()));
        let _ = tx.send(UpdateWorkerMsg::CheckDone { manual, result });
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
    });
}

fn update_peer<'a>(c: &'a super::DocIoCore<'_>, owner: Option<u64>) -> Option<&'a crate::net::Net> {
    if owner == Some(*c.doc_uid) {
        c.net.as_ref()
    } else {
        c.workspace.tabs.iter().find_map(|tab| match tab {
            TabSlot::Parked(doc) if Some(doc.core.doc_uid) == owner => doc.core.net.as_ref(),
            _ => None,
        })
    }
}

pub(crate) fn start_update_install(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let (c, a) = host.io_mut();
    if a.update_ui.downloading || a.update_ui.installed_ready_version.is_some() {
        return;
    }
    let Some(avail) = a.update_ui.available.clone() else {
        return;
    };
    if !avail.can_auto_install() || !update::is_newer(&avail.manifest.version, update::VERSION) {
        return;
    }
    // The user accepted this exact offer. Ignore any outstanding check result.
    a.update_ui.rx = None;
    a.update_ui.checking = false;
    a.update_ui.error = None;
    a.update_ui.downloading = true;
    a.update_ui.channels.download_failed = false;
    a.update_ui.installing = false;
    a.update_ui.progress = Some((0, avail.manifest.size.max(1)));
    a.update_ui.download_attempt = None;

    if let update::UpdateSource::CollabPeer { peer_site, .. } = &avail.source {
        let net = update_peer(&c, a.update_ui.peer_doc_uid);
        let Some(net) = net else {
            a.update_ui.fail_download("协作会话已断开，请重新检查更新源。".into());
            return;
        };
        match net.request_peer_update(*peer_site, &avail.manifest) {
            Err(e) => a.update_ui.fail_download(e),
            Ok(attempt) => {
                a.update_ui.peer_transfer = Some((attempt, Instant::now()));
                *c.status = format!("正在从协作成员同步 v{} 更新包…", avail.manifest.version);
            }
        }
        return;
    }

    let (tx, rx) = std::sync::mpsc::channel();
    a.update_ui.rx = Some(rx);
    let attempt = update::DownloadAttempt::new();
    a.update_ui.download_attempt = Some(attempt.clone());
    let wake = ctx.clone();
    let ver = avail.manifest.version.clone();
    *c.status = format!("正在下载并校验 v{ver} 更新包…");
    crate::bg_gate::spawn_named("cellan-doc-io-tabs", move || {
        let tx_prog = tx.clone();
        let wake_prog = wake.clone();
        let mut last_pct = 0u64;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            update::download_for_attempt(&avail, &attempt, |done, total| {
                let pct = (done.saturating_mul(100)) / total.max(1);
                // 从头重下时进度会回退，也要如实显示。
                if done == total || pct < last_pct || pct >= last_pct.saturating_add(2) {
                    last_pct = pct;
                    let _ = tx_prog.send(UpdateWorkerMsg::Progress {
                        received: done,
                        total,
                    });
                    wake_prog.request_repaint();
                }
            })
            .and_then(|verified_path| {
                if !attempt.try_install() {
                    // Only this attempt owns this verified staging file.
                    let _ = std::fs::remove_file(&verified_path);
                    return Err("已取消更新下载".into());
                }
                // A cancellation racing the notification must now leave the receiver intact.
                let _ = tx.send(UpdateWorkerMsg::Installing);
                wake.request_repaint();
                update::install_in_place(&verified_path)
            })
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

/// The only open workbook is new and empty, so another one may take its place.
/// Text still being typed in its own window belongs to it and keeps it open.
fn is_untouched_blank(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    c.workspace.tabs.len() == 1
        && c.wb.path.is_none()
        && c.wb.draft_title.is_none()
        && !c.wb.dirty
        && !host.is_editing()
        && host.workbook_draft_window(Some(c.doc_uid)).is_none()
        && c.net.is_none()
        && c.wb.sheets.len() == 1
        && c.wb.sheet(0).used_bounds().is_none()
}

pub(crate) fn safe_to_restart_after_update(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    c.net.is_none() && c.workspace.tabs.len() <= 1 && can_manual_restart_after_update(host)
}

pub(crate) fn can_manual_restart_after_update(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    !host.is_editing()
        && !host.is_note_editing()
        && !host.editor_has_dv_alert()
        && host.workbook_draft_window(None).is_none()
        && !host.has_shape_text_draft()
        && !host.has_resign_dialog()
        && !host.ai_is_busy()
        && !host.backup_busy()
        && !host.has_pending_update_writes()
        && !host.pivot_bg_running()
        && !save::has_pending_save(host)
        && !host.has_pending_file_output()
        && c.workspace.tab_close_confirm.is_none()
        && !c.workspace.save_all_before_exit
        && c.tasks.open_rx.is_none()
        && !crate::mandatory_update::needs_active_tab(c.tasks, c.doc)
        && c.doc.collab.pending_edit.is_none()
        && c.doc.collab.delegated_save_pending.is_none()
        && (!c.workspace.has_open_workbook || !c.wb.dirty)
        && !c.workspace.tabs.iter().enumerate().any(|(i, tab)| {
            host.tab_has_queued_edits(i) || matches!(tab, TabSlot::Parked(d)
                if d.core.wb.dirty
                    || d.core.tasks.open_rx.is_some()
                    || crate::mandatory_update::needs_active_tab(&d.core.tasks, &d.state)
                    || d.state.calc.parked_pivot.is_some()
                    || d.state.collab.delegated_save_pending.is_some()
                    || d.state.collab.pending_edit.is_some())
        })
}

/// 读取并删除一次性更新重启会话清单，恢复全部标签页与活动标签状态。
pub(crate) fn restore_restart_session(host: &mut impl DocIoHost) -> bool {
    // 新版带上父进程单独交付的清单名，旧版沿用固定文件名。
    let name = std::env::args().find_map(|a| a.strip_prefix("--restart-session=").map(str::to_owned));
    restore_session_file(host, name.as_deref().unwrap_or("restart-session.txt"))
}

fn restore_session_file(host: &mut impl DocIoHost, name: &str) -> bool {
    if name == "none" {
        return false;
    }
    if name != "restart-session.txt" {
        let Some((pid, id)) = name.strip_prefix("restart-session-")
            .and_then(|s| s.strip_suffix(".txt")).and_then(|s| s.split_once('-'))
        else { return false };
        if pid.parse::<u32>().is_err() || id.parse::<u128>().is_err() {
            return false;
        }
    }
    let sess_path = debug_flags::app_dir().join(name);
    let Ok(raw) = std::fs::read_to_string(&sess_path) else {
        return false;
    };
    if std::fs::remove_file(&sess_path).is_err() {
        return false;
    }
    let mut active_idx = 0usize;
    let mut paths: Vec<PathBuf> = Vec::new();
    // A missing file is left to the open worker. Its tab says so, and the others still open.
    let mut slots = Vec::new();
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("active=") {
            if let Ok(idx) = v.trim().parse::<usize>() {
                active_idx = idx;
            }
        } else if let Some(v) = line.strip_prefix("tab=") {
            let p = PathBuf::from(v.trim());
            slots.push(paths.iter().position(|x| x == &p).unwrap_or(paths.len()));
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    if paths.is_empty() {
        return false;
    }
    active_idx = slots.get(active_idx).copied().unwrap_or(0);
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

/// 导出旧版格式，保留已有清单。新版自动重启始终使用本次启动独有的名称。
pub(crate) fn save_restart_session(host: &impl DocIoHost) -> bool {
    let Some(data) = restart_session_text(host) else { return false };
    write_restart_session("restart-session.txt", &data).is_ok()
}

fn write_restart_session(name: &str, data: &str) -> std::io::Result<()> {
    use std::io::Write;
    let dir = debug_flags::app_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(name);
    let mut file = std::fs::File::create_new(&path)?;
    if let Err(e) = file.write_all(data.as_bytes()).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

fn prepare_restart_session(host: &impl DocIoHost) -> std::io::Result<Option<String>> {
    let Some(data) = restart_session_text(host) else { return Ok(None) };
    let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_nanos();
    let pid = std::process::id();
    for id in epoch..epoch+32 {
        let name = format!("restart-session-{pid}-{id}.txt");
        match write_restart_session(&name, &data) {
            Ok(()) => return Ok(Some(name)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

fn restart_session_text(host: &impl DocIoHost) -> Option<String> {
    let (c, _) = host.io_ref();
    if !c.workspace.has_open_workbook {
        return None;
    }
    let mut lines = Vec::new();
    let has_file = |tab: &TabSlot| match tab {
        TabSlot::Active => c.wb.path.is_some(),
        TabSlot::Parked(d) => d.core.wb.path.is_some(),
    };
    // Blank tabs are not listed, so they must not be counted either.
    let before = &c.workspace.tabs[..c.workspace.active_tab.min(c.workspace.tabs.len())];
    lines.push(format!("active={}", before.iter().filter(|tab| has_file(tab)).count()));
    for tab in &c.workspace.tabs {
        let path = match tab {
            TabSlot::Active => c.wb.path.as_ref(),
            TabSlot::Parked(d) => d.core.wb.path.as_ref(),
        };
        if let Some(p) = path {
            lines.push(format!("tab={}", p.display()));
        }
    }
    (lines.len() > 1).then(|| lines.join("\n"))
}

/// 保存指定标签页的上次打开位置（加载中或未落盘的空白文档自动跳过）。
pub(crate) fn save_tab_position(host: &mut impl DocIoHost, idx: usize) {
    let pos = {
        let (c, _) = host.io_mut();
        if !c.workspace.has_open_workbook {
            return;
        }
        match c.workspace.tabs.get(idx) {
            Some(TabSlot::Active) => crate::open_positions::capture_from_doc(
                c.wb,
                *c.sheet_idx,
                *c.sel,
                c.doc.view.scroll,
                &c.doc.view.sheet_views,
                c.tasks.open_rx.is_some() || c.tasks.open_path.is_some(),
            ),
            Some(TabSlot::Parked(doc)) => crate::open_positions::capture_from_doc(
                &doc.core.wb,
                doc.core.sheet_idx,
                doc.core.sel,
                doc.state.view.scroll,
                &doc.state.view.sheet_views,
                doc.core.tasks.open_rx.is_some() || doc.core.tasks.open_path.is_some(),
            ),
            None => None,
        }
    };
    if let Some(pos) = pos {
        crate::open_positions::save_position(pos);
    }
}

/// 批量保存所有已打开标签页的上次打开位置（用于退出窗口、更新重启等生命周期边界）。
pub(crate) fn save_all_open_tab_positions(host: &mut impl DocIoHost) {
    let (c, _) = host.io_mut();
    crate::open_positions::save_workspace_tabs(
        c.workspace.has_open_workbook,
        &c.workspace.tabs,
        c.wb,
        *c.sheet_idx,
        *c.sel,
        c.doc.view.scroll,
        &c.doc.view.sheet_views,
        c.tasks.open_rx.is_some() || c.tasks.open_path.is_some(),
    );
}

pub(crate) fn restart_for_update_now<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    if !can_manual_restart_after_update(host) {
        *host.io_mut().0.status = "请先保存未保存的工作簿后再重启更新".into();
        return;
    }
    save_all_open_tab_positions(host);
    // 若成功写出会话清单，重启进程时不额外再传单文件命令行参数，避免只打开当前文件并遗留未消费的会话文件。
    let session = match prepare_restart_session(host) {
        Ok(s) => s,
        Err(e) => {
            host.io_mut().1.update_ui.error = Some(format!("无法保存重启标签清单（{e}），请稍后重试"));
            return;
        }
    };
    let reopen_path = if session.is_some() { None } else { host.io_ref().0.wb.path.clone() };
    match update::spawn_restarted_process(reopen_path.as_deref(), session.as_deref()) {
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
            if let Some(name) = session {
                let _ = std::fs::remove_file(debug_flags::app_dir().join(name));
            }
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

/// 启动时及运行期间异步检查。离线或未签名的结果不会触发强制更新。
pub(crate) fn update_probe<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    let auto_probe = !cfg!(test) && (!cfg!(debug_assertions) || !is_headless_probe_env());
    let need_spawn_force = {
        let (_, a) = host.io_mut();
        if !*a.update_done {
            let force_probe = debug_flags::is_set("SC_UPDATE_CHECK");
            if force_probe || auto_probe {
                *a.update_done = true;
                crate::bg_gate::spawn_named("cellan-doc-io-tabs", || {
                    update::cleanup_old_exe();
                    sheetcore::xlsx::cleanup_stale_workbook_temp_dirs();
                    cleanup_stale_macro_temp_files();
                });
                a.update_ui.restore_required_update();
                if auto_probe && !is_headless_probe_env() {
                    a.update_ui.channels.start(ctx);
                }
                // Public-only installations may have no configured HTTP URL or share.
                Some(force_probe)
            } else {
                *a.update_done = true;
                None
            }
        } else {
            None
        }
    };
    let (c, a) = host.io_mut();
    let ui = a.update_ui;
    if let Some(attempt) = ui.check_peer_timeout(Instant::now())
        && let Some(net) = update_peer(&c, ui.peer_doc_uid)
    {
        net.cancel_peer_update(attempt);
    }
    if ui.checking {
        ctx.request_repaint_after(Duration::from_millis(250));
    }
    if auto_probe && !ui.downloading && ui.installed_ready_version.is_none()
        && let Some(nearby) = ui.channels.nearby()
        && ui.available.as_ref().is_none_or(|old| {
            update::is_newer(&nearby.manifest.version, &old.manifest.version)
                || matches!(old.source, update::UpdateSource::PendingSource)
        })
        && ui.offer(nearby, None)
    {
        *c.status = "局域网内发现新版，请点击「立即更新」。".into();
    }
    let pending_source = ui.available.as_ref()
        .is_some_and(|a| matches!(a.source, update::UpdateSource::PendingSource));
    if (!ui.required() || pending_source) && !ui.checking {
        if let Some(force_probe) = need_spawn_force {
            spawn_update_check(host, force_probe, Some(ctx.clone()));
        } else if let Some(next) = ui.next_check {
            let delay = next.saturating_duration_since(Instant::now());
            if delay.is_zero() && auto_probe {
                spawn_update_check(host, false, Some(ctx.clone()));
            } else {
                ctx.request_repaint_after(delay);
            }
        }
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
            if (a.update_ui.checking || a.update_ui.downloading)
                && msgs.iter().all(|m| {
                    matches!(m, UpdateWorkerMsg::Progress { .. } | UpdateWorkerMsg::Installing)
                })
            {
                msgs.push(UpdateWorkerMsg::Failed("检查或下载更新意外中断，请重试".into()));
            }
        }
        msgs
    };

    if !msgs.is_empty() {
        ctx.request_repaint();
    }
    for msg in msgs {
        match msg {
            UpdateWorkerMsg::CheckDone { manual, result } => {
                let mut notice_to_push: Option<NoticeBanner> = None;
                let mut clear_old_update_notices = false;
                {
                    let (c, a) = host.io_mut();
                    a.update_ui.checking = false;
                    a.update_ui.rx = None;
                    if a.update_ui.required() {
                        if let Ok(Some(offer)) = result
                            && a.update_ui.offer(offer, None)
                        {
                            *c.status = "已找到可用的新版，请点击「立即更新」。".into();
                        } else if manual {
                            a.update_ui.error = Some("暂未发现其他可用来源。请重试，或联系管理员获取新版安装包。".into());
                        }
                        continue;
                    }
                    match result {
                        Ok(None) => {
                            if manual {
                                let msg_txt = format!("暂未发现比 v{} 更新的可用版本", update::VERSION);
                                *c.status = msg_txt.clone();
                                notice_to_push = Some(NoticeBanner {
                                    level: NoticeLevel::Info,
                                    title: msg_txt,
                                    detail: "已检查可用的更新源，离线来源会在后台重试。".into(),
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
                                let ver = avail.manifest.version.clone();
                                if a.update_ui.offer(avail, None) {
                                    *c.status = format!("发现新版本 v{ver}，请先更新再继续使用。");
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
            UpdateWorkerMsg::Installing => host.io_mut().1.update_ui.installing = true,
            UpdateWorkerMsg::InstalledInPlace { version } => {
                {
                    let (_, a) = host.io_mut();
                    a.update_ui.downloading = false;
                    a.update_ui.progress = None;
                    a.update_ui.rx = None;
                    a.update_ui.error = None;
                    a.update_ui.available = None;
                    a.update_ui.download_attempt = None;
                    a.update_ui.installed_ready_version = Some(version.clone());
                    a.update_ui.dialog_open = true;
                    *a.update_ready_restart = true;
                }
                host.clear_notice_tag("update_downloading");
                host.clear_notice_tag("update_available");
                if !cfg!(test) && safe_to_restart_after_update(host) && !is_headless_probe_env() {
                    *host.io_mut().0.status = format!("v{version} 更新已完成，正在自动重启…");
                    trigger_restart_into_updated_exe(host, ctx);
                }
            }
            UpdateWorkerMsg::Failed(err) => {
                {
                    let (c, a) = host.io_mut();
                    a.update_ui.rx = None;
                    a.update_ui.checking = false;
                    *c.status = format!("更新失败：{err}");
                    a.update_ui.fail_download(err);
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
    c.workspace.doc_tab_rename = None;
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
    *c.tasks = Box::default();
    *c.net = None;
    *c.doc = Box::new(DocState::new_for_blank(c.wb));
    c.doc.calc.manual_calc = c.wb.calc_manual;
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
        if !is_untouched_blank(host) {
            host.release_lock();
            let parked = park_current(host);
            let (c, _) = host.io_mut();
            let cur = c.workspace.active_tab;
            c.workspace.tabs[cur] = TabSlot::Parked(parked);
            c.workspace.tabs.push(TabSlot::Active);
            c.workspace.active_tab = c.workspace.tabs.len() - 1;
        } else {
            let old_uid = host.io_ref().0.doc_uid;
            host.detach_session_for_navigation();
            host.invalidate_caches_on_doc_switch();
            host.forget_closed_doc_caches(old_uid);
        }
    } else {
        let old_uid = host.io_ref().0.doc_uid;
        host.detach_session_for_navigation();
        host.invalidate_caches_on_doc_switch();
        host.forget_closed_doc_caches(old_uid);
        let (c, _) = host.io_mut();
        c.workspace.tabs = vec![TabSlot::Active];
        c.workspace.active_tab = 0;
    }
    install_blank_doc_state(host, loaded);
    host.reset_editor_state();
    install_workbook_view(host);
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
    let old_uid = host.io_ref().0.doc_uid;
    host.release_lock();
    host.finish_pivot_refreshes_before_park();
    host.on_workbook_replaced_in_place();
    host.clear_transient_on_doc_switch(false);
    host.invalidate_caches_on_doc_switch();
    host.drop_merge_confirmation();
    host.cancel_bg_recalc_on_switch();
    install_blank_doc_state(host, loaded);
    host.reset_editor_state();
    // Evict derived caches bound to the outgoing workbook while keeping `doc_uid`
    // unchanged for unnamed-document backup lineage.
    host.forget_closed_doc_caches(old_uid);
    install_workbook_view(host);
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

/// Restore the workbook's own visible sheet and per-sheet selection
/// when there is no local path history (templates, copies and recovery).
pub(crate) fn install_workbook_view(host: &mut impl DocIoHost) {
    let reveal_sel = {
        let (c, a) = host.io_mut();
        let resolved =
            crate::open_positions::resolve_open_view(c.wb, a.prefs.grid_density, None);
        *c.sheet_idx = resolved.sheet_idx;
        *c.sel = resolved.sel;
        *c.sel_end = resolved.sel;
        c.doc.view.scroll = resolved.scroll;
        c.doc.view.zoom = resolved.zoom;
        c.doc.view.show_gridlines = resolved.show_gridlines;
        c.doc.view.show_headings = resolved.show_headings;
        c.doc.view.sheet_views = resolved.sheet_views;
        resolved.reveal_sel
    };
    host.set_reveal_probe_selection(reveal_sel);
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
    c.workspace.doc_tab_rename = None;
    // Background recalc on the outgoing tab was just cancelled (`cancel_bg_recalc_on_switch`),
    // and `resume_save_after_calculation` only polls the active tab. Convert a pending
    // `save_after_recalc` into `manual_save_queued` so the parked tab's manual save still
    // dispatches cleanly in the background without stranding tab rename or autosave pacing.
    if c.tasks.save_after_recalc {
        c.tasks.save_after_recalc = false;
        if c.wb.dirty {
            c.tasks.manual_save_queued = true;
        }
    }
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
    c.doc
        .load
        .notice_queue
        .retain(|n| n.target_doc_uid.is_none() || n.target_doc_uid == Some(*c.doc_uid));
    if c.doc.load.notice.is_none() && !c.doc.load.notice_queue.is_empty() {
        c.doc.load.dismiss_notice();
    }
    let mut parked = DocSession::new_blank_boxed(title);
    let DocSession { core, state, .. } = parked.as_mut();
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
    std::mem::swap(c.wb, wb);
    std::mem::swap(c.undo, undo);
    std::mem::swap(c.sheet_idx, sheet_idx);
    std::mem::swap(c.sel, sel);
    std::mem::swap(c.sel_end, sel_end);
    std::mem::swap(c.doc_gen, doc_gen);
    *doc_uid = *c.doc_uid;
    std::mem::swap(c.tasks, tasks);
    std::mem::swap(c.net, net);
    std::mem::swap(c.doc, state);
    c.doc.load.notice = carry_global_notice;
    parked
}

/// 把一份挂起的文档装到活动槽位上。
pub(crate) fn activate_parked(host: &mut impl DocIoHost, doc: Box<DocSession>) {
    activate_parked_inner(host, doc, false);
}

pub(crate) fn activate_parked_inner(
    host: &mut impl DocIoHost,
    mut doc: Box<DocSession>,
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
        {
            let DocSession {
                title: _,
                core,
                state,
            } = doc.as_mut();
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
            if state.load.notice.is_none() && !state.load.notice_queue.is_empty() {
                state.load.dismiss_notice();
            }
            if let Some(g) = carry_global_notice {
                state.load.push_notice(g);
            }
            std::mem::swap(c.wb, wb);
            std::mem::swap(c.undo, undo);
            std::mem::swap(c.sheet_idx, sheet_idx);
            std::mem::swap(c.sel, sel);
            std::mem::swap(c.sel_end, sel_end);
            std::mem::swap(c.doc_gen, doc_gen);
            *c.doc_uid = *doc_uid;
            std::mem::swap(c.tasks, tasks);
            std::mem::swap(c.net, net);
            std::mem::swap(c.doc, state);
        }
        drop(doc);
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
    if !preserve_edit && net_is_none && host.io_ref().0.tasks.member_join.is_none() {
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
    // During a member reload this slot still shows the outgoing document.
    // Let its parked loader finish before a formula can pick the replacement.
    if matches!(&host.io_ref().0.workspace.tabs[idx], TabSlot::Parked(doc)
        if doc.core.tasks.joining_at(crate::document_tasks::JoinStep::Loading))
    {
        *host.io_mut().0.status = crate::i18n::pick(
            "目标工作簿正在重新加载，完成后请再选取引用。",
            "The target workbook is reloading. Pick the reference when it finishes.",
        ).into();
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
    host.io_mut().0.workspace.doc_tab_rename = None;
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
    if synced.is_empty() {
        let needs_recalc = {
            let (c, _) = host.io_ref();
            c.tasks.needs_full
                && c.doc.calc.bg_recalc_rx.is_none()
                && !c.doc.calc.manual_calc
                && !c.wb.calc_manual
        };
        if needs_recalc {
            host.request_silent_bg_recalc();
        }
    }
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
    let en = crate::i18n::is_en();
    match c.workspace.tabs.get(idx) {
        Some(TabSlot::Active) => crate::collab_session::doc_title_with_remote(
            c.wb,
            c.tasks.open_path.as_ref(),
            c.net.as_ref(),
            en,
        ),
        Some(TabSlot::Parked(p)) => {
            let has_authoritative = p.core.wb.path.is_some()
                || p.core.tasks.open_path.is_some()
                || p.core.wb.draft_title.is_some()
                || p.core
                    .net
                    .as_ref()
                    .is_some_and(|n| !n.hosting && n.connected_doc_title().is_some());
            if has_authoritative {
                crate::collab_session::doc_title_with_remote(
                    &p.core.wb,
                    p.core.tasks.open_path.as_ref(),
                    p.core.net.as_ref(),
                    en,
                )
            } else if p.title == "未命名" && en {
                "Untitled".into()
            } else {
                p.title.clone()
            }
        }
        None => String::new(),
    }
}

/// 顶部文档标签页双击重命名提交结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TabRenameOutcome {
    Unchanged,
    RenamedDraft(String),
    RenamedFile {
        old_path: PathBuf,
        new_path: PathBuf,
        file_name: String,
    },
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end();
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// 校验工作簿标签页名称（同时适用于未命名草稿名与已保存文件主干名，确保跨保存与 Windows 磁盘命名一致合法）。
pub(crate) fn validate_workbook_tab_name(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(crate::i18n::pick(
            "工作簿名称不能为空",
            "Workbook name cannot be empty",
        ));
    }
    if trimmed.encode_utf16().count() > 180 {
        return Err(crate::i18n::pick(
            "工作簿名称过长（最多 180 个字符）",
            "Workbook name is too long (max 180 characters)",
        ));
    }
    if trimmed.chars().any(|ch| {
        ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return Err(crate::i18n::pick(
            "文件名不能包含 \\ / : * ? \" < > | 或控制字符",
            "File name cannot contain \\ / : * ? \" < > | or control characters",
        ));
    }
    if trimmed == "." || trimmed == ".." || trimmed.ends_with('.') {
        return Err(crate::i18n::pick(
            "文件名不能以小数点结尾",
            "File name cannot end with a period",
        ));
    }
    if is_windows_reserved_device_name(trimmed) {
        return Err(crate::i18n::pick(
            "不能使用系统保留文件名（如 CON、PRN、AUX、NUL）",
            "Reserved Windows device names (CON, PRN, AUX, NUL, etc.) are not allowed",
        ));
    }
    Ok(sheetcore::path_norm::normalize_nfc_owned(trimmed))
}

fn resolve_saved_file_name(old_path: &std::path::Path, raw_input: &str) -> Result<String, &'static str> {
    // 初始草稿已去掉一次扩展名。原样回车或失焦必须保留磁盘上的完整文件名。
    if let (Some(stem), Some(name)) = (old_path.file_stem(), old_path.file_name())
        && sheetcore::path_norm::normalize_nfc(&stem.to_string_lossy()) == raw_input
    {
        return Ok(name.to_string_lossy().into_owned());
    }
    let validated = validate_workbook_tab_name(raw_input)?;
    let orig_ext = old_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty());
    let final_name = if let Some(ext) = orig_ext {
        let suffix = format!(".{ext}");
        let cut = validated.len().saturating_sub(suffix.len());
        if validated.len() >= suffix.len()
            && validated.is_char_boundary(cut)
            && validated[cut..].eq_ignore_ascii_case(&suffix)
        {
            let stem_raw = &validated[..cut];
            let stem = validate_workbook_tab_name(stem_raw)?;
            format!("{stem}.{ext}")
        } else {
            format!("{validated}.{ext}")
        }
    } else {
        validated
    };
    if final_name.encode_utf16().count() > 200 {
        return Err(crate::i18n::pick(
            "文件名过长（最多 200 个字符）",
            "File name is too long (max 200 characters)",
        ));
    }
    Ok(final_name)
}

#[cfg(windows)]
pub(crate) fn rename_file_no_overwrite(
    old_path: &std::path::Path,
    new_path: &std::path::Path,
    same_file_case_only: bool,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    if !same_file_case_only && new_path.try_exists().unwrap_or(false) {
        let name = new_path
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        return Err(if crate::i18n::is_en() {
            format!("A file named \"{name}\" already exists in this folder")
        } else {
            format!("同目录下已存在同名文件：{name}")
        });
    }
    let src_w: Vec<u16> = old_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = new_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // Flags = 0: atomic same-volume rename that NEVER overwrites an existing distinct file.
    // Case-only renames (`a.xlsx` -> `A.xlsx`) also succeed on NTFS with flags = 0.
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
    if ok != 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    let name = new_path
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let msg = match err.raw_os_error() {
        Some(80 | 183) => {
            if crate::i18n::is_en() {
                format!("A file named \"{name}\" already exists in this folder")
            } else {
                format!("同目录下已存在同名文件：{name}")
            }
        }
        Some(2 | 3) => crate::i18n::pick(
            "重命名失败：原文件已不存在或被移走",
            "Rename failed: original file no longer exists",
        )
        .into(),
        Some(5 | 32 | 33) => crate::i18n::pick(
            "重命名失败：文件正被其他程序占用或没有写入权限",
            "Rename failed: file is in use by another program or access denied",
        )
        .into(),
        _ => {
            if crate::i18n::is_en() {
                format!("Rename failed: {err}")
            } else {
                format!("重命名失败：{err}")
            }
        }
    };
    Err(msg)
}

#[cfg(not(windows))]
pub(crate) fn rename_file_no_overwrite(
    old_path: &std::path::Path,
    new_path: &std::path::Path,
    same_file_case_only: bool,
) -> Result<(), String> {
    if !same_file_case_only && new_path.try_exists().unwrap_or(false) {
        let name = new_path
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        return Err(if crate::i18n::is_en() {
            format!("A file named \"{name}\" already exists in this folder")
        } else {
            format!("同目录下已存在同名文件：{name}")
        });
    }
    std::fs::rename(old_path, new_path).map_err(|err| {
        if crate::i18n::is_en() {
            format!("Rename failed: {err}")
        } else {
            format!("重命名失败：{err}")
        }
    })
}

/// 检查指定 `doc_uid` 的标签页当前是否允许重命名（入口与提交两阶段共用，杜绝协作/保存/加载中误改）。
pub(crate) fn can_rename_tab(host: &impl DocIoHost, uid: u64) -> Result<(), String> {
    let Some(idx) = find_tab_by_uid(host, uid) else {
        return Err(crate::i18n::pick("目标标签页已关闭", "Target tab is already closed").into());
    };
    if host.workbook_draft_window(Some(uid)).is_some() {
        return Err(crate::i18n::pick(
            "请先在独立窗口确认或取消正在编辑的单元格",
            "Finish or cancel cell editing in the detached window first",
        )
        .into());
    }
    let pivot_running = host.pivot_bg_running();
    let ai_busy = host.ai_is_busy();
    let (c, _) = host.io_ref();
    if c.workspace.tab_close_confirm == Some(uid) || c.workspace.pending_tab_closes.contains(&uid) {
        return Err(crate::i18n::pick(
            "该标签页正在关闭，暂不支持重命名",
            "Cannot rename a tab that is closing",
        )
        .into());
    }
    let (is_active, wb, tasks, net, collab, parked_pivot) = match &c.workspace.tabs[idx] {
        TabSlot::Active => (true, c.wb, c.tasks, c.net.as_ref(), &c.doc.collab, false),
        TabSlot::Parked(doc) => (
            false,
            &doc.core.wb,
            doc.core.tasks.as_ref(),
            doc.core.net.as_ref(),
            &doc.state.collab,
            doc.state.calc.parked_pivot.is_some(),
        ),
    };
    let shared_requires_host = crate::collab_session::doc_shared_source_requires_host(
        uid,
        wb.path.as_ref(),
        net,
        tasks,
        collab,
    );
    if net.is_some()
        || collab.room_lost
        || collab.joined_doc
        || collab.awaiting_initial_discovery
        || collab.pending_host_start.is_some()
        || collab.ready_host_start.is_some()
        || collab.delegated_save_pending.is_some()
        || !collab.outbox.is_empty()
        || shared_requires_host
    {
        if collab.awaiting_initial_discovery && net.is_none() && !shared_requires_host {
            return Err(crate::i18n::pick(
                "正在检测共享协作状态，请稍候再重命名",
                "Checking shared collaboration status; try renaming shortly",
            )
            .into());
        }
        if shared_requires_host
            || (wb.path.is_none() && (net.is_some_and(|n| !n.hosting) || collab.joined_doc))
        {
            return Err(crate::i18n::pick(
                "协作中的工作簿暂不支持直接重命名，请先停止共享或离开协作",
                "Cannot rename while collaborating; stop sharing or leave the session first",
            )
            .into());
        }
        return Err(crate::i18n::pick(
            "协作中的工作簿暂不支持直接重命名，请先停止共享或离开协作",
            "Cannot rename while collaborating; stop sharing or leave the session first",
        )
        .into());
    }
    if tasks.saving.is_some() || tasks.save_after_recalc {
        return Err(crate::i18n::pick(
            "正在保存，完成后再重命名",
            "Cannot rename while saving is in progress",
        )
        .into());
    }
    if tasks.open_rx.is_some() || tasks.open_path.is_some() {
        return Err(crate::i18n::pick(
            "正在加载或重算，完成后再重命名",
            "Cannot rename while loading or recalculating",
        )
        .into());
    }
    if tasks.csv_export.is_some() {
        return Err(crate::i18n::pick(
            "正在导出 CSV，完成后再重命名",
            "Cannot rename while exporting CSV",
        )
        .into());
    }
    if tasks.has_unfinished_edit() || (is_active && pivot_running) || parked_pivot {
        return Err(crate::i18n::pick(
            "正在处理后台任务，完成后再重命名",
            "Cannot rename while a background task is running",
        )
        .into());
    }
    if is_active && ai_busy {
        return Err(crate::i18n::pick(
            "AI 助手正在处理此工作簿，完成后再重命名",
            "Cannot rename while the AI assistant is modifying this workbook",
        )
        .into());
    }
    Ok(())
}

/// 生成双击顶部文档标签页时的初始编辑文本：
/// - 已保存文件预填不含扩展名的主干名（自动保留原扩展名）；
/// - 未命名工作簿预填当前草稿名或「未命名」。
pub(crate) fn initial_tab_rename_draft(host: &impl DocIoHost, uid: u64) -> Option<String> {
    let idx = find_tab_by_uid(host, uid)?;
    let (c, _) = host.io_ref();
    let wb = match c.workspace.tabs.get(idx)? {
        TabSlot::Active => c.wb,
        TabSlot::Parked(doc) => &doc.core.wb,
    };
    if let Some(path) = wb.path.as_deref() {
        let stem = path
            .file_stem()
            .or_else(|| path.file_name())
            .map(|s| sheetcore::path_norm::normalize_nfc_owned(&s.to_string_lossy()))
            .unwrap_or_default();
        Some(stem)
    } else {
        Some(
            wb.draft_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| crate::i18n::pick("未命名", "Untitled").into()),
        )
    }
}

/// 提交顶部文档标签页重命名：
/// - 未命名工作簿更新待保存草稿名（`Ctrl+S` 默认带入）；
/// - 已保存工作簿原子重命名同目录磁盘文件（不覆盖同名文件、保留原扩展名），并同步重绑路径、基准修订、最近文件与外链。
pub(crate) fn rename_tab_by_uid<H: DocIoHost>(
    host: &mut H,
    uid: u64,
    raw_input: &str,
) -> Result<TabRenameOutcome, String> {
    rename_tab(host, uid, raw_input, false)
}

/// 检查旧、新路径是否正被协作使用。会读取占用卡并探测主持人，共享盘上须在后台执行。
pub(crate) fn check_rename_collab(old_path: &Path, new_path: &Path) -> Result<(), String> {
    if let Some(msg) = super::save::check_save_host(old_path, None) {
        return Err(msg);
    }
    if crate::session_lock::has_fresh_election(old_path) {
        return Err(crate::i18n::pick(
            "检测到其他同事正在启动此文件的实时协作，暂不支持重命名原文件",
            "Another collaborator is starting a shared session for this file; cannot rename now",
        )
        .into());
    }
    if single_instance::same_save_spelling(old_path, new_path) {
        return Ok(());
    }
    if let Some(msg) = super::save::check_save_host(new_path, None) {
        return Err(msg);
    }
    if crate::session_lock::has_fresh_election(new_path) {
        return Err(crate::i18n::pick(
            "目标文件名正处于实时协作选主状态，请换一个名称",
            "Target file name has an active collaboration election; choose another name",
        )
        .into());
    }
    Ok(())
}

/// 重命名开始时绑定的磁盘文件。与主页重命名使用同一套文件标识。
#[derive(Clone)]
pub(crate) struct RenameSource {
    path: PathBuf,
    file: Arc<OnceLock<Option<same_file::Handle>>>,
}

impl std::fmt::Debug for RenameSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenameSource").field("path", &self.path).finish_non_exhaustive()
    }
}

impl RenameSource {
    /// 未保存过的工作簿没有原文件，返回 `None`。共享盘在后台读取标识。
    pub(crate) fn bind(host: &impl DocIoHost, ctx: &egui::Context, uid: u64) -> Option<Self> {
        let path = saved_tab_path(host, uid)?;
        let file = Arc::new(OnceLock::new());
        if crate::session_lock::is_remote_network_share(&path) {
            static BUSY: AtomicBool = AtomicBool::new(false);
            let (slot, old, wake) = (file.clone(), path.clone(), ctx.clone());
            // 没能开始就保持未知，提交时要求重新发起。
            let _ = recent::spawn_file_action(&BUSY, move || {
                let _ = slot.set(recent_rename::identity(&old).ok());
                wake.request_repaint();
            });
        } else {
            let _ = file.set(recent_rename::identity(&path).ok());
        }
        Some(Self { path, file })
    }

    fn check(&self, host: &impl DocIoHost, uid: u64) -> Result<(), String> {
        let Some(idx) = find_tab_by_uid(host, uid) else { return Err(recent_rename::changed()) };
        let (c, _) = host.io_ref();
        let wb = match &c.workspace.tabs[idx] {
            TabSlot::Active => c.wb,
            TabSlot::Parked(doc) => &doc.core.wb,
        };
        if wb.path.as_deref() != Some(self.path.as_path()) {
            return Err(recent_rename::changed());
        }
        let bound = self.file.get().and_then(Option::as_ref);
        if bound.is_some() && recent_rename::identity(&self.path).ok().as_ref() == bound {
            return Ok(());
        }
        // 输入期间自动保存会换成新的文件。内容仍是本工作簿最后读取或写入的版本，就是同一份。
        let own = sheetcore::xlsx::SaveTarget::prepare_deferred(wb, &self.path)
            .ok()
            .filter(|t| !t.is_deferred())
            .and_then(|t| t.expected_digest());
        let disk = own.and_then(|_| {
            sheetcore::xlsx::SaveTarget::capture(&self.path).ok()?.expected_digest()
        });
        if own.is_some() && own == disk { Ok(()) } else { Err(recent_rename::changed()) }
    }
}

/// 提交内联重命名。输入期间原路径换成了另一份文件时拒绝，不移动它，也不改绑工作簿。
pub(crate) fn rename_bound_tab<H: DocIoHost>(
    host: &mut H,
    uid: u64,
    raw_input: &str,
    source: Option<&RenameSource>,
) -> Result<TabRenameOutcome, String> {
    if let Some(source) = source {
        source.check(host, uid)?;
    }
    rename_tab_by_uid(host, uid, raw_input)
}

/// 等待后台核对的标签重命名。标签切换不影响它，提交前会重新核对标签状态与路径。
#[derive(Clone)]
struct RemoteRename {
    uid: u64,
    old_path: PathBuf,
    draft: String,
    source: Option<RenameSource>,
    checked: Arc<OnceLock<Result<(), String>>>,
}

fn remote_rename_id() -> egui::Id {
    egui::Id::new("remote_tab_rename")
}

fn saved_tab_path(host: &impl DocIoHost, uid: u64) -> Option<PathBuf> {
    let idx = find_tab_by_uid(host, uid)?;
    let (c, _) = host.io_ref();
    match &c.workspace.tabs[idx] {
        TabSlot::Active => c.wb.path.clone(),
        TabSlot::Parked(doc) => doc.core.wb.path.clone(),
    }
}

/// 共享盘文件先在后台核对协作状态，返回 `true` 表示已转入后台；其他文件由调用方直接重命名。
pub(crate) fn start_remote_rename(
    host: &impl DocIoHost,
    ctx: &egui::Context,
    uid: u64,
    raw_input: &str,
    source: Option<RenameSource>,
) -> Result<bool, String> {
    let Some(old_path) =
        saved_tab_path(host, uid).filter(|p| crate::session_lock::is_remote_network_share(p))
    else {
        return Ok(false);
    };
    queue_remote_rename(host, ctx, uid, old_path, raw_input, source)
}

fn queue_remote_rename(
    host: &impl DocIoHost,
    ctx: &egui::Context,
    uid: u64,
    old_path: PathBuf,
    raw_input: &str,
    source: Option<RenameSource>,
) -> Result<bool, String> {
    can_rename_tab(host, uid)?;
    let name = resolve_saved_file_name(&old_path, raw_input).map_err(str::to_owned)?;
    let new_path = old_path.with_file_name(name);
    if new_path == old_path {
        return Ok(false);
    }
    static BUSY: AtomicBool = AtomicBool::new(false);
    let checked = Arc::new(OnceLock::new());
    let (slot, old, wake) = (checked.clone(), old_path.clone(), ctx.clone());
    recent::spawn_file_action(&BUSY, move || {
        let _ = slot.set(check_rename_collab(&old, &new_path));
        wake.request_repaint();
    })?;
    let job = RemoteRename { uid, old_path, draft: raw_input.to_owned(), source, checked };
    ctx.data_mut(|d| d.insert_temp(remote_rename_id(), job));
    Ok(true)
}

/// 后台核对完成后提交重命名。每帧调用，没有任务时只查一次内存。
pub(crate) fn poll_remote_rename(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let Some(job) = ctx.data(|d| d.get_temp::<RemoteRename>(remote_rename_id())) else { return };
    let Some(checked) = job.checked.get() else { return };
    ctx.data_mut(|d| d.remove::<RemoteRename>(remote_rename_id()));
    let result = match checked {
        Err(msg) => Err(msg.clone()),
        Ok(()) if saved_tab_path(host, job.uid).as_ref() != Some(&job.old_path) => {
            Err(crate::i18n::pick(
                "标签页或文件位置已变化，未执行重命名",
                "The tab or its file changed, so it was not renamed",
            )
            .into())
        }
        Ok(()) => job
            .source
            .as_ref()
            .map_or(Ok(()), |source| source.check(host, job.uid))
            .and_then(|()| rename_tab(host, job.uid, &job.draft, true).map(|_| ())),
    };
    if let Err(msg) = result {
        *host.io_mut().0.status = msg;
    }
}

/// Call only after owner and sharing checks, for actual file renames. Never
/// reinterpret the saved view file. Preserve fields unknown to this version.
fn rename_owned_path(old: &std::path::Path, new: &std::path::Path, case_only: bool) -> Result<bool, String> {
    let views = crate::ui_prefs::views_path(&old.to_string_lossy())
        .zip(crate::ui_prefs::views_path(&new.to_string_lossy()))
        .filter(|(a, b)| a != b);
    let conflict = crate::i18n::pick(
        "新名称已有本机保存的自定义视图，请选择其他名称",
        "There are already saved local views for this name. Choose a different name.",
    );
    let views = match views {
        Some((_, dest)) if dest.try_exists().map_err(|e| e.to_string())? => return Err(conflict.into()),
        Some((src, dest)) if sheetcore::atomic_file::preflight_remove(&src).map_err(|e| e.to_string())? => {
            Some((src, dest))
        }
        _ => None,
    };
    rename_file_no_overwrite(old, new, case_only)?;
    recent::rename(old, new);
    crate::open_positions::rename_path(old, new);
    // The file has already moved. A later local failure must not leave the
    // live workbook pointing to the missing original or permit overwriting.
    Ok(views.is_none_or(|(src, dest)| rename_file_no_overwrite(&src, &dest, false).is_ok()))
}

fn views_move_warning() -> &'static str {
    crate::i18n::pick(
        "文件已重命名，自定义视图仍保留在旧名称下",
        "File renamed. The saved views remain under the old name.",
    )
}

fn rename_tab<H: DocIoHost>(
    host: &mut H,
    uid: u64,
    raw_input: &str,
    collab_checked: bool,
) -> Result<TabRenameOutcome, String> {
    can_rename_tab(host, uid)?;
    let Some(idx) = find_tab_by_uid(host, uid) else {
        return Err(crate::i18n::pick("目标标签页已关闭", "Target tab is already closed").into());
    };
    let (is_active, old_path_opt) = {
        let (c, _) = host.io_ref();
        match &c.workspace.tabs[idx] {
            TabSlot::Active => (true, c.wb.path.clone()),
            TabSlot::Parked(doc) => (false, doc.core.wb.path.clone()),
        }
    };

    let Some(old_path) = old_path_opt else {
        let validated = validate_workbook_tab_name(raw_input).map_err(str::to_owned)?;
        let desired = if validated == "未命名" || validated.eq_ignore_ascii_case("Untitled") {
            None
        } else {
            Some(validated)
        };
        let (c, a) = host.io_mut();
        let current_draft = match &c.workspace.tabs[idx] {
            TabSlot::Active => c.wb.draft_title.clone(),
            TabSlot::Parked(doc) => doc.core.wb.draft_title.clone(),
        };
        if current_draft == desired {
            return Ok(TabRenameOutcome::Unchanged);
        }
        match &mut c.workspace.tabs[idx] {
            TabSlot::Active => {
                c.wb.draft_title = desired.clone();
                c.tasks.recovery_name_revision = c.tasks.recovery_name_revision.wrapping_add(1).max(1);
            }
            TabSlot::Parked(doc) => {
                doc.core.wb.draft_title = desired.clone();
                doc.core.tasks.recovery_name_revision = doc.core.tasks.recovery_name_revision.wrapping_add(1).max(1);
                doc.title = desired.clone().unwrap_or_else(|| "未命名".into());
            }
        }
        a.recovery_saved_gen.remove(&uid);
        let display = desired
            .clone()
            .unwrap_or_else(|| crate::i18n::pick("未命名", "Untitled").into());
        *c.status = if desired.is_some() {
            if crate::i18n::is_en() {
                format!("Renamed workbook to {display}")
            } else {
                format!("已将工作簿命名为 {display}")
            }
        } else {
            crate::i18n::pick("已恢复为未命名工作簿", "Reset workbook name to Untitled").into()
        };
        return Ok(TabRenameOutcome::RenamedDraft(display));
    };

    let final_name = resolve_saved_file_name(&old_path, raw_input).map_err(str::to_owned)?;
    let old_name = old_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if final_name == old_name {
        return Ok(TabRenameOutcome::Unchanged);
    }
    let new_path = old_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join(&final_name))
        .unwrap_or_else(|| PathBuf::from(&final_name));

    let probe = single_instance::PathComparison::new(&new_path);
    let conflict = {
        let (c, _) = host.io_ref();
        c.workspace.tabs.iter().any(|tab| {
            let (other_uid, wb, tasks, collab) = match tab {
                TabSlot::Active => (c.doc_uid, c.wb, c.tasks, &c.doc.collab),
                TabSlot::Parked(doc) => (
                    doc.core.doc_uid,
                    &doc.core.wb,
                    doc.core.tasks.as_ref(),
                    &doc.state.collab,
                ),
            };
            if other_uid == uid {
                return false;
            }
            wb.path.as_deref().is_some_and(|p| probe.matches(p))
                || collab
                    .shared_client_source
                    .as_ref()
                    .is_some_and(|(_, p)| probe.matches(p))
                || tasks.open_path.as_deref().is_some_and(|p| probe.matches(p))
                || tasks.saving.as_ref().is_some_and(|s| probe.matches(&s.target))
                || tasks.csv_export.as_ref().is_some_and(|j| probe.matches(&j.target))
        })
    };
    if conflict {
        return Err(if crate::i18n::is_en() {
            format!("\"{final_name}\" is already open or saving in another tab")
        } else {
            format!("{final_name} 已由其他标签页打开或正在保存，请换一个名称")
        });
    }

    let same_file_case_only = sheetcore::path_norm::eq_nfc_case_insensitive(&old_name, &final_name)
        && sheetcore::xlsx::same_file(&old_path, &new_path);
    if !collab_checked {
        check_rename_collab(&old_path, &new_path)?;
    }
    let views_moved = rename_owned_path(&old_path, &new_path, same_file_case_only)?;

    {
        let (c, a) = host.io_mut();
        match &mut c.workspace.tabs[idx] {
            TabSlot::Active => {
                c.wb.rebind_renamed_path(&old_path, &new_path);
                c.tasks.recovery_name_revision = c.tasks.recovery_name_revision.wrapping_add(1).max(1);
                c.tasks.base_hash_rx = None;
                c.doc.collab.wb_base_hash.clear();
                c.doc.collab.collab_ui_cache = None;
                if !c.wb.calc_manual
                    && !c.doc.calc.manual_calc
                    && crate::document_tasks::workbook_has_env_formula(c.wb)
                {
                    c.tasks.needs_full = true;
                }
            }
            TabSlot::Parked(doc) => {
                doc.core.wb.rebind_renamed_path(&old_path, &new_path);
                doc.core.tasks.recovery_name_revision = doc.core.tasks.recovery_name_revision.wrapping_add(1).max(1);
                doc.core.tasks.base_hash_rx = None;
                doc.state.collab.wb_base_hash.clear();
                doc.state.collab.collab_ui_cache = None;
                doc.title = final_name.clone();
                if !doc.core.wb.calc_manual
                    && !doc.state.calc.manual_calc
                    && crate::document_tasks::workbook_has_env_formula(&doc.core.wb)
                {
                    doc.core.tasks.needs_full = true;
                }
            }
        }
        *a.recent_cache = None;
        a.recovery_saved_gen.remove(&uid);
        *a.xlink_last_check = None;
        *c.status = if !views_moved {
            views_move_warning().into()
        } else if crate::i18n::is_en() {
            format!("Renamed file to {final_name}")
        } else {
            format!("已将文件重命名为 {final_name}")
        };
    }
    host.tree_set_recent(recent::load());
    if is_active {
        host.tree_locate_current(new_path.clone());
    }
    host.on_doc_renamed(uid, old_path.clone(), new_path.clone());
    let _ = xlinks::sync_xlinks_from_open_tabs(host, None);
    Ok(TabRenameOutcome::RenamedFile {
        old_path,
        new_path,
        file_name: final_name,
    })
}

pub(crate) fn tab_uid(host: &impl DocIoHost, idx: usize) -> Option<u64> {
    let (c, _) = host.io_ref();
    match c.workspace.tabs.get(idx)? {
        TabSlot::Active => Some(c.doc_uid),
        TabSlot::Parked(p) => Some(p.core.doc_uid),
    }
}

/// 顶部标签栏批量关闭目标类别（自动保护已固定标签页）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum BatchCloseKind {
    Other(u64),
    Left(u64),
    Right(u64),
    All,
}

const MAX_RECENTLY_CLOSED_TABS: usize = 20;

/// 判断指定 `doc_uid` 的顶部标签页是否处于已固定状态。
pub(crate) fn is_tab_pinned(host: &impl DocIoHost, uid: u64) -> bool {
    host.io_ref().0.workspace.pinned_tabs.contains(&uid)
}

/// 当前打开标签页中已固定标签页的数量（固定标签恒位于左侧连续前缀）。
pub(crate) fn pinned_tab_count(host: &impl DocIoHost) -> usize {
    let (c, _) = host.io_ref();
    c.workspace
        .tabs
        .iter()
        .filter(|tab| {
            let uid = match tab {
                TabSlot::Active => c.doc_uid,
                TabSlot::Parked(doc) => doc.core.doc_uid,
            };
            c.workspace.pinned_tabs.contains(&uid)
        })
        .count()
}

/// 切换指定 `doc_uid` 标签页的固定状态，并将其归位到固定区末尾或非固定区首位。
pub(crate) fn toggle_pin_tab(host: &mut impl DocIoHost, uid: u64) -> bool {
    let Some(idx) = find_tab_by_uid(host, uid) else {
        return false;
    };
    let (currently_pinned, pinned_before, tabs_len) = {
        let (c, _) = host.io_ref();
        let currently_pinned = c.workspace.pinned_tabs.contains(&uid);
        let pinned_before = c
            .workspace
            .tabs
            .iter()
            .filter(|tab| {
                let id = match tab {
                    TabSlot::Active => c.doc_uid,
                    TabSlot::Parked(doc) => doc.core.doc_uid,
                };
                c.workspace.pinned_tabs.contains(&id)
            })
            .count();
        (currently_pinned, pinned_before, c.workspace.tabs.len())
    };
    let now_pinned = !currently_pinned;
    let target = if now_pinned {
        pinned_before.min(tabs_len.saturating_sub(1))
    } else {
        pinned_before.saturating_sub(1).min(tabs_len.saturating_sub(1))
    };
    {
        let (c, _) = host.io_mut();
        c.workspace.doc_tab_rename = None;
        if now_pinned {
            c.workspace.pinned_tabs.insert(uid);
        } else {
            c.workspace.pinned_tabs.remove(&uid);
        }
        if idx != target {
            let slot = c.workspace.tabs.remove(idx);
            let insert_at = target.min(c.workspace.tabs.len());
            c.workspace.tabs.insert(insert_at, slot);
            if c.workspace.active_tab == idx {
                c.workspace.active_tab = insert_at;
            } else if idx < c.workspace.active_tab && c.workspace.active_tab <= insert_at {
                c.workspace.active_tab -= 1;
            } else if insert_at <= c.workspace.active_tab && c.workspace.active_tab < idx {
                c.workspace.active_tab += 1;
            }
        }
        *c.status = if now_pinned {
            crate::i18n::pick("已固定标签页", "Tab pinned").into()
        } else {
            crate::i18n::pick("已取消固定标签页", "Tab unpinned").into()
        };
    }
    now_pinned
}

/// 读取指定 `doc_uid` 标签页的本地文件路径（支持后台停放标签，零切页）。
pub(crate) fn tab_file_path(host: &impl DocIoHost, uid: u64) -> Option<PathBuf> {
    let idx = find_tab_by_uid(host, uid)?;
    let (c, _) = host.io_ref();
    match c.workspace.tabs.get(idx)? {
        TabSlot::Active => c.wb.path.clone(),
        TabSlot::Parked(doc) => doc.core.wb.path.clone(),
    }
}

/// 读取指定 `doc_uid` 标签页的展示文件名（用于复制文件名或状态反馈）。
pub(crate) fn tab_display_name(host: &impl DocIoHost, uid: u64) -> Option<String> {
    let idx = find_tab_by_uid(host, uid)?;
    Some(tab_title(host, idx))
}

/// 在指定锚点标签右侧新建空白标签页（保持固定区在最左侧不变量）。
pub(crate) fn open_new_tab_right_of(host: &mut impl DocIoHost, anchor_uid: u64) {
    let Some(new_uid) = open_in_new_tab_after_check(host, PathBuf::new()) else { return };
    let (Some(anchor), Some(new_idx)) = (find_tab_by_uid(host, anchor_uid), find_tab_by_uid(host, new_uid)) else {
        return;
    };
    let desired = (anchor + 1).max(pinned_tab_count(host)).min(host.io_ref().0.workspace.tabs.len() - 1);
    if new_idx != desired {
        move_tab(host, new_idx, desired);
    }
}

/// 收集批量关闭的目标 `doc_uid` 列表（自动跳过已固定标签页）。
pub(crate) fn collect_batch_close_targets(
    host: &impl DocIoHost,
    kind: BatchCloseKind,
) -> Vec<u64> {
    let (c, _) = host.io_ref();
    let uids: Vec<u64> = c
        .workspace
        .tabs
        .iter()
        .map(|tab| match tab {
            TabSlot::Active => c.doc_uid,
            TabSlot::Parked(doc) => doc.core.doc_uid,
        })
        .collect();
    let is_closeable = |uid: u64| !c.workspace.pinned_tabs.contains(&uid);
    match kind {
        BatchCloseKind::Other(keep_uid) => uids
            .into_iter()
            .filter(|&uid| uid != keep_uid && is_closeable(uid))
            .collect(),
        BatchCloseKind::Left(anchor_uid) => {
            let Some(anchor_idx) = uids.iter().position(|&uid| uid == anchor_uid) else {
                return Vec::new();
            };
            uids[..anchor_idx]
                .iter()
                .copied()
                .filter(|&uid| is_closeable(uid))
                .collect()
        }
        BatchCloseKind::Right(anchor_uid) => {
            let Some(anchor_idx) = uids.iter().position(|&uid| uid == anchor_uid) else {
                return Vec::new();
            };
            uids[anchor_idx + 1..]
                .iter()
                .copied()
                .filter(|&uid| is_closeable(uid))
                .collect()
        }
        BatchCloseKind::All => uids.into_iter().filter(|&uid| is_closeable(uid)).collect(),
    }
}

/// 发起批量关闭（逐一走 `request_close_tab`，保留未保存确认、协作成员校验与后台保存落盘保障）。
pub(crate) fn request_close_tabs_batch<H: DocIoHost>(host: &mut H, kind: BatchCloseKind) {
    let targets = collect_batch_close_targets(host, kind);
    if targets.is_empty() {
        return;
    }
    // Validate the owner's draft before switching tabs or closing any sibling.
    // A pinned or explicitly retained workbook keeps its editor untouched.
    let owner = host.edit_doc_uid().unwrap_or(host.io_ref().0.doc_uid);
    if targets.contains(&owner) && !host.finish_edit_for_close() {
        host.io_mut().0.workspace.batch_close_queue.clear();
        return;
    }
    if super::conflict_close::pause_for_any(host, Some(&targets)) {
        return;
    }
    if let BatchCloseKind::Other(keep_uid) = kind {
        let active_uid = host.io_ref().0.doc_uid;
        if active_uid != keep_uid
            && targets.contains(&active_uid)
            && !host.is_editing()
            && let Some(keep_idx) = find_tab_by_uid(host, keep_uid)
        {
            switch_tab(host, keep_idx);
        }
    }
    {
        let (c, _) = host.io_mut();
        for uid in targets {
            if !c.workspace.batch_close_queue.contains(&uid) {
                c.workspace.batch_close_queue.push_back(uid);
            }
        }
    }
    drain_batch_close_queue(host);
}

/// 推进批量关闭队列：干净标签立即关闭，遇到脏标签或后台保存时暂停等待确认/落盘完成后继续。
pub(crate) fn drain_batch_close_queue<H: DocIoHost>(host: &mut H) {
    loop {
        let next_uid = {
            let (c, _) = host.io_mut();
            if c.workspace.tab_close_confirm.is_some()
                || !c.workspace.pending_tab_closes.is_empty()
                || c.workspace.save_all_before_exit
            {
                return;
            }
            c.workspace.batch_close_queue.pop_front()
        };
        let Some(uid) = next_uid else {
            return;
        };
        let Some(idx) = find_tab_by_uid(host, uid) else {
            continue;
        };
        request_close_tab(host, idx);
        let paused = {
            let (c, _) = host.io_ref();
            c.workspace.tab_close_confirm.is_some()
                || !c.workspace.pending_tab_closes.is_empty()
                || c.workspace.save_all_before_exit
        };
        if paused {
            return;
        }
    }
}

/// 重新打开最近关闭的本地已保存工作簿（`Ctrl+Shift+T` 或标签右键入口）。
pub(crate) fn reopen_last_closed_tab(host: &mut impl DocIoHost) -> bool {
    loop {
        let Some(path) = host.io_ref().0.workspace.recently_closed_tabs.back().cloned() else {
            *host.io_mut().0.status = crate::i18n::pick(
                "没有可重新打开的已关闭标签页",
                "No recently closed tabs to reopen",
            )
            .into();
            return false;
        };
        match open::try_focus_path(host, &path) {
            open::FocusPath::Activated | open::FocusPath::Queued => {
                host.io_mut().0.workspace.recently_closed_tabs.pop_back();
                return true;
            }
            open::FocusPath::Rejected => return false,
            open::FocusPath::Unmatched => {}
        }
        // The open worker finds out about a file on a share.
        if super::path_checks::is_quick(&path) && !path.is_file() {
            host.io_mut().0.workspace.recently_closed_tabs.pop_back();
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let still_has = !host.io_ref().0.workspace.recently_closed_tabs.is_empty();
            if still_has {
                continue;
            }
            *host.io_mut().0.status = if crate::i18n::is_en() {
                format!("Recently closed file no longer exists: {name}")
            } else {
                format!("最近关闭的文件已不存在：{name}")
            };
            return false;
        }
        if open_in_new_tab_after_check(host, path).is_none() {
            return false;
        }
        host.io_mut().0.workspace.recently_closed_tabs.pop_back();
        return true;
    }
}

/// 从磁盘异步重新加载指定 `doc_uid` 标签页（仅在已保存、无未保存改动、非协作且无进行中 I/O 时允许）。
pub(crate) fn reload_tab_from_disk(host: &mut impl DocIoHost, uid: u64) -> bool {
    let Some(idx) = find_tab_by_uid(host, uid) else {
        return false;
    };
    let unsaved = crate::i18n::pick(
        "当前有未保存修改，请先保存或关闭后再重新加载",
        "Save or discard unsaved changes before reloading from disk",
    );
    if host.workbook_draft_window(Some(uid)).is_some() {
        *host.io_mut().0.status = crate::i18n::pick(
            "请先在独立窗口确认或取消正在编辑的单元格",
            "Finish or cancel cell editing in the detached window first",
        )
        .into();
        return false;
    }
    let check = {
        let (c, _) = host.io_ref();
        let (wb, tasks, net, collab) = match &c.workspace.tabs[idx] {
            TabSlot::Active => (c.wb, c.tasks, c.net.as_ref(), &c.doc.collab),
            TabSlot::Parked(doc) => (
                &doc.core.wb,
                doc.core.tasks.as_ref(),
                doc.core.net.as_ref(),
                &doc.state.collab,
            ),
        };
        if wb.path.is_none() {
            Err(crate::i18n::pick(
                "未保存的工作簿尚无磁盘文件，无法重新加载",
                "Unsaved workbook has no file on disk to reload",
            ))
        } else if wb.dirty {
            Err(unsaved)
        } else if net.is_some() || collab.joined_doc || collab.room_lost {
            Err(crate::i18n::pick(
                "协作中的工作簿暂不支持从磁盘重新加载",
                "Cannot reload from disk while collaborating",
            ))
        } else if tasks.saving.is_some()
            || tasks.open_rx.is_some()
            || tasks.open_path.is_some()
            || tasks.csv_export.is_some()
            || tasks.has_unfinished_edit()
        {
            Err(crate::i18n::pick(
                "当前正在执行文件或后台任务，请稍后再重新加载",
                "Wait for ongoing file or background tasks to finish before reloading",
            ))
        } else {
            Ok(wb.path.clone().unwrap())
        }
    };
    let path = match check {
        Ok(p) => p,
        Err(reason) => {
            *host.io_mut().0.status = reason.into();
            return false;
        }
    };
    if super::path_checks::is_quick(&path) && !path.is_file() {
        *host.io_mut().0.status = crate::i18n::pick(
            "磁盘原文件已不存在或已被移动",
            "Original file no longer exists on disk",
        )
        .into();
        return false;
    }
    if idx != host.io_ref().0.workspace.active_tab {
        switch_tab(host, idx);
        if host.io_ref().0.doc_uid != uid {
            return false;
        }
    } else if !host.finish_pending_edit() {
        return false;
    }
    // Finishing a cell edit can dirty a workbook that passed the first check.
    if host.io_ref().0.wb.dirty {
        *host.io_mut().0.status = unsaved.into();
        return false;
    }
    save_tab_position(host, host.io_ref().0.workspace.active_tab);
    host.abort_ai_for_reload();
    open::open_path(host, path);
    true
}

/// 构造顶部文档标签或标签栏空白区右键菜单所需的只读状态快照（O(tabs) 轻量检查，零磁盘 I/O）。
pub(crate) fn build_doc_tab_menu_snapshot(
    host: &impl DocIoHost,
    target: crate::doc_tab_menu::DocTabMenuTarget,
) -> crate::doc_tab_menu::DocTabMenuSnapshot {
    let mut snap = crate::doc_tab_menu::DocTabMenuSnapshot::default();
    let (c, _) = host.io_ref();
    snap.can_reopen_closed = !c.workspace.recently_closed_tabs.is_empty();
    snap.any_dirty_saveable = c.workspace.tabs.iter().any(|tab| match tab {
        TabSlot::Active => c.wb.dirty && c.tasks.saving.is_none() && c.tasks.open_rx.is_none(),
        TabSlot::Parked(doc) => {
            doc.core.wb.dirty && doc.core.tasks.saving.is_none() && doc.core.tasks.open_rx.is_none()
        }
    });
    snap.closeable_all_count = collect_batch_close_targets(host, BatchCloseKind::All).len();

    if let crate::doc_tab_menu::DocTabMenuTarget::Tab(uid) = target
        && let Some(idx) = find_tab_by_uid(host, uid)
    {
        let (wb, tasks, net, collab) = match &c.workspace.tabs[idx] {
            TabSlot::Active => (c.wb, c.tasks, c.net.as_ref(), &c.doc.collab),
            TabSlot::Parked(doc) => (
                &doc.core.wb,
                doc.core.tasks.as_ref(),
                doc.core.net.as_ref(),
                &doc.state.collab,
            ),
        };
        snap.pinned = c.workspace.pinned_tabs.contains(&uid);
        snap.has_path = wb.path.is_some();
        snap.has_unsaved_changes = wb.dirty;
        snap.saving = tasks.saving.is_some();
        snap.loading = tasks.open_rx.is_some() || tasks.open_path.is_some();
        snap.csv_exporting = tasks.csv_export.is_some();
        snap.collaborating = net.is_some() || collab.joined_doc || collab.room_lost;
        snap.has_resign = wb.document_signature_source.is_some();
        snap.rename_disabled_reason = can_rename_tab(host, uid).err();
        snap.closeable_other_count =
            collect_batch_close_targets(host, BatchCloseKind::Other(uid)).len();
        snap.closeable_left_count =
            collect_batch_close_targets(host, BatchCloseKind::Left(uid)).len();
        snap.closeable_right_count =
            collect_batch_close_targets(host, BatchCloseKind::Right(uid)).len();
    }
    snap
}

/// 拖拽重排顶部文档标签页（仅调整槽位顺序，不切换当前文档，也不触碰工作簿内容或撤销栈；保持固定区连续在左侧）。
pub(crate) fn move_tab(host: &mut impl DocIoHost, from: usize, to: usize) -> bool {
    let (c, _) = host.io_mut();
    let len = c.workspace.tabs.len();
    if from == to || from >= len || to >= len {
        return false;
    }
    let from_uid = match &c.workspace.tabs[from] {
        TabSlot::Active => *c.doc_uid,
        TabSlot::Parked(p) => p.core.doc_uid,
    };
    let pinned_cnt = c
        .workspace
        .tabs
        .iter()
        .filter(|tab| {
            let id = match tab {
                TabSlot::Active => *c.doc_uid,
                TabSlot::Parked(p) => p.core.doc_uid,
            };
            c.workspace.pinned_tabs.contains(&id)
        })
        .count();
    let to = if c.workspace.pinned_tabs.contains(&from_uid) {
        to.min(pinned_cnt.saturating_sub(1))
    } else {
        to.clamp(pinned_cnt.min(len.saturating_sub(1)), len.saturating_sub(1))
    };
    if from == to {
        return false;
    }
    c.workspace.doc_tab_rename = None;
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

/// Defer a background tab or sheet switch until it cannot take the current
/// editor, modal decision or the input events still to be consumed this frame.
pub(crate) fn foreground_input_pending(host: &impl DocIoHost) -> bool {
    host.is_editing()
        || host.has_pending_join_input()
        || host.wiz_pick_active()
        || host.is_note_editing()
        || host.foreground_action_pending()
}

/// Return the allocated UID only after dispatch. File loading can still
/// fail asynchronously, independently of the edit and slot transition.
pub(crate) fn open_in_new_tab_after_check(host: &mut impl DocIoHost, path: PathBuf) -> Option<u64> {
    if !host.finish_pending_edit() {
        return None;
    }
    host.release_lock();
    host.drop_merge_confirmation();
    host.cancel_bg_recalc_on_switch();
    let has_open = {
        let (c, _) = host.io_mut();
        c.workspace.doc_tab_rename = None;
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
    Some(host.io_ref().0.doc_uid)
}

pub(crate) fn find_tab_by_uid(host: &impl DocIoHost, uid: u64) -> Option<usize> {
    let (c, _) = host.io_ref();
    c.workspace.tabs.iter().position(|tab| match tab {
        TabSlot::Active => c.doc_uid == uid,
        TabSlot::Parked(doc) => doc.core.doc_uid == uid,
    })
}

/// Closing the workbook being viewed during cross-book formula picking must
/// return to the original cell without committing the formula there.
fn restore_edit_before_closing_reference(host: &mut impl DocIoHost) {
    host.return_to_edit_origin();
    let (uid, sheet, sel) = {
        let (c, _) = host.io_mut();
        (*c.doc_uid, *c.sheet_idx, *c.sel)
    };
    host.set_edit_origin(uid, sheet, sel);
}

/// UI 入口（顶栏文档标签 ×、Ctrl+W、文件菜单/功能区关闭）调用的标签关闭请求：
/// 存在未保存更改时弹出“保存 / 不保存 / 取消”确认（不静默覆盖原文件）；正在保存中的标签待落盘后关闭。
pub(crate) fn request_close_tab<H: DocIoHost>(host: &mut H, idx: usize) {
    let Some(closing_uid) = tab_uid(host, idx) else {
        return;
    };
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
    if host.workbook_draft_window(Some(closing_uid)).is_some() {
        *host.io_mut().0.status = "请先在独立窗口确认或取消正在编辑的单元格".into();
        return;
    }
    // Closing an untouched workbook may commit its very first edit. Resolve its
    // slot again afterwards, then check the resulting collaboration queue, dirty
    // flag and host receipt against the document that actually owns the edit.
    if host.edit_doc_uid().unwrap_or(c.doc_uid) == closing_uid {
        if !host.tab_has_queued_edits(idx) && !host.finish_edit_for_close() {
            host.io_mut().0.workspace.batch_close_queue.clear();
            return;
        }
    } else if c.doc_uid == closing_uid && host.is_editing() {
        restore_edit_before_closing_reference(host);
    }
    let Some(idx) = find_tab_by_uid(host, closing_uid) else {
        return;
    };
    if host.tab_has_queued_edits(idx) {
        if idx != host.io_ref().0.workspace.active_tab && !host.is_editing() {
            switch_tab(host, idx);
        }
        *host.io_mut().0.status =
            "此工作簿有待主持人确认的编辑，确认后可关闭，也可在状态栏处理排队的编辑".into();
        return;
    }
    if super::conflict_close::pause(host, idx) {
        return;
    }
    let pivot_running = host.pivot_bg_running();
    let active_delegated = host.is_delegated_collab_client();
    if idx == host.io_ref().0.workspace.active_tab
        && active_delegated
        && !host.io_ref().0.doc.collab.outbox.is_empty()
    {
        host.drain_collab_outbox_all();
    }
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
                c.tasks.has_unfinished_edit() || pivot_running
                    || c.net.as_ref().is_some_and(|n| n.has_pending_host_writes()),
                active_delegated,
                active_covers,
            ),
            TabSlot::Parked(doc) => (
                doc.core.doc_uid,
                doc.core.wb.dirty,
                doc.core.tasks.saving.is_some(),
                doc.core.tasks.has_unfinished_edit() || doc.state.calc.parked_pivot.is_some()
                    || !doc.state.calc.waiting_undo.is_empty()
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
    if idx == active_tab && !host.finish_edit_for_close() {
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

pub(crate) fn force_close_tab<H: DocIoHost>(host: &mut H, idx: usize) {
    close_ready_tab(host,idx,false)
}

pub(crate) fn discard_confirmed_tab<H: DocIoHost>(host: &mut H, idx: usize) {
    close_ready_tab(host,idx,true)
}

fn close_ready_tab<H: DocIoHost>(host:&mut H, mut idx:usize, discard:bool) {
    let Some(closing_uid) = tab_uid(host, idx) else {
        return;
    };
    // A new conflict can arrive after Save was chosen, including for a parked tab.
    if super::conflict_close::pause(host, idx) {
        return;
    }
    save_tab_position(host, idx);
    {
        let (c, _) = host.io_mut();
        if c.workspace
            .doc_tab_rename
            .as_ref()
            .is_some_and(|r| r.doc_uid == closing_uid)
        {
            c.workspace.doc_tab_rename = None;
        }
        if c.workspace
            .doc_tab_menu
            .as_ref()
            .is_some_and(|m| m.target == crate::doc_tab_menu::DocTabMenuTarget::Tab(closing_uid))
        {
            c.workspace.doc_tab_menu = None;
        }
    }
    if host.workbook_draft_window(Some(closing_uid)).is_some() {
        *host.io_mut().0.status = "请先在独立窗口确认或取消正在编辑的单元格".into();
        return;
    }
    let (c, _) = host.io_ref();
    let net = match &c.workspace.tabs[idx] {
        TabSlot::Active => c.net.as_ref(),
        TabSlot::Parked(doc) => doc.core.net.as_ref(),
    };
    if net.is_some_and(|n| !n.try_pause_host_writes()) {
        save::pause_close(host, closing_uid, Some("有成员刚提交了修改，请核对后再关闭".into()));
        return;
    }
    {
        let closed_path = tab_file_path(host, closing_uid);
        let (c, _) = host.io_mut();
        c.workspace.pinned_tabs.remove(&closing_uid);
        c.workspace
            .batch_close_queue
            .retain(|&uid| uid != closing_uid);
        if let Some(path) = closed_path {
            c.workspace.recently_closed_tabs.retain(|p| p != &path);
            c.workspace.recently_closed_tabs.push_back(path);
            while c.workspace.recently_closed_tabs.len() > MAX_RECENTLY_CLOSED_TABS {
                c.workspace.recently_closed_tabs.pop_front();
            }
        }
    }
    {
        if host.edit_doc_uid() == Some(closing_uid) {
            host.cancel_edit();
        } else if idx == host.io_ref().0.workspace.active_tab
            && host.is_editing()
            && !host.is_on_edit_origin_doc()
        {
            restore_edit_before_closing_reference(host);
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
        host.remember_closing_picks(idx);
        if discard { host.discard_source_links(idx); }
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
        // Tab caches may contain unsaved inputs while disk still has exactly
        // its previous stamp. Restore disk ownership before dropping the bindings.
        let mut retry = false;
        for (key,source) in a.xlink_tab_uids.iter() {
            if *source == closing_uid {
                a.xlink_stamps.remove(key);
                retry |= key.0 == *c.doc_uid;
            }
        }
        if retry { *a.xlink_last_check = None; }
        a.xlink_stamps.retain(|&(doc, _), _| doc != closing_uid);
        a.xlink_resolved.retain(|&(doc, _), _| doc != closing_uid);
        a.xlink_tab_gens
            .retain(|&(doc, _), stamp| doc != closing_uid && stamp.source_uid != closing_uid);
        a.xlink_tab_uids
            .retain(|&(doc, _), src| doc != closing_uid && *src != closing_uid);
        a.xlink_ref_history.remove(&closing_uid);
        for entries in a.xlink_ref_history.values_mut() {
            for entry in entries.iter_mut() {
                entry.dependents.retain(|d| d.dep_doc_uid != closing_uid);
            }
            entries.retain(|entry| !entry.dependents.is_empty());
        }
        a.xlink_ref_history.retain(|_, entries| !entries.is_empty());
        a.xlinks_trusted_docs.remove(&closing_uid);
    }
    crate::collaboration::discard_pending_join_probe(closing_uid);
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
            c.workspace.batch_close_queue.clear();
            c.workspace.pinned_tabs.clear();
            c.workspace.doc_tab_menu = None;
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

#[cfg(test)]
mod close_edit_tests;

#[cfg(test)]
mod short_dir_tests {
    use super::format_recent_short_dir;
    use std::path::Path;

    #[test]
    fn format_recent_short_dir_uses_native_backslash_and_middle_ellipsis() {
        assert_eq!(
            format_recent_short_dir(Path::new(r"D:\finance\dept\2026\Q1")),
            r"D:\…\2026\Q1"
        );
        assert_eq!(
            format_recent_short_dir(Path::new(r"\\?\D:\finance\dept\2026\Q1")),
            r"D:\…\2026\Q1"
        );
        assert_eq!(
            format_recent_short_dir(Path::new(r"\\nas\share\2025\2026\Q1")),
            r"\\nas\share\…\2026\Q1"
        );
        assert_eq!(
            format_recent_short_dir(Path::new(r"\\?\UNC\nas\share\2025\2026\Q1")),
            r"\\nas\share\…\2026\Q1"
        );
        assert_eq!(
            format_recent_short_dir(Path::new(r"D:\docs")),
            r"D:\docs"
        );
        assert_eq!(
            format_recent_short_dir(Path::new(r"D:\")),
            r"D:\"
        );
        assert!(
            !format_recent_short_dir(Path::new("D:/finance/dept/2026/Q1")).contains('/'),
            "Windows recent directory display must use native backslash separators"
        );
    }
}

#[cfg(test)]
mod remote_rename_tests {
    use super::*;

    #[test]
    fn remote_rename_checks_in_background_and_commits_without_probing() {
        let env = crate::test_env::TestEnv::new("n9-remote-rename");
        let ctx = egui::Context::default();
        let old = env.path("before.xlsx");
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        sheetcore::xlsx::save_atomic(&old, &app.wb).unwrap();
        app.wb.path = Some(old.clone());
        let uid = app.doc_uid;
        let run = |app: &mut crate::SheetApp, name: &str| {
            assert_eq!(queue_remote_rename(&*app, &ctx, uid, old.clone(), name, None), Ok(true));
            let end = Instant::now() + Duration::from_secs(10);
            while ctx.data(|d| d.get_temp::<RemoteRename>(remote_rename_id())).is_some() {
                assert!(Instant::now() < end);
                poll_remote_rename(app, &ctx);
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        assert!(crate::session_lock::claim_election_for(&old, "someone-else"));
        run(&mut app, "blocked");
        assert!(old.exists() && !env.path("blocked.xlsx").exists());
        crate::session_lock::release_election_for(&old, "someone-else");

        // A dead host's card costs a probe. That must happen in the worker only.
        crate::session_lock::write_session(&old, "127.0.0.1:1", "gone", "dead-room", 1).unwrap();
        crate::session_lock::reset_save_check_probe_calls_for_test();
        run(&mut app, "after");
        assert_eq!(crate::session_lock::save_check_probe_calls_for_test(), 0);
        assert_eq!(app.wb.path.as_deref(), Some(env.path("after.xlsx").as_path()), "{}", app.status);
        assert!(!old.exists());
    }
}

#[cfg(test)]
mod file_association_tests {
    use super::*;

    #[test]
    fn registration_runs_in_the_background_and_reports_how_it_ended() {
        let _env = crate::test_env::TestEnv::new("file-association");
        let ctx = egui::Context::default();
        let mut boxed = crate::SheetApp::new_with_context(&ctx, None);
        let app = &mut *boxed;
        let finish = |app: &mut crate::SheetApp| {
            let end = Instant::now() + Duration::from_secs(20);
            while app.workspace.association_rx.is_some() {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(2));
                poll_file_association(app, &ctx);
            }
        };
        let ui = std::thread::current().id();
        let (release, held) = std::sync::mpsc::channel::<()>();
        register_in_background(app, false, move || {
            assert_ne!(std::thread::current().id(), ui);
            let _ = held.recv();
            Err(std::io::Error::other("denied"))
        });
        poll_file_association(app, &ctx);
        assert!(app.status.contains("正在登记"), "{}", app.status);
        register_in_background(app, true, || panic!("two at once"));
        assert!(app.status.contains("还没完成"), "{}", app.status);
        release.send(()).unwrap();
        finish(app);
        assert_eq!(app.status, "注册关联失败：denied");

        register_in_background(app, true, || Ok(()));
        finish(app);
        assert!(app.status.contains("默认打开方式"), "{}", app.status);
    }
}

#[cfg(test)]
mod m5p2c_o_restart;
