//! 「批量管理工作表」与「按工作表拆分工作簿」现代化工作台弹窗。
//!
//! 本模块仅只读访问工作簿快照；所有工作簿结构/颜色修改均返回高层 `ManageOutput`，
//! 由宿主经统一事务（单步撤销、保护预检、协同房间补丁）提交；
//! 按工作表拆分导出为独立 `.xlsx` 文件在后台线程并行执行并支持进度与取消。

use super::split::{POLL, SplitView, export_password_notice, host_password_unavailable};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::{Sheet, SheetVisibility, Workbook};
use sheetcore::sheet_manage::{
    self, DIRECTORY_SHEET_NAME, DirectoryOptions, DuplicateRequest, ExportContentMode,
    ExportControl, ExportFileEntry, MAX_COPIES_PER_SHEET, RenameMode, RenamePlan, RenameStatus,
    SheetSummary, SortOrder, SortPlan, TAB_COLOR_PRESETS,
};
use sheetcore::style::StyleTable;
use sheetcore::tx::SheetTabOp;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
#[cfg(test)]
use std::time::Duration;

/// 顶层五大工作模式页签。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ManageTab {
    #[default]
    Rename,
    Structure,
    Sort,
    ExportFiles,
    Directory,
}

/// 批量重命名子模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RenameKind {
    #[default]
    Prefix,
    Suffix,
    Numbered,
    FindReplace,
    FromCell,
}

/// 批量结构与状态子操作。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum StructureAction {
    #[default]
    Duplicate,
    Delete,
    Hide,
    Unhide,
    TabColor,
}

/// 提交给宿主执行的高层工作表管理结果。
pub(super) enum ManageOutput {
    /// 批量重命名 / 隐藏 / 取消隐藏 / 排序（均通过 `SheetTabOp` 原子提交）
    SheetOps {
        ops: Vec<SheetTabOp>,
        label: String,
        status_msg: String,
    },
    /// 批量复制：`(源表下标, 新表名)` 列表
    Duplicate {
        sources: Vec<(usize, String)>,
        label: String,
        status_msg: String,
    },
    /// 批量删除：原始 0-based 升序下标列表（已严格校验至少保留 1 张可见表）
    Delete {
        indices: Vec<usize>,
        label: String,
        status_msg: String,
    },
    /// 批量设置/清除标签颜色：`(表下标, 新颜色)` 列表（仅含实际有变化的表）
    TabColor {
        updates: Vec<(usize, Option<[u8; 3]>)>,
        label: String,
        status_msg: String,
    },
    /// 生成或更新超链接目录工作表
    Directory {
        sheet: Sheet,
        styles: StyleTable,
        replace_index: Option<usize>,
        insert_first: bool,
        label: String,
        status_msg: String,
    },
}

/// 弹窗向宿主发出的事件。
pub(super) enum ManageEvent {
    None,
    Close,
    PickFolder,
    OpenFolder(PathBuf),
    /// 宿主先提交未完成的单元格编辑，再调 `panel.build_commit(&view)` 落地事务
    Commit,
    /// 宿主先提交未完成的单元格编辑，再调 `panel.start_export(&view)` 启动后台导出
    StartExport,
    /// 后台文件导出已完成，通知宿主更新状态栏（弹窗保持打开方便打开目录）
    ExportFinished {
        count: usize,
        folder: PathBuf,
    },
}

/// 后台按表拆分导出任务；丢弃即自动取消，防止关窗/切文档后孤立线程继续写盘。
pub(super) struct ExportJob {
    ctl: Arc<ExportControl>,
    rx: mpsc::Receiver<Result<(usize, PathBuf), String>>,
}

impl Drop for ExportJob {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}

impl ExportJob {
    fn spawn(
        work: impl FnOnce(&ExportControl) -> anyhow::Result<(usize, PathBuf)> + Send + 'static,
    ) -> Self {
        let ctl = Arc::new(ExportControl::default());
        let (tx, rx) = mpsc::channel();
        let worker_ctl = Arc::clone(&ctl);
        crate::bg_gate::spawn_named("cellan-wps-sheet-manage-export", move || {
            let _ = tx.send(work(&worker_ctl).map_err(|e| format!("{e:#}")));
        });
        Self { ctl, rx }
    }

    pub(super) fn cancel(&self) {
        self.ctl.cancel();
    }

    pub(super) fn progress(&self) -> (usize, usize) {
        self.ctl.progress()
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.ctl.is_cancelled()
    }

