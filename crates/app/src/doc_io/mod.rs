//! 文档 I/O、多标签会话、外部链接同步与重启恢复窄接口模块族（M2-4b）。
//!
//! 本模块族按职责拆分为 6 个高内聚子模块，生产代码对顶层应用结构体严格保持 0 标识符、0 编译警告：
//! - [`open`]：文件打开、拖放工作簿/图片队列、加载诊断判定、后台打开/挂起标签轮询；
//! - [`save`]：原位保存、另存为、后台保存轮询、自动保存、关闭前保存队列与宿主保存回执；
//! - [`export_import`]：PDF/CSV/工作簿导入导出与打印页码范围；
//! - [`dialogs`]：加载诊断、打开/修改密码、加密设置、未保存关闭确认、CSV 导入导出与软件更新对话框；
//! - [`pictures`]：后台核对未载入的图片是否仍在文件中；
//! - [`xlinks`]：外部链接内存标签同步、后台磁盘监控与不受信任链接横幅；
//! - [`tabs`]：工作簿多标签停放/激活/切换/重排/关闭、重启会话恢复、窗口标题与单实例状态同步。

mod conflict_close;
pub(crate) mod dialogs;
pub(crate) mod export_import;
pub(crate) mod open;
pub(crate) mod path_checks;
pub(crate) mod pictures;
pub(crate) mod save;
pub(crate) mod tabs;
pub(crate) mod xlinks;
#[path = "../xls_bounds_guard.rs"]
pub(crate) mod xls_bounds_guard;

#[cfg(test)]
mod first_saved_source_tests;
#[cfg(test)]
mod link_history_tests;
#[cfg(test)]
mod open_path_tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui;
use sheetcore::Workbook;

use crate::app_state::AppWorkspaceState;
use crate::audit_ui::DocAuditState;
use crate::csv_import::CsvDlg;
use crate::doc_session::{DocSession, DocState};
use crate::document_tasks::DocumentTasks;
use crate::document_sign_ui;
use crate::net;
use crate::recovery;
use crate::single_instance;
use crate::ui_prefs;
use crate::{CsvExportDlg, HomeRecentEntry, NoticeBanner, UpdateUiState};

/// 核心单文档与工作区可变投影（保留原始 `wb` 与 `undo` 字段名，确保 M1 棘轮 1:1 透明可见）。
pub(crate) struct DocIoCore<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) undo: &'a mut sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) doc_uid: &'a mut u64,
    pub(crate) tasks: &'a mut Box<DocumentTasks>,
    pub(crate) net: &'a mut Option<net::Net>,
    pub(crate) doc: &'a mut Box<DocState>,
    pub(crate) status: &'a mut String,
    pub(crate) workspace: &'a mut AppWorkspaceState,
}

/// 应用运行态窄引用（仅暴露文件 I/O、最近文件、恢复、外链与更新所需字段，不暴露重型 UI/树组件）。
pub(crate) struct DocIoAppRefs<'a> {
    pub(crate) t0: Instant,
    pub(crate) prefs: &'a mut ui_prefs::UiPrefs,
    pub(crate) my_name: &'a str,
    pub(crate) autosave: bool,
    pub(crate) show_formula_bar: bool,
    pub(crate) last_title: &'a mut String,
    pub(crate) win_geom_dirty_at: &'a mut Option<Instant>,
    pub(crate) last_typing_input: Option<Instant>,
    pub(crate) open_requests: &'a Option<Receiver<PathBuf>>,
    pub(crate) shared_instance_state: &'a Option<Arc<Mutex<single_instance::InstanceState>>>,
    pub(crate) allow_instance_handoff: bool,
    pub(crate) last_instance_fp: &'a mut Option<u64>,
    pub(crate) update_done: &'a mut bool,
    pub(crate) update_ui: &'a mut UpdateUiState,
    pub(crate) update_ready_restart: &'a mut bool,
    pub(crate) audit_keypair: &'a mut Option<sheetcore::audit::AuditKeyPair>,
    pub(crate) backstage: &'a mut bool,
    pub(crate) recent_cache: &'a mut Option<Vec<HomeRecentEntry>>,
    pub(crate) recovery_worker: Option<&'a recovery::RecoveryWorker>,
    pub(crate) recovery_saved_gen: &'a mut HashMap<u64, u64>,
    pub(crate) recovery_inflight_gen: &'a mut HashMap<u64, u64>,
    pub(crate) xlink_last_check: &'a mut Option<Instant>,
    pub(crate) xlink_stamps: &'a mut HashMap<(u64, usize), Option<(PathBuf, u64, u128, u64)>>,
    pub(crate) xlink_resolved: &'a mut HashMap<(u64, usize), Option<PathBuf>>,
    pub(crate) xlink_tab_gens: &'a mut HashMap<(u64, usize), xlinks::OpenTabSync>,
    pub(crate) xlink_tab_uids: &'a mut HashMap<(u64, usize), u64>,
    pub(crate) xlink_ref_history: &'a mut HashMap<u64, std::collections::VecDeque<crate::app_state::SourceXlinkHistoryEntry>>,
    pub(crate) xlink_bg_rx: &'a mut Option<crate::doc_io::xlinks::XlinkWatch>,
    pub(crate) xlinks_trusted_docs: &'a mut HashSet<u64>,
    pub(crate) outputs: &'a mut crate::output_jobs::OutputJobs,
    pub(crate) macro_run_rx: &'a mut Option<Receiver<Result<(String, PathBuf), String>>>,
    pub(crate) macro_result_dlg: &'a mut Option<(String, PathBuf)>,
    pub(crate) has_csv_job: bool,
}

/// 核心单文档与工作区只读投影（用于 `&self` 查询方法如 `tab_title`/`has_pending_save`/`xlink_hint_paths`）。
pub(crate) struct DocIoCoreRef<'a> {
    pub(crate) wb: &'a Workbook,
    pub(crate) doc_uid: u64,
    pub(crate) tasks: &'a DocumentTasks,
    pub(crate) net: &'a Option<net::Net>,
    pub(crate) doc: &'a DocState,
    pub(crate) workspace: &'a AppWorkspaceState,
}

/// 应用运行态只读投影。
pub(crate) struct DocIoAppRead<'a> {
    pub(crate) recent_cache: &'a Option<Vec<HomeRecentEntry>>,
    pub(crate) xlink_resolved: &'a HashMap<(u64, usize), Option<PathBuf>>,
    pub(crate) xlink_tab_uids: &'a HashMap<(u64, usize), u64>,
}

/// 文档 I/O 与多标签工作簿宿主窄接口。
pub(crate) trait DocIoHost {
    fn io_mut(&mut self) -> (DocIoCore<'_>, DocIoAppRefs<'_>);
    fn io_ref(&self) -> (DocIoCoreRef<'_>, DocIoAppRead<'_>);

    // Lightweight state queries
    fn is_editing(&self) -> bool;
    fn is_note_editing(&self) -> bool { false }
    /// Observation only. Async joins must not submit a draft to test whether a tab may be replaced.
    fn has_pending_join_input(&self) -> bool { false }
    /// Cell input of this workbook that a host save will not include because it is not committed.
    fn has_uncommitted_save_input(&self) -> bool { false }
    /// A parked save must not redirect input destined for the active tab.
    fn foreground_action_pending(&self) -> bool { false }
    fn editing_is_formula(&self) -> bool;
    fn focus_editing_for_cross_book_ref(&mut self, move_to_fx: bool);
    fn ai_is_busy(&self) -> bool;
    fn has_pending_update_writes(&self) -> bool { false }
    fn ai_sync_sandbox_mounts(&mut self, doc_uid: u64);
    fn on_workbook_replaced_in_place(&mut self) {}
    fn abort_ai_for_reload(&mut self) {}
    fn ai_recalculated(&mut self, _previous_gen: u64) {}
    fn ai_drop_target(&self, pos: Option<egui::Pos2>) -> path_checks::AiDropTarget;
    fn try_drop_on_ai_panel(
        &mut self,
        drop_pos: Option<egui::Pos2>,
        dirs: &[PathBuf],
        images: &[PathBuf],
        files: &[PathBuf],
    ) -> bool;
    fn try_drop_dirs_to_ai(&mut self, ctx: &egui::Context, dirs: Vec<PathBuf>, only_dirs: bool) -> bool;
    fn pivot_bg_running(&self) -> bool;
    fn pivot_has_save_after_refresh(&self) -> bool;
    /// Exports and templates the user asked for that are still being written. The window waits.
    fn has_pending_file_output(&self) -> bool { false }
    /// Runs an undo asked for before this save. True while it still has to wait for an open draft.
    fn undo_goes_before_save(&mut self) -> bool { false }
    fn set_pivot_save_after_refresh(
        &mut self,
        doc_uid: u64,
        force_dialog: bool,
        cert: Option<document_sign_ui::SignatureChoice>,
    );
    fn finish_pivot_refreshes_before_park(&mut self);
    fn park_pivot_refreshes(&mut self) {}
    fn restore_pivot_refreshes(&mut self) {}
    fn poll_pivot_model_bg(&mut self);

