mod clean;
mod convert;
mod diagonal_header;
pub(crate) mod image_table;
mod lookup;
mod manage;
mod merge;
mod pair;
mod payslip;
mod pdf_import;
mod reconcile;
mod reshape;
mod snapshot;
mod split;
mod text_batch;
mod translate;

use crate::SheetApp;
use anyhow::{Result, ensure};
use clean::{CleanEvent, CleanPanel, CleanPlan};
use convert::{ConvertEvent, ConvertOutput, ConvertPanel};
use diagonal_header::{DiagonalHeaderEvent, DiagonalHeaderPanel};
use eframe::egui;
use image_table::{ImageTableEvent, ImageTableOutput, ImageTablePanel};
use lookup::{LookupEvent, LookupPanel};
use manage::{ManageEvent, ManageOutput, ManagePanel};
use merge::{MergeEvent, MergeOutput, MergePanel, OpenTabBook};
use pair::{FileRequest, OtherSource};
use payslip::{PayslipEvent, PayslipOutput, PayslipPanel, PayslipTarget};
use pdf_import::{PdfImportEvent, PdfImportOutput, PdfImportPanel, PdfImportTarget};
use reconcile::{ReconcileEvent, ReconcilePanel};
use reshape::{ReshapeEvent, ReshapeOutput, ReshapePanel, ReshapeTarget};
use sheetcore::model::{Sheet, Value};
use sheetcore::wps_data;
use split::{SplitEvent, SplitOutput, SplitPanel, SplitTarget, SplitView};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use text_batch::{TextBatchEvent, TextBatchPanel};
use translate::{TranslateCommit, TranslateEvent, TranslatePanel};

#[derive(Default)]
pub(super) struct ToolsDialog {
    document: u64,
    awaiting_ai_settings: bool,
    merge: Option<Box<MergePanel>>,
    manage: Option<Box<ManagePanel>>,
    split: Option<Box<SplitPanel>>,
    lookup: Option<Box<LookupPanel>>,
    reconcile: Option<Box<ReconcilePanel>>,
    reshape: Option<Box<ReshapePanel>>,
    payslip: Option<Box<PayslipPanel>>,
    clean: Option<Box<CleanPanel>>,
    text: Option<Box<TextBatchPanel>>,
    convert: Option<Box<ConvertPanel>>,
    diagonal: Option<Box<DiagonalHeaderPanel>>,
    image_table: Option<Box<ImageTablePanel>>,
    pdf_import: Option<Box<PdfImportPanel>>,
    translate: Option<Box<TranslatePanel>>,
}

impl ToolsDialog {
    /// True only while a data tool panel has an active, uncancelled background reader that
    /// may be waiting on a `file_password` prompt; clicking Stop immediately drops pending prompts.
    pub(crate) fn has_uncancelled_external_reader(&self) -> bool {
        self.convert
            .as_ref()
            .is_some_and(|p| p.has_uncancelled_external_reader())
            || self
                .merge
                .as_ref()
                .is_some_and(|p| p.has_uncancelled_external_reader())
            || self.lookup.as_ref().is_some_and(|p| p.pair.loading())
            || self.reconcile.as_ref().is_some_and(|p| p.pair.loading())
    }
}

