//! 单标签协作会话状态辅助、后台保活判定与多窗口启动入口（窄接口零 `SheetApp` 耦合）。
//!
//! 本模块仅操作 `DocSession` / `DocCollabState` / `DocumentTasks` / `Workbook` / `Net` 等单文档域类型，
//! 供多标签切换、后台轮询、保存回执、标签栏状态指示与协作面板复用。

use std::path::PathBuf;

use sheetcore::Workbook;

use crate::doc_session::{DocCollabState, DocSession};
use crate::document_tasks::DocumentTasks;
use crate::net;

/// 顶部文档标签页的协作状态指示（活动与后台标签页统一渲染）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabCollabBadge {
    None,
    Hosting { peers: usize },
    Guest { peers: usize },
    Disconnected,
}

impl TabCollabBadge {
    pub(crate) fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) fn tooltip_suffix(self, en: bool) -> Option<String> {
        match self {
            Self::None => None,
            Self::Hosting { peers } => Some(if en {
                if peers > 1 {
                    format!("Sharing · {peers} online")
                } else {
                    "Sharing (waiting for peers)".into()
                }
            } else if peers > 1 {
                format!("正在共享 · {peers} 人在线")
            } else {
                "正在共享（等待成员加入）".into()
            }),
            Self::Guest { peers } => Some(if en {
                format!("Collaborating · {peers} online")
            } else {
                format!("协作中 · {peers} 人在线")
            }),
            Self::Disconnected => Some(if en {
                "Collaboration disconnected".into()
            } else {
                "协作已断开".into()
            }),
        }
    }
}

/// 根据单个标签页的 `Net`、`room_lost` 与在线人数计算顶栏协作状态圆点。
pub(crate) fn tab_collab_badge(
    net: Option<&net::Net>,
    room_lost: bool,
    peers_len: usize,
) -> TabCollabBadge {
    if room_lost {
        return TabCollabBadge::Disconnected;
    }
    let Some(n) = net else {
        return TabCollabBadge::None;
    };
    let peers = peers_len.max(1);
    if n.hosting {
        TabCollabBadge::Hosting { peers }
    } else {
        TabCollabBadge::Guest { peers }
    }
}

/// 后台挂起标签页是否需要保持低频重绘与后台事件轮询。
pub(crate) fn parked_tab_needs_repaint(doc: &DocSession) -> bool {
    doc.core.net.is_some()
        || doc.state.collab.room_lost
        || doc.state.collab.pending_host_start.is_some()
        || doc.state.collab.failover_retry_at.is_some()
        || !doc.state.collab.outbox.is_empty()
}

/// 后台挂起标签页是否存在可立即继续排空的协作发件箱分片。
pub(crate) fn parked_tab_has_pending_outbox(doc: &DocSession) -> bool {
    !doc.state.collab.outbox.is_empty()
        && doc
            .core
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !doc.state.collab.room_lost)
}

/// 后台挂起标签页是否需要由 `SessionMonitor` 持续跟踪无感故障转移。
pub(crate) fn parked_tab_needs_failover_monitor(doc: &DocSession) -> bool {
    doc.core.wb.path.is_some()
        && doc.state.collab.auto_share
        && doc.state.collab.room_lost
        && doc.core.net.is_some()
}

/// 统一计算文档标签标题（兼容无本地路径的邀请码远端访客标签与未保存自定义草稿名）。
pub(crate) fn doc_title_with_remote(
    wb: &Workbook,
    open_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    en: bool,
) -> String {
    wb.path
        .as_ref()
        .or(open_path)
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .or_else(|| {
            net.filter(|n| !n.hosting)
                .and_then(|n| n.connected_doc_title())
                .filter(|t| t != "未命名" && t != "Untitled")
                .map(|t| {
                    if en {
                        format!("{t} (Shared)")
                    } else {
                        format!("{t}（共享）")
                    }
                })
        })
        .or_else(|| {
            wb.draft_title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| if en { "Untitled".into() } else { "未命名".into() })
}

fn outline_levels_digest(sh: &sheetcore::model::Sheet) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    let mut rows: Vec<(u32, u8)> = sh.row_levels.iter().map(|(&r, &l)| (r, l)).collect();
    rows.sort_unstable_by_key(|&(r, _)| r);
    mix(&mut h, rows.len() as u64);
    for (r, l) in rows {
        mix(&mut h, ((r as u64) << 8) | (l as u64));
    }
    let mut cols: Vec<(u32, u8)> = sh.col_levels.iter().map(|(&c, &l)| (c, l)).collect();
    cols.sort_unstable_by_key(|&(c, _)| c);
    mix(&mut h, cols.len() as u64);
    for (c, l) in cols {
        mix(&mut h, ((c as u64) << 8) | (l as u64) | (1u64 << 48));
    }
    h
}