    pub(super) fn poll(&self) -> Option<Result<(usize, PathBuf), String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("后台导出任务意外中断".into())),
        }
    }

    #[cfg(test)]
    pub(super) fn wait(self) -> Result<(usize, PathBuf), String> {
        self.rx
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or_else(|e| Err(e.to_string()))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkbookStamp {
    sheets: Vec<(u64, String, SheetVisibility, Option<[u8; 3]>, u64, bool)>,
    pivot_count: usize,
    external_pivot_count: usize,
}

impl WorkbookStamp {
    fn capture(book: &Workbook) -> Self {
        Self {
            sheets: book
                .sheets
                .iter()
                .map(|s| {
                    (
                        s.identity,
                        s.name.clone(),
                        s.visibility(),
                        s.tab_color,
                        s.cell_revision(),
                        s.protection.as_ref().is_some_and(|p| p.sheet),
                    )
                })
                .collect(),
            pivot_count: book.pivots.len(),
            external_pivot_count: book.external_pivots.len(),
        }
    }
}

// Pending only between two clicks. Never infer ownership of a sheet from its name.
#[derive(PartialEq, Eq)]
struct DirectoryOverwrite {
    doc: u64,
    generation: u64,
    sheet: u64,
    revision: u64,
    hidden: bool,
    canonical: String,
    typed: String,
    sources: Vec<u64>,
}

/// 「批量管理工作表」弹窗状态。
pub(super) struct ManagePanel {
    pub tab: ManageTab,
    pub selected: HashSet<u64>,
    pub search: String,
    // 重命名选项
    pub rename_kind: RenameKind,
    pub rename_prefix: String,
    pub rename_suffix: String,
    pub num_prefix: String,
    pub num_suffix: String,
    pub num_start: u32,
    pub num_pad: u8,
    pub find_text: String,
    pub replace_text: String,
    pub case_sensitive: bool,
    pub cell_ref: String,
    // 结构与状态选项
    pub structure_action: StructureAction,
    pub copy_count: u32,
    pub copy_suffix: String,
    pub target_color: Option<[u8; 3]>,
    pub custom_rgb: [u8; 3],
    // 排序选项
    pub sort_order: SortOrder,
    // 拆分导出选项
    pub folder: Option<PathBuf>,
    pub export_template: String,
    pub export_mode: ExportContentMode,
    pub book_title: String,
    pub confirm_plaintext_export: bool,
    // 目录选项
    pub dir_name: String,
    pub dir_replace_existing: bool,
    overwrite: crate::confirmation::PendingConfirmation<Box<DirectoryOverwrite>>,
    pub dir_insert_first: bool,
    // 缓存与后台导出
    cache_stamp: Option<WorkbookStamp>,
    summaries: Vec<SheetSummary>,
    pub export_job: Option<ExportJob>,
    exported: Option<(usize, PathBuf)>,
    pub error: String,
}

impl ManagePanel {
    pub(super) fn new(book: &Workbook, folder: Option<PathBuf>, book_title: String) -> Self {
        let summaries = sheet_manage::inspect_workbook(book);
        let selected: HashSet<u64> = summaries
            .iter()
            .filter(|s| !s.is_hidden())
            .map(|s| s.identity)
            .collect();
        Self {
            tab: ManageTab::Rename,
            selected,
            search: String::new(),
            rename_kind: RenameKind::Prefix,
            rename_prefix: String::new(),
            rename_suffix: String::new(),
            num_prefix: String::new(),
            num_suffix: String::new(),
            num_start: 1,
            num_pad: 2,
            find_text: String::new(),
            replace_text: String::new(),
            case_sensitive: false,
            cell_ref: "A1".into(),
            structure_action: StructureAction::Duplicate,
            copy_count: 1,
            copy_suffix: String::new(),
            target_color: Some([68, 114, 196]),
            custom_rgb: [68, 114, 196],
            sort_order: SortOrder::NameAsc,
            folder,
            export_template: "{表名}".into(),
            export_mode: ExportContentMode::PreserveFormulas,
            book_title,
            confirm_plaintext_export: false,
            dir_name: DIRECTORY_SHEET_NAME.to_owned(),
            dir_replace_existing: false,
            overwrite: Default::default(),
            dir_insert_first: true,
            cache_stamp: Some(WorkbookStamp::capture(book)),
            summaries,
            export_job: None,
            exported: None,
            error: String::new(),
        }
    }

    fn refresh_summaries(&mut self, book: &Workbook) {
        let stamp = WorkbookStamp::capture(book);
        if self.cache_stamp.as_ref() == Some(&stamp) {
            return;
        }
        self.summaries = sheet_manage::inspect_workbook(book);
        let alive: HashSet<u64> = self.summaries.iter().map(|s| s.identity).collect();
        self.selected.retain(|id| alive.contains(id));
        self.cache_stamp = Some(stamp);
    }

    fn selected_ids_ordered(&self, book: &Workbook) -> Vec<u64> {
        book.sheets
            .iter()
            .filter(|s| self.selected.contains(&s.identity))
            .map(|s| s.identity)
            .collect()
    }

    fn current_rename_mode(&self) -> RenameMode {
        match self.rename_kind {
            RenameKind::Prefix => RenameMode::Prefix {
                text: self.rename_prefix.clone(),
            },
            RenameKind::Suffix => RenameMode::Suffix {
                text: self.rename_suffix.clone(),
            },
            RenameKind::Numbered => RenameMode::Numbered {
                prefix: self.num_prefix.clone(),
                suffix: self.num_suffix.clone(),
                start: self.num_start,
                pad_width: self.num_pad,
            },
            RenameKind::FindReplace => RenameMode::FindReplace {
                find: self.find_text.clone(),
                replace: self.replace_text.clone(),
                case_sensitive: self.case_sensitive,
            },
            RenameKind::FromCell => RenameMode::FromCell {
                cell_ref: self.cell_ref.clone(),
            },
        }
    }

    pub(super) fn approve_replacement(
        &mut self,
        book: &Workbook,
        doc: u64,
        generation: u64,
        idx: usize,
    ) -> Result<(), String> {
        let target = book.sheets.get(idx).ok_or_else(|| {
            pick(
                "工作表已变化，请重新预览",
                "Sheet changed. Review the selection.",
            )
            .to_owned()
        })?;
        let overwrite = Box::new(DirectoryOverwrite {
            doc,
            generation,
            sheet: target.identity,
            revision: target.cell_revision(),
            hidden: target.is_hidden(),
            canonical: target.name.clone(),
            typed: self.dir_name.clone(),
            sources: self.selected_ids_ordered(book),
        });
        if self.overwrite.take_matching(&overwrite) {
            return Ok(());
        }
        self.overwrite.request(overwrite);
        let hidden = if target.is_hidden() {
            pick("隐藏", "hidden ")
        } else {
            ""
        };
        Err(if is_en() {
            format!(
                "Replace the entire {hidden}sheet “{}”? All existing data will be removed. Click Update again to confirm.",
                target.name
            )
        } else {
            format!(
                "将清空并替换整张{hidden}工作表“{}”。确认后请再点一次更新目录。",
                target.name
            )
        })
    }

    fn directory_options(&self) -> DirectoryOptions {
        DirectoryOptions {
            sheet_name: self.dir_name.clone(),
            replace_existing: self.dir_replace_existing,
            insert_first: self.dir_insert_first,
        }
    }

    /// 检查当前模式是否就绪；返回可执行动作按钮文案或不可执行原因。
    fn readiness(&self, view: &SplitView<'_>) -> Result<String, String> {
        let ids = self.selected_ids_ordered(view.book);
        if ids.is_empty() {
            return Err(pick("请至少勾选 1 张工作表", "Select at least 1 worksheet").into());
        }
        match self.tab {
            ManageTab::Rename => {
                let plan = sheet_manage::plan_rename(view.book, &ids, &self.current_rename_mode())
                    .map_err(|e| format!("{e:#}"))?;
                if plan.ops.is_empty() {
                    return Err(pick(
                        "所选工作表名称没有变化",
                        "No worksheet names will change",
                    )
                    .into());
                }
                Ok(if is_en() {
                    format!("Rename {} Sheets", plan.changed_count)
                } else {
                    format!("重命名 {} 张表", plan.changed_count)
                })
            }
            ManageTab::Structure => match self.structure_action {
                StructureAction::Duplicate => {
                    let req = DuplicateRequest {
                        copies_per_sheet: self.copy_count,
                        suffix: self.copy_suffix.clone(),
                    };
                    let plan = sheet_manage::plan_duplicate(view.book, &ids, &req)
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(if is_en() {
                        format!("Duplicate ({} New)", plan.items.len())
                    } else {
                        format!("复制生成 {} 张表", plan.items.len())
                    })
                }
                StructureAction::Delete => {
                    let plan = sheet_manage::plan_delete(view.book, &ids)
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(if is_en() {
                        format!("Delete {} Sheets", plan.indices.len())
                    } else {
                        format!("删除 {} 张表", plan.indices.len())
                    })
                }
                StructureAction::Hide => {
                    let plan =
                        sheet_manage::plan_visibility(view.book, &ids, SheetVisibility::Hidden)
                            .map_err(|e| format!("{e:#}"))?;
                    if plan.ops.is_empty() {
                        return Err(pick(
                            "所选工作表均已隐藏",
                            "All selected sheets are already hidden",
                        )
                        .into());
                    }
                    Ok(if is_en() {
                        format!("Hide {} Sheets", plan.ops.len())
                    } else {
                        format!("隐藏 {} 张表", plan.ops.len())
                    })
                }
                StructureAction::Unhide => {
                    let plan =
                        sheet_manage::plan_visibility(view.book, &ids, SheetVisibility::Visible)
                            .map_err(|e| format!("{e:#}"))?;
                    if plan.ops.is_empty() {
                        return Err(pick(
                            "所选工作表中没有隐藏工作表",
                            "None of the selected sheets are hidden",
                        )
                        .into());
                    }
                    Ok(if is_en() {
                        format!("Unhide {} Sheets", plan.ops.len())
                    } else {
                        format!("取消隐藏 {} 张表", plan.ops.len())
                    })
                }
                StructureAction::TabColor => {
                    let plan = sheet_manage::plan_tab_color(view.book, &ids, self.target_color)
                        .map_err(|e| format!("{e:#}"))?;
                    if plan.updates.is_empty() {
                        return Err(pick(
                            "所选工作表已是该标签颜色",
                            "Selected sheets already have this tab color",
                        )
                        .into());
                    }
                    Ok(if self.target_color.is_some() {
                        if is_en() {
                            format!("Apply Color ({})", plan.updates.len())
                        } else {
                            format!("应用颜色（{} 张）", plan.updates.len())
                        }
                    } else if is_en() {
                        format!("Clear Color ({})", plan.updates.len())
                    } else {
                        format!("清除颜色（{} 张）", plan.updates.len())
                    })
                }
            },
            ManageTab::Sort => {
                let plan = sheet_manage::plan_sort(view.book, &ids, self.sort_order)
                    .map_err(|e| format!("{e:#}"))?;
                if plan.ops.is_empty() {
                    return Err(pick(
                        "工作表已符合目标顺序，无需移动",
                        "Worksheets are already in the target order",
                    )
                    .into());
                }
                Ok(if is_en() {
                    format!("Sort ({} Moves)", plan.ops.len())
                } else {
                    format!("应用排序（移动 {} 步）", plan.ops.len())
                })
            }
            ManageTab::ExportFiles => {
                let entries = sheet_manage::plan_export_files(
                    view.book,
                    &ids,
                    &self.export_template,
                    &self.book_title,
                )
                .map_err(|e| format!("{e:#}"))?;
                if self.folder.is_none() {
                    return Err(pick("请选择导出文件夹", "Choose an output folder").into());
                }
                if host_password_unavailable(view.book) && !self.confirm_plaintext_export {
                    return Err(pick(
                        "请先勾选确认明文导出",
                        "Confirm unencrypted export first",
                    )
                    .into());
                }
                Ok(if is_en() {
                    format!("Export {} Files", entries.len())
                } else {
                    format!("导出 {} 个文件", entries.len())
                })
            }
            ManageTab::Directory => {
                let (rows, replace_index) =
                    sheet_manage::preview_directory_rows(view.book, &ids, &self.directory_options());
                if rows.is_empty() {
                    return Err(pick(
                        "请至少选择 1 张非目录工作表",
                        "Select at least 1 target worksheet",
                    )
                    .into());
                }
                Ok(if replace_index.is_some() {
                    if is_en() {
                        format!("Update Directory ({})", rows.len())
                    } else {
                        format!("更新目录（{} 张）", rows.len())
                    }
                } else if is_en() {
                    format!("Create Directory ({})", rows.len())
                } else {
                    format!("生成目录（{} 张）", rows.len())
                })
            }
        }
    }

    /// 按最新工作簿状态构造提交载荷（避免旧预览过期导致写入错位）。
    pub(super) fn build_commit(&mut self, view: &SplitView<'_>) -> Result<ManageOutput, String> {
        self.refresh_summaries(view.book);
        let ids = self.selected_ids_ordered(view.book);
        if ids.is_empty() {
            return Err(pick("请至少勾选 1 张工作表", "Select at least 1 worksheet").into());
        }
        match self.tab {
            ManageTab::Rename => {
                let plan = sheet_manage::plan_rename(view.book, &ids, &self.current_rename_mode())
                    .map_err(|e| format!("{e:#}"))?;
                if plan.ops.is_empty() {
                    return Err(pick("所选工作表名称没有变化", "No worksheet names changed").into());
                }
                let n = plan.changed_count;
                Ok(ManageOutput::SheetOps {
                    ops: plan.ops,
                    label: "批量重命名工作表".into(),
                    status_msg: format!("已批量重命名 {n} 张工作表"),
                })
            }
            ManageTab::Structure => match self.structure_action {
                StructureAction::Duplicate => {
                    let req = DuplicateRequest {
                        copies_per_sheet: self.copy_count,
                        suffix: self.copy_suffix.clone(),
                    };
                    let plan = sheet_manage::plan_duplicate(view.book, &ids, &req)
                        .map_err(|e| format!("{e:#}"))?;
                    let count = plan.items.len();
                    let sources = plan
                        .items
                        .into_iter()
                        .map(|it| (it.source_index, it.new_name))
                        .collect();
                    Ok(ManageOutput::Duplicate {
                        sources,
                        label: "批量复制工作表".into(),
                        status_msg: format!("已批量复制生成 {count} 张工作表"),
                    })
                }
                StructureAction::Delete => {
                    let plan = sheet_manage::plan_delete(view.book, &ids)
                        .map_err(|e| format!("{e:#}"))?;
                    let count = plan.indices.len();
                    Ok(ManageOutput::Delete {
                        indices: plan.indices,
                        label: "批量删除工作表".into(),
                        status_msg: format!("已批量删除 {count} 张工作表"),
                    })
                }
                StructureAction::Hide => {
                    let plan =
                        sheet_manage::plan_visibility(view.book, &ids, SheetVisibility::Hidden)
                            .map_err(|e| format!("{e:#}"))?;
                    if plan.ops.is_empty() {
                        return Err(pick("所选工作表均已隐藏", "Selected sheets are already hidden").into());
                    }
                    let count = plan.ops.len();
                    Ok(ManageOutput::SheetOps {
                        ops: plan.ops,
                        label: "批量隐藏工作表".into(),
                        status_msg: format!("已批量隐藏 {count} 张工作表"),
                    })
                }
                StructureAction::Unhide => {
                    let plan =
                        sheet_manage::plan_visibility(view.book, &ids, SheetVisibility::Visible)
                            .map_err(|e| format!("{e:#}"))?;
                    if plan.ops.is_empty() {
                        return Err(pick("所选工作表中没有隐藏工作表", "No hidden sheets selected").into());
                    }
                    let count = plan.ops.len();
                    Ok(ManageOutput::SheetOps {
                        ops: plan.ops,
                        label: "批量取消隐藏工作表".into(),
                        status_msg: format!("已批量取消隐藏 {count} 张工作表"),
                    })
                }
                StructureAction::TabColor => {
                    let plan = sheet_manage::plan_tab_color(view.book, &ids, self.target_color)
                        .map_err(|e| format!("{e:#}"))?;
                    if plan.updates.is_empty() {
                        return Err(pick("所选工作表已是该标签颜色", "No tab color changes").into());
                    }
                    let count = plan.updates.len();
                    let updates = plan
                        .updates
                        .into_iter()
                        .map(|(idx, _, _, after)| (idx, after))
                        .collect();
                    let status_msg = if self.target_color.is_some() {
                        format!("已为 {count} 张工作表设置标签颜色")
                    } else {
                        format!("已清除 {count} 张工作表的标签颜色")
                    };
                    Ok(ManageOutput::TabColor {
                        updates,
                        label: "批量设置标签颜色".into(),
                        status_msg,
                    })
                }
            },
            ManageTab::Sort => {
                let plan = sheet_manage::plan_sort(view.book, &ids, self.sort_order)
                    .map_err(|e| format!("{e:#}"))?;
                if plan.ops.is_empty() {
                    return Err(pick("工作表已符合目标顺序", "Sheets are already sorted").into());
                }
                let moved = plan.moved_count;
                Ok(ManageOutput::SheetOps {
                    ops: plan.ops,
                    label: "工作表排序".into(),
                    status_msg: format!("已完成工作表排序（调整 {moved} 张表位置）"),
                })
            }
            ManageTab::Directory => {
                let built = sheet_manage::build_directory(
                    view.book,
                    &ids,
                    &self.directory_options(),
                )
                .map_err(|e| format!("{e:#}"))?;
                let count = built.rows.len();
                let is_replace = built.replace_index.is_some();
                Ok(ManageOutput::Directory {
                    sheet: built.sheet,
                    styles: built.styles,
                    replace_index: built.replace_index,
                    insert_first: built.insert_first,
                    label: if is_replace {
                        "更新工作表目录".into()
                    } else {
                        "生成工作表目录".into()
                    },
                    status_msg: if is_replace {
                        format!("已更新工作表目录（共 {count} 张表）")
                    } else {
                        format!("已生成工作表目录（共 {count} 张表）")
                    },
                })
            }
            ManageTab::ExportFiles => {
                Err("拆分为独立文件请通过后台导出启动".into())
            }
        }
    }

    /// 启动后台「按工作表拆分导出为独立 `.xlsx`」任务。
    pub(super) fn start_export(&mut self, view: &SplitView<'_>) -> Result<(), String> {
        if host_password_unavailable(view.book) && !self.confirm_plaintext_export {
            return Err(pick("请先勾选确认明文导出", "Confirm unencrypted export first").into());
        }
        self.refresh_summaries(view.book);
        let ids = self.selected_ids_ordered(view.book);
        let entries = sheet_manage::plan_export_files(
            view.book,
            &ids,
            &self.export_template,
            &self.book_title,
        )
        .map_err(|e| format!("{e:#}"))?;
        let folder = self
            .folder
            .clone()
            .ok_or_else(|| pick("请选择导出文件夹", "Choose an output folder").to_owned())?;
        let book = view.book.clone();
        let mode = self.export_mode;
        let recalc = view.recalc;
        let count = entries.len();
        let base_folder = if self.book_title.trim().is_empty() {
            "拆分工作簿结果".to_owned()
        } else {
            let clean = self
                .book_title
                .trim()
                .strip_suffix(".xlsx")
                .or_else(|| self.book_title.trim().strip_suffix(".xlsm"))
                .or_else(|| self.book_title.trim().strip_suffix(".xls"))
                .unwrap_or(self.book_title.trim());
            format!("{clean}_拆分结果")
        };
        self.error.clear();
        self.exported = None;
        self.export_job = Some(ExportJob::spawn(move |ctl| {
            let out_dir = sheet_manage::export_worksheets_to_folder(
                book,
                &entries,
                mode,
                recalc,
                &folder,
                &base_folder,
                ctl,
            )?;
            Ok((count, out_dir))
        }));
        Ok(())
    }

    /// 绘制弹窗并返回宿主事件。
    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> ManageEvent {
        let mut export_landed = None;
        if let Some(job) = &self.export_job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(result) => {
                    let cancelled = job.is_cancelled();
                    self.export_job = None;
                    match result {
                        Ok((count, folder)) => {
                            self.exported = Some((count, folder.clone()));
                            export_landed = Some((count, folder));
                        }
                        Err(e) if !cancelled => self.error = e,
                        Err(_) => {}
                    }
                }
            }
        }
        self.refresh_summaries(view.book);

        let mut open = true;
        let mut event = ManageEvent::None;
        let width = (ctx.screen_rect().width() - 32.0).clamp(560.0, 760.0);
        ui_kit::window(ctx, pick("批量管理工作表", "Batch Worksheet Manager"), width)
            .id_salt("wps_sheet_manage_studio")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view);
            });

        if let Some((count, folder)) = export_landed {
            ManageEvent::ExportFinished { count, folder }
        } else if !open {
            ManageEvent::Close
        } else {
            event
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> ManageEvent {
        let running = self.export_job.is_some();
        let mut event = ManageEvent::None;

        // 顶层 5 大功能页签
        ui.add_enabled_ui(!running, |ui| {
            if let Some(next_tab) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.tab),
                &[
                    (ManageTab::Rename, pick("批量重命名", "Rename")),
                    (ManageTab::Structure, pick("结构与状态", "Structure")),
                    (ManageTab::Sort, pick("工作表排序", "Sort")),
                    (ManageTab::ExportFiles, pick("按表拆分文件", "Export Files")),
                    (ManageTab::Directory, pick("超链接目录", "Directory")),
                ],
            ) && next_tab != self.tab
            {
                self.tab = next_tab;
                self.overwrite.clear();
                self.error.clear();
            }
        });

        // 页签换行后的实际剩余高度才是正文预算。列表自身保持有界。
        let status_h = if !self.error.is_empty() { 76.0 } else { 0.0 }
            + if self.exported.is_some() { 96.0 } else { 0.0 }
            + if running { 34.0 } else { 26.0 };
        let body_max_h = (ui_kit::body_height_above_footer(ui) - status_h).max(1.0);

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("manage_body_scroll")
            .max_height(body_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let total_w = ui.available_width();
                // 选表栏和命名模板一行放不下时上下排，保留足够的操作区宽度。
                let gap = 12.0;
                let min_tools_w = if is_en() { 360.0 } else { 340.0 };
                let stacked = total_w < 210.0 + gap + min_tools_w;
                let (layout, left_w, right_w) = if stacked {
                    (egui::Layout::top_down(egui::Align::Min), total_w, total_w)
                } else {
                    let left = (total_w * 0.37).clamp(210.0, 276.0).min(total_w - gap - min_tools_w);
                    (egui::Layout::left_to_right(egui::Align::Min), left, total_w - left - gap)
                };
                let list_h = (body_max_h - 116.0).clamp(88.0, if stacked { 136.0 } else { 260.0 });
                ui.add_enabled_ui(!running, |ui| {
                    ui.with_layout(layout, |ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        // 工作表总览与多选器
                        ui.vertical(|ui| {
                            ui.set_width(left_w);
                            ui.set_max_width(left_w);
                            self.sheet_selector_panel(ui, list_h);
                        });
                        // 当前模式的参数与实时预览
                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui.set_max_width(right_w);
                            match self.tab {
                                ManageTab::Rename => self.rename_panel(ui, view, list_h),
                                ManageTab::Structure => self.structure_panel(ui, view, list_h),
                                ManageTab::Sort => self.sort_panel(ui, view, list_h),
                                ManageTab::ExportFiles => {
                                    if self.export_panel(ui, view, list_h) {
                                        event = ManageEvent::PickFolder;
                                    }
                                }
                                ManageTab::Directory => self.directory_panel(ui, view, list_h),
                            }
                        });
                    });
                });
                ui_kit::scroll_to_focused_control(ui);
            });

        // 导出完成提示条与「打开文件夹」
        if let Some((count, folder)) = &self.exported {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Info,
                &if is_en() {
                    format!("{count} standalone workbooks exported")
                } else {
                    format!("已按工作表拆分导出 {count} 个独立文件")
                },
                &folder.display().to_string(),
            );
            if ui_kit::small_action(ui, pick("打开文件夹", "Open Folder")).clicked() {
                event = ManageEvent::OpenFolder(folder.clone());
            }
        }

        // 错误提示
        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("操作未完成", "Operation did not complete"),
                &self.error,
            );
        }

        // 后台导出进度条
        if let Some(job) = &self.export_job {
            let (done, total) = job.progress();
            let label = if job.is_cancelled() {
                pick("正在取消导出…", "Cancelling export…").to_owned()
            } else if total == 0 {
                pick("正在准备导出数据…", "Preparing export…").to_owned()
            } else {
                format!("{} {done}/{total}", pick("正在导出独立工作簿", "Exporting workbooks"))
            };
            ui_kit::progress_bar(ui, done as f32 / total.max(1) as f32, &label);
            let stoppable = !job.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止导出", "Stop Export"))
                });
                if stop.inner.clicked() {
                    job.cancel();
                }
            });
            return event;
        }

        // 底部就绪态与动作按钮
        let ready = self.readiness(view);
        if let Err(reason) = &ready {
            ui.label(
                egui::RichText::new(reason)
                    .size(ui_kit::T_SMALL)
                    .color(crate::theme::palette().text_weak),
            );
        }
        let action_label = ready.clone().unwrap_or_else(|_| {
            match self.tab {
                ManageTab::ExportFiles => pick("开始导出", "Export").to_owned(),
                ManageTab::Structure if self.structure_action == StructureAction::Delete => {
                    pick("删除所选", "Delete").to_owned()
                }
                _ => pick("执行", "Apply").to_owned(),
            }
        });
        let dismiss = if self.exported.is_some() {
            pick("关闭", "Close")
        } else {
            pick("取消", "Cancel")
        };

        let is_destructive =
            self.tab == ManageTab::Structure && self.structure_action == StructureAction::Delete
                || self.tab == ManageTab::Directory && self.dir_replace_existing;
        let (ok, cancel) = if is_destructive {
            let mut ok_clicked = false;
            let mut cancel_clicked = false;
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, dismiss).clicked() {
                    cancel_clicked = true;
                }
                if ui
                    .add_enabled_ui(ready.is_ok(), |ui| {
                        ui_kit::danger_button(ui, &action_label, true)
                    })
                    .inner
                    .clicked()
                {
                    ok_clicked = true;
                }
            });
            (ok_clicked, cancel_clicked)
        } else {
            ui_kit::footer_ok_cancel(ui, &action_label, ready.is_ok(), dismiss)
        };

        if cancel {
            ManageEvent::Close
        } else if ok {
            self.error.clear();
            if self.tab == ManageTab::ExportFiles {
                ManageEvent::StartExport
            } else {
                ManageEvent::Commit
            }
        } else {
            event
        }
    }

    fn matches_search(sheet: &SheetSummary, query: &str) -> bool {
        query.is_empty() || sheet.name.to_lowercase().contains(query)
    }

    fn select_matching(&mut self, query: &str, only_hidden: Option<bool>, invert: bool) {
        // Replace the default selection, which can contain sheets outside the search.
        self.selected = self.summaries.iter()
            .filter(|s| Self::matches_search(s, query))
            .filter(|s| only_hidden.is_none_or(|hidden| s.is_hidden() == hidden))
            .filter(|s| !invert || !self.selected.contains(&s.identity))
            .map(|s| s.identity)
            .collect();
    }

    /// 工作表列表（支持搜索、快捷选择芯片、可见/隐藏徽标、标签色点与轻量维度统计）。
    fn sheet_selector_panel(&mut self, ui: &mut egui::Ui, list_h: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("工作表列表", "Worksheets"));

        // 搜索框
        let _ = ui_kit::compact_text_input(
            ui,
            Some(ui.make_persistent_id("manage_sheet_search")),
            &mut self.search,
            pick("搜索工作表名称…", "Filter worksheets…"),
        );

        // 快捷选择芯片：全选 / 反选 / 仅可见 / 仅隐藏 / 清空
        let query = self.search.trim().to_lowercase();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            if ui_kit::action_chip(ui, pick("全选", "All"), false).clicked() {
                self.select_matching(&query, None, false);
            }
            if ui_kit::action_chip(ui, pick("反选", "Invert"), false).clicked() {
                self.select_matching(&query, None, true);
            }
            if ui_kit::action_chip(ui, pick("仅可见", "Visible"), false).clicked() {
                self.select_matching(&query, Some(false), false);
            }
            if ui_kit::action_chip(ui, pick("仅隐藏", "Hidden"), false).clicked() {
                self.select_matching(&query, Some(true), false);
            }
            if ui_kit::action_chip(ui, pick("清空", "None"), false).clicked() {
                self.selected.clear();
            }
        });

        // 工作表滚动清单
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("manage_sheet_selector_scroll")
                .max_height(list_h)
                .min_scrolled_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    set_compact_list_spacing(ui);
                    let mut shown = 0usize;
                    for sh in &self.summaries {
                        if !Self::matches_search(sh, &query) {
                            continue;
                        }
                        shown += 1;
                        let mut checked = self.selected.contains(&sh.identity);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            if ui_kit::checkbox(ui, &mut checked, "").changed() {
                                if checked {
                                    self.selected.insert(sh.identity);
                                } else {
                                    self.selected.remove(&sh.identity);
                                }
                            }
                            // 标签色小圆点（浅/深主题自动补对比边）
                            if let Some(rgb) = sh.tab_color {
                                paint_tab_color_dot(ui, rgb, 16.0_f32);
                            }
                            let name_color = if sh.is_hidden() {
                                pal.text_weak
                            } else {
                                pal.text
                            };
                            let dims_tip = if sh.cell_count == 0 {
                                pick("空工作表", "Empty sheet").to_owned()
                            } else if is_en() {
                                format!(
                                    "{} rows × {} cols · {} cells",
                                    sh.used_rows, sh.used_cols, sh.cell_count
                                )
                            } else {
                                format!(
                                    "{} 行 × {} 列 · {} 格",
                                    sh.used_rows, sh.used_cols, sh.cell_count
                                )
                            };
                            // 先从右侧布局尺寸和隐藏徽标，再把剩余宽度完整交给截断表名，防止长表名挤飞徽标
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let dims = if sh.cell_count == 0 {
                                        pick("空", "Empty").to_owned()
                                    } else {
                                        format!("{}×{}", sh.used_rows, sh.used_cols)
                                    };
                                    ui.label(
                                        egui::RichText::new(dims)
                                            .size(11.0)
                                            .color(pal.text_weak),
                                    );
                                    match sh.visibility {
                                        SheetVisibility::Hidden => {
                                            paint_inline_badge(
                                                ui,
                                                pick("隐藏", "Hidden"),
                                                pal.warn_bg,
                                                pal.warn_fg,
                                            );
                                        }
                                        SheetVisibility::VeryHidden => {
                                            paint_inline_badge(
                                                ui,
                                                pick("深度隐藏", "VeryHidden"),
                                                pal.err_bg,
                                                pal.err_fg,
                                            );
                                        }
                                        SheetVisibility::Visible => {}
                                    }
                                    let name_w = ui.available_width().max(24.0);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(name_w, 18.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            let resp = ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&sh.name)
                                                        .size(ui_kit::T_SMALL)
                                                        .color(name_color),
                                                )
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                            );
                                            if resp.clicked() {
                                                if self.selected.contains(&sh.identity) {
                                                    self.selected.remove(&sh.identity);
                                                } else {
                                                    self.selected.insert(sh.identity);
                                                }
                                            }
                                            resp.on_hover_text(format!("{} — {dims_tip}", sh.name));
                                        },
                                    );
                                },
                            );
                        });
                    }
                    if shown == 0 {
                        ui.label(
                            egui::RichText::new(pick("没有匹配的工作表", "No matching worksheets"))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                    }
                });
        });

        // 底部汇总统计
        let sel_count = self.selected.len();
        let total = self.summaries.len();
        let hid_count = self.summaries.iter().filter(|s| s.is_hidden()).count();
        let vis_count = total - hid_count;
        let footer_text = if is_en() {
            format!("Selected {sel_count}/{total} ({vis_count} visible, {hid_count} hidden)")
        } else {
            format!("已选 {sel_count}/{total} 张（可见 {vis_count} / 隐藏 {hid_count}）")
        };
        ui.label(
            egui::RichText::new(footer_text)
                .size(11.0)
                .color(pal.text_weak),
        );
    }

    /// 模式 1：批量重命名。
    fn rename_panel(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, list_h: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("重命名规则", "Rename Rule"));

        if let Some(kind) = ui_kit::dialog_segmented_pills(
            ui,
            Some(self.rename_kind),
            &[
                (RenameKind::Prefix, pick("加前缀", "Prefix")),
                (RenameKind::Suffix, pick("加后缀", "Suffix")),
                (RenameKind::Numbered, pick("编号", "Numbered")),
                (RenameKind::FindReplace, pick("查找替换", "Replace")),
                (RenameKind::FromCell, pick("单元格内容", "From Cell")),
            ],
        ) {
            self.rename_kind = kind;
            self.error.clear();
        }

        match self.rename_kind {
            RenameKind::Prefix => {
                ui_kit::field(ui, pick("前缀", "Prefix"), |ui| {
                    let _ = ui_kit::compact_text_input(
                        ui,
                        Some(ui.make_persistent_id("manage_ren_prefix")),
                        &mut self.rename_prefix,
                        pick("例如 2026-", "e.g. 2026-"),
                    );
                });
            }
            RenameKind::Suffix => {
                ui_kit::field(ui, pick("后缀", "Suffix"), |ui| {
                    let _ = ui_kit::compact_text_input(
                        ui,
                        Some(ui.make_persistent_id("manage_ren_suffix")),
                        &mut self.rename_suffix,
                        pick("例如 _归档", "e.g. _final"),
                    );
                });
            }
            RenameKind::Numbered => {
                ui_kit::field(ui, pick("前缀", "Prefix"), |ui| {
                    let avail = ui.available_width();
                    let pre_w = (avail * 0.44).clamp(90.0, 150.0);
                    let _ = ui_kit::text_input_sized(
                        ui,
                        Some(ui.make_persistent_id("manage_num_prefix")),
                        &mut self.num_prefix,
                        pick("例如 台账（可留空）", "e.g. Sheet (optional)"),
                        egui::vec2(pre_w, 26.0),
                    );
                    ui.label(
                        egui::RichText::new(pick("后缀", "Suffix"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    let suf_w = (ui.available_width() - 2.0).clamp(64.0, 120.0);
                    let _ = ui_kit::text_input_sized(
                        ui,
                        Some(ui.make_persistent_id("manage_num_suffix")),
                        &mut self.num_suffix,
                        pick("可留空", "Optional"),
                        egui::vec2(suf_w, 26.0),
                    );
                });
                ui_kit::field(ui, pick("起始号", "Start"), |ui| {
                    let mut start = f64::from(self.num_start);
                    if ui_kit::spin(ui, &mut start, 0.0, 99_999.0, 1.0, 82.0) {
                        self.num_start = start.round().clamp(0.0, 99_999.0) as u32;
                    }
                    ui.label(
                        egui::RichText::new(pick("补零位数", "Pad Width"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    let mut pad = f64::from(self.num_pad);
                    if ui_kit::spin(ui, &mut pad, 1.0, 6.0, 1.0, 68.0) {
                        self.num_pad = pad.round().clamp(1.0, 6.0) as u8;
                    }
                });
            }
            RenameKind::FindReplace => {
                ui_kit::field(ui, pick("查找", "Find"), |ui| {
                    let _ = ui_kit::compact_text_input(
                        ui,
                        Some(ui.make_persistent_id("manage_find")),
                        &mut self.find_text,
                        pick("要替换的原文字", "Text to find"),
                    );
                });
                ui_kit::field(ui, pick("替换为", "Replace"), |ui| {
                    let input_w = (ui.available_width() - 108.0).clamp(110.0, 220.0);
                    let _ = ui_kit::text_input_sized(
                        ui,
                        Some(ui.make_persistent_id("manage_replace")),
                        &mut self.replace_text,
                        pick("新文字（留空即删除）", "Replacement (empty removes)"),
                        egui::vec2(input_w, 26.0),
                    );
                    ui_kit::checkbox(
                        ui,
                        &mut self.case_sensitive,
                        pick("区分大小写", "Match case"),
                    );
                });
            }
            RenameKind::FromCell => {
                ui_kit::field(ui, pick("单元格", "Cell Ref"), |ui| {
                    ui_kit::pick_input(
                        ui, &mut self.cell_ref, 152.0, "A1", ui_kit::PickField::RenameCell,
                    );
                });
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(pick(
                            "按各表该格显示值命名；空格保留原名，非法字符自动清洗并限 31 字",
                            "Uses formatted display value; blanks keep original, invalid chars sanitized (max 31 chars)",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
            }
        }

        // 实时原名 -> 新名预览表
        let ids = self.selected_ids_ordered(view.book);
        let preview_h = (list_h - 68.0).clamp(110.0, 240.0);
        ui_kit::dialog_section_title(ui, pick("变更预览（原表名 → 新表名）", "Preview (Before → After)"));
        if ids.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Empty,
                pick("尚未选择工作表", "No worksheets selected"),
                pick("请勾选需要重命名的工作表。", "Select worksheets to rename."),
            );
            return;
        }
        match sheet_manage::plan_rename(view.book, &ids, &self.current_rename_mode()) {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    pick("等待完善重命名条件", "Complete rename settings"),
                    &format!("{e:#}"),
                );
            }
            Ok(plan) => {
                self.render_rename_preview(ui, &plan, preview_h);
            }
        }
    }

    fn render_rename_preview(&self, ui: &mut egui::Ui, plan: &RenamePlan, height: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("manage_rename_preview_scroll")
                .max_height(height)
                .min_scrolled_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    set_compact_list_spacing(ui);
                    for entry in &plan.entries {
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                match entry.status {
                                    RenameStatus::Changed => paint_inline_badge(
                                        ui,
                                        pick("更名", "Renamed"),
                                        pal.accent_tint,
                                        pal.accent,
                                    ),
                                    RenameStatus::Deduplicated => paint_inline_badge(
                                        ui,
                                        pick("自动去重", "Deduped"),
                                        pal.warn_bg,
                                        pal.warn_fg,
                                    ),
                                    RenameStatus::Sanitized => paint_inline_badge(
                                        ui,
                                        pick("已规范", "Sanitized"),
                                        pal.warn_bg,
                                        pal.warn_fg,
                                    ),
                                    RenameStatus::BlankCellKept => paint_inline_badge(
                                        ui,
                                        pick("空值保留", "Blank Kept"),
                                        pal.surface_subtle(),
                                        pal.text_weak,
                                    ),
                                    RenameStatus::Unchanged => paint_inline_badge(
                                        ui,
                                        pick("不变", "Same"),
                                        pal.surface_subtle(),
                                        pal.text_weak,
                                    ),
                                }
                                let after_color = match entry.status {
                                    RenameStatus::Unchanged | RenameStatus::BlankCellKept => {
                                        pal.text_weak
                                    }
                                    _ => pal.text,
                                };
                                let pair_w = ui.available_width().max(60.0);
                                paint_before_after_pair(
                                    ui,
                                    pair_w,
                                    &entry.old_name,
                                    &entry.new_name,
                                    pal.text_weak,
                                    after_color,
                                );
                            },
                        );
                    }
                });
        });

        let summary = if is_en() {
            format!(
                "{} will change, {} deduped, {} blank kept",
                plan.changed_count, plan.dedup_count, plan.blank_cell_count
            )
        } else {
            format!(
                "将更名 {} 张（自动去重 {}、空值保留 {}）",
                plan.changed_count, plan.dedup_count, plan.blank_cell_count
            )
        };
        ui.label(
            egui::RichText::new(summary)
                .size(11.0)
                .color(pal.text_weak),
        );
    }

    /// 模式 2：批量结构与状态（复制 / 删除 / 隐藏 / 取消隐藏 / 标签颜色）。
    fn structure_panel(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, list_h: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("批量操作", "Batch Operation"));

        if let Some(act) = ui_kit::dialog_segmented_pills(
            ui,
            Some(self.structure_action),
            &[
                (StructureAction::Duplicate, pick("复制", "Duplicate")),
                (StructureAction::Delete, pick("删除", "Delete")),
                (StructureAction::Hide, pick("隐藏", "Hide")),
                (StructureAction::Unhide, pick("取消隐藏", "Unhide")),
                (StructureAction::TabColor, pick("标签颜色", "Tab Color")),
            ],
        ) {
            self.structure_action = act;
            self.error.clear();
        }

        let ids = self.selected_ids_ordered(view.book);
        let preview_h = (list_h - 72.0).clamp(88.0, 210.0);

        match self.structure_action {
            StructureAction::Duplicate => {
                ui_kit::field(ui, pick("每表份数", "Copies"), |ui| {
                    let mut n = f64::from(self.copy_count);
                    if ui_kit::spin(ui, &mut n, 1.0, f64::from(MAX_COPIES_PER_SHEET), 1.0, 76.0) {
                        self.copy_count = n.round().clamp(1.0, f64::from(MAX_COPIES_PER_SHEET)) as u32;
                    }
                    ui.label(
                        egui::RichText::new(pick("名称后缀", "Suffix"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    let suf_w = (ui.available_width() - 2.0).clamp(80.0, 160.0);
                    let _ = ui_kit::text_input_sized(
                        ui,
                        Some(ui.make_persistent_id("manage_copy_suffix")),
                        &mut self.copy_suffix,
                        pick("留空默认 (2)", "Default (2)"),
                        egui::vec2(suf_w, 26.0),
                    );
                });
                let req = DuplicateRequest {
                    copies_per_sheet: self.copy_count,
                    suffix: self.copy_suffix.clone(),
                };
                match sheet_manage::plan_duplicate(view.book, &ids, &req) {
                    Err(e) => {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Warn,
                            pick("无法生成复制计划", "Cannot duplicate"),
                            &format!("{e:#}"),
                        );
                    }
                    Ok(plan) => {
                        ui_kit::dialog_section_title(
                            ui,
                            pick("将新增的工作表", "New Copies Preview"),
                        );
                        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt("manage_dup_preview_scroll")
                                .max_height(preview_h)
                                .min_scrolled_height(preview_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    set_compact_list_spacing(ui);
                                    for item in &plan.items {
                                        let row_w = ui.available_width().max(60.0);
                                        paint_before_after_pair(
                                            ui,
                                            row_w,
                                            &item.source_name,
                                            &item.new_name,
                                            pal.text_weak,
                                            pal.text,
                                        );
                                    }
                                });
                        });
                    }
                }
            }
            StructureAction::Delete => {
                match sheet_manage::plan_delete(view.book, &ids) {
                    Err(e) => {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Warn,
                            pick("无法执行批量删除", "Cannot delete selected sheets"),
                            &format!("{e:#}"),
                        );
                    }
                    Ok(plan) => {
                        let detail = if is_en() {
                            format!(
                                "Will delete {} sheets ({} non-empty, {} pivot tables). {} visible sheets will remain. Supports single-step Undo.",
                                plan.indices.len(),
                                plan.non_empty_count,
                                plan.pivot_count,
                                plan.remaining_visible
                            )
                        } else {
                            format!(
                                "将删除 {} 张工作表（其中 {} 张含数据、含 {} 个透视表），删除后剩余 {} 张可见工作表。单机支持一步撤销还原。",
                                plan.indices.len(),
                                plan.non_empty_count,
                                plan.pivot_count,
                                plan.remaining_visible
                            )
                        };
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Warn,
                            pick("请核对待删除工作表清单", "Review sheets to be deleted"),
                            &detail,
                        );
                        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt("manage_del_preview_scroll")
                                .max_height(preview_h)
                                .min_scrolled_height(preview_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    set_compact_list_spacing(ui);
                                    for name in &plan.names {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(format!("• {name}"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.err_fg),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(name);
                                    }
                                });
                        });
                    }
                }
            }
            StructureAction::Hide | StructureAction::Unhide => {
                let target = if self.structure_action == StructureAction::Hide {
                    SheetVisibility::Hidden
                } else {
                    SheetVisibility::Visible
                };
                // 取消隐藏时提供一键选中全部隐藏表的快捷入口
                if target == SheetVisibility::Visible {
                    let query = self.search.trim().to_lowercase();
                    let hidden_count = self.summaries.iter()
                        .filter(|s| s.is_hidden() && Self::matches_search(s, &query))
                        .count();
                    if hidden_count > 0 {
                        ui.horizontal(|ui| {
                            if ui_kit::action_chip(
                                ui,
                                &if is_en() {
                                    format!("Select All Hidden ({hidden_count})")
                                } else {
                                    format!("一键勾选全部隐藏表（{hidden_count}）")
                                },
                                false,
                            )
                            .clicked()
                            {
                                self.select_matching(&query, Some(true), false);
                            }
                        });
                    }
                }
                match sheet_manage::plan_visibility(view.book, &ids, target) {
                    Err(e) => {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Warn,
                            pick("无法修改可见性", "Cannot update visibility"),
                            &format!("{e:#}"),
                        );
                    }
                    Ok(plan) => {
                        if plan.ops.is_empty() {
                            ui_kit::state_banner(
                                ui,
                                ui_kit::StateKind::Empty,
                                pick("没有需要更改状态的工作表", "Nothing to change"),
                                pick(
                                    "当前勾选的工作表均已处于目标状态。",
                                    "All selected sheets are already in the requested state.",
                                ),
                            );
                        } else {
                            ui_kit::dialog_section_title(
                                ui,
                                if target == SheetVisibility::Hidden {
                                    pick("将被隐藏的工作表", "Sheets to Hide")
                                } else {
                                    pick("将恢复可见的工作表", "Sheets to Unhide")
                                },
                            );
                            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt("manage_vis_preview_scroll")
                                    .max_height(preview_h)
                                    .min_scrolled_height(preview_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        set_compact_list_spacing(ui);
                                        for (_, name, before) in &plan.changed {
                                            let from_str = match before {
                                                SheetVisibility::Visible => pick("可见", "Visible"),
                                                SheetVisibility::Hidden => pick("隐藏", "Hidden"),
                                                SheetVisibility::VeryHidden => {
                                                    pick("深度隐藏", "VeryHidden")
                                                }
                                            };
                                            let to_str = if target == SheetVisibility::Hidden {
                                                pick("隐藏", "Hidden")
                                            } else {
                                                pick("可见", "Visible")
                                            };
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{from_str} → {to_str}"
                                                        ))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                    );
                                                    let name_w = ui.available_width().max(32.0);
                                                    ui.allocate_ui_with_layout(
                                                        egui::vec2(name_w, 18.0),
                                                        egui::Layout::left_to_right(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(name)
                                                                        .size(ui_kit::T_SMALL)
                                                                        .color(pal.text),
                                                                )
                                                                .truncate(),
                                                            )
                                                            .on_hover_text(name);
                                                        },
                                                    );
                                                },
                                            );
                                        }
                                    });
                            });
                        }
                    }
                }
            }
            StructureAction::TabColor => {
                ui_kit::field(ui, pick("预设色", "Presets"), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                        for &(zh, en, opt_rgb) in TAB_COLOR_PRESETS {
                            let label = pick(zh, en);
                            let active = self.target_color == opt_rgb;
                            match opt_rgb {
                                None => {
                                    if ui_kit::action_chip(ui, label, active).clicked() {
                                        self.target_color = None;
                                    }
                                }
                                Some(rgb) => {
                                    if paint_color_preset_swatch(ui, rgb, active, label).clicked() {
                                        self.target_color = Some(rgb);
                                        self.custom_rgb = rgb;
                                    }
                                }
                            }
                        }
                    });
                });
                ui_kit::field(ui, pick("自定义", "Custom"), |ui| {
                    if ui_kit::color_swatch_picker(
                        ui,
                        "manage_tab_custom_rgb",
                        &mut self.custom_rgb,
                        pick("选择自定义标签颜色", "Pick custom tab color"),
                    ) {
                        self.target_color = Some(self.custom_rgb);
                    }
                    let hex = match self.target_color {
                        Some([r, g, b]) => format!("#{r:02X}{g:02X}{b:02X}"),
                        None => pick("无标签颜色（恢复默认）", "No color (default)").to_owned(),
                    };
                    ui.label(
                        egui::RichText::new(hex)
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                });
                match sheet_manage::plan_tab_color(view.book, &ids, self.target_color) {
                    Err(e) => {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Empty,
                            pick("请选择工作表", "Select worksheets"),
                            &format!("{e:#}"),
                        );
                    }
                    Ok(plan) => {
                        let summary = if is_en() {
                            format!(
                                "{} sheets will update ({} unchanged)",
                                plan.updates.len(),
                                plan.unchanged_count
                            )
                        } else {
                            format!(
                                "将更新 {} 张工作表颜色（{} 张原色相同跳过）",
                                plan.updates.len(),
                                plan.unchanged_count
                            )
                        };
                        ui.label(
                            egui::RichText::new(summary)
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        if !plan.updates.is_empty() {
                            let color_preview_h = (preview_h - 46.0).clamp(72.0, 150.0);
                            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt("manage_tab_color_preview_scroll")
                                    .max_height(color_preview_h)
                                    .min_scrolled_height(color_preview_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        set_compact_list_spacing(ui);
                                        for (_, name, before, after) in &plan.updates {
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing.x = 5.0;
                                                    paint_optional_color_dot(ui, *after);
                                                    ui.label(
                                                        egui::RichText::new("→")
                                                            .size(11.0)
                                                            .color(pal.text_weak),
                                                    );
                                                    paint_optional_color_dot(ui, *before);
                                                    let name_w = ui.available_width().max(32.0);
                                                    ui.allocate_ui_with_layout(
                                                        egui::vec2(name_w, 18.0),
                                                        egui::Layout::left_to_right(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(name)
                                                                        .size(ui_kit::T_SMALL),
                                                                )
                                                                .truncate(),
                                                            )
                                                            .on_hover_text(name);
                                                        },
                                                    );
                                                },
                                            );
                                        }
                                    });
                            });
                        }
                    }
                }
            }
        }
    }

    /// 模式 3：工作表排序。
    fn sort_panel(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, list_h: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("排序方式", "Sort Order"));

        if let Some(order) = ui_kit::dialog_segmented_pills(
            ui,
            Some(self.sort_order),
            &[
                (SortOrder::NameAsc, pick("表名升序 A→Z", "Name A→Z")),
                (SortOrder::NameDesc, pick("表名降序 Z→A", "Name Z→A")),
                (SortOrder::TabColorGroup, pick("按标签颜色", "By Tab Color")),
                (SortOrder::Reverse, pick("反转顺序", "Reverse")),
            ],
        ) {
            self.sort_order = order;
            self.error.clear();
        }

        let ids = self.selected_ids_ordered(view.book);
        let note = if ids.len() == view.book.sheets.len() {
            pick(
                "中文按拼音序排列；整次排序合并为一步撤销。",
                "Uses Chinese pinyin collation; entire sort is 1 Undo step.",
            )
        } else {
            pick(
                "未勾选的工作表将保持原位置不动，仅在已勾选槽位间重排。",
                "Unselected sheets stay in place; only selected slots are reordered.",
            )
        };
        ui.add(
            egui::Label::new(egui::RichText::new(note).size(11.0).color(pal.text_weak)).wrap(),
        );

        let preview_h = (list_h - 46.0).clamp(96.0, 240.0);
        match sheet_manage::plan_sort(view.book, &ids, self.sort_order) {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Empty,
                    pick("无法排序", "Cannot sort"),
                    &format!("{e:#}"),
                );
            }
            Ok(plan) => {
                self.render_sort_preview(ui, &plan, preview_h);
            }
        }
    }

    fn render_sort_preview(&self, ui: &mut egui::Ui, plan: &SortPlan, height: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(
            ui,
            pick("排序后顺序预览（新位 · 原位 → 表名）", "Result Order Preview"),
        );
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("manage_sort_preview_scroll")
                .max_height(height)
                .min_scrolled_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    set_compact_list_spacing(ui);
                    for row in &plan.rows {
                        let moved = row.from_index != row.to_index;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                egui::RichText::new(format!("{:>2}.", row.to_index + 1))
                                    .size(ui_kit::T_SMALL)
                                    .color(if moved { pal.accent } else { pal.text_weak }),
                            );
                            if let Some(rgb) = row.tab_color {
                                paint_tab_color_dot(ui, rgb, 14.0_f32);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let tag = if moved {
                                        format!("#{} → #{}", row.from_index + 1, row.to_index + 1)
                                    } else {
                                        pick("不变", "Unchanged").to_owned()
                                    };
                                    ui.label(
                                        egui::RichText::new(tag)
                                            .size(11.0)
                                            .color(if moved { pal.accent } else { pal.text_weak }),
                                    );
                                    let name_w = ui.available_width().max(32.0);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(name_w, 18.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&row.name)
                                                        .size(ui_kit::T_SMALL)
                                                        .color(if moved {
                                                            pal.text
                                                        } else {
                                                            pal.text_weak
                                                        }),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(&row.name);
                                        },
                                    );
                                },
                            );
                        });
                    }
                });
        });
    }

    /// 模式 4：按工作表拆分导出为独立 `.xlsx` 文件；返回是否点击了「选择文件夹」。
    fn export_panel(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, list_h: f32) -> bool {
        let pal = crate::theme::palette();
        let mut pick_folder = false;
        ui_kit::dialog_section_title(ui, pick("按工作表拆分工作簿", "Split Workbook by Sheet"));

        ui_kit::field(ui, pick("输出目录", "Folder"), |ui| {
            if ui_kit::compact_button(ui, pick("选择…", "Choose…")).clicked() {
                pick_folder = true;
            }
            if let Some(folder) = &self.folder {
                let path = folder.display().to_string();
                let short = crate::small_dialogs::elide_middle(&path, 38);
                ui.add(egui::Label::new(short).truncate())
                    .on_hover_text(&path);
            } else {
                ui.label(
                    egui::RichText::new(pick("请选择目标文件夹", "No folder chosen"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
        });

        ui_kit::field(ui, pick("命名模板", "Filename"), |ui| {
            let tpl_w = (ui.available_width() - 168.0).clamp(96.0, 170.0);
            let _ = ui_kit::text_input_sized(
                ui,
                Some(ui.make_persistent_id("manage_export_tpl")),
                &mut self.export_template,
                "{表名}",
                egui::vec2(tpl_w, 26.0),
            );
            for (tok, label) in [
                ("{表名}", pick("表名", "Sheet")),
                ("{原簿}", pick("原簿", "Book")),
                ("{序号}", pick("序号", "No.")),
            ] {
                if ui_kit::action_chip(ui, label, false).clicked() {
                    self.export_template.push_str(tok);
                }
            }
        });

        ui_kit::field(ui, pick("内容模式", "Content"), |ui| {
            if let Some(mode) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.export_mode),
                &[
                    (
                        ExportContentMode::PreserveFormulas,
                        pick("保留本表公式与结构", "Keep Local Formulas"),
                    ),
                    (
                        ExportContentMode::ValuesOnly,
                        pick("转为纯数值快照", "Values Snapshot"),
                    ),
                ],
            ) {
                self.export_mode = mode;
            }
        });

        let hint = match self.export_mode {
            ExportContentMode::PreserveFormulas => pick(
                "保留样式、合并、列宽行高、打印与自包含图表；跨表公式、名称调用和依赖已固化数组的溢出引用会转为当前值。",
                "Keeps styles, layout, self-contained charts & formulas; freezes external formulas, named calls and references to frozen spills.",
            ),
            ExportContentMode::ValuesOnly => pick(
                "全部公式转为静态结果，单元格内嵌图片自动固化随表带走；导出的独立目录绝不覆盖已有文件。",
                "Freezes all formulas to values while preserving embedded cell images; never overwrites existing folders.",
            ),
        };
        ui.add(
            egui::Label::new(egui::RichText::new(hint).size(11.0).color(pal.text_weak)).wrap(),
        );

        export_password_notice(ui, view.book, &mut self.confirm_plaintext_export);

        let ids = self.selected_ids_ordered(view.book);
        let preview_h = (list_h - 104.0).clamp(84.0, 180.0);
        match sheet_manage::plan_export_files(
            view.book,
            &ids,
            &self.export_template,
            &self.book_title,
        ) {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Empty,
                    pick("暂无待导出文件", "No files to export"),
                    &format!("{e:#}"),
                );
            }
            Ok(entries) => {
                self.render_export_preview(ui, &entries, preview_h);
            }
        }
        pick_folder
    }

    fn render_export_preview(&self, ui: &mut egui::Ui, entries: &[ExportFileEntry], height: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("导出文件预览", "Output Files Preview"));
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("manage_export_preview_scroll")
                .max_height(height)
                .min_scrolled_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    set_compact_list_spacing(ui);
                    for e in entries {
                        let row_w = ui.available_width().max(60.0);
                        paint_before_after_pair(
                            ui,
                            row_w,
                            &e.sheet_name,
                            &e.file_name,
                            pal.text_weak,
                            pal.text,
                        );
                    }
                });
        });
    }

    /// 模式 5：生成 / 更新超链接目录。
    fn directory_panel(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, list_h: f32) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("超链接目录设置", "Hyperlink Directory Options"));

        ui_kit::field(ui, pick("目录表名", "Sheet Name"), |ui| {
            let _ = ui_kit::compact_text_input(
                ui,
                Some(ui.make_persistent_id("manage_dir_name")),
                &mut self.dir_name,
                DIRECTORY_SHEET_NAME,
            );
        });
        ui_kit::field(ui, pick("选项", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui_kit::checkbox(
                    ui,
                    &mut self.dir_replace_existing,
                    pick(
                        "清空同名工作表并重建目录",
                        "Replace the entire matching sheet with a directory",
                    ),
                );
                ui_kit::checkbox(
                    ui,
                    &mut self.dir_insert_first,
                    pick("置于第一个标签页", "Place as first tab"),
                );
            });
        });

        let ids = self.selected_ids_ordered(view.book);
        if self.overwrite.requested().is_some_and(|x| {
            !self.dir_replace_existing
                || x.typed != self.dir_name
                || x.sources != ids
                || !view.book.sheets.iter().any(|s| {
                    s.identity == x.sheet
                        && s.name == x.canonical
                        && s.cell_revision() == x.revision
                        && s.is_hidden() == x.hidden
                })
        }) {
            self.overwrite.clear();
            self.error.clear();
        }
        let (rows, replace_index) =
            sheet_manage::preview_directory_rows(view.book, &ids, &self.directory_options());
        let note = if replace_index.is_some() {
            pick(
                "替换前请核对实际表名。同名表的现有内容将全部删除。",
                "Review the final name. Replacement removes all existing data from that sheet.",
            )
        } else {
            pick(
                "新建带表头样式、自适应列宽、首行冻结与内部超链接的目录表，不改动其他工作表内容。",
                "Creates a styled directory sheet with clickable internal links and autofit widths without altering other sheets.",
            )
        };
        ui.add(
            egui::Label::new(egui::RichText::new(note).size(11.0).color(pal.text_weak)).wrap(),
        );

        let preview_h = (list_h - 76.0).clamp(88.0, 210.0);
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("manage_dir_preview_scroll")
                .max_height(preview_h)
                .min_scrolled_height(preview_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    set_compact_list_spacing(ui);
                    if rows.is_empty() {
                        ui.label(
                            egui::RichText::new(pick(
                                "请勾选要纳入目录的工作表",
                                "Select worksheets to include in the directory",
                            ))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                        );
                        return;
                    }
                    for r in &rows {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                egui::RichText::new(format!("{:>2}.", r.seq))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let vis = match r.visibility {
                                        SheetVisibility::Visible => pick("可见", "Visible"),
                                        SheetVisibility::Hidden => pick("隐藏", "Hidden"),
                                        SheetVisibility::VeryHidden => pick("深隐", "VeryHidden"),
                                    };
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{}×{} · {} · {vis}",
                                            r.used_rows, r.used_cols, r.cell_count
                                        ))
                                        .size(11.0)
                                        .color(pal.text_weak),
                                    );
                                    let name_w = ui.available_width().max(32.0);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(name_w, 18.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&r.sheet_name)
                                                        .size(ui_kit::T_SMALL)
                                                        .underline()
                                                        .color(pal.accent),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(&r.sheet_name);
                                        },
                                    );
                                },
                            );
                        });
                    }
                });
        });
    }
}