impl SheetApp {
    pub(super) fn open_data_tool(&mut self, action: &str) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if matches!(action, "IdBirthday" | "IdSex" | "IdCheck") {
            let label = match action {
                "IdBirthday" => "出生日期",
                "IdSex" => "性别",
                _ => "校验结果",
            };
            let mut report = Sheet::new_blank(&format!("身份证{label}"));
            report.set(0, 0, wps_data::text_cell("来源单元格"));
            report.set(0, 1, wps_data::text_cell(label));
            let rects = self.sel_rects();
            let source = self.wb.sheet(self.sheet_idx);
            let mut entries: Vec<_> = source
                .iter()
                .filter(|(p, _)| {
                    !source.hidden_rows.contains(&p.row) && rects.iter().any(|&(r, c, rr, cc)| {
                        r <= p.row && p.row <= rr && c <= p.col && p.col <= cc
                    })
                })
                .collect();
            if entries.len() >= 1_048_576 {
                self.status = "结果超过单张工作表的行数，请缩小选区".into();
                return;
            }
            entries.sort_by_key(|(p, _)| *p);
            for (i, (p, cell)) in entries.iter().enumerate() {
                let checked = match &cell.value {
                    Value::Text(id) => wps_data::resident_id(id),
                    _ => Err(anyhow::anyhow!("身份证号须以文本保存")),
                };
                let value = match (action, checked) {
                    ("IdBirthday", Ok((day, _))) => day,
                    ("IdSex", Ok((_, sex))) => sex.into(),
                    (_, Ok(_)) => "有效".into(),
                    (_, Err(e)) => e.to_string(),
                };
                report.set(
                    i as u32 + 1,
                    0,
                    wps_data::text_cell(format!(
                        "{}!{}",
                        source.name,
                        sheetcore::model::cell_name(p.row, p.col)
                    )),
                );
                report.set(i as u32 + 1, 1, wps_data::text_cell(value));
            }
            if entries.is_empty() {
                self.status = "请先选中身份证号".into();
                return;
            }
            if let Err(e) = self.add_tool_sheets(vec![report], &format!("已生成身份证{label}"))
            {
                self.status = e.to_string();
            }
            return;
        }
        if matches!(action, "RmbText" | "MaskPhone" | "MaskCard") {
            match self.transform_chinese_cells(action) {
                Ok(n) => self.status = format!("已处理 {n} 个单元格"),
                Err(e) => self.status = e.to_string(),
            }
            return;
        }
        if action == "SheetDirectory" {
            let page = wps_data::directory(&self.wb.sheets);
            if let Err(e) = self.add_tool_sheets(vec![page], "生成目录") {
                self.status = e.to_string();
            }
            return;
        }
        let visible: Vec<_> = self
            .wb
            .sheets
            .iter()
            .filter(|s| !s.hidden)
            .map(|s| s.identity)
            .collect();
        let current = self.wb.sheets[self.sheet_idx].identity;
        let folder = self.wb.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        let merge = (action == "MergeTables").then(|| {
            let title = self.tab_title(self.workspace.active_tab);
            Box::new(MergePanel::new(title, self.wb.path.clone(), &visible))
        });
        let manage = (action == "ManageWorksheets").then(|| {
            let title = self.tab_title(self.workspace.active_tab);
            Box::new(ManagePanel::new(&self.wb, folder.clone(), title))
        });
        let split = (action == "SplitTable")
            .then(|| Box::new(SplitPanel::new(current, self.sel, folder.clone())));
        let lookup = (action == "LookupFill")
            .then(|| Box::new(LookupPanel::new(current, self.sel, &self.split_view())));
        let reconcile = (action == "ReconcileTables")
            .then(|| Box::new(ReconcilePanel::new(current, self.sel, &self.split_view())));
        let reshape = (action == "TableReshape")
            .then(|| Box::new(ReshapePanel::new(current, self.sel)));
        let payslip = (action == "Payslip")
            .then(|| Box::new(PayslipPanel::new(current, self.sel, folder.clone())));
        let convert = (action == "BatchConvert")
            .then(|| Box::new(ConvertPanel::new(folder.clone())));
        let diagonal = (action == "DiagonalHeader")
            .then(|| Box::new(DiagonalHeaderPanel::new(&self.split_view(), self.sheet_idx, self.sel)));
        let image_table = (action == "ImageToTable")
            .then(|| Box::new(ImageTablePanel::new(folder.clone())));
        let pdf_import = (action == "PdfImport")
            .then(|| Box::new(PdfImportPanel::new(folder)));
        let translate = (action == "TranslateCells")
            .then(|| Box::new(TranslatePanel::new(current, self.ai.cfg.clone())));
        self.dialogs.data.wps_data_dialog = Some(ToolsDialog {
            document: self.doc_uid,
            awaiting_ai_settings: false,
            merge,
            manage,
            split,
            lookup,
            reconcile,
            reshape,
            payslip,
            clean: (action == "RowColClean").then(|| Box::new(CleanPanel::new(self.sel))),
            text: (action == "TextBatch").then(Box::default),
            convert,
            diagonal,
            image_table,
            pdf_import,
            translate,
        });
    }

    #[allow(dead_code)]
    pub(super) fn open_image_to_table_with_bytes(&mut self, bytes: Vec<u8>, label: String) {
        if !self.finish_pending_edit() {
            return;
        }
        let folder = self.wb.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        self.dialogs.data.wps_data_dialog = Some(ToolsDialog {
            document: self.doc_uid,
            image_table: Some(Box::new(ImageTablePanel::with_image(bytes, label, folder))),
            ..Default::default()
        });
    }

    fn transform_chinese_cells(&mut self, action: &str) -> Result<usize> {
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        let sheet = self.wb.sheet(self.sheet_idx);
        let selection = self.selection_index();
        let pending = crate::recalc_sched::calculation_readiness(&self.wb, &self.doc.calc, &self.tasks)
            .blocking_reason();
        if let Some(reason) = pending {
            // A fixed array can cache numbers without a per-cell formula. Displayed
            // precision can also change numeric inputs during calculation.
            ensure!(
                !self.wb.precision_as_displayed
                    && !sheet.arrays.iter().any(|&(_, (r, c, rr, cc))| {
                        selection.overlaps_rect(r, c, rr, cc)
                    }),
                "{reason}"
            );
        }
        let mut writes = Vec::new();
        for (p, cell) in sheet.iter() {
            if sheet.hidden_rows.contains(&p.row) || !selection.contains_cell(p.row, p.col) {
                continue;
            }
            if let Some(reason) = pending {
                // Unrelated formula work need not block literal inputs. One formula or
                // spill result in the request must stop the entire batch before commit.
                ensure!(sheet.input_state(p.row, p.col).is_literal(), "{reason}");
            }
            let raw = sheetcore::style::format_value(&cell.value, "");
            let result = match action {
                "RmbText" => match cell.value {
                    Value::Number(n) => Some(sheetcore::dbnum::try_format_rmb_upper(n)
                        .ok_or_else(|| anyhow::anyhow!(crate::i18n::pick(
                            "选区内有金额超出人民币大写转换范围，未转换任何单元格",
                            "An amount is out of range. No cells were converted."
                        )))?),
                    _ => None,
                },
                "MaskPhone" => wps_data::mask(&raw, true),
                "MaskCard" => {
                    if matches!(cell.value, Value::Text(_)) {
                        wps_data::mask(&raw, false)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(result) = result {
                writes.push(CellWrite::cell(p.row, p.col, wps_data::text_cell(result)));
            }
        }
        let keys: Vec<_> = writes.iter().map(|w| (w.row, w.col)).collect();
        ensure!(
            !keys.is_empty(),
            "选区内没有符合条件的值；银行卡号须以文本保存以保留完整精度"
        );
        ensure!(
            self.write_preflight(&keys, "中文数据处理"),
            "{}",
            self.status
        );
        let count = writes.len();
        self.execute_cell_batch_tx_opts(
            CellBatchIntent {
                sheet: self.sheet_idx,
                writes,
            },
            Some("中文数据处理".into()),
            (self.sheet_idx, self.sel.0, self.sel.1),
            false,
            true,
        )
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        Ok(count)
    }

    fn add_tool_sheets(&mut self, sheets: Vec<Sheet>, label: &str) -> Result<()> {
        ensure!(self.can_change_sheets(), "{}", self.status);
        let mut taken: HashSet<_> = self
            .wb
            .sheets
            .iter()
            .map(|s| s.name.to_lowercase())
            .collect();
        if self.net.is_some() {
            let mut next_idx = self.wb.sheets.len();
            let mut ops = Vec::with_capacity(sheets.len());
            for mut sheet in sheets {
                sheet.name = wps_data::unique_sheet_name(&sheet.name, &mut taken);
                ops.push(sheetcore::tx::SheetTabOp::Insert {
                    index: next_idx,
                    sheet: Box::new(sheetcore::tx::PortableNewSheet::capture(&self.wb, &sheet)),
                });
                next_idx += 1;
            }
            if !ops.is_empty() {
                self.submit_room_sheet_tab_ops(ops, Some(label))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            return Ok(());
        }
        if sheets.len() > 1 {
            let mut next_idx = self.wb.sheets.len();
            let mut ops = Vec::with_capacity(sheets.len());
            for mut sheet in sheets {
                sheet.name = wps_data::unique_sheet_name(&sheet.name, &mut taken);
                ops.push(sheetcore::tx::SheetTabOp::Insert {
                    index: next_idx,
                    sheet: Box::new(sheetcore::tx::PortableNewSheet::capture(&self.wb, &sheet)),
                });
                next_idx += 1;
            }
            let patch = sheetcore::tx::SheetTabPatch::prepare_ops(&self.wb, ops)
                .ok_or_else(|| anyhow::anyhow!("工作表批量插入无效或名称冲突"))?;
            self.execute_local_tx(
                sheetcore::tx::TxIntent::from_local_sheet_tab_patch(Arc::new(patch)),
                Some(label.into()),
                (self.sheet_idx, self.sel.0, self.sel.1),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            self.status = label.into();
            return Ok(());
        }
        for mut sheet in sheets {
            sheet.name = wps_data::unique_sheet_name(&sheet.name, &mut taken);
            let last = self.wb.sheets.len();
            self.execute_local_tx(
                sheetcore::tx::TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::Insert {
                    index: last,
                    sheet: Box::new(sheet),
                }),
                Some(label.into()),
                (self.sheet_idx, self.sel.0, self.sel.1),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        self.status = label.into();
        Ok(())
    }

    fn collect_open_tab_books(&self) -> Vec<OpenTabBook> {
        self.workspace
            .tabs
            .iter()
            .filter_map(|tab| match tab {
                crate::TabSlot::Parked(doc) if !doc.core.tasks.awaiting_open_workbook() => {
                    let path = doc.core.wb.path.as_ref()?.clone();
                    let recalc = !doc.core.wb.calc_manual
                        && (doc.core.wb.calc_pending
                            || doc.core.tasks.has_pending_calculation(false));
                    Some(OpenTabBook {
                        path,
                        book: Box::new(doc.core.wb.clone()),
                        recalc,
                    })
                }
                _ => None,
            })
            .collect()
    }

    fn show_merge_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.merge.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            MergeEvent::None => {}
            MergeEvent::Close => return,
            MergeEvent::PickFiles => {
                let mut dialog = crate::native_dialog::FileDialog::new().add_filter(
                    crate::i18n::pick("电子表格", "Spreadsheets"),
                    sheetcore::other_book::EXTENSIONS,
                );
                if let Some(folder) = &panel.folder {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(paths) = dialog.pick_files() {
                    let sources = paths.into_iter().map(|p| self.other_source(p)).collect();
                    panel.add_sources(sources, self.data_tool_asker());
                    ctx.request_repaint();
                }
            }
            MergeEvent::PickFolder => {
                let mut dialog = crate::native_dialog::FileDialog::new();
                if let Some(folder) = &panel.folder {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(folder) = dialog.pick_folder() {
                    let open = self.collect_open_tab_books();
                    panel.add_folder(folder, open, self.wb.path.clone(), self.data_tool_asker());
                    ctx.request_repaint();
                }
            }
            MergeEvent::ReloadFile(path) => {
                let src = self.other_source(path.clone());
                panel.reload_source(path, src, self.data_tool_asker());
                ctx.request_repaint();
            }
            MergeEvent::Start => {
                panel.error = self.start_merge(panel).err().unwrap_or_default();
                ctx.request_repaint();
            }
            MergeEvent::Commit(output) => match self.commit_merge(d.document, output) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn start_merge(&mut self, panel: &mut MergePanel) -> Result<(), String> {
        if !self.finish_pending_edit()
            || (panel.options.target == sheetcore::merge_tables::MergeTarget::CurrentWorkbook
                && !self.can_change_sheets())
        {
            panel.clear_snapshot();
            return Err(self.status.clone());
        }
        let title = self.tab_title(self.workspace.active_tab);
        let view = self.split_view();
        panel.review_snapshot((self.doc_uid, self.doc_gen), &view, &title)?;
        panel.start(&view, &title)
    }

    /// Atomically settle styles/names and commit generated tool sheets via `AppendMany`,
    /// preparing sheets for collaboration if in a live room and rolling back newly interned
    /// styles and cell-image assets on failure OR queued async room submission (`entry_id == 0`).
    fn commit_settled_tool_sheets(
        &mut self,
        sheets: Vec<Sheet>,
        styles: &sheetcore::style::StyleTable,
        images: sheetcore::cell_images::Assets,
        label: &str,
        fail_prefix: &str,
        summary: String,
    ) -> Result<()> {
        self.commit_settled_tool_sheets_with_level(
            sheets,
            styles,
            images,
            label,
            fail_prefix,
            summary,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_settled_tool_sheets_with_level(
        &mut self,
        sheets: Vec<Sheet>,
        styles: &sheetcore::style::StyleTable,
        images: sheetcore::cell_images::Assets,
        label: &str,
        fail_prefix: &str,
        summary: String,
        status_level: Option<crate::app_state::StatusLevel>,
    ) -> Result<()> {
        ensure!(self.can_change_sheets(), "{}", self.status);
        let sheets = if self.net.is_some() {
            ensure!(sheets.iter().all(|s| s.rich_vm.is_empty()),
                "协作新增工作表暂不能携带原生富值，请改为新工作簿或独立文件");
            sheetcore::room_tx::prepare_sheets_for_room(sheets)?
        } else {
            sheets
        };
        let prev_styles = self.wb.styles.clone();
        let prev_catalog = self.wb.cell_image_catalog.clone();
        let prev_retired = self.wb.retired_cell_images.clone();
        let mut settled = sheetcore::sheet_split::settle_sheets(
            sheets,
            styles,
            &self.wb.sheets,
            &mut self.wb.styles,
        );
        let needed_ids: std::collections::HashSet<String> = images.keys().cloned().collect();
        let (img_remap, added_images) =
            sheetcore::cell_images::import_cell_images_into_collections(
                &mut self.wb.cell_images,
                &mut self.wb.cell_image_catalog,
                &mut self.wb.retired_cell_images,
                &images,
                &needed_ids,
            );
        if !img_remap.is_empty() {
            for sh in &mut settled {
                sheetcore::cell_images::rewrite_sheet_image_ids(sh, &img_remap);
            }
        }
        let outcome = self.execute_local_tx(
            sheetcore::tx::TxIntent::from_sheet_tab(
                sheetcore::tx::SheetTabIntent::AppendMany { sheets: settled },
            ),
            Some(label.into()),
            (self.sheet_idx, self.sel.0, self.sel.1),
        );
        match outcome {
            Ok((entry_id, _)) => {
                // Async room submission (or no-op) returns `entry_id == 0`; rollback speculative
                // local style/image pool additions because `PortableNewSheet` carries its own
                // palette/assets by value and re-interns them upon host confirmation.
                if entry_id == 0 {
                    self.wb.styles = prev_styles;
                    self.wb.cell_image_catalog = prev_catalog;
                    self.wb.retired_cell_images = prev_retired;
                    for id in added_images {
                        self.wb.cell_images.remove(&id);
                    }
                } else if self.net.is_none() {
                    match status_level {
                        Some(level) => self.set_status_with_level(level, summary),
                        None => self.status = summary,
                    }
                }
                Ok(())
            }
            Err(e) => {
                self.wb.styles = prev_styles;
                self.wb.cell_image_catalog = prev_catalog;
                self.wb.retired_cell_images = prev_retired;
                for id in added_images {
                    self.wb.cell_images.remove(&id);
                }
                Err(match e {
                    sheetcore::tx::TxError::WriteBlocked
                    | sheetcore::tx::TxError::CollabRejected => anyhow::anyhow!("{}", self.status),
                    other => anyhow::anyhow!("{fail_prefix}：{other:?}"),
                })
            }
        }
    }

    fn commit_merge(&mut self, doc_uid: u64, output: MergeOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        match output {
            MergeOutput::Workbook { book, summary } => {
                crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
                    self, *book,
                );
                self.status = summary;
                Ok(())
            }
            MergeOutput::Sheets {
                sheets,
                styles,
                images,
                summary,
            } => self.commit_settled_tool_sheets(
                sheets,
                &styles,
                images,
                "合并多表",
                "未能加入合并结果表",
                summary,
            ),
        }
    }

    fn show_manage_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.manage.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            ManageEvent::None => {}
            ManageEvent::Close => return,
            ManageEvent::PickFolder => {
                let mut dialog = crate::native_dialog::FileDialog::new();
                if let Some(folder) = &panel.folder {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(folder) = dialog.pick_folder() {
                    panel.folder = Some(folder);
                }
            }
            ManageEvent::OpenFolder(folder) => {
                if let Err(e) = crate::backup_center::open_folder_in_explorer(&folder) {
                    panel.error = e;
                }
            }
            ManageEvent::Commit => match self.commit_manage(d.document, panel) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
            ManageEvent::StartExport => {
                panel.error = self.start_manage_export(panel).err().unwrap_or_default();
                ctx.request_repaint();
            }
            ManageEvent::ExportFinished { count, folder } => {
                self.status = format!("已导出 {count} 个工作簿到 {}", folder.display());
            }
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn start_manage_export(&mut self, panel: &mut ManagePanel) -> Result<(), String> {
        if !self.finish_pending_edit() {
            return Err(self.status.clone());
        }
        panel.start_export(&self.split_view())
    }

    fn commit_manage(&mut self, doc_uid: u64, panel: &mut ManagePanel) -> Result<()> {
        use sheetcore::tx::{SheetTabIntent, SheetTabPatch, TxError, TxIntent};
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        let output = panel
            .build_commit(&self.split_view())
            .map_err(|e| anyhow::anyhow!(e))?;
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        match output {
            ManageOutput::SheetOps {
                ops,
                label,
                status_msg,
            } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                if self.net.is_some() {
                    self.submit_room_sheet_tab_ops(ops, Some(&label))
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    return Ok(());
                }
                let patch = SheetTabPatch::prepare_ops(&self.wb, ops)
                    .ok_or_else(|| anyhow::anyhow!("工作表批量操作无效或存在名称冲突"))?;
                self.execute_local_tx(
                    TxIntent::from_local_sheet_tab_patch(Arc::new(patch)),
                    Some(label),
                    focus,
                )
                .map_err(|e| match e {
                    TxError::WriteBlocked | TxError::CollabRejected => {
                        anyhow::anyhow!("{}", self.status)
                    }
                    other => anyhow::anyhow!("{}", other.message()),
                })?;
                self.status = status_msg;
                Ok(())
            }
            ManageOutput::Duplicate {
                sources,
                label,
                status_msg,
            } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                self.execute_local_tx(
                    TxIntent::from_sheet_tab(SheetTabIntent::DuplicateMany { items: sources }),
                    Some(label),
                    focus,
                )
                .map_err(|e| match e {
                    TxError::WriteBlocked | TxError::CollabRejected => {
                        anyhow::anyhow!("{}", self.status)
                    }
                    other => anyhow::anyhow!("{}", other.message()),
                })?;
                if self.net.is_none() {
                    self.status = status_msg;
                }
                Ok(())
            }
            ManageOutput::Delete {
                indices,
                label,
                status_msg,
            } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                if self.net.is_some() {
                    let ops = sheetcore::sheet_manage::delete_ops_descending(&self.wb, &indices)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    self.submit_room_sheet_tab_ops(ops, Some(&label))
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    return Ok(());
                }
                self.execute_local_tx(
                    TxIntent::from_sheet_tab(SheetTabIntent::DeleteMany { indices }),
                    Some(label),
                    focus,
                )
                .map_err(|e| match e {
                    TxError::WriteBlocked | TxError::CollabRejected => {
                        anyhow::anyhow!("{}", self.status)
                    }
                    other => anyhow::anyhow!("{}", other.message()),
                })?;
                self.status = status_msg;
                Ok(())
            }
            ManageOutput::TabColor {
                updates,
                label,
                status_msg,
            } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                self.commit_batch_tab_colors(&updates, label)
                    .map_err(|e| anyhow::anyhow!(e))?;
                self.status = status_msg;
                Ok(())
            }
            ManageOutput::Directory {
                mut sheet,
                styles,
                replace_index,
                insert_first,
                label,
                status_msg,
            } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                if let Some(idx) = replace_index {
                    panel
                        .approve_replacement(&self.wb, self.doc_uid, self.doc_gen, idx)
                        .map_err(|message| anyhow::anyhow!(message))?;
                }
                if replace_index.is_none() && self.net.is_some() {
                    let mut validated = sheetcore::room_tx::prepare_sheets_for_room(vec![sheet])?;
                    sheet = validated
                        .pop()
                        .ok_or_else(|| anyhow::anyhow!("未能生成目录工作表"))?;
                }
                let prev_styles = self.wb.styles.clone();
                self.wb.remap_sheet_styles_from(&mut sheet, &styles);
                let intent = if let Some(idx) = replace_index {
                    SheetTabIntent::Replace {
                        index: idx,
                        sheet: Box::new(sheet),
                    }
                } else {
                    let mut taken: HashSet<_> = self
                        .wb
                        .sheets
                        .iter()
                        .map(|s| s.name.to_lowercase())
                        .collect();
                    sheet.name = wps_data::unique_sheet_name(&sheet.name, &mut taken);
                    if insert_first {
                        SheetTabIntent::Insert {
                            index: 0,
                            sheet: Box::new(sheet),
                        }
                    } else {
                        SheetTabIntent::AppendMany { sheets: vec![sheet] }
                    }
                };
                let prev_status = self.status.clone();
                match self.execute_local_tx(TxIntent::from_sheet_tab(intent), Some(label), focus) {
                    Ok((entry_id, _)) => {
                        if entry_id == 0 {
                            self.wb.styles = prev_styles;
                        } else if self.net.is_none() {
                            self.status = status_msg;
                        }
                        Ok(())
                    }
                    Err(e) => {
                        self.wb.styles = prev_styles;
                        Err(match e {
                            TxError::WriteBlocked | TxError::CollabRejected => {
                                if self.status.trim().is_empty() || self.status == prev_status {
                                    anyhow::anyhow!("{}", e.message())
                                } else {
                                    anyhow::anyhow!("{}", self.status)
                                }
                            }
                            other => anyhow::anyhow!("{}", other.message()),
                        })
                    }
                }
            }
        }
    }

    fn split_view(&self) -> SplitView<'_> {
        SplitView {
            book: &self.wb,
            recalc: !self.wb.calc_manual
                && (self.wb.calc_pending || self.tasks.has_pending_calculation(false)),
            room: self.net.is_some(),
        }
    }

    fn show_split_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.split.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            SplitEvent::None => {}
            SplitEvent::Close => return,
            SplitEvent::PickFolder => {
                let mut dialog = crate::native_dialog::FileDialog::new();
                if let Some(folder) = &panel.folder {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(folder) = dialog.pick_folder() {
                    panel.folder = Some(folder);
                }
            }
            SplitEvent::OpenFolder(folder) => {
                if let Err(e) = crate::backup_center::open_folder_in_explorer(&folder) {
                    panel.error = e;
                }
            }
            SplitEvent::Start => {
                panel.error = self.start_split(panel).err().unwrap_or_default();
                ctx.request_repaint();
            }
            SplitEvent::Commit(output) => match self.commit_split(d.document, output) {
                Ok(()) if panel.stays_open() => {}
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn start_split(&mut self, panel: &mut SplitPanel) -> Result<(), String> {
        if !self.finish_pending_edit()
            || (panel.target == SplitTarget::Sheets && !self.can_change_sheets())
        {
            panel.clear_snapshot();
            return Err(self.status.clone());
        }
        let view = self.split_view();
        panel.review_snapshot((self.doc_uid, self.doc_gen), &view)?;
        panel.start(&view)
    }

    /// 后台结果落到当前工作簿。整批新表是一笔事务，一次撤销全部移除。
    fn commit_split(&mut self, doc_uid: u64, output: SplitOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        match output {
            SplitOutput::Files { count, folder } => {
                self.status = format!("已导出 {count} 个文件到 {}", folder.display());
            }
            SplitOutput::Workbook { book, rows } => {
                let count = book.sheets.len();
                crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
                    self, *book,
                );
                self.status = format!("已在新工作簿中拆成 {count} 张表，共 {rows} 行");
            }
            SplitOutput::Sheets { sheets, styles, images, rows } => {
                let count = sheets.len();
                return self.commit_settled_tool_sheets(
                    sheets,
                    &styles,
                    images,
                    "拆分工作表",
                    "未能加入结果表",
                    format!("已拆成 {count} 张表，共 {rows} 行"),
                );
            }
        }
        Ok(())
    }

    fn data_tool_asker(&self) -> crate::file_password::Asker {
        self.dialogs.security.file_passwords.asker(
            self.doc_uid,
            crate::file_password::Reader::DataTool,
            self.caches.ui_ctx.clone(),
        )
    }

    /// 让用户选另一个文件。取消选择时返回 `None`。
    fn other_file(&self, request: FileRequest) -> Option<Result<OtherSource, String>> {
        let path = match request {
            FileRequest::Reload(path) => path,
            FileRequest::Pick => {
                let mut dialog = crate::native_dialog::FileDialog::new().add_filter(
                    crate::i18n::pick("电子表格", "Spreadsheets"),
                    sheetcore::other_book::EXTENSIONS,
                );
                if let Some(folder) = self.wb.path.as_deref().and_then(Path::parent) {
                    dialog = dialog.set_directory(folder);
                }
                dialog.pick_file()?
            }
        };
        Some(self.other_source(path))
    }

    /// 已经在别的标签里打开的文件直接用打开着的内容，没保存的改动也算数。
    fn other_source(&self, path: PathBuf) -> Result<OtherSource, String> {
        let same = |p: &PathBuf| crate::recent::same_spelling(p, &path);
        if self.wb.path.as_ref().is_some_and(same) {
            return Err(crate::i18n::pick(
                "这就是当前文件，直接在上面选工作表就行",
                "This is the current file. Pick its sheet above",
            )
            .to_owned());
        }
        let open = self.workspace.tabs.iter().find_map(|tab| match tab {
            crate::TabSlot::Parked(doc) if doc.core.wb.path.as_ref().is_some_and(same) => {
                Some(&doc.core)
            }
            _ => None,
        });
        Ok(match open {
            Some(doc) if !doc.tasks.awaiting_open_workbook() => {
                let recalc = !doc.wb.calc_manual
                    && (doc.wb.calc_pending || doc.tasks.has_pending_calculation(false));
                OtherSource::Open { path, book: Box::new(doc.wb.clone()), recalc }
            }
            _ => OtherSource::Disk(path),
        })
    }

    fn show_lookup_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.lookup.as_mut() else { return };
        let active = self.wb.sheet(self.sheet_idx).identity;
        match panel.show(ctx, &self.split_view(), active) {
            LookupEvent::None => {}
            LookupEvent::Close => return,
            LookupEvent::File(request) => {
                if let Some(source) = self.other_file(request) {
                    panel.pair.load(source, self.data_tool_asker());
                    ctx.request_repaint();
                }
            }
            LookupEvent::Commit => match self.commit_lookup(d.document, panel) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    /// 内容、数字格式和新列的宽度是一笔事务，一次撤销全部还原。
    fn commit_lookup(&mut self, doc_uid: u64, panel: &LookupPanel) -> Result<()> {
        use crate::tx_exec::{AccessRequirements, ValuesBatchOutcome};
        use sheetcore::tx::{PasteCellWrite, PasteRichWrite, PasteStyleWrite, SheetPasteIntent, TxError};
        const LABEL: &str = "查找录入";
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        let si = self.sheet_idx;
        let sheet = self.wb.sheet(si);
        // 刚提交的编辑可能改了数据，按最新状态确认预览仍然有效。
        let plan = panel
            .ready(&self.split_view(), sheet.identity)
            .map_err(|reason| anyhow::anyhow!(reason))?;
        let mut styles = self.wb.styles.clone();
        let mut ids = std::collections::HashMap::new();
        let mut intent = SheetPasteIntent::new(si);
        let mut req = AccessRequirements::for_sheet(si);
        intent.writes.reserve(plan.writes.len());
        let mut rich = false;
        for w in &plan.writes {
            let style = match w.style {
                Some(pair) => Some(match ids.get(&pair) {
                    Some(&id) => id,
                    None => {
                        let id = sheetcore::lookup_fill::merged_style(
                            &mut styles,
                            pair.0,
                            &plan.styles,
                            pair.1,
                        )?;
                        ids.insert(pair, id);
                        id
                    }
                }),
                None => None,
            };
            let old_rich = w.value.is_some() && sheet.rich.contains_key(&(w.row, w.col));
            rich |= old_rich;
            if w.value.is_some() {
                req.content_cells.push((w.row, w.col));
            }
            if style.is_some() {
                req.format_cell_coords.push((w.row, w.col));
            }
            intent.writes.push(PasteCellWrite {
                row: w.row,
                col: w.col,
                cell: w.value.clone().map(|value| sheetcore::model::Cell { value, formula: None }),
                dynamic: None,
                style: style.map(PasteStyleWrite::Id),
                rich: if old_rich { PasteRichWrite::Clear } else { PasteRichWrite::Preserve },
            });
        }
        intent.col_widths = plan
            .new_columns
            .iter()
            .copied()
            .filter(|&(col, width)| (sheet.cols.size(col) - width).abs() > 0.01)
            .collect();
        // 协作时带列宽的提交要整包校验，格数有上限。超出时只填内容，走分批发送。
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let skip_widths = in_room
            && !intent.col_widths.is_empty()
            && intent.writes.len() > sheetcore::cell_shift_patch::MAX_CONDITIONAL_PASTE_ENTRIES;
        if skip_widths {
            intent.col_widths.clear();
        }
        req.format_cells = rich;
        req.format_cols = !intent.col_widths.is_empty();
        let focus = plan.writes.first().map_or(self.sel, |w| (w.row, w.col));
        let previous = std::mem::replace(&mut self.wb.styles, styles);
        let result = self.execute_sheet_paste_edit(intent, &req, LABEL, (si, focus.0, focus.1));
        // 没有落到本机工作簿时，不留下没人用的样式。
        if !matches!(result, Ok(ValuesBatchOutcome::Committed(_))) {
            self.wb.styles = previous;
        }
        match result {
            Ok(ValuesBatchOutcome::Committed(_)) => {
                self.status = lookup::done_message(&plan, skip_widths);
                Ok(())
            }
            Ok(ValuesBatchOutcome::QueuedInRoom | ValuesBatchOutcome::NoOp) => Ok(()),
            Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                Err(anyhow::anyhow!("{}", self.status))
            }
            Err(e) => Err(anyhow::anyhow!("{}", e.message())),
        }
    }

    fn show_reconcile_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.reconcile.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            ReconcileEvent::None => {}
            ReconcileEvent::Close => return,
            ReconcileEvent::File(request) => {
                if let Some(source) = self.other_file(request) {
                    panel.pair.load(source, self.data_tool_asker());
                    ctx.request_repaint();
                }
            }
            ReconcileEvent::Commit => match self.commit_reconcile(d.document, panel) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    /// 两张原表的标色是一笔事务，结果表是另一笔。先确认能标色再动手，任何一步被拒都不会只做一半。
    fn commit_reconcile(&mut self, doc_uid: u64, panel: &ReconcilePanel) -> Result<()> {
        use sheetcore::tx::{CellBatchIntent, CellWrite, SheetTabIntent, TxError, TxIntent};
        const LABEL: &str = "两表核对标色";
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        // 刚提交的编辑可能改了数据，按最新状态确认预览仍然有效。
        let work = panel.ready(&self.split_view()).map_err(|reason| anyhow::anyhow!(reason))?;
        let plan = &work.plan;
        ensure!(!work.report || self.can_change_sheets(), "{}", self.status);
        let mut styles = self.wb.styles.clone();
        let mut ids = std::collections::HashMap::new();
        let mut batches = Vec::new();
        // 另一个文件的那一侧没有要标色的格子，也没有对应的工作表。
        let sides = plan.marks.iter().enumerate().filter(|(_, m)| work.mark && !m.is_empty());
        for (side, marks) in sides {
            let mut writes = Vec::with_capacity(marks.len());
            for m in marks {
                let id = match ids.get(&(m.base, m.issue)) {
                    Some(&id) => id,
                    None => {
                        let id = sheetcore::reconcile::mark_style(&mut styles, m.base, m.issue)?;
                        ids.insert((m.base, m.issue), id);
                        id
                    }
                };
                writes.push(CellWrite::style(m.row, m.col, id));
            }
            batches.push(CellBatchIntent::new(work.sheets[side], writes));
        }
        let mark_styles = styles.clone();
        // 后台核对期间可能有人加了样式或同名表，按当前状态换算。
        let sheets = if work.report {
            let settled = sheetcore::sheet_split::settle_sheets(
                plan.reports.clone(),
                &plan.styles,
                &self.wb.sheets,
                &mut styles,
            );
            if self.net.is_some() && !settled.is_empty() {
                sheetcore::room_tx::prepare_sheets_for_room(settled)?
            } else {
                settled
            }
        } else {
            Vec::new()
        };
        let previous = std::mem::replace(&mut self.wb.styles, styles);
        let explain = |app: &Self, e: TxError| match e {
            TxError::WriteBlocked | TxError::CollabRejected => anyhow::anyhow!("{}", app.status),
            e => anyhow::anyhow!("{}", e.message()),
        };
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let prepared = match self.prepare_sheet_batches(batches, LABEL) {
            Ok(prepared) => prepared,
            Err(e) => {
                self.wb.styles = previous;
                return Err(explain(self, e));
            }
        };
        let done = reconcile::done_message(&work);
        let append = |app: &mut Self| -> Result<u64> {
            if sheets.is_empty() {
                return Ok(0);
            }
            let intent = TxIntent::from_sheet_tab(SheetTabIntent::AppendMany { sheets });
            app.execute_local_tx(intent, Some("两表核对结果".into()), focus)
                .map(|(entry_id, _)| entry_id)
                .map_err(|e| explain(app, e))
        };
        if self.net.is_some() {
            // 房间里加表要等主持人核对，期间再有编辑就会作废，所以先发标色。
            if let Some(prepared) = prepared {
                if let Err(e) = self.commit_sheet_batches(prepared, LABEL, focus) {
                    self.wb.styles = previous;
                    return Err(explain(self, e));
                }
                self.status = done;
            }
            match append(self) {
                Ok(entry_id) => {
                    // 排队的结果表自带样式，主持人确认后才登记，这里只留标色用到的。
                    if entry_id == 0 {
                        self.wb.styles = mark_styles;
                    }
                }
                Err(e) => {
                    self.wb.styles = mark_styles;
                    if !work.mark {
                        return Err(e);
                    }
                    self.status = format!("已在原表标色，结果表没有加上：{e}");
                }
            }
            return Ok(());
        }
        if let Err(e) = append(self) {
            self.wb.styles = previous;
            return Err(e);
        }
        if let Some(prepared) = prepared {
            let outcome = self
                .commit_sheet_batches(prepared, LABEL, focus)
                .map_err(|e| explain(self, e))?;
            if outcome.entry_id != 0 {
                self.wb.acknowledge_local_marks(&plan, work.sheets);
            }
        }
        self.status = done;
        Ok(())
    }

    fn show_reshape_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.reshape.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            ReshapeEvent::None => {}
            ReshapeEvent::Close => return,
            ReshapeEvent::Start => {
                panel.error = self.start_reshape(panel).err().unwrap_or_default();
                ctx.request_repaint();
            }
            ReshapeEvent::Commit(output) => match self.commit_reshape(d.document, output) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn start_reshape(&mut self, panel: &mut ReshapePanel) -> Result<(), String> {
        if !self.finish_pending_edit()
            || (panel.target == ReshapeTarget::Sheet && !self.can_change_sheets())
        {
            return Err(self.status.clone());
        }
        panel.start(&self.split_view())
    }

    fn commit_reshape(&mut self, doc_uid: u64, output: ReshapeOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        match output {
            ReshapeOutput::Workbook { book, summary } => {
                crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
                    self, *book,
                );
                self.status = summary;
            }
            ReshapeOutput::Sheets {
                sheets,
                styles,
                images,
                summary,
            } => {
                return self.commit_settled_tool_sheets(
                    sheets,
                    &styles,
                    images,
                    "二维/一维表互转",
                    "未能加入结果表",
                    summary,
                );
            }
        }
        Ok(())
    }

    fn show_payslip_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.payslip.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            PayslipEvent::None => {}
            PayslipEvent::Close => return,
            PayslipEvent::PickFolder => {
                let mut dialog = crate::native_dialog::FileDialog::new();
                if let Some(folder) = &panel.folder {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(folder) = dialog.pick_folder() {
                    panel.folder = Some(folder);
                }
            }
            PayslipEvent::OpenFolder(folder) => {
                if let Err(e) = crate::backup_center::open_folder_in_explorer(&folder) {
                    panel.error = e;
                }
            }
            PayslipEvent::Start => {
                panel.error = self.start_payslip(panel).err().unwrap_or_default();
                ctx.request_repaint();
            }
            PayslipEvent::Commit(output) => match self.commit_payslip(d.document, output) {
                Ok(()) if panel.stays_open() => {}
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn start_payslip(&mut self, panel: &mut PayslipPanel) -> Result<(), String> {
        if !self.finish_pending_edit()
            || (panel.target == PayslipTarget::ThisWorkbook && !self.can_change_sheets())
        {
            panel.clear_snapshot();
            return Err(self.status.clone());
        }
        let view = self.split_view();
        panel.review_snapshot((self.doc_uid, self.doc_gen), &view)?;
        panel.start(&view)
    }

    fn commit_payslip(&mut self, doc_uid: u64, output: PayslipOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        match output {
            PayslipOutput::Files { count, folder } => {
                self.status = format!("已导出 {count} 份工资条到 {}", folder.display());
            }
            PayslipOutput::Workbook { book, records } => {
                crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
                    self, *book,
                );
                self.status = format!("已在新工作簿中生成 {records} 条工资条");
            }
            PayslipOutput::Sheets {
                sheets,
                styles,
                images,
                records,
            } => {
                return self.commit_settled_tool_sheets(
                    sheets,
                    &styles,
                    images,
                    "生成工资条",
                    "未能加入工资条工作表",
                    format!("已生成 {records} 条工资条"),
                );
            }
        }
        Ok(())
    }

    fn show_clean_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.clean.as_mut() else { return };
        match panel.show(ctx, &self.split_view(), self.sheet_idx, self.sel, &self.sel_rects()) {
            CleanEvent::None => {}
            CleanEvent::Close => return,
            CleanEvent::Commit => match self.commit_clean(d.document, panel) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn commit_clean(&mut self, doc_uid: u64, panel: &mut CleanPanel) -> Result<()> {
        use crate::structural_ops::StructuralOpsHost;
        use crate::tx_exec::{AccessRequirements, ValuesBatchOutcome};
        use sheetcore::protection::ProtOp;
        use sheetcore::structural::Structural;
        use sheetcore::tx::{
            CellBatchIntent, PasteCellWrite, PasteRichWrite, PasteStyleWrite, SheetPasteIntent,
            TxError, TxIntent, WorkbookTx,
        };
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        let (si, active, rects) = (self.sheet_idx, self.sel, self.sel_rects());
        let done = panel
            .ready(&self.split_view(), si, active, &rects)
            .map(clean::done_message)
            .map_err(|reason| anyhow::anyhow!(reason))?;
        let Some(plan) = panel.take_plan() else {
            anyhow::bail!("预览结果不可用，请重试");
        };
        match plan {
            CleanPlan::FillBlanks(p) => {
                const LABEL: &str = "批量填充空单元格";
                let focus = p.writes.first().map_or(active, |w| (w.row, w.col));
                if !p.has_style_writes {
                    let intent = CellBatchIntent::new(si, p.cell_writes());
                    match self.execute_cell_batch_edit(intent, LABEL, (si, focus.0, focus.1)) {
                        Ok(_) => {
                            self.status = done;
                            Ok(())
                        }
                        Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                            Err(anyhow::anyhow!("{}", self.status))
                        }
                        Err(e) => Err(anyhow::anyhow!("{}", e.message())),
                    }
                } else {
                    let mut styles = self.wb.styles.clone();
                    let mut ids = std::collections::HashMap::new();
                    let mut intent = SheetPasteIntent::new(si);
                    let mut req = AccessRequirements::for_sheet(si);
                    intent.writes.reserve(p.writes.len());
                    for w in &p.writes {
                        let style = match w.style_pair {
                            Some(pair) => Some(match ids.get(&pair) {
                                Some(&id) => id,
                                None => {
                                    let id = sheetcore::row_col_clean::merge_number_format(
                                        &mut styles,
                                        pair.0,
                                        &p.styles,
                                        pair.1,
                                    )?;
                                    ids.insert(pair, id);
                                    id
                                }
                            }),
                            None => None,
                        };
                        req.content_cells.push((w.row, w.col));
                        if style.is_some() {
                            req.format_cell_coords.push((w.row, w.col));
                        }
                        intent.writes.push(PasteCellWrite {
                            row: w.row,
                            col: w.col,
                            cell: Some(sheetcore::model::Cell {
                                value: w.value.clone(),
                                formula: None,
                            }),
                            dynamic: None,
                            style: style.map(PasteStyleWrite::Id),
                            rich: PasteRichWrite::Clear,
                        });
                    }
                    let previous = std::mem::replace(&mut self.wb.styles, styles);
                    let result =
                        self.execute_sheet_paste_edit(intent, &req, LABEL, (si, focus.0, focus.1));
                    if !matches!(result, Ok(ValuesBatchOutcome::Committed(_))) {
                        self.wb.styles = previous;
                    }
                    match result {
                        Ok(ValuesBatchOutcome::Committed(_)) => {
                            self.status = done;
                            Ok(())
                        }
                        Ok(ValuesBatchOutcome::QueuedInRoom | ValuesBatchOutcome::NoOp) => Ok(()),
                        Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                            Err(anyhow::anyhow!("{}", self.status))
                        }
                        Err(e) => Err(anyhow::anyhow!("{}", e.message())),
                    }
                }
            }
            CleanPlan::InsertRows(p) => {
                const LABEL: &str = "批量插入行";
                if self.waiting_for_shared_snapshot() {
                    anyhow::bail!("{}", self.status);
                }
                if self.net.as_ref().is_some_and(crate::net::Net::pending_structure) {
                    let msg = "正在等待宿主确认插删操作".to_string();
                    self.status = msg.clone();
                    anyhow::bail!(msg);
                }
                if self.doc.calc.deps_pending {
                    let msg = "大型工作簿正在后台构建依赖图，请稍候再操作".to_string();
                    self.status = msg.clone();
                    anyhow::bail!(msg);
                }
                if StructuralOpsHost::prot_denied(self, ProtOp::InsertRows, LABEL) {
                    anyhow::bail!("{}", self.status);
                }
                if self.net.is_some() || self.doc.collab.room_lost {
                    if self.doc.collab.room_lost {
                        let msg = "协作连接已断开，请重连后再执行批量插入行".to_string();
                        self.status = msg.clone();
                        anyhow::bail!(msg);
                    }
                    if let Some((at, n)) = p.single_spot() {
                        let op = Structural::InsertRows { at, n };
                        if let Err(msg) =
                            crate::doc_io::xls_bounds_guard::check_structural_bounds(&self.wb, si, &op)
                        {
                            self.doc.load.push_notice(
                                crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(
                                    self.doc_uid,
                                    msg.clone(),
                                ),
                            );
                            self.status = msg.clone();
                            anyhow::bail!(msg);
                        }
                        if let Some((holder, lr, lc)) =
                            StructuralOpsHost::structural_lease_conflict(self, si, &op)
                        {
                            let msg = format!(
                                "{holder} 正在编辑 {}，无法在此处插入行",
                                sheetcore::model::cell_name(lr, lc)
                            );
                            self.status = msg.clone();
                            anyhow::bail!(msg);
                        }
                        if let Err(msg) = self.flush_before_ordered_change() {
                            self.status = msg.clone();
                            anyhow::bail!(msg);
                        }
                        match self.try_request_room_axis_structural(si, &op) {
                            Ok(true) => return Ok(()),
                            Err(msg) => {
                                self.status = msg.clone();
                                anyhow::bail!(msg);
                            }
                            Ok(false) => {
                                let msg = if self
                                    .net
                                    .as_ref()
                                    .is_some_and(|n| !n.supports_peer_eq_meta())
                                {
                                    "当前协作房间包含旧版本客户端，暂不支持在批量插行中插入行，请升级客户端或先在本地编辑"
                                        .to_string()
                                } else {
                                    "本次批量插入行超出协作单次传输上限，请缩小插入行数或先在本地编辑"
                                        .to_string()
                                };
                                self.status = msg.clone();
                                anyhow::bail!(msg);
                            }
                        }
                    }
                    let msg = "当前协作会话暂不支持一次在多处同时插入行，请分次操作或先在本地编辑"
                        .to_string();
                    self.status = msg.clone();
                    anyhow::bail!(msg);
                }
                let intent = TxIntent::from_multi_insert_with_inserted_borders(
                    si,
                    sheetcore::refs::Axis::Row,
                    p.positions,
                );
                WorkbookTx::preflight(&self.wb, &intent)
                    .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
                self.execute_local_tx(intent, Some(LABEL.into()), (si, active.0, active.1))
                    .map_err(|e| match e {
                        TxError::WriteBlocked | TxError::CollabRejected => {
                            anyhow::anyhow!("{}", self.status)
                        }
                        other => anyhow::anyhow!("{}", other.message()),
                    })?;
                self.status = done;
                Ok(())
            }
            CleanPlan::DeleteRows(p) => {
                const LABEL: &str = "按条件删除行";
                if StructuralOpsHost::prot_denied(self, ProtOp::DeleteRows, LABEL) {
                    anyhow::bail!("{}", self.status);
                }
                if self.net.is_some() || self.doc.collab.room_lost {
                    for &(lo, hi) in &p.intervals {
                        let op = Structural::DeleteRows {
                            at: lo,
                            n: hi.saturating_sub(lo).saturating_add(1),
                        };
                        if let Some((holder, lr, lc)) =
                            StructuralOpsHost::structural_lease_conflict(self, si, &op)
                        {
                            let msg = format!(
                                "{holder} 正在编辑 {}，无法删除相关行",
                                sheetcore::model::cell_name(lr, lc)
                            );
                            self.status = msg.clone();
                            anyhow::bail!(msg);
                        }
                    }
                }
                match self.execute_delete_row_intervals(si, p.intervals, LABEL.into()) {
                    Ok(true) => {
                        self.status = done;
                        Ok(())
                    }
                    Ok(false) => Ok(()),
                    Err(msg) => Err(anyhow::anyhow!(msg)),
                }
            }
        }
    }

    fn show_text_batch_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.text.as_mut() else { return };
        match panel.show(ctx, &self.split_view(), self.sheet_idx, &self.sel_rects()) {
            TextBatchEvent::None => {}
            TextBatchEvent::Close => return,
            TextBatchEvent::Commit => match self.commit_text_batch(d.document, panel) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    /// 写入的就是预览里算好的内容，整批一次撤销。
    fn commit_text_batch(&mut self, doc_uid: u64, panel: &mut TextBatchPanel) -> Result<()> {
        use sheetcore::tx::{CellBatchIntent, TxError};
        const LABEL: &str = "批量处理文本";
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        let (si, rects) = (self.sheet_idx, self.sel_rects());
        // 刚提交的编辑可能改了数据，按最新状态确认预览仍然有效。
        let done = panel
            .ready(&self.split_view(), si, &rects)
            .map(text_batch::done_message)
            .map_err(|reason| anyhow::anyhow!(reason))?;
        let writes = panel.take_plan().map(|p| p.writes).unwrap_or_default();
        // 局部文字格式变化不推进内容版本，单独确认，免得旧格式套到新文字上。
        let rich = &self.wb.sheet(si).rich;
        ensure!(
            rich.is_empty() || !writes.iter().any(|w| rich.contains_key(&(w.row, w.col))),
            "部分单元格的文字格式刚刚变了，请核对预览后再试"
        );
        let focus = writes.first().map_or(self.sel, |w| (w.row, w.col));
        let intent = CellBatchIntent::new(si, writes);
        match self.execute_cell_batch_edit(intent, LABEL, (si, focus.0, focus.1)) {
            Ok(_) => {
                self.status = done;
                Ok(())
            }
            Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                Err(anyhow::anyhow!("{}", self.status))
            }
            Err(e) => Err(anyhow::anyhow!("{}", e.message())),
        }
    }

    fn show_convert_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.convert.as_mut() else { return };
        match panel.show(ctx) {
            ConvertEvent::None => {}
            ConvertEvent::Close => return,
            ConvertEvent::PickFiles => {
                let mut dialog = crate::native_dialog::FileDialog::new().add_filter(
                    crate::i18n::pick("电子表格", "Spreadsheets"),
                    sheetcore::batch_convert::CONVERTIBLE_EXTENSIONS,
                );
                if let Some(dir) = panel.browse_dir() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(paths) = dialog.pick_files() {
                    panel.add_files(paths);
                }
            }
            ConvertEvent::PickInputFolder => {
                let mut dialog = crate::native_dialog::FileDialog::new();
                if let Some(dir) = panel.browse_dir() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(folder) = dialog.pick_folder() {
                    panel.scan_folder(folder);
                    ctx.request_repaint();
                }
            }
            ConvertEvent::PickOutputFolder => {
                let mut dialog = crate::native_dialog::FileDialog::new();
                if let Some(dir) = panel.output_dir().or_else(|| panel.browse_dir()) {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(folder) = dialog.pick_folder() {
                    panel.set_output_dir(folder);
                }
            }
            ConvertEvent::OpenFolder(folder) => {
                if let Err(e) = crate::backup_center::open_folder_in_explorer(&folder) {
                    panel.error = e;
                }
            }
            ConvertEvent::Start => {
                let asker = self.data_tool_asker();
                panel.error = panel.start(Some(asker)).err().unwrap_or_default();
                ctx.request_repaint();
            }
            ConvertEvent::Finished {
                counts,
                cancelled,
                status_level,
                output_dir,
            } => {
                let msg = if crate::i18n::is_en() {
                    if cancelled {
                        format!("Stopped batch conversion ({counts})")
                    } else {
                        format!(
                            "Batch conversion complete: {counts} ({})",
                            output_dir.display()
                        )
                    }
                } else if cancelled {
                    format!("已停止批量转换（{counts}）")
                } else {
                    format!("批量转换完成 {counts}（{}）", output_dir.display())
                };
                self.set_status_with_level(status_level, msg);
            }
            ConvertEvent::CommitReport(output) => {
                match self.commit_convert_report(d.document, output) {
                    Ok(()) => return,
                    Err(e) => panel.error = e.to_string(),
                }
            }
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn commit_convert_report(&mut self, doc_uid: u64, output: ConvertOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        self.commit_settled_tool_sheets_with_level(
            output.sheets,
            &output.styles,
            Default::default(),
            "批量转换报告",
            "未能插入转换报告表",
            output.summary,
            Some(output.status_level),
        )
    }

    fn show_diagonal_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.diagonal.as_mut() else { return };
        let ev = panel.show(ctx, &self.split_view(), self.sheet_idx);
        match ev {
            DiagonalHeaderEvent::None => {}
            DiagonalHeaderEvent::Close => return,
            DiagonalHeaderEvent::Commit(_) | DiagonalHeaderEvent::Clear(_) => {
                let is_clear = matches!(ev, DiagonalHeaderEvent::Clear(_));
                if d.document != self.doc_uid {
                    return;
                }
                match self.commit_diagonal_panel(panel, is_clear) {
                    Ok(()) => return,
                    Err(err) => panel.error = err,
                }
            }
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    /// Resolve the diagonal header panel's bound `sheet_identity` (rejecting missing or hidden
    /// sheets), rebuild the plan against post-edit state, and commit strictly to that target sheet
    /// so switching tabs/sheets while the dialog is open can never overwrite another sheet.
    fn commit_diagonal_panel(
        &mut self,
        panel: &DiagonalHeaderPanel,
        is_clear: bool,
    ) -> Result<(), String> {
        if !self.finish_pending_edit() {
            return Err(self.status.clone());
        }
        let target_si = (panel.sheet_identity != 0)
            .then(|| {
                self.wb
                    .sheets
                    .iter()
                    .position(|s| s.identity == panel.sheet_identity && !s.is_hidden())
            })
            .flatten()
            .ok_or_else(|| "目标工作表已不存在或被隐藏".to_string())?;
        let view = self.split_view();
        let plan = if is_clear {
            panel.build_clear_plan(&view, target_si)?
        } else {
            panel.build_apply_plan(&view, target_si)?
        };
        let msg = diagonal_header::done_message(&plan);
        self.execute_diagonal_header_tx(target_si, plan)?;
        if self.net.is_none() {
            self.status = msg;
        }
        Ok(())
    }

    fn show_image_table_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.image_table.as_mut() else { return };
        let ev = panel.show(ctx, &self.split_view(), self.sheet_idx, self.sel, &self.ai.cfg);
        match ev {
            ImageTableEvent::None => {}
            ImageTableEvent::Close => return,
            ImageTableEvent::PickImageFile => {
                let mut dialog = crate::native_dialog::FileDialog::new().add_filter(
                    crate::i18n::pick("图片文件", "Images"),
                    image_table::IMAGE_EXTENSIONS,
                );
                if let Some(dir) = panel.folder.as_deref() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(path) = dialog.pick_file() {
                    panel.load_image_file(&path);
                }
            }
            ImageTableEvent::OpenAiSettings => {
                self.show_settings_for_data_tool(ctx, &mut d);
            }
            ImageTableEvent::Commit(output) => match self.commit_image_table(d.document, output) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn commit_image_table(&mut self, doc_uid: u64, output: ImageTableOutput) -> Result<()> {
        use crate::tx_exec::{AccessRequirements, ValuesBatchOutcome};
        use sheetcore::tx::TxError;

        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        match output {
            ImageTableOutput::Workbook { book, summary } => {
                crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
                    self, *book,
                );
                self.status = summary;
                Ok(())
            }
            ImageTableOutput::Sheet {
                sheets,
                styles,
                images,
                summary,
            } => self.commit_settled_tool_sheets(
                sheets,
                &styles,
                images,
                "图片转表格",
                "未能加入识别结果表",
                summary,
            ),
            ImageTableOutput::Paste {
                sheet_identity,
                mut plan,
                summary,
            } => {
                let si = self
                    .wb
                    .sheets
                    .iter()
                    .position(|s| s.identity == sheet_identity && !s.hidden)
                    .ok_or_else(|| anyhow::anyhow!("目标工作表已不存在或被隐藏"))?;
                plan.intent.sheet = si;
                let mut req = AccessRequirements::for_sheet(si);
                let mut any_style = false;
                for w in &plan.intent.writes {
                    if w.cell.is_some() {
                        req.content_cells.push((w.row, w.col));
                    }
                    if w.style.is_some() {
                        req.format_cell_coords.push((w.row, w.col));
                        any_style = true;
                    }
                }
                req.format_cells = any_style || plan.intent.merges.is_some();
                req.format_cols = !plan.intent.col_widths.is_empty();
                let focus = plan
                    .intent
                    .writes
                    .first()
                    .map_or(self.sel, |w| (w.row, w.col));
                match self.execute_sheet_paste_edit(
                    plan.intent,
                    &req,
                    "图片转表格",
                    (si, focus.0, focus.1),
                ) {
                    Ok(ValuesBatchOutcome::Committed(_)) => {
                        self.status = summary;
                        Ok(())
                    }
                    Ok(ValuesBatchOutcome::QueuedInRoom | ValuesBatchOutcome::NoOp) => Ok(()),
                    Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                        Err(anyhow::anyhow!("{}", self.status))
                    }
                    Err(e) => Err(anyhow::anyhow!("{}", e.message())),
                }
            }
        }
    }

    fn show_pdf_import_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.pdf_import.as_mut() else { return };
        match panel.show(ctx, &self.split_view()) {
            PdfImportEvent::None => {}
            PdfImportEvent::Close => return,
            PdfImportEvent::PickFile => {
                let mut dialog = crate::native_dialog::FileDialog::new().add_filter(
                    crate::i18n::pick("PDF 文档", "PDF Documents"),
                    &["pdf"],
                );
                if let Some(folder) = &panel.folder {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(path) = dialog.pick_file() {
                    panel.set_file(path);
                    ctx.request_repaint();
                }
            }
            PdfImportEvent::Start => {
                panel.error = self.start_pdf_import(panel).err().unwrap_or_default();
                ctx.request_repaint();
            }
            PdfImportEvent::Commit(output) => match self.commit_pdf_import(d.document, output) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
            PdfImportEvent::HandoffScannedImage { png_or_jpeg, label } => {
                let folder = panel.folder.clone();
                d.pdf_import = None;
                d.image_table = Some(Box::new(ImageTablePanel::with_image(
                    png_or_jpeg,
                    label,
                    folder,
                )));
                ctx.request_repaint();
            }
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn start_pdf_import(&mut self, panel: &mut PdfImportPanel) -> Result<(), String> {
        if !self.finish_pending_edit() {
            return Err(self.status.clone());
        }
        if panel.target == PdfImportTarget::CurrentWorkbook && !self.can_change_sheets() {
            return Err(self.status.clone());
        }
        panel.start(&self.split_view())
    }

    fn commit_pdf_import(&mut self, doc_uid: u64, output: PdfImportOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        match output {
            PdfImportOutput::Workbook { book, summary } => {
                crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
                    self, *book,
                );
                self.status = summary;
                Ok(())
            }
            PdfImportOutput::Sheets {
                sheets,
                styles,
                summary,
            } => self.commit_settled_tool_sheets(
                sheets,
                &styles,
                Default::default(),
                "导入 PDF 表格",
                "未能加入 PDF 导入工作表",
                summary,
            ),
        }
    }

    fn show_translate_panel(&mut self, ctx: &egui::Context, mut d: ToolsDialog) {
        let Some(panel) = d.translate.as_mut() else { return };
        panel.update_ai_config(self.ai.cfg.clone());
        let rects = self.sel_rects();
        match panel.show(ctx, &self.split_view(), self.sheet_idx, &rects) {
            TranslateEvent::None => {}
            TranslateEvent::Close => return,
            TranslateEvent::OpenAiSettings => {
                self.show_settings_for_data_tool(ctx, &mut d);
            }
            TranslateEvent::Commit(commit) => match self.commit_translate(d.document, commit) {
                Ok(()) => return,
                Err(e) => panel.error = e.to_string(),
            },
        }
        self.dialogs.data.wps_data_dialog = Some(d);
    }

    fn commit_translate(&mut self, doc_uid: u64, commit: TranslateCommit) -> Result<()> {
        use crate::tx_exec::{AccessRequirements, ValuesBatchOutcome};
        use sheetcore::tx::{
            CellBatchIntent, PasteCellWrite, PasteRichWrite, PasteStyleWrite, SheetPasteIntent,
            TxError,
        };

        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        match commit {
            TranslateCommit::InPlace {
                sheet_identity,
                stamp,
                writes,
                summary,
            } => {
                let si = self
                    .wb
                    .sheets
                    .iter()
                    .position(|s| s.identity == sheet_identity && !s.hidden)
                    .ok_or_else(|| anyhow::anyhow!("目标工作表已不存在或被隐藏"))?;
                sheetcore::translate_cells::check_not_stale(stamp, self.wb.sheet(si))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let focus = writes.first().map_or(self.sel, |w| (w.row, w.col));
                let intent = CellBatchIntent::new(si, writes);
                match self.execute_cell_batch_edit(intent, "AI 翻译", (si, focus.0, focus.1)) {
                    Ok(_) => {
                        if self.net.is_none() {
                            self.status = summary;
                        }
                        Ok(())
                    }
                    Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                        Err(anyhow::anyhow!("{}", self.status))
                    }
                    Err(e) => Err(anyhow::anyhow!("{}", e.message())),
                }
            }
            TranslateCommit::AdjacentColumns {
                sheet_identity,
                stamp,
                plan,
                summary,
            } => {
                let si = self
                    .wb
                    .sheets
                    .iter()
                    .position(|s| s.identity == sheet_identity && !s.hidden)
                    .ok_or_else(|| anyhow::anyhow!("目标工作表已不存在或被隐藏"))?;
                sheetcore::translate_cells::check_not_stale(stamp, self.wb.sheet(si))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let mut intent = SheetPasteIntent::new(si);
                let mut req = AccessRequirements::for_sheet(si);
                let mut any_style = false;
                for w in &plan.writes {
                    req.content_cells.push((w.row, w.col));
                    let style = (w.style_id != 0).then_some(PasteStyleWrite::Id(w.style_id));
                    if style.is_some() {
                        req.format_cell_coords.push((w.row, w.col));
                        any_style = true;
                    }
                    intent.writes.push(PasteCellWrite {
                        row: w.row,
                        col: w.col,
                        cell: Some(sheetcore::model::Cell {
                            value: Value::text(w.text.as_str()),
                            formula: None,
                        }),
                        dynamic: None,
                        style,
                        rich: PasteRichWrite::Clear,
                    });
                }
                let in_room = self.net.is_some() || self.doc.collab.room_lost;
                let skip_widths = in_room
                    && intent.writes.len()
                        > sheetcore::cell_shift_patch::MAX_CONDITIONAL_PASTE_ENTRIES;
                if !skip_widths {
                    intent.col_widths = plan
                        .new_columns
                        .iter()
                        .map(|&(col, width, _)| (col, width))
                        .collect();
                }
                req.format_cells = any_style;
                req.format_cols = !intent.col_widths.is_empty();
                let focus = plan
                    .writes
                    .first()
                    .map_or(self.sel, |w| (w.row, w.col));
                match self.execute_sheet_paste_edit(intent, &req, "AI 翻译", (si, focus.0, focus.1))
                {
                    Ok(ValuesBatchOutcome::Committed(_)) => {
                        self.status = summary;
                        Ok(())
                    }
                    Ok(ValuesBatchOutcome::QueuedInRoom | ValuesBatchOutcome::NoOp) => Ok(()),
                    Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                        Err(anyhow::anyhow!("{}", self.status))
                    }
                    Err(e) => Err(anyhow::anyhow!("{}", e.message())),
                }
            }
            TranslateCommit::NewSheet {
                sheet_identity: _,
                sheet,
                styles,
                summary,
            } => self.commit_settled_tool_sheets(
                vec![sheet],
                &styles,
                Default::default(),
                "AI 翻译",
                "未能加入译文工作表",
                summary,
            ),
        }
    }

    fn show_settings_for_data_tool(&mut self, ctx: &egui::Context, dialog: &mut ToolsDialog) {
        dialog.awaiting_ai_settings = true;
        self.ai.open = true;
        if !self.ai.settings_open {
            self.ai.draft_cfg = self.ai.cfg.clone();
            self.ai.draft_mode_explicitly_set = false;
            self.ai.settings_error = None;
            self.ai.advanced_settings_open = false;
            self.ai.confirm_new_chat = false;
            self.ai.settings_open = true;
        }
        self.ai.show_key = false;
        crate::ui_kit::workspace_panels::reveal(ctx, self.doc_uid, true);
        ctx.request_repaint();
    }

    pub(super) fn data_tool_modal_open(&self) -> bool {
        self.dialogs.data.wps_data_dialog.as_ref().is_some_and(|dialog| {
            !dialog.awaiting_ai_settings || !self.ai.open || !self.ai.settings_open
        })
    }

    pub(super) fn show_wps_data_tools(&mut self, ctx: &egui::Context) {
        if !self.data_tool_modal_open() {
            return;
        }
        let Some(mut d) = self.dialogs.data.wps_data_dialog.take() else {
            return;
        };
        if d.document != self.doc_uid {
            return;
        }
        d.awaiting_ai_settings = false;
        if d.merge.is_some() {
            return self.show_merge_panel(ctx, d);
        }
        if d.manage.is_some() {
            return self.show_manage_panel(ctx, d);
        }
        if d.split.is_some() {
            return self.show_split_panel(ctx, d);
        }
        if d.lookup.is_some() {
            return self.show_lookup_panel(ctx, d);
        }
        if d.reconcile.is_some() {
            return self.show_reconcile_panel(ctx, d);
        }
        if d.reshape.is_some() {
            return self.show_reshape_panel(ctx, d);
        }
        if d.payslip.is_some() {
            return self.show_payslip_panel(ctx, d);
        }
        if d.clean.is_some() {
            return self.show_clean_panel(ctx, d);
        }
        if d.text.is_some() {
            return self.show_text_batch_panel(ctx, d);
        }
        if d.convert.is_some() {
            return self.show_convert_panel(ctx, d);
        }
        if d.diagonal.is_some() {
            return self.show_diagonal_panel(ctx, d);
        }
        if d.image_table.is_some() {
            return self.show_image_table_panel(ctx, d);
        }
        if d.pdf_import.is_some() {
            return self.show_pdf_import_panel(ctx, d);
        }
        if d.translate.is_some() {
            return self.show_translate_panel(ctx, d);
        }
    }
}

#[cfg(test)]
pub(crate) mod clean_tests;
#[cfg(test)]
mod convert_tests;
#[cfg(test)]
mod diagonal_header_tests;
#[cfg(test)]
mod image_table_tests;
#[cfg(test)]
mod lookup_tests;
#[cfg(test)]
mod manage_tests;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod other_file_tests;
#[cfg(test)]
mod payslip_tests;
#[cfg(test)]
mod pdf_import_tests;
#[cfg(test)]
mod reconcile_tests;
#[cfg(test)]
mod reshape_tests;
#[cfg(test)]
pub(crate) mod split_tests;
#[cfg(test)]
pub(crate) mod text_batch_tests;
#[cfg(test)]
mod translate_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::Workbook;
    #[test]
    fn ai_settings_suspend_image_and_translation_modals_until_closed() {
        let _env = crate::test_env::TestEnv::new("data-tools-ai-settings");
        for action in ["ImageToTable", "TranslateCells"] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.open_data_tool(action);
            let labels = split_tests::draw(&mut app, &ctx);
            let label = if labels.iter().any(|s| s == "打开 AI 设置…") {
                "打开 AI 设置…"
            } else {
                "AI 设置…"
            };
            split_tests::click(&mut app, &ctx, label);
            assert!(app.ai.open && app.ai.settings_open);
            assert!(!app.data_tool_modal_open());
            assert!(split_tests::draw(&mut app, &ctx).is_empty());
            app.ai.settings_open = false;
            assert!(app.data_tool_modal_open());
            assert!(!split_tests::draw(&mut app, &ctx).is_empty());
            let dialog = app.dialogs.data.wps_data_dialog.as_ref().unwrap();
            assert!(!dialog.awaiting_ai_settings);
            assert_eq!(dialog.image_table.is_some(), action == "ImageToTable");
            assert_eq!(dialog.translate.is_some(), action == "TranslateCells");
        }
    }

    #[test]
    fn merge_external_invoice_uses_recalculated_amount_before_values_only_copy() {
        let env = crate::test_env::TestEnv::new("merge-external-invoice");
        let ctx = egui::Context::default();
        let source = env.path("incoming.xlsx");
        let original = include_bytes!("../../core/tests/fixtures/release-192/uncalculated.xlsx");
        std::fs::write(&source, original).unwrap();
        let input = sheetcore::xlsx::load(&source).unwrap();
        assert!(input.calc_pending);
        assert_eq!(input.sheets[0].value(1, 3), Value::Number(0.0));
        let mut app = SheetApp::new_with_context(&ctx, None);
        merge_tests::run_merge(&mut app, &ctx, |panel, host| {
            panel.selected_current.clear();
            panel.add_sources(
                vec![host.other_source(source.clone())],
                host.data_tool_asker(),
            );
        })
        .unwrap();
        let saved = env.path("merged.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let result = sheetcore::xlsx::load(&saved).unwrap();
        let sheet = result.sheets.last().unwrap();
        assert_eq!(sheet.value(1, 2).display(), "INV-001");
        assert_eq!(sheet.value(1, 3), Value::Number(3.0));
        assert_eq!(sheet.value(1, 4), Value::Number(120.0));
        assert_eq!(sheet.value(1, 5), Value::Number(360.0));
        assert!(sheet.formula_of(1, 5).is_none());
        assert_eq!(std::fs::read(source).unwrap(), original.as_slice());
    }

    #[test]
    fn wps_entry_points_merge_split_export_reconcile_and_transform_restore_source() {
        let env = crate::test_env::TestEnv::new("wps-chinese-tools");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "月初".into();
        let mut sh = Sheet::new("月末");
        for (row, id, dept, amount) in [
            (0, "编号", "部门", "金额"),
            (1, "001", "市场", "25"),
            (2, "002", "研发", "12"),
        ] {
            for (col, text) in [id, dept, amount].iter().enumerate() {
                app.wb.sheets[0].set(row, col as u32, wps_data::text_cell(*text));
                sh.set(row, col as u32, wps_data::text_cell(*text));
            }
        }
        sh.set(2, 2, wps_data::text_cell("13"));
        app.wb.sheets.push(sh);
        app.ribbon_action("ReconcileTables", &ctx);
        let mut dlg = app.dialogs.data.wps_data_dialog.take().unwrap();
        let panel = dlg.reconcile.as_mut().unwrap();
        panel.settle(&app.split_view());
        app.commit_reconcile(dlg.document, panel).unwrap();
        assert_eq!(app.wb.sheets.last().unwrap().value(1, 1).display(), "金额");
        app.do_undo(false);
        assert_eq!(app.wb.sheets.len(), 2);
        app.wb.sheets[0].set(0, 3, wps_data::text_cell("照片"));
        app.wb.sheets[0].set(
            1,
            3,
            sheetcore::Cell {
                value: Value::Text("采购照片".into()),
                formula: Some("_xlfn.DISPIMG(A2,1)".into()),
            },
        );
        let photo = sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![1, 2, 3, 4]),
            alt: "采购照片".into(),
            ext: "png".into(),
            width: 2,
            height: 2,
        };
        app.wb.cell_images.insert("001".into(), photo.clone());
        let mut external = Workbook::new_blank();
        external.sheets[0].name = "外部采购".into();
        external.sheets[0].set(0, 0, wps_data::text_cell("金额"));
        external.sheets[0].set(1, 0, wps_data::text_cell("295"));
        let extra = env.path("外部.xlsx");
        sheetcore::xlsx::save_atomic(&extra, &external).unwrap();
        merge_tests::run_merge(&mut app, &ctx, |panel, host| {
            panel.add_sources(
                vec![host.other_source(extra.clone())],
                host.data_tool_asker(),
            );
        })
        .unwrap();
        assert_eq!(app.wb.sheets.last().unwrap().value(4, 1).display(), "月末");
        assert_eq!(
            app.wb.sheets.last().unwrap().value(5, 0).display(),
            "外部.xlsx"
        );
        assert_eq!(
            app.wb
                .sheets
                .last()
                .unwrap()
                .get(1, 5)
                .unwrap()
                .formula
                .as_deref(),
            Some("_xlfn.DISPIMG(\"001\",1)")
        );
        app.switch_sheet_view(0);
        split_tests::run_split(&mut app, &ctx, |panel| {
            panel.keys[0].col = 1;
            panel.target = SplitTarget::Files;
            panel.folder = Some(env.root().to_owned());
        })
        .unwrap();
        let files: Vec<_> = std::fs::read_dir(env.path("拆分结果"))
            .unwrap()
            .collect::<std::io::Result<_>>()
            .unwrap();
        assert_eq!(files.len(), 2);
        for f in files {
            let wb = sheetcore::xlsx::load(&f.path()).unwrap();
            assert_eq!(wb.sheets[0].value(0, 1).display(), "部门");
            if wb.sheets[0].name == "市场" {
                assert_eq!(wb.cell_images.get("001"), Some(&photo));
                assert_eq!(
                    sheetcore::cell_images::resolve(
                        &wb,
                        0,
                        1,
                        3,
                        wb.sheets[0].get(1, 3).unwrap().formula.as_deref().unwrap()
                    )
                    .unwrap()
                    .source,
                    "001"
                );
            } else {
                assert!(wb.cell_images.is_empty());
            }
        }
        let pair = [app.wb.sheets[0].identity, app.wb.sheets[1].identity];
        app.ribbon_action("ManageWorksheets", &ctx);
        let mut manage = app.dialogs.data.wps_data_dialog.take().unwrap();
        {
            let p = manage.manage.as_mut().unwrap();
            p.tab = manage::ManageTab::Rename;
            p.rename_kind = manage::RenameKind::Numbered;
            p.selected = pair.into_iter().collect();
            p.num_prefix = "台账".into();
            p.num_start = 1;
            p.num_pad = 2;
        }
        app.commit_manage(manage.document, manage.manage.as_mut().unwrap())
            .unwrap();
        assert_eq!(
            (&*app.wb.sheets[0].name, &*app.wb.sheets[1].name),
            ("台账01", "台账02")
        );
        app.ribbon_action("ManageWorksheets", &ctx);
        let mut manage = app.dialogs.data.wps_data_dialog.take().unwrap();
        {
            let p = manage.manage.as_mut().unwrap();
            p.tab = manage::ManageTab::Structure;
            p.structure_action = manage::StructureAction::Duplicate;
            p.selected = pair.into_iter().collect();
        }
        app.commit_manage(manage.document, manage.manage.as_mut().unwrap())
            .unwrap();
        assert_eq!(app.wb.sheets.len(), 5);
        assert_eq!(app.wb.sheets[4].value(2, 2).display(), "13");
        app.switch_sheet_view(0);
        let original = sheetcore::model::Cell {
            value: Value::Number(25.71),
            formula: None,
        };
        app.wb.sheets[0].set(3, 0, original.clone());
        app.wb.sheets[0].set(4, 0, original.clone());
        app.wb.sheets[0].hidden_rows.insert(4);
        app.sel = (3, 0);
        app.sel_end = (4, 0);
        app.ribbon_action("RmbText", &ctx);
        assert_eq!(app.wb.sheets[0].value(4, 0), original.value);
        app.sel_end = app.sel;
        assert_eq!(
            app.wb.sheet(0).value(3, 0).display(),
            sheetcore::dbnum::format_rmb_upper(25.71)
        );
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(3, 0), original.value);
        app.wb.sheets[0].set(3, 0, wps_data::text_cell("11010519491231002X"));
        app.ribbon_action("IdBirthday", &ctx);
        assert_eq!(
            app.wb.sheets.last().unwrap().value(1, 1).display(),
            "1949-12-31"
        );
        assert_eq!(app.wb.sheets[0].value(3, 0).display(), "11010519491231002X");
        app.ribbon_action("SheetDirectory", &ctx);
        assert!(!app.wb.sheets.last().unwrap().hyperlinks.is_empty());
    }

    #[test]
    fn split_table_offline_uses_single_undo_step_and_background_job_commits_cleanly() {
        let _env = crate::test_env::TestEnv::new("wps-split-single-undo-bg");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, wps_data::text_cell("Dept"));
        app.wb.sheets[0].set(0, 1, wps_data::text_cell("Val"));
        for (i, (dept, v)) in [("A", 1.0), ("B", 2.0), ("C", 3.0)].into_iter().enumerate() {
            app.wb.sheets[0].set(i as u32 + 1, 0, wps_data::text_cell(dept));
            app.wb.sheets[0].set(i as u32 + 1, 1, sheetcore::model::Cell { value: Value::Number(v), formula: None });
        }
        let undo_before = app.undo.depth().0;
        app.ribbon_action("SplitTable", &ctx);
        let mut dlg = app.dialogs.data.wps_data_dialog.take().unwrap();
        let panel = dlg.split.as_mut().unwrap();
        panel.settle(&app.split_view());
        app.start_split(panel).unwrap();
        // Simulate a concurrent style added to live `app.wb.styles` while the bg worker is in flight.
        let concurrent_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([12, 34, 56]),
            ..Default::default()
        });
        app.wb.sheets[0].set_style(0, 0, concurrent_sid);
        let output = panel.job.take().unwrap().wait().unwrap();
        app.commit_split(dlg.document, output).unwrap();
        assert_eq!(app.wb.sheets.len(), 4, "1 source + 3 split sheets");
        assert_eq!(app.wb.styles.get(concurrent_sid).fill, Some([12, 34, 56]), "concurrent live style must not be clobbered");
        assert_eq!(app.wb.sheet(0).style_of(0, 0), concurrent_sid);
        assert_eq!(app.undo.depth().0, undo_before + 1, "all split sheets must commit as 1 undo step");

        // Single undo removes all 3 split sheets atomically!
        app.do_undo(false);
        assert_eq!(app.wb.sheets.len(), 1);
        // Single redo restores all 3 split sheets atomically!
        app.do_undo(true);
        assert_eq!(app.wb.sheets.len(), 4);

        // Failed settled commit rolls back newly interned styles and cell_images cleanly.
        let styles_before = app.wb.styles.len();
        let images_before = app.wb.cell_images.len();
        let mut extra_styles = sheetcore::style::StyleTable::default();
        let _new_sid = extra_styles.intern(sheetcore::style::CellStyle {
            fill: Some([77, 88, 99]),
            ..Default::default()
        });
        let mut extra_images = sheetcore::cell_images::Assets::new();
        extra_images.insert(
            "TEMP_ROLLBACK_IMG".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![9, 8, 7]),
                alt: "temp".into(),
                ext: "png".into(),
                width: 1,
                height: 1,
            },
        );
        // Empty `sheets` fails `AppendMany` with `TxError::NoOp`, triggering rollback.
        let err = app.commit_settled_tool_sheets(
            Vec::new(),
            &extra_styles,
            extra_images,
            "回滚检查",
            "失败",
            "done".into(),
        );
        assert!(err.is_err());
        assert_eq!(app.wb.styles.len(), styles_before);
        assert_eq!(app.wb.cell_images.len(), images_before);
        assert!(!app.wb.cell_images.contains_key("TEMP_ROLLBACK_IMG"));
    }

    #[test]
    fn h6_diagonal_header_sheet_switch_never_overwrites_other_sheet_or_shapes() {
        let _env = crate::test_env::TestEnv::new("h6-diagonal-sheet-switch");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "表A".into();
        app.wb.sheets[0].set(0, 0, wps_data::text_cell("旧A"));
        let s1 = sheetcore::textbox::TextBox {
            id: 101,
            name: "S1".into(),
            from: (3, 0, 0, 0),
            to: (4, 0, 2, 0),
            text: "S1".into(),
            ..Default::default()
        };
        app.wb.sheets[0].textboxes.push(s1);

        let mut sh_b = Sheet::new("表B");
        sh_b.set(0, 0, wps_data::text_cell("表B数据"));
        let s2 = sheetcore::textbox::TextBox {
            id: 202,
            name: "S2".into(),
            from: (3, 0, 0, 0),
            to: (4, 0, 2, 0),
            text: "S2".into(),
            ..Default::default()
        };
        let s3 = sheetcore::textbox::TextBox {
            id: 203,
            name: "S3".into(),
            from: (3, 0, 3, 0),
            to: (4, 0, 5, 0),
            text: "S3".into(),
            ..Default::default()
        };
        sh_b.textboxes.push(s2);
        sh_b.textboxes.push(s3);
        app.wb.sheets.push(sh_b);

        // Open Diagonal Header wizard on Sheet A (index 0, A1).
        app.switch_sheet_view(0);
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.ribbon_action("DiagonalHeader", &ctx);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let panel = d.diagonal.as_mut().unwrap();
        panel.spec.kind = sheetcore::diagonal_header::DiagonalKind::Double;
        panel.spec.top_right = "月份".into();
        panel.spec.middle = "指标".into();
        panel.spec.bottom_left = "项目".into();

        // Switch active sheet to Sheet B while the non-modal wizard stays open!
        app.switch_sheet_view(1);
        assert_eq!(app.sheet_idx, 1);

        // Committing the wizard MUST target Sheet A (bound sheet_identity) and NEVER touch Sheet B!
        app.commit_diagonal_panel(panel, false)
            .expect("commit diagonal header to bound Sheet A");
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("表B数据"));
        assert_eq!(
            app.wb.sheets[1]
                .textboxes
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![202, 203],
            "Sheet B shapes S2/S3 must remain completely untouched"
        );
        assert!(
            app.wb.sheets[0].textboxes.iter().any(|t| t.id == 101)
                && app.wb.sheets[0].textboxes.len() == 3,
            "Sheet A must keep S1 plus the 2 double-diagonal vector lines"
        );

        // Hiding Sheet A before commit must reject cleanly without touching Sheet B.
        app.wb.sheets[0].set_visibility(sheetcore::model::SheetVisibility::Hidden);
        let err = app.commit_diagonal_panel(panel, true).unwrap_err();
        assert!(err.contains("不存在") || err.contains("隐藏"), "{err}");
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("表B数据"));
        assert_eq!(app.wb.sheets[1].textboxes.len(), 2);
    }

    #[test]
    fn h7_clean_insert_rows_rejects_room_lost_and_snapshot_wait_and_syncs_single_spot() {
        use crate::data_reorder::{sort_apps_with_baseline, until};

        let env = crate::test_env::TestEnv::new("h7-clean-insert-room");
        let ctx = egui::Context::default();

        // 1) Disconnected collab room (`room_lost = true`, `net = None`) MUST return Err
        //    instead of silently swallowing `Ok(false)` and closing the dialog.
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            for (r, txt) in ["标题", "甲", "乙"].into_iter().enumerate() {
                app.wb.sheets[0].set(r as u32, 0, wps_data::text_cell(txt));
            }
            app.sel = (0, 0);
            app.sel_end = (2, 0);
            app.doc.collab.room_lost = true;
            app.ribbon_action("RowColClean", &ctx);
            let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
            let p = d.clean.as_mut().unwrap();
            p.mode = clean::CleanMode::InsertRows;
            p.insert_mode = clean::InsertSubMode::EveryNRows;
            p.every_n = 1.0;
            p.insert_count_n = 1.0;
            p.insert_skip_header = true;
            p.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
            let err = app.commit_clean(d.document, p).unwrap_err().to_string();
            assert!(err.contains("断开") || err.contains("协作"), "{err}");
            assert_eq!(app.wb.sheets[0].value(2, 0), Value::text("乙"), "no row inserted");
        }

        // 2) Live collab room: guest waiting for shared snapshot rejects cleanly; when ready,
        //    single-spot InsertRows converges across host & guest.
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            for (r, txt) in ["标题", "甲", "乙"].into_iter().enumerate() {
                wb.sheets[0].set(r as u32, 0, wps_data::text_cell(txt));
            }
        });
        guest.sel = (0, 0);
        guest.sel_end = (2, 0);
        guest.doc.collab.joined_doc = false;
        guest.ribbon_action("RowColClean", &ctx);
        let mut gd = guest.dialogs.data.wps_data_dialog.take().unwrap();
        let gp = gd.clean.as_mut().unwrap();
        gp.settle(&guest.split_view(), guest.sheet_idx, guest.sel, &guest.sel_rects());
        gp.mode = clean::CleanMode::InsertRows;
        gp.insert_mode = clean::InsertSubMode::EveryNRows;
        gp.every_n = 1.0;
        gp.insert_count_n = 1.0;
        gp.insert_skip_header = true;
        gp.settle(&guest.split_view(), guest.sheet_idx, guest.sel, &guest.sel_rects());
        assert!(
            guest.commit_clean(gd.document, gp).is_err(),
            "guest waiting_for_shared_snapshot must reject"
        );
        assert_eq!(guest.wb.sheets[0].value(2, 0), Value::text("乙"));
        guest.doc.collab.joined_doc = true;

        host.sel = (0, 0);
        host.sel_end = (2, 0);
        host.ribbon_action("RowColClean", &ctx);
        let mut d = host.dialogs.data.wps_data_dialog.take().unwrap();
        let p = d.clean.as_mut().unwrap();
        p.settle(&host.split_view(), host.sheet_idx, host.sel, &host.sel_rects());
        p.mode = clean::CleanMode::InsertRows;
        p.insert_mode = clean::InsertSubMode::EveryNRows;
        p.every_n = 1.0;
        p.insert_count_n = 1.0;
        p.insert_skip_header = true;
        p.settle(&host.split_view(), host.sheet_idx, host.sel, &host.sel_rects());
        host.commit_clean(d.document, p)
            .expect("live room single-spot insert must succeed");
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(2, 0) == Value::Empty
                && h.wb.sheets[0].value(3, 0) == Value::text("乙")
                && g.wb.sheets[0].value(2, 0) == Value::Empty
                && g.wb.sheets[0].value(3, 0) == Value::text("乙")
        });
    }

    #[test]
    fn h10_clean_panel_defaults_visible_only_and_protects_hidden_rows_on_invert_delete() {
        let _env = crate::test_env::TestEnv::new("h10-clean-visible-only");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = &mut app.wb.sheets[0];
            sh.set(0, 0, wps_data::text_cell("部门"));
            sh.set(0, 1, wps_data::text_cell("金额"));
            sh.set(1, 0, wps_data::text_cell("研发"));
            sh.set(1, 1, sheetcore::Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, wps_data::text_cell("研发"));
            sh.set(2, 1, sheetcore::Cell { value: Value::Number(0.0), formula: None });
            sh.set(3, 0, wps_data::text_cell("市场"));
            sh.set(3, 1, sheetcore::Cell { value: Value::Number(500.0), formula: None });
            sh.set(4, 0, wps_data::text_cell("财务"));
            sh.set(4, 1, sheetcore::Cell { value: Value::Number(800.0), formula: None });
            sh.hidden_rows.insert(3);
            sh.hidden_rows_user.insert(4);
        }
        app.sel = (0, 0);
        app.sel_end = (4, 1);

        app.ribbon_action("RowColClean", &ctx);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let p = d.clean.as_mut().unwrap();
        p.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
        p.mode = clean::CleanMode::DeleteRows;
        p.delete_cond = clean::DeleteCondKind::ColZero;
        p.delete_col = 1;
        p.invert_delete = true;
        p.delete_skip_header = true;
        p.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
        assert!(p.delete_visible_only, "filter-hidden rows must default delete_visible_only=true");
        assert!(p.insert_visible_only, "filter-hidden rows must default insert_visible_only=true");
        app.commit_clean(d.document, p).unwrap();

        // Only visible non-zero row 1 ("研发", 100) was deleted; visible row 2 ("研发", 0) and
        // BOTH hidden rows ("市场" 500, "财务" 800) must survive!
        let remaining: Vec<String> = (1..=3)
            .map(|r| app.wb.sheets[0].value(r, 0).display())
            .collect();
        assert_eq!(remaining, vec!["研发", "市场", "财务"]);
    }

    #[test]
    fn h12_collab_payslip_preserves_page_setup_and_rolls_back_queued_styles_and_images() {
        use crate::data_reorder::{sort_apps_with_baseline, until};

        let env = crate::test_env::TestEnv::new("h12-collab-payslip-page-rollback");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets[0].set(0, 0, wps_data::text_cell("姓名"));
            wb.sheets[0].set(0, 1, wps_data::text_cell("实发"));
            for (i, (name, amt)) in [("张三", 8000.0), ("李四", 9000.0), ("王五", 10000.0)]
                .into_iter()
                .enumerate()
            {
                let r = i as u32 + 1;
                wb.sheets[0].set(r, 0, wps_data::text_cell(name));
                wb.sheets[0].set(
                    r,
                    1,
                    sheetcore::Cell {
                        value: Value::Number(amt),
                        formula: None,
                    },
                );
            }
            wb.sheets[0].page.landscape = true;
            wb.sheets[0].page.paper = 9;
        });

        // 1) Collab payslip preserves `row_breaks`, `landscape`, `fit_to_page` on both host and guest!
        host.ribbon_action("Payslip", &ctx);
        let mut d = host.dialogs.data.wps_data_dialog.take().unwrap();
        let p = d.payslip.as_mut().unwrap();
        p.records_per_page = 2;
        p.fit_to_width = true;
        p.spacer_rows = 1;
        p.settle(&host.split_view());
        host.start_payslip(p).unwrap();
        let output = p.job.take().unwrap().wait().unwrap();

        let styles_before = host.wb.styles.len();
        host.commit_payslip(d.document, output).unwrap();
        // Immediately after queueing (`entry_id == 0`), speculative styles MUST be rolled back!
        assert_eq!(
            host.wb.styles.len(),
            styles_before,
            "queued async room commit must roll back speculative local styles"
        );

        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
        });
        for (who, app) in [("host", &host), ("guest", &guest)] {
            let ps = &app.wb.sheets[1].page;
            assert!(ps.landscape, "{who}: landscape must survive collab sync");
            assert!(ps.fit_to_page && ps.fit_width == 1 && ps.fit_height == 0, "{who}: fit_to_width");
            assert_eq!(ps.row_breaks, vec![6], "{who}: row_breaks must survive collab sync");
        }

        // 2) Pre-interned styles AND cell_images roll back immediately when queued via commit_settled_tool_sheets
        //    (and late-join `prepare_sheets_for_room` flattens axis styles + enforces merge cap).
        let styles_before = host.wb.styles.len();
        let imgs_before = host.wb.cell_images.len();
        let mut too_many_merges = Sheet::new("MergeLimit");
        for r in 0..=(sheetcore::room_tx::MAX_SHEET_TAB_MERGES as u32) {
            too_many_merges.merges.push((r, 0, r, 1));
        }
        let err = host
            .commit_settled_tool_sheets(
                vec![too_many_merges],
                &sheetcore::style::StyleTable::default(),
                Default::default(),
                "超合并表",
                "失败",
                "done".into(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("合并单元格"), "expected clear merge-cap error, got: {err}");
        assert_eq!(host.wb.styles.len(), styles_before);
        assert_eq!(host.wb.cell_images.len(), imgs_before);

        // 3) PayslipPanel blocker itself flags >MAX_SHEET_TAB_IMAGES in collab rooms with clear UI error.
        let mut many_imgs_app = SheetApp::new_with_context(&ctx, None);
        many_imgs_app.wb.sheets[0].set(0, 0, wps_data::text_cell("姓名"));
        many_imgs_app.wb.sheets[0].set(0, 1, wps_data::text_cell("签章"));
        for r in 1..=(sheetcore::room_tx::MAX_SHEET_TAB_IMAGES as u32 + 1) {
            many_imgs_app.wb.sheets[0].set(r, 0, wps_data::text_cell(&format!("员工{r}")));
            many_imgs_app.wb.sheets[0].set(
                r,
                1,
                sheetcore::Cell {
                    value: Value::Empty,
                    formula: Some(format!("_xlfn.DISPIMG(\"IMG_{r}\",1)").into()),
                },
            );
        }
        many_imgs_app.ribbon_action("Payslip", &ctx);
        let mut d_many = many_imgs_app.dialogs.data.wps_data_dialog.take().unwrap();
        let pm = d_many.payslip.as_mut().unwrap();
        let mut view = many_imgs_app.split_view();
        view.room = true;
        pm.settle(&view);
        let block_err = pm.start(&view).unwrap_err();
        assert!(
            block_err.contains("单元格图片") || block_err.contains("embedded cell images"),
            "PayslipPanel blocker must catch image cap before commit, got: {block_err}"
        );

        // 4) Reconcile report-only commit in collab room runs prepare_sheets_for_room and rolls back
        //    speculative local styles when AppendMany queues asynchronously (`entry_id == 0`).
        let (mut rec_host, _rec_guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets[0].set(0, 0, wps_data::text_cell("姓名"));
            wb.sheets[0].set(0, 1, wps_data::text_cell("实发"));
            wb.sheets[0].set(1, 0, wps_data::text_cell("张三"));
            wb.sheets[0].set(1, 1, sheetcore::Cell { value: Value::Number(8000.0), formula: None });
            let mut s2 = Sheet::new("对照表");
            s2.set(0, 0, wps_data::text_cell("姓名"));
            s2.set(0, 1, wps_data::text_cell("实发"));
            s2.set(1, 0, wps_data::text_cell("张三"));
            s2.set(1, 1, sheetcore::Cell { value: Value::Number(8500.0), formula: None });
            wb.sheets.push(s2);
        });
        let rec_styles_before = rec_host.wb.styles.len();
        rec_host.ribbon_action("ReconcileTables", &ctx);
        let mut rd = rec_host.dialogs.data.wps_data_dialog.take().unwrap();
        let rp = rd.reconcile.as_mut().unwrap();
        rp.mark = false;
        rp.report = true;
        rp.settle(&rec_host.split_view());
        rec_host.commit_reconcile(rd.document, rp).unwrap();
        assert_eq!(
            rec_host.wb.styles.len(),
            rec_styles_before,
            "reconcile report-only queued collab commit must roll back speculative local styles"
        );
    }

    #[test]
    fn m11_payslip_and_reshape_refresh_on_merge_and_date_system_changes() {
        let _env = crate::test_env::TestEnv::new("m11-merges-datesys-stamp");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = &mut app.wb.sheets[0];
            sh.set(0, 0, wps_data::text_cell("姓名"));
            sh.set(0, 1, wps_data::text_cell("部门"));
            sh.set(0, 2, wps_data::text_cell("1月"));
            sh.set(1, 0, wps_data::text_cell("张三"));
            sh.set(1, 1, wps_data::text_cell("研发"));
            sh.set(1, 2, sheetcore::Cell { value: Value::Number(100.0), formula: None });
        }

        // 1) PayslipPanel invalidates SourceStamp + PlanKey on merges & date_system changes.
        app.ribbon_action("Payslip", &ctx);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let pp = d.payslip.as_mut().unwrap();
        pp.settle(&app.split_view());
        let w0 = pp.work_counts();

        app.wb.sheets[0].merges.merge_range(0, 0, 0, 1);
        pp.settle(&app.split_view());
        let w1 = pp.work_counts();
        assert!(w1.0 > w0.0 && w1.1 > w0.1, "PayslipPanel must re-scan on merge change");

        app.wb.date_system = sheetcore::model::DateSystem::D1904;
        pp.settle(&app.split_view());
        let w2 = pp.work_counts();
        assert!(w2.0 > w1.0 && w2.1 > w1.1, "PayslipPanel must re-scan on date_system change");

        // 2) ReshapePanel invalidates SourceStamp + PlanKey on merges & date_system changes.
        app.wb.sheets[0].merges.clear();
        app.wb.date_system = sheetcore::model::DateSystem::D1900;
        app.ribbon_action("TableReshape", &ctx);
        let mut d2 = app.dialogs.data.wps_data_dialog.take().unwrap();
        let rp = d2.reshape.as_mut().unwrap();
        rp.settle(&app.split_view());
        let r0 = rp.work_counts();

        app.wb.sheets[0].merges.merge_range(0, 0, 0, 1);
        rp.settle(&app.split_view());
        let r1 = rp.work_counts();
        assert!(r1.0 > r0.0 && r1.1 > r0.1, "ReshapePanel must re-scan on merge change");

        app.wb.date_system = sheetcore::model::DateSystem::D1904;
        rp.settle(&app.split_view());
        let r2 = rp.work_counts();
        assert!(r2.0 > r1.0 && r2.1 > r1.1, "ReshapePanel must re-scan on date_system change");
    }

    #[test]
    fn m11_wps_data_tools_reintroduced_images_clear_retired_update_catalog_and_rollback_cleanly() {
        let _env = crate::test_env::TestEnv::new("m11-wps-data-tools-retired");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.retired_cell_images.insert("IMG_REINTRO".into());
        let existing_dup = sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 1, 1, 1, 1]),
            ext: "png".into(),
            alt: "existing".into(),
            width: 4,
            height: 4,
        };
        app.wb.cell_images.insert("IMG_DUP".into(), existing_dup.clone());
        app.wb.cell_image_catalog.insert("IMG_DUP".into());

        let mut incoming_images = sheetcore::cell_images::Assets::new();
        incoming_images.insert(
            "IMG_REINTRO".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 2, 2, 2, 2]),
                ext: "png".into(),
                alt: "reintro".into(),
                width: 4,
                height: 4,
            },
        );
        incoming_images.insert(
            "IMG_DUP".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 3, 3, 3, 3]),
                ext: "png".into(),
                alt: "new-dup".into(),
                width: 4,
                height: 4,
            },
        );
        let mut sh = sheetcore::Sheet::new("ToolOut");
        sh.set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("IMG_REINTRO",1)"#.into()),
            },
        );
        sh.set(
            1,
            0,
            sheetcore::model::Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("IMG_DUP",1)"#.into()),
            },
        );

        // 1) Failed commit (empty sheets -> NoOp) must restore retired_cell_images & catalog cleanly!
        let styles = sheetcore::style::StyleTable::default();
        assert!(
            app.commit_settled_tool_sheets(
                Vec::new(),
                &styles,
                incoming_images.clone(),
                "失败回滚",
                "失败",
                "ok".into(),
            )
            .is_err()
        );
        assert!(app.wb.retired_cell_images.contains("IMG_REINTRO"));
        assert!(!app.wb.cell_images.contains_key("IMG_REINTRO"));
        assert!(!app.wb.cell_image_catalog.contains("IMG_REINTRO"));
        assert!(!app.wb.cell_images.contains_key("IMG_DUP_2"));

        // 2) Successful commit clears retired_cell_images, updates catalog, and remaps colliding ID.
        app.commit_settled_tool_sheets(
            vec![sh],
            &styles,
            incoming_images,
            "工具导入",
            "失败",
            "ok".into(),
        )
        .unwrap();
        assert!(!app.wb.retired_cell_images.contains("IMG_REINTRO"));
        assert!(app.wb.cell_images.contains_key("IMG_REINTRO"));
        assert!(app.wb.cell_image_catalog.contains("IMG_REINTRO"));
        assert_eq!(app.wb.cell_images.get("IMG_DUP"), Some(&existing_dup));
        assert_eq!(
            app.wb.cell_images.get("IMG_DUP_2").map(|i| i.alt.as_str()),
            Some("new-dup")
        );
        assert!(app.wb.cell_image_catalog.contains("IMG_DUP_2"));
        let added = app.wb.sheets.last().unwrap();
        assert_eq!(added.formula_of(1, 0), Some(r#"=DISPIMG("IMG_DUP_2",1)"#));
    }
}