/// 单个工作表布局修订五元组（列宽/行高/用户隐藏行/隐藏列/分级大纲层级摘要，用于校验委托保存是否已同步）。
pub(crate) fn sheet_layout_revs(sh: &sheetcore::model::Sheet) -> (u64, u64, u64, u64, u64) {
    (
        sh.cols.revision(),
        sh.rows.revision(),
        sh.hidden_rows_user.revision(),
        sh.hidden_cols.revision(),
        outline_levels_digest(sh),
    )
}

/// 目标文档是否通过共享盘占用卡连入过与本地路径一致的原文件。
pub(crate) fn is_doc_shared_client_source(
    doc_uid: u64,
    wb_path: Option<&PathBuf>,
    collab: &DocCollabState,
) -> bool {
    collab
        .shared_client_source
        .as_ref()
        .is_some_and(|(uid, source)| *uid == doc_uid && wb_path == Some(source))
}

/// 目标文档当前是否处于委托宿主保存的活跃访客态（活动与后台标签统一判定，避免后台脏访客直写覆盖原文件）。
pub(crate) fn is_doc_delegated_collab_client(
    doc_uid: u64,
    wb_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> bool {
    let Some(net) = net else { return false };
    if net.hosting || collab.room_lost || !collab.joined_doc {
        return false;
    }
    is_doc_shared_client_source(doc_uid, wb_path, collab)
}

/// 目标文档是否必须由宿主执行原位保存（禁止访客断线/切标签后直接覆写共享原文件）。
pub(crate) fn doc_shared_source_requires_host(
    doc_uid: u64,
    wb_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    tasks: &DocumentTasks,
    collab: &DocCollabState,
) -> bool {
    net.is_none_or(|n| !n.hosting)
        && (tasks.autosave_after_detach == Some(false)
            || is_doc_shared_client_source(doc_uid, wb_path, collab))
}

/// 目标文档是否仅包含已通过协作同步的单元格修改。
pub(crate) fn doc_only_shared_cell_edits(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    collab: &DocCollabState,
) -> bool {
    !wb.dirty || collab.shared_cell_generation == Some((doc_uid, doc_gen))
}

/// 校验目标文档（活动或后台标签）的全部改动是否已被宿主保存回执覆盖。
pub(crate) fn doc_host_receipt_covers_workbook(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    collab: &DocCollabState,
) -> bool {
    let pivots_covered = collab.shift_intro.synced_pivots_digest
        == Some(sheetcore::pivot_sync::pivots_digest(wb))
        || (!wb.pivots.iter().any(|p| p.needs_rebuild(wb))
            && wb.pivots_removed_parts.is_empty()
            && wb.pivot_calc_fields.is_empty()
            && wb.pivot_shifts.is_empty());
    let names_covered = !wb.names_dirty
        || collab
            .synced_names
            .as_ref()
            .is_some_and(|(uid, names, hidden)| {
                *uid == doc_uid && *names == wb.names && *hidden == wb.hidden_names
            });
    let wb_protection_covered = !wb.protection_dirty
        || collab
            .synced_wb_protection
            .as_ref()
            .is_some_and(|(uid, prot)| *uid == doc_uid && *prot == wb.protection);
    let encryption_covered = wb.encryption.as_ref().map(|e| (&e.password, e.spin))
        == wb.source_encryption.as_ref().map(|e| (&e.password, e.spin))
        || (wb.encryption.is_none() && collab.synced_open_password_cleared == Some(doc_uid));
    let links_covered = match collab.synced_external_links.as_ref() {
        Some((uid, links, removed)) => {
            *uid == doc_uid && *links == wb.links && *removed == wb.links_removed
        }
        None => !wb.links.iter().any(|l| l.refreshed) && !wb.links_removed,
    };
    let sources_covered = match collab.synced_external_sources.as_ref() {
        Some((uid, sources)) => *uid == doc_uid && *sources == wb.sources,
        None => true,
    };
    !wb.dirty
        || (doc_only_shared_cell_edits(doc_uid, doc_gen, wb, collab)
            && names_covered
            && pivots_covered
            && wb_protection_covered
            && wb.chart_edits.is_empty()
            && links_covered
            && sources_covered
            && encryption_covered
            && !wb.sheets.iter().any(|sh| {
                let layout_synced = collab
                    .synced_layout_revs
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|&rev| rev == sheet_layout_revs(sh));
                let tables_synced = (!sh.tables_dirty && !sh.filter_dirty)
                    || collab
                        .synced_tables
                        .get(&(doc_uid, sh.identity))
                        .is_some_and(|(tables, filter, hidden)| {
                            *tables == sh.tables
                                && *filter == sh.filter
                                && *hidden == sh.hidden_rows
                        });
                let dv_synced = !sh.dv_dirty
                    || collab
                        .synced_validations
                        .get(&(doc_uid, sh.identity))
                        .is_some_and(|dv| *dv == sh.dv);
                let cf_synced = !sh.cf_dirty
                    || collab
                        .synced_cf
                        .get(&(doc_uid, sh.identity))
                        .is_some_and(|cf| *cf == sh.cf);
                let struct_meta = collab.synced_structural_meta.get(&(doc_uid, sh.identity));
                let row_styles_synced = !sh.row_styles_dirty
                    || struct_meta.is_some_and(|m| m.covers_row_styles(sh));
                let col_styles_synced = !sh.col_styles_dirty
                    || struct_meta.is_some_and(|m| m.covers_col_styles(sh));
                let freeze_synced = !sh.freeze_dirty
                    || struct_meta.is_some_and(|m| m.covers_freeze(sh));
                let page_synced = !sh.page_dirty
                    || struct_meta.is_some_and(|m| m.covers_page(sh));
                let ignored_errors_synced = !sh.ignored_errors_dirty
                    || struct_meta.is_some_and(|m| m.covers_ignored_errors(sh));
                let charts_synced = !sh.charts_dirty
                    || struct_meta.is_some_and(|m| m.covers_charts(sh));
                let sparklines_synced = !sh.sparklines_dirty
                    || struct_meta.is_some_and(|m| m.covers_sparklines(sh));
                let pictures_synced = !sh.pictures_dirty
                    || struct_meta.is_some_and(|m| m.covers_pictures(sh));
                let textboxes_synced = !sh.textboxes_dirty
                    || struct_meta.is_some_and(|m| m.covers_textboxes(sh));
                let foreign_anchors_synced = !sh.foreign_anchors_dirty
                    || struct_meta.is_some_and(|m| m.covers_foreign_anchors(sh));
                let visibility_synced = !sh.hidden_dirty
                    || struct_meta.is_some_and(|m| m.covers_visibility(sh));
                let tab_color_synced = !sh.tab_color_dirty
                    || struct_meta.is_some_and(|m| m.covers_tab_color(sh));
                let protection_synced = !sh.protect_dirty
                    || struct_meta.is_some_and(|m| m.covers_protection(sh));
                let protected_ranges_synced = !sh.protected_ranges_dirty
                    || struct_meta.is_some_and(|m| m.covers_protected_ranges(sh));
                let scenarios_synced = !sh.scenarios_dirty
                    || struct_meta.is_some_and(|m| m.covers_scenarios(sh));
                let sheet_view_synced = !sh.view_dirty
                    || struct_meta.is_some_and(|m| m.covers_sheet_view(sh));
                let outline_pr_synced = !sh.outline_pr_dirty
                    || struct_meta.is_some_and(|m| m.covers_outline_pr(sh));
                let arrays_synced = struct_meta.is_none_or(|m| m.covers_arrays(sh));
                !page_synced
                    || !pictures_synced
                    || !col_styles_synced
                    || !row_styles_synced
                    || !cf_synced
                    || !dv_synced
                    || !freeze_synced
                    || (sh.layout_dirty && !layout_synced)
                    || !scenarios_synced
                    || !ignored_errors_synced
                    || !outline_pr_synced
                    || !arrays_synced
                    || !tables_synced
                    || !charts_synced
                    || !tab_color_synced
                    || !protection_synced
                    || !protected_ranges_synced
                    || !sheet_view_synced
                    || ((sh.notes_dirty || sh.rich_dirty || sh.hyperlinks_dirty)
                        && !collab
                            .synced_record_metadata
                            .get(&(doc_uid, sh.identity))
                            .is_some_and(|m| m.covers(sh)))
                    || !sparklines_synced
                    || !textboxes_synced
                    || !foreign_anchors_synced
                    || !visibility_synced
            }))
}