    fn editor_has_dv_alert(&self) -> bool;
    fn edit_doc_uid(&self) -> Option<u64>;
    fn set_edit_origin(&mut self, uid: u64, sheet: usize, sel: (u32, u32));
    fn get_or_insert_edit_origin(&mut self, uid: u64, sheet: usize, sel: (u32, u32));
    fn save_edit_origin_locks(
        &mut self,
        my_lock: Option<(usize, u32, u32)>,
        req_lock: Option<(usize, u32, u32)>,
    );
    fn take_edit_origin_locks(
        &mut self,
    ) -> Option<(Option<(usize, u32, u32)>, Option<(usize, u32, u32)>)>;
    fn edit_picked_book(&self, name_lower: &str) -> Option<&xlinks::PickedBook>;
    fn remember_closing_picks(&mut self, idx: usize);
    fn discard_source_links(&mut self, _idx: usize) {}
    fn wiz_pick_active(&self) -> bool;
    fn fn_wizard_orig_doc_uid(&self) -> Option<u64>;
    fn clear_fn_wizard(&mut self);

    fn is_modal_blocking_open(&self) -> bool;
    fn has_sort_warn_dlg(&self) -> bool;
    fn has_resign_dialog(&self) -> bool;
    fn clear_print_preview(&mut self);
    #[cfg(test)]
    fn print_range_config(&self) -> (u8, usize, u32, u32);
    fn take_member_password(&mut self, _addr: &str) -> String { String::new() }
    fn set_join_addr(&mut self, addr: String);
    fn set_join_addr_if_empty(&mut self, addr: String) {
        self.set_join_addr(addr);
    }
    fn clear_audit_archive_msg(&mut self);
    fn security_dialogs_mut(
        &mut self,
    ) -> (
        &mut Option<(u64, String, bool)>,
        &mut Option<(PathBuf, String, String)>,
        &mut Option<dialogs::EncryptDialog>,
    );
    /// 后台读取别的文件时，向用户要打开密码。
    fn file_password_asker(&self, reader: crate::file_password::Reader) -> crate::file_password::Asker;
    fn take_csv_export_dlg(&mut self) -> Option<CsvExportDlg>;
    fn put_csv_export_dlg(&mut self, dlg: CsvExportDlg);
    fn take_csv_dlg(&mut self) -> Option<CsvDlg>;
    fn put_csv_dlg(&mut self, dlg: CsvDlg);
    fn csv_dlg_is_valid(&self, dlg: &CsvDlg) -> bool;
    fn invalidate_cf_stats(&mut self);
    fn commit_link_cache_change(&mut self);
    fn only_shared_cell_edits(&self) -> bool { false }
    /// Whether a room may need the links as they were before a change.
    fn shares_link_changes(&self) -> bool { false }
    fn sync_external_links_meta(
        &mut self,
        _before: (Vec<sheetcore::xlinks::ExternalBook>, bool),
        _was_shared_only: bool,
    ) {}
    fn on_first_source_path(&mut self, uid: u64, path: &Path);
    fn forget_closed_doc_caches(&mut self, doc_uid: u64);
    fn set_reveal_probe_selection(&mut self, reveal: bool);

    // AppRuntime non-plain helper hooks
    fn revision_barrier(&self) -> crate::RevisionBarrier;
    fn tree_set_recent(&mut self, paths: Vec<PathBuf>);
    fn tree_locate_current(&mut self, abs: PathBuf);
    fn request_recent_metadata(&mut self, path: &Path);

    // Delegate actions onto existing sibling subsystems
    fn ensure_audit_keypair(&mut self) -> Result<sheetcore::audit::AuditKeyPair, String>;
    fn sync_audit_undo_steps(
        _wb: &Workbook,
        _undo: &sheetcore::undo::UndoStack,
        _audit_state: &mut DocAuditState,
        _my_name: &str,
        _keypair_cache: Option<&sheetcore::audit::AuditKeyPair>,
    ) {}
    fn prepare_audit_save_ctx(
        wb: &Workbook,
        audit_state: &DocAuditState,
        tasks: &mut DocumentTasks,
        net: Option<&net::Net>,
        my_name: &str,
        keypair_cache: &mut Option<sheetcore::audit::AuditKeyPair>,
        rev_len: usize,
    );
    fn on_audit_save_completed(
        wb: &Workbook,
        audit_state: &mut DocAuditState,
        tasks: &mut DocumentTasks,
        net: Option<&net::Net>,
        saved_path: &Path,
        my_pubkey: Option<&str>,
    ) -> (Option<String>, bool);
    fn stop_parked_doc_session(doc: &mut DocSession);
    fn stop_parked_doc_session_at(doc: &mut DocSession, source: Option<&Path>);
    fn apply_recalculated_workbook(wb: &mut Workbook, calculated: Workbook);

    fn reload_revisions_after_open(&mut self);
    fn on_workbook_loaded_audit(&mut self);
    fn views_key(&self) -> String;
    fn set_notice(&mut self, banner: NoticeBanner);
    fn set_notice_quiet(&mut self, banner: NoticeBanner) {
        self.io_mut().0.doc.load.push_notice(banner);
    }
    fn clear_notice_tag(&mut self, tag: &str);
    fn run_post_load_probes(&mut self);
    fn start_host(&mut self);
    fn join_shared_in_place(&mut self);
    fn try_auto_join(&mut self);
    fn try_auto_join_parked(&mut self, _doc_uid: u64) {}
    fn start_filter(&mut self);

    fn set_deps(&mut self, deps: Arc<sheetcore::formula::deps::Deps>);
    fn fresh_deps_for_worker(&mut self) -> Option<Arc<sheetcore::formula::deps::Deps>>;
    fn request_silent_bg_recalc(&mut self);
    fn cancel_silent_recalc(&mut self);
    fn cancel_bg_recalc_on_switch(&mut self);
    fn flush_pending_dep_updates(&mut self) -> bool;

    fn is_delegated_collab_client(&self) -> bool;
    fn host_receipt_covers_workbook(&self) -> bool;
    fn drain_collab_outbox_all(&mut self) {}
    fn poll_pending_host_writes(&mut self) {}
    fn shared_source_requires_host(&self) -> bool;
    fn guest_send_audit_attest_before_save(&mut self);
    fn save_parked_room_original(&mut self, _idx: usize) -> bool { false }
    fn leave_session_at(&mut self, source: Option<&Path>);
    fn detach_session_for_navigation(&mut self);
    fn release_lock(&mut self);
    fn open_resign_dialog(&mut self);
    fn poll_history_warnings(&mut self);
    fn backup_busy(&self) -> bool;
    fn on_backup_doc_saved(&mut self, doc_uid: u64, old_path: Option<PathBuf>, new_path: PathBuf);
    fn on_doc_renamed(&mut self, _doc_uid: u64, _old_path: PathBuf, _new_path: PathBuf) {}
    fn poll_reorder(&mut self);
    fn set_workbook_open_password(&mut self, password: String);
    fn clear_workbook_open_password(&mut self);

    fn finish_pending_edit(&mut self) -> bool;
    /// 关闭文档时等待输入法上屏，普通点击换格仍走已有的失焦处理。
    fn finish_edit_for_close(&mut self) -> bool;
    fn cancel_edit(&mut self);
    fn reset_editor_state(&mut self);
    fn clear_formula_pick_state(&mut self);
    fn is_on_edit_origin(&self) -> bool;
    fn is_on_edit_origin_doc(&self) -> bool;
    fn edit_origin_label(&self) -> String;
    fn return_to_edit_origin(&mut self);
    fn copy_cancelled_offline_drafts_to_clipboard(&mut self) -> bool;
    fn clear_cancelled_offline_drafts(&mut self);
    fn drop_merge_confirmation(&mut self);
    fn clear_transient_on_doc_switch(&mut self, preserve_edit: bool);
    fn invalidate_caches_on_doc_switch(&mut self);

    fn workbook_draft_window(&self, doc: Option<u64>) -> Option<egui::ViewportId>;
    fn has_shape_text_draft(&self) -> bool;
    fn tab_has_queued_edits(&self, idx: usize) -> bool;
    fn grid_cell_at_pos(&self, pos: egui::Pos2) -> Option<(u32, u32)>;
    /// Whether `pos` is over the read-only workbook shown for comparison.
    fn over_comparison_pane(&self, pos: egui::Pos2) -> bool;
    fn insert_cell_image_files_at(&mut self, paths: &[PathBuf], anchor: (u32, u32));
    fn insert_picture_files_at(&mut self, paths: &[PathBuf], anchor: (u32, u32));