#[cfg(test)]
mod m5p2b_s_view;

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use crate::app_state::StatusLevel;
    use crate::i18n::{self, AppLang};
    use crate::test_env::TestEnv;
    use sheetcore::batch_convert::{
        BatchResult, BatchSummary, ConvertFormat, ConvertInput, FileRecord, FileStatus,
    };

    struct LangGuard(AppLang);

    impl LangGuard {
        fn set(lang: AppLang) -> Self {
            let prev = i18n::current_lang();
            i18n::set_current_lang(lang);
            Self(prev)
        }
    }

    impl Drop for LangGuard {
        fn drop(&mut self) {
            i18n::set_current_lang(self.0);
        }
    }

    #[test]
    fn m5p3b_1180_batch_convert_report_status_level_follows_counts_in_zh_and_en() {
        let env = TestEnv::new("m5p3b-1180-convert-report-level");
        env.sc("SC_AUTO_SHARE", "0");

        for lang in [AppLang::ZhCn, AppLang::EnUs] {
            for (case, succeeded, failed, cancelled, expected_level, expected_notice) in [
                ("zero_fail", 2usize, 0usize, false, StatusLevel::Info, None),
                (
                    "has_fail",
                    1usize,
                    1usize,
                    false,
                    StatusLevel::Warn,
                    Some(StatusLevel::Warn),
                ),
                (
                    "cancelled",
                    1usize,
                    0usize,
                    true,
                    StatusLevel::Warn,
                    Some(StatusLevel::Warn),
                ),
            ] {
                let ctx = egui::Context::default();
                let mut app = SheetApp::new_with_context(&ctx, None);
                let _lang_guard = LangGuard::set(lang);
                app.app.prefs.lang = lang as u8;
                app.workspace.show_start = false;
                app.workspace.has_open_workbook = true;
                app.app.autosave = false;
                app.doc.collab.auto_share = false;

                let out_dir = env.path(&format!("out_{lang:?}_{case}"));
                let mut records = Vec::new();
                for i in 0..succeeded {
                    records.push(FileRecord {
                        input: ConvertInput::from_path(
                            PathBuf::from(format!("ok_{i}.csv")),
                            PathBuf::new(),
                        ),
                        status: FileStatus::Done {
                            outputs: vec![out_dir.join(format!("ok_{i}.xlsx"))],
                            elapsed_ms: 5,
                        },
                    });
                }
                for i in 0..failed {
                    records.push(FileRecord {
                        input: ConvertInput::from_path(
                            PathBuf::from(format!("bad_{i}.xlsx")),
                            PathBuf::new(),
                        ),
                        status: FileStatus::Failed("文件已损坏".into()),
                    });
                }

                let mut panel = ConvertPanel::new(Some(out_dir.clone()));
                panel.set_result_for_test(BatchResult {
                    records,
                    summary: BatchSummary {
                        total: succeeded + failed,
                        succeeded,
                        skipped: 0,
                        failed,
                        pending: 0,
                        output_files: succeeded,
                        total_elapsed_ms: 12,
                        cancelled,
                    },
                    output_dir: out_dir,
                    format: ConvertFormat::Xlsx,
                });

                let output = panel.build_report_output().expect("report output");
                app.app.feedback.note_input(10.0_f64);
                app.commit_convert_report(app.doc_uid, output)
                    .expect("report sheet commit must succeed");
                assert_eq!(app.wb.sheets.len(), 2, "report sheet must be inserted");

                let notice = app.app.take_action_notice(&app.status, 10.1_f64);
                assert_eq!(
                    app.app.status_level, expected_level,
                    "lang={lang:?} case={case} status={}",
                    app.status
                );
                assert_eq!(
                    notice.as_ref().map(|n| n.level),
                    expected_notice,
                    "lang={lang:?} case={case} status={}",
                    app.status
                );
            }
        }
    }
}