/// 列表与预览行采用紧凑密度，覆盖 `ui_kit::window` 的表单行高，让小屏下可同时看到更多条目。
fn set_compact_list_spacing(ui: &mut egui::Ui) {
    ui.spacing_mut().item_spacing.y = 3.0;
    ui.spacing_mut().interact_size.y = 20.0;
}

/// 紧凑状态徽标（复用 `ui_kit::StatusBadge`，遵循全局调色板）。
fn paint_inline_badge(
    ui: &mut egui::Ui,
    text: &str,
    bg: egui::Color32,
    fg: egui::Color32,
) {
    ui_kit::StatusBadge::new(ui, text, bg, egui::Color32::TRANSPARENT, fg, true).show(ui);
}

/// 紧凑「原名 → 新名」两栏等比截断行，确保超长工作表名/文件名始终双向可读且悬浮显示全文。
fn paint_before_after_pair(
    ui: &mut egui::Ui,
    total_w: f32,
    before: &str,
    after: &str,
    before_color: egui::Color32,
    after_color: egui::Color32,
) {
    let pal = crate::theme::palette();
    let arrow_w = 14.0_f32;
    let gap = 5.0_f32;
    let half = ((total_w - arrow_w - gap * 2.0) * 0.5).max(24.0);
    ui.allocate_ui_with_layout(
        egui::vec2(total_w, 18.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(
                egui::vec2(half, 18.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(before)
                                .size(ui_kit::T_SMALL)
                                .color(before_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(before);
                },
            );
            ui.label(
                egui::RichText::new("→")
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let right_w = ui.available_width().max(24.0);
            ui.allocate_ui_with_layout(
                egui::vec2(right_w, 18.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(after)
                                .size(ui_kit::T_SMALL)
                                .color(after_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(after);
                },
            );
        },
    );
}

/// 紧凑标签色小圆点（浅色/深色主题下自动补对比边，避免纯白/深黑标签色融入背景）。
fn paint_tab_color_dot(ui: &mut egui::Ui, rgb: [u8; 3], height: f32) {
    let pal = crate::theme::palette();
    let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(10.0, height), egui::Sense::hover());
    let fill = egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    ui.painter().circle_filled(dot_rect.center(), 4.0_f32, fill);
    if crate::theme::contrast_ratio(fill, pal.card_bg) < 1.35 {
        ui.painter().circle_stroke(
            dot_rect.center(),
            4.0_f32,
            egui::Stroke::new(1.0_f32, pal.card_border),
        );
    }
}

/// 预览行里的可选标签颜色指示（无色时显示简短文字「无」/「None」）。
fn paint_optional_color_dot(ui: &mut egui::Ui, color: Option<[u8; 3]>) {
    match color {
        Some(rgb) => paint_tab_color_dot(ui, rgb, 14.0_f32),
        None => {
            ui.label(
                egui::RichText::new(pick("无", "None"))
                    .size(11.0)
                    .color(crate::theme::palette().text_weak),
            );
        }
    }
}

/// 预设标签颜色色块按钮（使用 `ui_kit` 焦点环与可访问性名牌，自动适配浅色/深色对比边）。
fn paint_color_preset_swatch(
    ui: &mut egui::Ui,
    rgb: [u8; 3],
    active: bool,
    tip: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let border = if active {
        egui::Stroke::new(2.0_f32, pal.accent)
    } else if resp.hovered() {
        egui::Stroke::new(1.0_f32, pal.text)
    } else {
        egui::Stroke::new(1.0_f32, pal.card_border)
    };
    ui.painter().rect(
        rect,
        4.0_f32,
        pal.card_bg,
        border,
        egui::StrokeKind::Inside,
    );
    let fill = egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let inner_stroke = if crate::theme::contrast_ratio(fill, pal.card_bg) < 1.35 {
        egui::Stroke::new(1.0_f32, pal.card_border)
    } else {
        egui::Stroke::NONE
    };
    ui.painter().rect(
        rect.shrink(3.0_f32),
        2.0_f32,
        fill,
        inner_stroke,
        egui::StrokeKind::Inside,
    );
    ui_kit::focus_ring(ui, &resp, rect, 4.0_f32);
    ui_kit::a11y_name(&resp, tip, ui.is_enabled(), Some(active));
    resp.on_hover_text(tip)
}

#[cfg(test)]
#[test] // #1447
fn cleaned_directory_name_is_not_consent_to_replace_existing_sheets() {
    use sheetcore::{Cell, Sheet, Value, Workbook, formula::recalc_all_force, xlsx};
    let env = crate::test_env::TestEnv::new("m2x04-index");
    env.sc("SC_AUTO_SHARE", "0");
    for hidden in [false, true] {
        for mode in ["default", "no-replace", "fresh"] {
            let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.app.autosave = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).name = "Detail".into();
            let mut old = Sheet::new("Index_1");
            old.hidden = hidden;
            old.set(
                6,
                1,
                Cell {
                    value: Value::Number(7100.),
                    formula: None,
                },
            );
            a.wb.sheets.push(old);
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("='Index_1'!B7".into()),
                },
            );
            recalc_all_force(&mut a.wb);
            let mut p = ManagePanel::new(&a.wb, None, "Synthetic".into());
            p.tab = ManageTab::Directory;
            p.dir_name = if mode == "fresh" {
                "Contents".into()
            } else {
                "Index/1".into()
            };
            if mode == "no-replace" {
                p.dir_replace_existing = false;
            }
            let check = |w: &mut Workbook| {
                recalc_all_force(w);
                let old = w.sheets.iter().find(|s| s.name == "Index_1").unwrap();
                assert_eq!(old.value(6, 1), Value::Number(7100.));
                assert_eq!(old.hidden, hidden);
                assert_eq!(
                    w.sheets
                        .iter()
                        .find(|s| s.name == "Detail")
                        .unwrap()
                        .value(0, 0),
                    Value::Number(7100.)
                );
            };
            check(&mut a.wb);
            let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
            let ready = p.readiness(&a.split_view()).is_ok();
            let result = a.commit_manage(a.doc_uid, &mut p);
            check(&mut a.wb);
            if result.is_ok() {
                assert!(ready);
                assert_eq!(a.wb.sheets.len(), 3);
                assert_eq!(a.undo.depth(), (1, 0));
            } else {
                assert_ne!(mode, "fresh", "{result:?}");
                assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
            }
            let file = env.path(&format!("index-{mode}-{hidden}.xlsx"));
            xlsx::save_atomic(&file, &a.wb).unwrap();
            env.retain_xlsx(
                &format!("04-{}", file.file_stem().unwrap().to_str().unwrap()),
                &file,
            );
            check(&mut xlsx::load(&file).unwrap());
            if result.is_ok() {
                assert!(a.apply_undo(false));
                check(&mut a.wb);
            }
        }
    }
}