    fn draw_print_preview_wps(&mut self, ctx: &egui::Context);
    fn print_to_printer_native(&mut self);
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn finish_sheet_change(&mut self);
    fn submit_room_sheet_tab_ops(
        &mut self,
        _ops: Vec<sheetcore::tx::SheetTabOp>,
        _label: Option<&str>,
    ) -> Result<(), String> {
        Err("当前宿主不支持协作工作表批量提交".into())
    }
    fn open_csv_dialog(&mut self, path: &Path);
    fn confirm_csv(&mut self, dlg: CsvDlg);
    fn import_csv_choice(
        &mut self,
        path: &Path,
        delim: char,
        header: bool,
        enc: Option<sheetcore::csv::Encoding>,
        quote: char,
        text_cols: &[u32],
    );
}

pub(crate) fn sheet_layout_revs(sh: &sheetcore::model::Sheet) -> (u64, u64, u64, u64, u64) {
    crate::collab_session::sheet_layout_revs(sh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_session::TabSlot;
    use crate::test_env::TestEnv;

    struct MockDocIoHost {
        wb: Workbook,
        undo: sheetcore::undo::UndoStack,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        doc_gen: u64,
        doc_uid: u64,
        tasks: Box<DocumentTasks>,
        net: Option<net::Net>,
        doc: Box<DocState>,
        status: String,
        workspace: AppWorkspaceState,
        t0: Instant,
        prefs: ui_prefs::UiPrefs,
        my_name: String,
        autosave: bool,
        show_formula_bar: bool,
        last_title: String,
        win_geom_dirty_at: Option<Instant>,
        last_typing_input: Option<Instant>,
        open_requests: Option<Receiver<PathBuf>>,
        shared_instance_state: Option<Arc<Mutex<single_instance::InstanceState>>>,
        last_instance_fp: Option<u64>,
        update_done: bool,
        update_ui: UpdateUiState,
        update_ready_restart: bool,
        audit_keypair: Option<sheetcore::audit::AuditKeyPair>,
        backstage: bool,
        recent_cache: Option<Vec<HomeRecentEntry>>,
        recovery_saved_gen: HashMap<u64, u64>,
        recovery_inflight_gen: HashMap<u64, u64>,
        xlink_last_check: Option<Instant>,
        xlink_stamps: HashMap<(u64, usize), Option<(PathBuf, u64, u128, u64)>>,
        xlink_resolved: HashMap<(u64, usize), Option<PathBuf>>,
        xlink_tab_gens: HashMap<(u64, usize), xlinks::OpenTabSync>,
        xlink_tab_uids: HashMap<(u64, usize), u64>,
        xlink_ref_history: HashMap<u64, std::collections::VecDeque<crate::app_state::SourceXlinkHistoryEntry>>,
        xlink_bg_rx: Option<crate::doc_io::xlinks::XlinkWatch>,
        xlinks_trusted_docs: HashSet<u64>,
        outputs: crate::output_jobs::OutputJobs,
        macro_run_rx: Option<Receiver<Result<(String, PathBuf), String>>>,
        macro_result_dlg: Option<(String, PathBuf)>,
        modify_password_prompt: Option<(u64, String, bool)>,
        pw_prompt: Option<(PathBuf, String, String)>,
        enc_dlg: Option<dialogs::EncryptDialog>,
        file_passwords: crate::file_password::FilePasswords,
        csv_export_dlg: Option<CsvExportDlg>,
        csv_dlg: Option<CsvDlg>,
        last_password_set: Option<String>,
        opened_csv_paths: Vec<PathBuf>,
        transient_resets: usize,
        cache_invalidations: usize,
    }

    impl MockDocIoHost {
        fn new() -> Self {
            let wb = Workbook::new_blank();
            let doc = Box::new(DocState::new_for_blank(&wb));
            Self {
                wb,
                undo: sheetcore::undo::UndoStack::new(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 0,
                doc_uid: 1,
                tasks: Box::default(),
                net: None,
                doc,
                status: String::new(),
                workspace: AppWorkspaceState {
                    tabs: vec![TabSlot::Active],
                    active_tab: 0,
                    has_open_workbook: true,
                    show_start: false,
                    wb_epoch: 1,
                    confirm_close_target: None,
                    resume_exit_after_close_choice: false,
                    tab_close_confirm: None,
                    pending_tab_closes: Vec::new(),
                    close_save_error: None,
                    save_all_before_exit: false,
                    close_confirmed_uids: HashSet::new(),
                    prompt_next_dirty_on_exit: false,
                    pending_tab_switch: None,
                    pending_home_join_doc: None,
                    dropped_workbooks: std::collections::VecDeque::new(),
                    dropped_images: std::collections::VecDeque::new(),
                    drop_waits_for_edit: false,
                    path_checks: Default::default(),
                    association_rx: None,
                    detached_canvas: false,
                    detached_pick: None,
                    workbook_windows: Vec::new(),
                    split_grids: HashMap::new(),
                    polling_parked_collab: false,
                    autosave_pace: Default::default(),
                    doc_tab_rename: None,
                    pinned_tabs: HashSet::new(),
                    recently_closed_tabs: std::collections::VecDeque::new(),
                    batch_close_queue: std::collections::VecDeque::new(),
                    doc_tab_menu: None,
                },
                t0: Instant::now(),
                prefs: ui_prefs::UiPrefs::default(),
                my_name: "Tester".into(),
                autosave: false,
                show_formula_bar: true,
                last_title: String::new(),
                win_geom_dirty_at: None,
                last_typing_input: None,
                open_requests: None,
                shared_instance_state: None,
                last_instance_fp: None,
                update_done: true,
                update_ui: UpdateUiState::default(),
                update_ready_restart: false,
                audit_keypair: None,
                backstage: false,
                recent_cache: None,
                recovery_saved_gen: HashMap::new(),
                recovery_inflight_gen: HashMap::new(),
                xlink_last_check: None,
                xlink_stamps: HashMap::new(),
                xlink_resolved: HashMap::new(),
                xlink_tab_gens: HashMap::new(),
                xlink_tab_uids: HashMap::new(),
                xlink_ref_history: HashMap::new(),
                xlink_bg_rx: None,
                xlinks_trusted_docs: HashSet::new(),
                outputs: Default::default(),
                macro_run_rx: None,
                macro_result_dlg: None,
                modify_password_prompt: None,
                pw_prompt: None,
                enc_dlg: None,
                file_passwords: Default::default(),
                csv_export_dlg: None,
                csv_dlg: None,
                last_password_set: None,
                opened_csv_paths: Vec::new(),
                transient_resets: 0,
                cache_invalidations: 0,
            }
        }
    }

    impl DocIoHost for MockDocIoHost {
        fn io_mut(&mut self) -> (DocIoCore<'_>, DocIoAppRefs<'_>) {
            (
                DocIoCore {
                    wb: &mut self.wb,
                    undo: &mut self.undo,
                    sheet_idx: &mut self.sheet_idx,
                    sel: &mut self.sel,
                    sel_end: &mut self.sel_end,
                    doc_gen: &mut self.doc_gen,
                    doc_uid: &mut self.doc_uid,
                    tasks: &mut self.tasks,
                    net: &mut self.net,
                    doc: &mut self.doc,
                    status: &mut self.status,
                    workspace: &mut self.workspace,
                },
                DocIoAppRefs {
                    t0: self.t0,
                    prefs: &mut self.prefs,
                    my_name: &self.my_name,
                    autosave: self.autosave,
                    show_formula_bar: self.show_formula_bar,
                    last_title: &mut self.last_title,
                    win_geom_dirty_at: &mut self.win_geom_dirty_at,
                    last_typing_input: self.last_typing_input,
                    open_requests: &self.open_requests,
                    shared_instance_state: &self.shared_instance_state,
                    allow_instance_handoff: false,
                    last_instance_fp: &mut self.last_instance_fp,
                    update_done: &mut self.update_done,
                    update_ui: &mut self.update_ui,
                    update_ready_restart: &mut self.update_ready_restart,
                    audit_keypair: &mut self.audit_keypair,
                    backstage: &mut self.backstage,
                    recent_cache: &mut self.recent_cache,
                    recovery_worker: None,
                    recovery_saved_gen: &mut self.recovery_saved_gen,
                    recovery_inflight_gen: &mut self.recovery_inflight_gen,
                    xlink_last_check: &mut self.xlink_last_check,
                    xlink_stamps: &mut self.xlink_stamps,
                    xlink_resolved: &mut self.xlink_resolved,
                    xlink_tab_gens: &mut self.xlink_tab_gens,
                    xlink_tab_uids: &mut self.xlink_tab_uids,
                    xlink_ref_history: &mut self.xlink_ref_history,
                    xlink_bg_rx: &mut self.xlink_bg_rx,
                    xlinks_trusted_docs: &mut self.xlinks_trusted_docs,
                    outputs: &mut self.outputs,
                    macro_run_rx: &mut self.macro_run_rx,
                    macro_result_dlg: &mut self.macro_result_dlg,
                    has_csv_job: false,
                },
            )
        }

        fn io_ref(&self) -> (DocIoCoreRef<'_>, DocIoAppRead<'_>) {
            (
                DocIoCoreRef {
                    wb: &self.wb,
                    doc_uid: self.doc_uid,
                    tasks: &self.tasks,
                    net: &self.net,
                    doc: &self.doc,
                    workspace: &self.workspace,
                },
                DocIoAppRead {
                    recent_cache: &self.recent_cache,
                    xlink_resolved: &self.xlink_resolved,
                    xlink_tab_uids: &self.xlink_tab_uids,
                },
            )
        }

        fn is_editing(&self) -> bool { false }
        fn editing_is_formula(&self) -> bool { false }
        fn focus_editing_for_cross_book_ref(&mut self, _move_to_fx: bool) {}
        fn ai_is_busy(&self) -> bool { false }
        fn ai_sync_sandbox_mounts(&mut self, _doc_uid: u64) {}
        fn ai_drop_target(&self, _: Option<egui::Pos2>) -> path_checks::AiDropTarget {
            path_checks::AiDropTarget { session: (self.io_ref().0.doc_uid, 0, 0), epoch: 0, on_panel: false }
        }
        fn try_drop_on_ai_panel(&mut self, _: Option<egui::Pos2>, _: &[PathBuf], _: &[PathBuf], _: &[PathBuf]) -> bool { false }
        fn try_drop_dirs_to_ai(&mut self, _: &egui::Context, _: Vec<PathBuf>, _: bool) -> bool { false }
        fn pivot_bg_running(&self) -> bool { false }
        fn pivot_has_save_after_refresh(&self) -> bool { false }
        fn set_pivot_save_after_refresh(&mut self, _: u64, _: bool, _: Option<document_sign_ui::SignatureChoice>) {}
        fn finish_pivot_refreshes_before_park(&mut self) {}
        fn poll_pivot_model_bg(&mut self) {}
        fn editor_has_dv_alert(&self) -> bool { false }
        fn edit_doc_uid(&self) -> Option<u64> { None }
        fn set_edit_origin(&mut self, _: u64, _: usize, _: (u32, u32)) {}
        fn get_or_insert_edit_origin(&mut self, _: u64, _: usize, _: (u32, u32)) {}
        fn save_edit_origin_locks(&mut self, _: Option<(usize, u32, u32)>, _: Option<(usize, u32, u32)>) {}
        fn take_edit_origin_locks(&mut self) -> Option<(Option<(usize, u32, u32)>, Option<(usize, u32, u32)>)> { None }
        fn edit_picked_book(&self, _: &str) -> Option<&xlinks::PickedBook> { None }
        fn remember_closing_picks(&mut self, _: usize) {}
        fn wiz_pick_active(&self) -> bool { false }
        fn fn_wizard_orig_doc_uid(&self) -> Option<u64> { None }
        fn clear_fn_wizard(&mut self) {}
        fn is_modal_blocking_open(&self) -> bool { false }
        fn has_sort_warn_dlg(&self) -> bool { false }
        fn has_resign_dialog(&self) -> bool { false }
        fn clear_print_preview(&mut self) {}
        #[cfg(test)]
        fn print_range_config(&self) -> (u8, usize, u32, u32) { (0, 0, 1, 1) }
        fn set_join_addr(&mut self, _: String) {}
        fn clear_audit_archive_msg(&mut self) {}
        fn security_dialogs_mut(&mut self) -> (
            &mut Option<(u64, String, bool)>,
            &mut Option<(PathBuf, String, String)>,
            &mut Option<dialogs::EncryptDialog>,
        ) {
            (&mut self.modify_password_prompt, &mut self.pw_prompt, &mut self.enc_dlg)
        }
        fn file_password_asker(&self, reader: crate::file_password::Reader) -> crate::file_password::Asker {
            self.file_passwords.asker(self.doc_uid, reader, None)
        }
        fn clear_workbook_open_password(&mut self) { self.wb.encryption = None; }
        fn take_csv_export_dlg(&mut self) -> Option<CsvExportDlg> { self.csv_export_dlg.take() }
        fn put_csv_export_dlg(&mut self, dlg: CsvExportDlg) { self.csv_export_dlg = Some(dlg); }
        fn take_csv_dlg(&mut self) -> Option<CsvDlg> { self.csv_dlg.take() }
        fn put_csv_dlg(&mut self, dlg: CsvDlg) { self.csv_dlg = Some(dlg); }
        fn csv_dlg_is_valid(&self, _: &CsvDlg) -> bool { true }
        fn invalidate_cf_stats(&mut self) {}
        fn commit_link_cache_change(&mut self) { self.doc_gen = self.doc_gen.wrapping_add(1); }
        fn on_first_source_path(&mut self, _: u64, _: &Path) {}
        fn forget_closed_doc_caches(&mut self, _: u64) {}
        fn set_reveal_probe_selection(&mut self, _: bool) {}
        fn revision_barrier(&self) -> crate::RevisionBarrier { crate::RevisionBarrier::default() }
        fn tree_set_recent(&mut self, _: Vec<PathBuf>) {}
        fn tree_locate_current(&mut self, _: PathBuf) {}
        fn request_recent_metadata(&mut self, _: &Path) {}
        fn ensure_audit_keypair(&mut self) -> Result<sheetcore::audit::AuditKeyPair, String> { Err("mock".into()) }
        fn prepare_audit_save_ctx(_: &Workbook, _: &DocAuditState, _: &mut DocumentTasks, _: Option<&net::Net>, _: &str, _: &mut Option<sheetcore::audit::AuditKeyPair>, _: usize) {}
        fn on_audit_save_completed(_: &Workbook, _: &mut DocAuditState, _: &mut DocumentTasks, _: Option<&net::Net>, _: &Path, _: Option<&str>) -> (Option<String>, bool) { (None, false) }
        fn stop_parked_doc_session(_: &mut DocSession) {}
        fn stop_parked_doc_session_at(_: &mut DocSession, _: Option<&Path>) {}
        fn apply_recalculated_workbook(wb: &mut Workbook, calculated: Workbook) { *wb = calculated; }
        fn reload_revisions_after_open(&mut self) {}
        fn on_workbook_loaded_audit(&mut self) {}
        fn views_key(&self) -> String { "mock".into() }
        fn set_notice(&mut self, banner: NoticeBanner) { self.doc.load.push_notice(banner); }
        fn clear_notice_tag(&mut self, tag: &str) { self.doc.load.clear_notice_tag(tag); }
        fn run_post_load_probes(&mut self) {}
        fn start_host(&mut self) {}
        fn join_shared_in_place(&mut self) {}
        fn try_auto_join(&mut self) {}
        fn start_filter(&mut self) {}
        fn set_deps(&mut self, deps: Arc<sheetcore::formula::deps::Deps>) { self.doc.calc.deps = deps; }
        fn fresh_deps_for_worker(&mut self) -> Option<Arc<sheetcore::formula::deps::Deps>> { None }
        fn request_silent_bg_recalc(&mut self) {}
        fn cancel_silent_recalc(&mut self) {}
        fn cancel_bg_recalc_on_switch(&mut self) {}
        fn flush_pending_dep_updates(&mut self) -> bool { true }
        fn is_delegated_collab_client(&self) -> bool { false }
        fn host_receipt_covers_workbook(&self) -> bool { false }
        fn shared_source_requires_host(&self) -> bool { false }
        fn guest_send_audit_attest_before_save(&mut self) {}
        fn leave_session_at(&mut self, _: Option<&Path>) {}
        fn detach_session_for_navigation(&mut self) {}
        fn release_lock(&mut self) {}
        fn open_resign_dialog(&mut self) {}
        fn poll_history_warnings(&mut self) {}
        fn backup_busy(&self) -> bool { false }
        fn on_backup_doc_saved(&mut self, _: u64, _: Option<PathBuf>, _: PathBuf) {}
        fn poll_reorder(&mut self) {}
        fn set_workbook_open_password(&mut self, password: String) { self.last_password_set = Some(password); }
        fn finish_pending_edit(&mut self) -> bool { true }
        fn finish_edit_for_close(&mut self) -> bool { self.finish_pending_edit() }
        fn cancel_edit(&mut self) {}
        fn reset_editor_state(&mut self) {}
        fn clear_formula_pick_state(&mut self) {}
        fn is_on_edit_origin(&self) -> bool { true }
        fn is_on_edit_origin_doc(&self) -> bool { true }
        fn edit_origin_label(&self) -> String { String::new() }
        fn return_to_edit_origin(&mut self) {}
        fn copy_cancelled_offline_drafts_to_clipboard(&mut self) -> bool { false }
        fn clear_cancelled_offline_drafts(&mut self) {}
        fn drop_merge_confirmation(&mut self) {}
        fn clear_transient_on_doc_switch(&mut self, _preserve_edit: bool) { self.transient_resets += 1; }
        fn invalidate_caches_on_doc_switch(&mut self) { self.cache_invalidations += 1; }
        fn workbook_draft_window(&self, _: Option<u64>) -> Option<egui::ViewportId> { None }
        fn has_shape_text_draft(&self) -> bool { false }
        fn tab_has_queued_edits(&self, _: usize) -> bool { false }
        fn grid_cell_at_pos(&self, _: egui::Pos2) -> Option<(u32, u32)> { None }
        fn over_comparison_pane(&self, _: egui::Pos2) -> bool { false }
        fn insert_cell_image_files_at(&mut self, _: &[PathBuf], _: (u32, u32)) {}
        fn insert_picture_files_at(&mut self, _: &[PathBuf], _: (u32, u32)) {}
        fn draw_print_preview_wps(&mut self, _: &egui::Context) {}
        fn print_to_printer_native(&mut self) {}
        fn switch_sheet_view(&mut self, idx: usize) -> bool {
            if idx < self.wb.sheets.len() { self.sheet_idx = idx; true } else { false }
        }
        fn finish_sheet_change(&mut self) {}
        fn open_csv_dialog(&mut self, path: &Path) { self.opened_csv_paths.push(path.to_path_buf()); }
        fn confirm_csv(&mut self, _: CsvDlg) {}
        fn import_csv_choice(&mut self, _: &Path, _: char, _: bool, _: Option<sheetcore::csv::Encoding>, _: char, _: &[u32]) {}
    }

    #[test]
    fn tabs_park_switch_move_and_title_via_narrow_host() {
        let mut host = MockDocIoHost::new();
        host.wb.path = Some(PathBuf::from("alpha.xlsx"));
        host.sel = (3, 4);
        assert_eq!(tabs::tab_title(&host, 0), "alpha.xlsx");

        tabs::open_in_new_tab(&mut host, PathBuf::new());
        assert_eq!(host.workspace.tabs.len(), 2);
        assert_eq!(host.workspace.active_tab, 1);
        assert_eq!(tabs::tab_title(&host, 0), "alpha.xlsx");
        assert_eq!(tabs::tab_title(&host, 1), "未命名");
        assert!(host.transient_resets >= 1);
        assert!(host.cache_invalidations >= 1);

        assert!(tabs::move_tab(&mut host, 0, 1));
        assert_eq!(host.workspace.active_tab, 0);
        assert_eq!(tabs::tab_title(&host, 1), "alpha.xlsx");

        tabs::switch_tab(&mut host, 1);
        assert_eq!(host.workspace.active_tab, 1);
        assert_eq!(host.sel, (3, 4));
        assert_eq!(host.wb.path.as_deref(), Some(Path::new("alpha.xlsx")));
    }

    #[test]
    fn save_restart_session_roundtrips_paths_and_active_tab() {
        let env = TestEnv::new("doc_io_restart_session");
        let f1 = env.root().join("book1.xlsx");
        let f2 = env.root().join("book2.xlsx");
        std::fs::write(&f1, b"stub1").unwrap();
        std::fs::write(&f2, b"stub2").unwrap();

        let mut host = MockDocIoHost::new();
        host.wb.path = Some(f1.clone());
        let mut parked_wb = Workbook::new_blank();
        parked_wb.path = Some(f2.clone());
        let parked_state = DocState::new_for_blank(&parked_wb);
        host.workspace.tabs.push(TabSlot::Parked(Box::new(DocSession {
            title: "book2.xlsx".into(),
            core: crate::doc_session::DocCore {
                wb: parked_wb,
                undo: sheetcore::undo::UndoStack::new(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 0,
                doc_uid: 2,
                tasks: Box::default(),
                net: None,
            },
            state: Box::new(parked_state),
        })));
        host.workspace.active_tab = 0;

        assert!(tabs::save_restart_session(&host));
        let sess_path = crate::debug_flags::app_dir().join("restart-session.txt");
        let raw = std::fs::read_to_string(&sess_path).unwrap();
        assert!(raw.contains("active=0"));
        assert!(raw.contains("book1.xlsx"));
        assert!(raw.contains("book2.xlsx"));
    }

    #[test]
    fn csv_export_polls_parked_snapshot_recalculates_and_guards_approved_target() {
        use sheetcore::csv::Encoding;
        use sheetcore::xlsx::SaveTarget;
        use sheetcore::{Cell, Value};
        let env = TestEnv::new("csv_export_snapshot");
        let mut host = MockDocIoHost::new();
        let out = env.path("selected.csv");
        let wait = |host: &mut MockDocIoHost| {
            let deadline = Instant::now() + std::time::Duration::from_secs(15);
            while save::has_pending_save(host) && Instant::now() < deadline {
                save::poll_save(host);
                std::thread::yield_now();
            }
            assert!(!save::has_pending_save(host), "{}", host.status);
        };
        host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(4.0), formula: None });
        host.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
        host.wb.dirty = true;
        host.tasks.needs_full = true;
        let approved = SaveTarget::new_file(&out).unwrap();
        save::start_csv_export(&mut host.io_mut().0, approved, &[], ',', Encoding::Utf8, false).unwrap();
        host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        assert!(save::has_pending_save(&host));
        tabs::open_in_new_tab(&mut host, PathBuf::new());
        assert!(save::other_document_paths(&host, 1).contains(&out));
        tabs::request_close_tab(&mut host, 0);
        assert_eq!(host.workspace.tabs.len(), 2);
        wait(&mut host);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "4,12\n");
        assert_eq!(host.workspace.active_tab, 1);
        let TabSlot::Parked(parked) = &host.workspace.tabs[0] else { panic!("missing owner") };
        assert_eq!(parked.core.wb.sheets[0].value(0, 0), Value::Number(7.0));
        assert!(parked.core.wb.dirty);

        let approved = SaveTarget::capture(&out).unwrap();
        std::fs::write(&out, "newer contents").unwrap();
        host.workspace.pending_tab_closes.push(host.doc_uid);
        assert!(save::start_csv_export(
            &mut host.io_mut().0, approved.clone(), &[], ',', Encoding::Utf8, true,
        ).is_err());
        host.workspace.pending_tab_closes.clear();
        assert!(save::start_csv_export(
            &mut host.io_mut().0, approved.clone(), std::slice::from_ref(&out), ',', Encoding::Utf8, true,
        ).is_err());
        save::start_csv_export(&mut host.io_mut().0, approved, &[], ',', Encoding::Utf16Le, false).unwrap();
        host.workspace.save_all_before_exit = true;
        host.workspace.prompt_next_dirty_on_exit = true;
        wait(&mut host);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "newer contents");
        assert!(!host.workspace.save_all_before_exit);
        assert!(!host.workspace.prompt_next_dirty_on_exit);
        assert_eq!(host.doc.load.notice.as_ref().and_then(|n| n.tag), Some("csv_export_error"));
    }

    #[test]
    fn saved_package_cannot_reuse_open_time_hash_on_active_or_parked_tab() {
        let env = TestEnv::new("shared-saved-base");
        for park in [false, true] {
            let mut host = MockDocIoHost::new();
            let path = env.path(&format!("version-{park}.xlsx"));
            sheetcore::xlsx::save(&path, &host.wb).unwrap();
            host.wb = sheetcore::xlsx::load(&path).unwrap();
            let old = crate::session_lock::file_base_hash(&path);
            assert!(!old.is_empty());
            host.doc.collab.wb_base_hash = old.clone();
            let (late, rx) = std::sync::mpsc::channel();
            host.tasks.base_hash_rx = Some(rx);
            host.wb.sheet_mut(0).set(0, 0, sheetcore::Cell {
                value: sheetcore::Value::Number(31.0), formula: None,
            });
            host.wb.dirty = true;
            host.tasks.start_save(&mut host.wb, path.clone());
            if park {
                tabs::open_in_new_tab(&mut host, PathBuf::new());
            }
            late.send((path.clone(), old.clone())).unwrap();
            let end = Instant::now() + std::time::Duration::from_secs(12);
            while save::has_pending_save(&host) {
                save::poll_save(&mut host);
                assert!(Instant::now() < end);
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            if park {
                tabs::switch_tab(&mut host, 0);
            }
            let hash = crate::session_lock::file_base_hash(&path);
            assert_ne!(old, hash);
            assert!(host.tasks.base_hash_rx.is_none());
            assert_ne!(host.doc.collab.wb_base_hash, old);
            assert!(host.doc.collab.wb_base_hash.is_empty() || host.doc.collab.wb_base_hash == hash);
            assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                sheetcore::Value::Number(31.0));
        }
    }

    #[test]
    fn shared_path_csv_worker_guards_alias_before_export() {
        let env = TestEnv::new("csv-export-alias");
        let original = env.path("source.csv");
        std::fs::write(&original, b"keep original").unwrap();
        std::fs::create_dir_all(env.path("aliases")).unwrap();
        let alias = env.path("aliases").join("..").join("source.csv");
        let approved = sheetcore::xlsx::SaveTarget::capture(&alias).unwrap();
        let mut host = MockDocIoHost::new();
        host.wb.path = Some(original.clone());
        single_instance::PATH_LOOKUPS.with(|n| n.set(0));
        save::start_csv_export(
            &mut host.io_mut().0, approved, &[], ',', sheetcore::csv::Encoding::Utf8, false,
        ).unwrap();
        assert_eq!(single_instance::PATH_LOOKUPS.with(|n| n.get()), 0);
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while save::has_pending_save(&host) && Instant::now() < deadline {
            save::poll_save(&mut host);
            std::thread::yield_now();
        }
        assert!(!save::has_pending_save(&host));
        assert_eq!(std::fs::read(&original).unwrap(), b"keep original");
        assert_eq!(host.doc.load.notice.as_ref().and_then(|n| n.tag), Some("csv_export_error"));
    }

    #[test]
    fn open_csv_routes_delimited_text_and_renames_sheet() {
        let env = TestEnv::new("doc_io_open_csv");
        let csv = env.root().join("sales_report.csv");
        std::fs::write(&csv, "a,b\n1,2\n").unwrap();

        let mut host = MockDocIoHost::new();
        open::open_path_plain(&mut host, csv.clone());
        assert_eq!(host.wb.sheet(0).name, "sales_report");
        assert_eq!(host.opened_csv_paths, vec![csv]);
    }

    fn linked_source_fixture(env: &TestEnv, rows: u32) -> MockDocIoHost {
        let mut host = MockDocIoHost::new();
        host.wb.path = Some(env.path("destination.xlsx"));
        let mut source = Workbook::new_blank();
        source.sheets[0].name = "Sheet1".into();
        for row in 0..rows {
            for col in 0..5 {
                source.sheets[0].set(row, col, sheetcore::Cell {
                    formula: None,
                    value: sheetcore::Value::Number((1 + row * 5 + col) as f64),
                });
            }
        }
        let first = env.path("src1.xlsx");
        sheetcore::xlsx::save_atomic(&first, &source).unwrap();
        for index in 1..=3 {
            let name = format!("src{index}.xlsx");
            if index > 1 {
                std::fs::copy(&first, env.path(&name)).unwrap();
            }
            host.wb.links.push(sheetcore::xlinks::ExternalBook {
                index,
                target: name,
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            });
            host.wb.sheets[0].set(index as u32, 0, sheetcore::Cell {
                formula: Some(format!("=[{index}]Sheet1!A1").into()),
                value: sheetcore::Value::Empty,
            });
        }
        host
    }

    fn wait_for_links(host: &mut MockDocIoHost, ctx: &egui::Context) {
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        while host.xlink_bg_rx.is_some() {
            xlinks::poll_auto_xlinks(host, ctx);
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[test]
    fn manual_link_refresh_is_scoped_and_discards_stale_snapshots() {
        let env = TestEnv::new("scoped-link-refresh");
        let ctx = egui::Context::default();
        let mut host = linked_source_fixture(&env, 5);
        xlinks::request_refresh(&mut host, &ctx, Some(2));
        assert!(host.wb.links.iter().all(|l| l.cache.is_empty()));
        assert!(host.xlink_bg_rx.is_some());
        wait_for_links(&mut host, &ctx);
        assert!(host.xlinks_trusted_docs.is_empty());
        assert_eq!(host.xlink_resolved.len(), 1);
        assert_eq!(host.wb.links[1].cache.get(&(0, 0, 0)), Some(&sheetcore::Value::Number(1.0)));
        assert!(host.wb.links[0].cache.is_empty() && host.wb.links[2].cache.is_empty());

        xlinks::request_refresh(&mut host, &ctx, Some(1));
        host.doc_gen += 1;
        wait_for_links(&mut host, &ctx);
        assert!(host.wb.links[0].cache.is_empty());
        xlinks::request_refresh(&mut host, &ctx, Some(3));
        host.wb.links[2].target = "other.xlsx".into();
        wait_for_links(&mut host, &ctx);
        assert!(host.wb.links[2].cache.is_empty());
        host.wb.links[2].target = "src3.xlsx".into();
        xlinks::request_refresh(&mut host, &ctx, None);
        wait_for_links(&mut host, &ctx);
        assert!(host.xlinks_trusted_docs.contains(&host.doc_uid));
        assert!(host.wb.links.iter().all(|l| l.cache.len() == 1));

        host.wb.sheets[0].set(1, 0, sheetcore::Cell {
            formula: Some("=[1]Sheet1!Z100".into()),
            value: sheetcore::Value::Empty,
        });
        host.wb.links[0].cache.clear();
        host.wb.links[0].refreshed = false;
        xlinks::request_refresh(&mut host, &ctx, Some(1));
        wait_for_links(&mut host, &ctx);
        assert!(host.wb.links[0].refreshed && host.wb.links[0].cache.is_empty());

        std::fs::remove_file(env.path("src2.xlsx")).unwrap();
        xlinks::request_refresh(&mut host, &ctx, Some(2));
        wait_for_links(&mut host, &ctx);
        assert_eq!(host.wb.links[1].cache.get(&(0, 0, 0)), Some(&sheetcore::Value::Number(1.0)));
        assert!(host.status.contains("失败") || host.status.contains("failed"));
    }

    #[test]
    fn benchmark_manual_link_refresh() {
        let env = TestEnv::new("bench-link-refresh");
        let ctx = egui::Context::default();
        let mut host = linked_source_fixture(&env, 100_000);
        for only in [Some(2), None] {
            let start = Instant::now();
            xlinks::request_refresh(&mut host, &ctx, only);
            let dispatch = start.elapsed();
            wait_for_links(&mut host, &ctx);
            eprintln!("link refresh {only:?} dispatch={dispatch:?} completed={:?}", start.elapsed());
            assert_eq!(host.wb.links.iter().filter(|l| !l.cache.is_empty()).count(),
                if only.is_some() { 1 } else { 3 });
        }
    }

    #[test]
    fn xlinks_path_matching_and_save_error_detail_helpers() {
        assert!(xlinks::paths_match_for_xlink(
            Path::new("C:/Work/Ref.xlsx"),
            Path::new("c:\\work\\ref.xlsx")
        ));
        let mut wb = Workbook::new_blank();
        wb.sheets[0].dv_dirty = true;
        assert_eq!(
            save::format_save_error_detail(
                &wb,
                "原包写回只接受已有单元格的数值、布尔值或文本".into(),
            )
            .contains("无法原位写回旧版 .xls"),
            true
        );
    }

    #[test]
    fn save_as_different_directory_rebases_live_and_saved_xlinks_and_clears_cache() {
        let env = TestEnv::new("save-as-rebase-xlinks");
        let v1 = env.path("v1");
        let v2 = env.path("v2");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();

        let src_v1 = v1.join("价格表.xlsx");
        let mut src_wb = Workbook::new_blank();
        src_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                formula: None,
                value: sheetcore::Value::Number(321.0),
            },
        );
        sheetcore::xlsx::save_atomic(&src_v1, &src_wb).unwrap();

        let main_v1 = v1.join("main.xlsx");
        let mut host = MockDocIoHost::new();
        host.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                formula: Some("=[1]Sheet1!A1".into()),
                value: sheetcore::Value::Empty,
            },
        );
        host.wb.links.push(sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "价格表.xlsx".into(),
            abs: None,
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        sheetcore::xlsx::save_atomic(&main_v1, &host.wb).unwrap();
        host.wb = sheetcore::xlsx::load(&main_v1).unwrap();
        host.xlink_resolved
            .insert((host.doc_uid, 1), Some(src_v1.clone()));

        let moved_v2 = v2.join("moved.xlsx");
        let target = sheetcore::xlsx::SaveTarget::prepare_deferred(&host.wb, &moved_v2).unwrap();
        save::start_document_save_to(
            &mut host.wb,
            &mut host.tasks,
            None,
            true,
            &[],
            None,
            host.doc_gen,
            None,
            Some(target),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        while host.tasks.saving.is_some() {
            save::poll_save(&mut host);
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(host.wb.path.as_deref(), Some(moved_v2.as_path()));
        assert_eq!(host.wb.links[0].target, "../v1/价格表.xlsx");
        assert_eq!(
            host.wb.links[0].abs.as_deref(),
            Some(sheetcore::xlinks::path_to_file_url(&src_v1).as_str())
        );
        assert!(
            !host.xlink_resolved.contains_key(&(host.doc_uid, 1)),
            "Save As to new path must invalidate stale xlink_resolved cache"
        );
        let mut reopened = sheetcore::xlsx::load(&moved_v2).unwrap();
        assert_eq!(reopened.links[0].target, "../v1/价格表.xlsx");
        assert_eq!(
            reopened.links[0].abs.as_deref(),
            Some(sheetcore::xlinks::path_to_file_url(&src_v1).as_str())
        );
        let rep = sheetcore::xlinks::refresh(&mut reopened);
        assert_eq!(rep.ok, 1, "{:?}", rep.failed);
        assert_eq!(
            sheetcore::formula::eval_formula(&reopened, 0, "=[1]Sheet1!A1"),
            sheetcore::formula::FValue::Number(321.0)
        );
    }

    #[test]
    fn export_print_page_span_clamps_ranges() {
        assert_eq!(export_import::print_page_span_for(0, 0, 1, 1, 5), None);
        assert_eq!(export_import::print_page_span_for(1, 2, 1, 1, 5), Some((2, 2)));
        assert_eq!(export_import::print_page_span_for(2, 0, 4, 2, 5), Some((1, 3)));
    }

    #[test]
    fn biff8_save_error_detail_matches_live_m1_m3_messages_and_real_dv_rejection() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].dv_dirty = true;
        for live_err in [
            "原包写回只接受常量单元格的数值、布尔值、错误值、文本或清空更改",
            "原包结构写回只接受整行增删及单元格内容更改",
            "工作簿的保护、设置或对象已改变",
        ] {
            let msg = save::format_save_error_detail(&wb, live_err.into());
            assert!(
                msg.contains("无法原位写回旧版 .xls") && msg.contains(".xlsx"),
                "expected DV Save As hint for live error `{live_err}`, got `{msg}`"
            );
        }

        // Without dv_dirty, unrelated errors must not append the DV-specific suffix.
        wb.sheets[0].dv_dirty = false;
        let plain = save::format_save_error_detail(
            &wb,
            "原包写回只接受常量单元格的数值、布尔值、错误值、文本或清空更改".into(),
        );
        assert!(
            !plain.contains("修改了数据验证"),
            "clean dv_dirty must not append DV hint: {plain}"
        );

        // End-to-end against real BIFF8 fixture (`metadata.xls`): mutating DV must reject,
        // leave source bytes untouched, and trigger the live DV guidance message.
        let env = TestEnv::new("doc_io_biff8_live_dv_err");
        let xls = env.root().join("metadata.xls");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/office-compat/metadata.xls");
        std::fs::copy(&fixture, &xls).unwrap();
        let orig_bytes = std::fs::read(&xls).unwrap();

        let (mut loaded, _diag) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert!(loaded.biff8_source.is_some());
        loaded.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 3, 0)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });
        loaded.sheets[0].dv_dirty = true;

        let err = sheetcore::xlsx::save_atomic_with_receipt(&xls, &loaded)
            .expect_err("DV mutation on complex .xls must reject in-place overwrite");
        assert_eq!(
            std::fs::read(&xls).unwrap(),
            orig_bytes,
            "rejected save must leave original .xls bytes untouched"
        );
        let detail = save::format_save_error_detail(&loaded, format!("{err:#}"));
        assert!(
            detail.contains("无法原位写回旧版 .xls") && detail.contains("数据验证"),
            "live biff8_native DV error must trigger DV guidance: {detail}"
        );
    }

    #[test]
    fn pseudo_xls_open_shows_incomplete_notice_blocks_overwrite_and_allows_save_as() {
        let env = TestEnv::new("doc_io_pseudo_xls_guard");

        // 1. GBK HTML table saved with .xls extension ("科目" = BF C6 C4 BF, "金额" = BD F0 B6 EE)
        let html_path = env.root().join("erp_export.xls");
        let mut gbk_bytes = Vec::new();
        gbk_bytes.extend_from_slice(b"<html><head><meta charset=\"gbk\"></head><body><table><tr><th>");
        gbk_bytes.extend_from_slice(&[0xBF, 0xC6, 0xC4, 0xBF]);
        gbk_bytes.extend_from_slice(b"</th><th>");
        gbk_bytes.extend_from_slice(&[0xBD, 0xF0, 0xB6, 0xEE]);
        gbk_bytes.extend_from_slice(
            b"</th></tr><tr><td>001234</td><td>1234.56</td></tr></table></body></html>",
        );
        std::fs::write(&html_path, &gbk_bytes).unwrap();

        // 2. Multi-sheet SpreadsheetML 2003 XML saved with .xls extension
        let xmlss_path = env.root().join("xmlss_export.xls");
        std::fs::write(
            &xmlss_path,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<?mso-application progid="Excel.Sheet"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
  <Worksheet ss:Name="明细"><Table><Row><Cell><Data ss:Type="String">009988</Data></Cell><Cell><Data ss:Type="Number">88.5</Data></Cell></Row></Table></Worksheet>
  <Worksheet ss:Name="汇总"><Table><Row><Cell ss:Formula="=明细!R1C2"><Data ss:Type="Number">88.5</Data></Cell></Row></Table></Worksheet>
</Workbook>"#,
        )
        .unwrap();

        // 3. UTF-16LE TSV saved with .xls extension
        let tsv_path = env.root().join("tsv_export.xls");
        let mut tsv_bytes = vec![0xFFu8, 0xFEu8];
        for unit in "工号\t金额\r\n007766\t500\r\n".encode_utf16() {
            tsv_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&tsv_path, &tsv_bytes).unwrap();

        for (label, path, save_ext) in [
            ("html_gbk", html_path, "xlsx"),
            ("xmlss_2003", xmlss_path, "xls"),
            ("tsv_utf16", tsv_path, "xlsx"),
        ] {
            let orig_bytes = std::fs::read(&path).unwrap();
            let (mut wb, diag) = sheetcore::xlsx::load_diag(&path)
                .unwrap_or_else(|e| panic!("{label}: load_diag failed: {e:#}"));
            assert!(wb.load_incomplete, "{label}: pseudo-.xls must set load_incomplete=true");
            assert!(diag.has_fatal(), "{label}: pseudo-.xls must carry fatal diagnostic");
            assert!(wb.biff8_source.is_none(), "{label}: pseudo-.xls must not bind biff8_source");
            assert!(
                !sheetcore::xlsx::can_save_compat_diagnostics(&wb, &diag),
                "{label}: pseudo-.xls must not pass can_save_compat_diagnostics"
            );
            assert!(
                !open::is_biff8_seamless_open(&wb, &diag),
                "{label}: pseudo-.xls must not be treated as seamless pure-Rust BIFF8"
            );
            assert!(
                !open::is_compat_inplace_load(&wb, &diag),
                "{label}: pseudo-.xls must not be treated as compat-inplace BIFF8"
            );
            assert!(
                open::should_open_load_diag(&wb, &diag),
                "{label}: pseudo-.xls must surface diagnostics"
            );

            // In-app Ctrl+S (`start_document_save_to` with `force_dialog=false`) must block overwrite!
            let mut tasks = crate::document_tasks::DocumentTasks::default();
            let save_err = save::start_document_save_to(
                &mut wb,
                &mut tasks,
                Some(&diag),
                false,
                &[],
                None,
                1,
                None,
                None,
                None,
            )
            .expect_err("start_document_save_to must block direct overwrite on pseudo-.xls");
            assert!(
                save_err.contains("打开不完整，已禁止覆盖保存") && save_err.contains("另存为"),
                "{label}: unexpected save block message: {save_err}"
            );

            let banner = open::build_load_incomplete_notice(&wb, &diag, 42)
                .expect("pseudo-.xls must build incomplete-load notice banner");
            assert_eq!(banner.level, crate::NoticeLevel::Error, "{label}: banner level");
            assert_eq!(banner.title.as_str(), "打开不完整，已禁止覆盖保存");
            assert!(
                banner.detail.contains("伪 XLS 兼容导入"),
                "{label}: banner detail should explain pseudo-.xls import: {}",
                banner.detail
            );
            assert!(
                banner.actions.iter().any(|(_, a)| matches!(a, crate::NoticeAction::SaveAs)),
                "{label}: banner must offer Save As"
            );

            // Direct overwrite MUST fail and preserve source bytes identically.
            assert!(
                sheetcore::xlsx::save_atomic(&path, &wb).is_err(),
                "{label}: direct overwrite of pseudo-.xls must be blocked"
            );
            assert_eq!(std::fs::read(&path).unwrap(), orig_bytes);

            // Save As genuine .xlsx / .xls MUST succeed cleanly.
            let out = env.root().join(format!("{label}_saved.{save_ext}"));
            sheetcore::xlsx::save_atomic(&out, &wb)
                .unwrap_or_else(|e| panic!("{label}: Save As .{save_ext} failed: {e:#}"));
            let (reopened, _) = sheetcore::xlsx::load_diag(&out).unwrap();
            assert_eq!(reopened.sheets.len(), wb.sheets.len(), "{label}: sheet count preserved");
        }
    }

    #[test]
    fn biff8_async_save_receipt_adoption_preserves_post_snapshot_row_ops() {
        let env = TestEnv::new("doc_io_biff8_async_row_ops");
        let xls = env.root().join("wps_invoice_ledger.xls");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        std::fs::copy(&fixture, &xls).unwrap();

        let (mut wb, diag) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert!(wb.biff8_source.is_some());

        // 1. First structural edit before launching async Save #1
        sheetcore::structural::apply_structural_wb(
            &mut wb,
            0,
            &sheetcore::structural::Structural::InsertRows { at: 10, n: 1 },
        );
        wb.sheets[0].set(
            10,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("INV-APP-ASYNC-1".into()),
                formula: None,
            },
        );
        sheetcore::formula::recalc_all_force(&mut wb);

        let mut tasks = crate::document_tasks::DocumentTasks::default();
        save::start_document_save_to(
            &mut wb,
            &mut tasks,
            Some(&diag),
            false,
            &[],
            None,
            1,
            None,
            None,
            None,
        )
        .expect("async Save #1 must start cleanly");

        // 2. Post-snapshot InsertRows on live `wb` BEFORE Save #1 receipt is adopted!
        sheetcore::structural::apply_structural_wb(
            &mut wb,
            0,
            &sheetcore::structural::Structural::InsertRows { at: 15, n: 2 },
        );
        wb.sheets[0].set(
            15,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("INV-APP-ASYNC-2".into()),
                formula: None,
            },
        );
        wb.dirty = true;
        sheetcore::formula::recalc_all_force(&mut wb);

        // 3. Wait for async Save #1 completion and adopt its SaveReceipt onto live `wb`
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let save1_res = loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                break res;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for async Save #1"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        save1_res.expect("async Save #1 must succeed");

        // Post-snapshot op MUST survive receipt adoption!
        assert_eq!(
            wb.biff8_row_ops,
            vec![sheetcore::model::BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 15,
                count: 2
            }]
        );
        assert!(wb.dirty, "post-snapshot op must keep workbook dirty");
        assert!(
            wb.sheets[0].page_dirty && wb.sheets[0].freeze_dirty && wb.sheets[0].layout_dirty,
            "post-snapshot dirty flags must survive async SaveReceipt adoption (page={}, freeze={}, layout={})",
            wb.sheets[0].page_dirty,
            wb.sheets[0].freeze_dirty,
            wb.sheets[0].layout_dirty
        );

        // 4. Async Save #2 commits the remaining post-snapshot op cleanly against the new disk digest
        save::start_document_save_to(
            &mut wb,
            &mut tasks,
            Some(&diag),
            false,
            &[],
            None,
            2,
            None,
            None,
            None,
        )
        .expect("async Save #2 must start cleanly");
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let save2_res = loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                break res;
            }
            assert!(
                std::time::Instant::now() < deadline2,
                "timed out waiting for async Save #2"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        save2_res.expect("async Save #2 must succeed");
        assert!(wb.biff8_row_ops.is_empty());

        let (reloaded, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(
            reloaded.sheets[0].value(10, 0),
            sheetcore::model::Value::Text("INV-APP-ASYNC-1".into())
        );
        assert_eq!(
            reloaded.sheets[0].value(15, 0),
            sheetcore::model::Value::Text("INV-APP-ASYNC-2".into())
        );
        assert_eq!(
            reloaded.sheets[0]
                .get(45, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H45)".to_owned())
        );
    }

    #[cfg(windows)]
    #[test]
    fn mandatory_update_probe_locks_until_restart_and_keeps_retry_available() {
        let env = crate::test_env::TestEnv::new("mandatory-update-probe");
        let key = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &key.pubkey_hex);
        let ctx = egui::Context::default();
        let make_avail = |ver: &str| crate::update::AvailableUpdate {
            manifest: crate::update::make_test_signed_release(&key, ver, b"MZ", "测试更新说明").0,
            source: crate::update::UpdateSource::Http {
                base_url: "http://127.0.0.1:48768".into(),
            },
        };

        // 1) 自动后台检查发现新版本：必须直接弹出软件更新弹窗，而非仅在顶部显示横条
        let mut host = MockDocIoHost::new();
        host.update_done = true;
        let (tx, rx) = std::sync::mpsc::channel();
        host.update_ui.rx = Some(rx);
        tx.send(crate::UpdateWorkerMsg::CheckDone {
            manual: false,
            result: Ok(Some(make_avail("9.99"))),
        })
        .unwrap();
        tabs::update_probe(&mut host, &ctx);
        assert!(
            host.update_ui.dialog_open,
            "自动检测到新版本时应直接弹出软件更新对话框"
        );
        assert!(
            host.doc.load.notice.is_none(),
            "自动检测到新版本时不应只落到顶部横条"
        );

        // 2) 迟到的旧版本、检查失败或窗口标记变化都不能恢复旧版编辑。
        host.update_ui.dialog_open = false;
        for result in [Ok(Some(make_avail("9.98"))), Ok(None), Err("offline".into())] {
            let (tx, rx) = std::sync::mpsc::channel();
            host.update_ui.rx = Some(rx);
            tx.send(crate::UpdateWorkerMsg::CheckDone { manual: false, result }).unwrap();
            tabs::update_probe(&mut host, &ctx);
            assert!(host.update_ui.required());
            assert_eq!(host.update_ui.available.as_ref().unwrap().manifest.version, "9.99");
            assert!(!host.update_ui.downloading);
        }

        let mut restarted = MockDocIoHost::new();
        restarted.update_done = true;
        restarted.update_ui.restore_required_update();
        assert!(restarted.update_ui.required());
        assert!(!restarted.update_ui.available.as_ref().unwrap().can_auto_install());
        assert!(restarted.update_ui.offer(make_avail("9.99"), None));
        assert!(restarted.update_ui.available.as_ref().unwrap().can_auto_install());

        // 3) 就地安装完成但存在未保存改动（不可自动重启）：弹出重启就绪对话框
        let mut ready_host = MockDocIoHost::new();
        ready_host.update_done = true;
        ready_host.wb.dirty = true;
        let (tx, rx) = std::sync::mpsc::channel();
        ready_host.update_ui.rx = Some(rx);
        tx.send(crate::UpdateWorkerMsg::InstalledInPlace {
            version: "9.99".into(),
        })
        .unwrap();
        tabs::update_probe(&mut ready_host, &ctx);
        assert!(
            ready_host.update_ui.dialog_open,
            "更新就绪但无法立即自动重启时应弹出更新对话框提醒重启"
        );
        assert_eq!(
            ready_host.update_ui.installed_ready_version.as_deref(),
            Some("9.99")
        );

        // 4) 更新失败：直接弹出软件更新对话框展示错误详情
        let mut fail_host = MockDocIoHost::new();
        fail_host.update_done = true;
        fail_host.update_ui.available = Some(make_avail("9.99"));
        let (tx, rx) = std::sync::mpsc::channel();
        fail_host.update_ui.rx = Some(rx);
        tx.send(crate::UpdateWorkerMsg::Failed("网络中断".into()))
            .unwrap();
        tabs::update_probe(&mut fail_host, &ctx);
        assert!(
            fail_host.update_ui.dialog_open,
            "更新失败时应弹出软件更新对话框展示错误"
        );
        assert_eq!(fail_host.update_ui.error.as_deref(), Some("网络中断"));

        let (tx, rx) = std::sync::mpsc::channel();
        fail_host.update_ui.rx = Some(rx);
        fail_host.update_ui.downloading = true;
        tx.send(crate::UpdateWorkerMsg::Progress { received: 1, total: 2 }).unwrap();
        drop(tx);
        tabs::update_probe(&mut fail_host, &ctx);
        assert!(fail_host.update_ui.required() && !fail_host.update_ui.downloading);
        assert!(fail_host.update_ui.progress.is_none() && fail_host.update_ui.error.is_some());
    }

    #[test]
    fn m14_biff8_unmodeled_save_as_xls_prompt_and_fail_closed_guard() {
        let env = TestEnv::new("m14_biff8_unmodeled_save_as_xls");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let orig = env.root().join("orig.xls");
        let copy = env.root().join("copy.xls");
        std::fs::copy(&fixture, &orig).unwrap();

        let (mut wb, _diag) = sheetcore::xlsx::load_diag(&orig).unwrap();
        assert!(wb.biff8_source.is_some());
        assert!(wb.has_biff8_unmodeled_objects());
        assert!(sheetcore::xlsx::will_preserve_biff8_container(&wb, &copy));
        assert!(
            save::biff8_unmodeled_loss_prompt(&wb, &copy).is_none(),
            "no pre-save loss dialog when preservation is predicted"
        );

        // Runtime-rejected BIFF8 edit (`=LAMBDA(...)`) must NOT silently strip charts/drawings via xls_write.
        wb.sheets[0].set(
            200,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(6.0),
                formula: Some("=LAMBDA(x,x+1)(5)".into()),
            },
        );
        assert!(save::biff8_unmodeled_loss_prompt(&wb, &copy).is_none());
        let err = sheetcore::xlsx::save_atomic_with_receipt(&copy, &wb)
            .expect_err("Save As .xls must fail closed rather than silently stripping unmodeled objects");
        assert!(format!("{err:#}").contains("未建模对象"));
        assert!(!copy.exists());

        // Protection change moves out of preservation scope -> pre-save dialog MUST warn user.
        wb.protection_dirty = true;
        assert!(!sheetcore::xlsx::will_preserve_biff8_container(&wb, &copy));
        let prompt = save::biff8_unmodeled_loss_prompt(&wb, &copy)
            .expect("must warn before lossy Save As .xls when protection changed");
        assert!(prompt.contains("未建模对象"));
    }
}