/// 为活动或后台宿主文档提取保存水位回执快照信息 `(session_id, peer_clock, watermark_cursor)`。
pub(crate) fn doc_save_host_info(
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> Option<(String, u64, Option<(u64, usize)>)> {
    net.filter(|n| n.hosting).map(|n| {
        let clock = collab.peer.as_ref().map_or(0, |p| p.clock);
        let cursor = n.note_save_snapshot(clock);
        (n.session_id.clone(), clock, cursor)
    })
}

/// 启动独立的 CELLAN 进程窗口（不带文件参数时 `single_instance` 自动进入 `Role::Standalone`，
/// 方便用户双窗并排对照或同时打开不同工作区）。
pub(crate) fn spawn_new_window() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径：{e}"))?;
    std::process::Command::new(exe)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动新窗口失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_session::{DocCore, DocState};

    #[test]
    fn tab_collab_badge_distinguishes_hosting_guest_and_disconnected() {
        assert_eq!(tab_collab_badge(None, false, 0), TabCollabBadge::None);
        assert_eq!(tab_collab_badge(None, true, 0), TabCollabBadge::Disconnected);
        assert_eq!(
            TabCollabBadge::Hosting { peers: 3 }.tooltip_suffix(false).as_deref(),
            Some("正在共享 · 3 人在线")
        );
        assert_eq!(
            TabCollabBadge::Guest { peers: 2 }.tooltip_suffix(true).as_deref(),
            Some("Collaborating · 2 online")
        );
        assert_eq!(
            TabCollabBadge::Disconnected.tooltip_suffix(false).as_deref(),
            Some("协作已断开")
        );
    }

    #[test]
    fn parked_tab_delegated_save_and_failover_predicates_work_on_doc_session() {
        let mut wb = Workbook::new_blank();
        let path = PathBuf::from(r"\\server\share\budget.xlsx");
        wb.path = Some(path.clone());
        let mut state = DocState::new_for_blank(&wb);
        state.collab.shared_client_source = Some((42, path));
        state.collab.room_lost = true;
        state.collab.auto_share = true;
        let doc = DocSession {
            title: "budget.xlsx".into(),
            core: DocCore {
                wb,
                undo: sheetcore::undo::UndoStack::new(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 1,
                doc_uid: 42,
                tasks: DocumentTasks::default(),
                net: None,
            },
            state,
        };
        assert!(parked_tab_needs_repaint(&doc));
        assert!(doc_shared_source_requires_host(
            doc.core.doc_uid,
            doc.core.wb.path.as_ref(),
            doc.core.net.as_ref(),
            &doc.core.tasks,
            &doc.state.collab,
        ));
        assert!(!parked_tab_needs_failover_monitor(&doc));
    }
}