// #1447. Check that a user CAN opt in, but cannot reuse stale consent.
#[cfg(test)]
#[test]
fn directory_overwrite_confirms_the_final_sheet_and_invalidates_old_consent() {
    use sheetcore::{Cell, Sheet, Value};
    let env = crate::test_env::TestEnv::new("m2x04-approve-index");
    env.sc("SC_AUTO_SHARE", "0");
    for change in ["none", "data", "identity"] {
        let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        let sample = |n| Cell {
            value: Value::Number(n),
            formula: None,
        };
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).name = "Detail".into();
        let mut old = Sheet::new("Index_1");
        old.hidden = true;
        old.set(6, 1, sample(7100.));
        a.wb.sheets.push(old);
        let mut p = ManagePanel::new(&a.wb, None, "Synthetic".into());
        p.tab = ManageTab::Directory;
        p.dir_name = "Index/1".into();
        p.dir_replace_existing = true;
        let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
        let alert = a.commit_manage(a.doc_uid, &mut p).unwrap_err().to_string();
        assert!(alert.contains("Index_1"), "{alert}");
        assert_eq!(a.wb.sheets.len(), 2);
        assert_eq!(a.wb.sheet(1).value(6, 1), Value::Number(7100.));
        assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
        if change != "none" {
            if change == "identity" {
                let identity = a.wb.sheet(1).identity;
                let mut another = Sheet::new("Index_1");
                another.hidden = true;
                another.set(6, 1, sample(7300.));
                a.wb.sheets[1] = another;
                assert_ne!(identity, a.wb.sheet(1).identity);
            } else {
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 1).set(
                    6,
                    1,
                    sample(7300.),
                );
            }
            let alert = a.commit_manage(a.doc_uid, &mut p).unwrap_err().to_string();
            assert!(alert.contains("Index_1"), "{alert}");
            assert_eq!(a.wb.sheet(1).value(6, 1), Value::Number(7300.));
            assert_eq!(a.undo.depth(), before.0);
        }
        a.commit_manage(a.doc_uid, &mut p).unwrap();
        assert_eq!(a.wb.sheets.len(), 2);
        assert_eq!(a.wb.sheet(1).name, "Index_1");
        assert_eq!(a.wb.sheet(1).value(6, 1), Value::Empty);
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        assert!(a.wb.sheet(1).hidden);
        assert_eq!(
            a.wb.sheet(1).value(6, 1),
            Value::Number(if change == "none" { 7100. } else { 7300. })
        );
    }
}
