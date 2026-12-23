mod lookup;
mod pair;
mod reconcile;
mod split;
mod text_batch;

use crate::SheetApp;
use anyhow::{Result, ensure};
use eframe::egui;
use lookup::{LookupEvent, LookupPanel};
use pair::{FileRequest, OtherSource};
use reconcile::{ReconcileEvent, ReconcilePanel};
use sheetcore::model::{Sheet, Value};
use sheetcore::wps_data;
use split::{SplitEvent, SplitOutput, SplitPanel, SplitTarget, SplitView};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};
use text_batch::{TextBatchEvent, TextBatchPanel};

enum WpsBgOutput {
    Merge {
        sheet: Sheet,
        styles: sheetcore::style::StyleTable,
        assets: sheetcore::cell_images::Assets,
    },
}

struct WpsBgJob {
    rx: mpsc::Receiver<Result<WpsBgOutput, String>>,
    label: String,
}

#[derive(Default)]
pub(super) struct ToolsDialog {
    document: u64,
    action: String,
    sheets: Vec<u64>,
    files: Vec<PathBuf>,
    split: Option<Box<SplitPanel>>,
    lookup: Option<Box<LookupPanel>>,
    reconcile: Option<Box<ReconcilePanel>>,
    text: Option<Box<TextBatchPanel>>,
    prefix: String,
    management: u8,
    error: String,
    bg_job: Option<WpsBgJob>,
}

impl SheetApp {
    pub(super) fn open_data_tool(&mut self, action: &str) {
        if !self.finish_pending_edit() {
            return;
        }
        if matches!(action, "IdBirthday" | "IdSex" | "IdCheck") {
            let label = match action {
                "IdBirthday" => "出生日期",
                "IdSex" => "性别",
                _ => "校验结果",
            };
            let mut report = Sheet::new(&format!("身份证{label}"));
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
        let split = (action == "SplitTable").then(|| {
            let folder = self.wb.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
            Box::new(SplitPanel::new(current, self.sel, folder))
        });
        let lookup = (action == "LookupFill")
            .then(|| Box::new(LookupPanel::new(current, self.sel, &self.split_view())));
        let reconcile = (action == "ReconcileTables")
            .then(|| Box::new(ReconcilePanel::new(current, self.sel, &self.split_view())));
        self.dialogs.data.wps_data_dialog = Some(ToolsDialog {
            document: self.doc_uid,
            action: action.into(),
            sheets: visible,
            split,
            lookup,
            reconcile,
            text: (action == "TextBatch").then(Box::default),
            ..Default::default()
        });
    }

    fn transform_chinese_cells(&mut self, action: &str) -> Result<usize> {
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        let sheet = self.wb.sheet(self.sheet_idx);
        let rects = self.sel_rects();
        let mut writes = Vec::new();
        for (p, cell) in sheet.iter() {
            if sheet.hidden_rows.contains(&p.row) || !rects
                .iter()
                .any(|&(r, c, rr, cc)| r <= p.row && p.row <= rr && c <= p.col && p.col <= cc)
            {
                continue;
            }
            let raw = sheetcore::style::format_value(&cell.value, "");
            let result = match action {
                "RmbText" => match cell.value {
                    Value::Number(n) if n.is_finite() => {
                        Some(sheetcore::dbnum::format_rmb_upper(n))
                    }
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

    fn run_data_dialog(&mut self, d: &ToolsDialog) -> Result<()> {
        ensure!(d.document == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        match d.action.as_str() {
            "MergeTables" => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                let mut extra = vec![];
                for path in &d.files {
                    let (mut book, diag) = sheetcore::xlsx::load_diag(path)?;
                    ensure!(!diag.has_fatal(), "无法完整读取 {}：{}", path.display(), diag.summary());
                    if book.calc_pending {
                        sheetcore::formula::recalc_all(&mut book);
                    }
                    extra.push((path.display().to_string(), book));
                }
                let title = self.tab_title(self.workspace.active_tab);
                let mut assets = self.wb.cell_images.clone();
                let mut inputs = Vec::new();
                let mut current = std::borrow::Cow::Borrowed(&self.wb);
                if !current.calc_manual && (current.calc_pending || self.tasks.recalc_pending()) {
                    sheetcore::formula::recalc_all(current.to_mut());
                }
                for (si, sheet) in current.sheets.iter().enumerate() {
                    if d.sheets.contains(&sheet.identity) && !sheet.hidden {
                        inputs.push((
                            title.as_str(),
                            wps_data::image_value_sheet(&current, si, &mut assets),
                            &current.styles,
                            current.date_system,
                        ));
                    }
                }
                for (label, book) in &extra {
                    let filename = Path::new(label)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(label);
                    for (si, _) in book.sheets.iter().enumerate().filter(|(_, s)| !s.hidden) {
                        inputs.push((
                            filename,
                            wps_data::image_value_sheet(book, si, &mut assets),
                            &book.styles,
                            book.date_system,
                        ));
                    }
                }
                let sources = inputs
                    .iter()
                    .map(|(title, sh, styles, epoch)| (*title, sh.as_ref(), *styles, *epoch))
                    .collect::<Vec<_>>();
                let mut styles = self.wb.styles.clone();
                let sheet = wps_data::merge_tables(&sources, &mut styles, self.wb.date_system)?;
                self.wb.styles = styles;
                self.wb.cell_images = assets;
                self.add_tool_sheets(vec![sheet], "已生成合并总表")
            }
            "ManageWorksheets" => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                ensure!(!d.sheets.is_empty(), "请选择工作表");
                if d.management == 3 {
                    let mut used: HashSet<String> = self
                        .wb
                        .sheets
                        .iter()
                        .map(|s| s.name.to_lowercase())
                        .collect();
                    let mut next_to = self.wb.sheets.len();
                    let mut ops = Vec::with_capacity(d.sheets.len());
                    for &id in &d.sheets {
                        let i = self
                            .wb
                            .sheets
                            .iter()
                            .position(|s| s.identity == id)
                            .ok_or_else(|| anyhow::anyhow!("工作表已被删除"))?;
                        let base = self.wb.sheets[i].name.clone();
                        let new_name = wps_data::unique_sheet_name(&format!("{base} (2)"), &mut used);
                        ops.push(sheetcore::tx::SheetTabOp::Duplicate {
                            from: i,
                            from_name: base,
                            to: next_to,
                            new_name,
                        });
                        next_to += 1;
                    }
                    if self.net.is_some() {
                        self.submit_room_sheet_tab_ops(ops, Some("批量复制工作表"))
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                        return Ok(());
                    }
                    if ops.len() > 1 {
                        let patch = sheetcore::tx::SheetTabPatch::prepare_ops(&self.wb, ops)
                            .ok_or_else(|| anyhow::anyhow!("工作表批量复制无效或名称冲突"))?;
                        self.execute_local_tx(
                            sheetcore::tx::TxIntent::from_local_sheet_tab_patch(Arc::new(patch)),
                            Some("批量复制工作表".into()),
                            (self.sheet_idx, self.sel.0, self.sel.1),
                        )
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                        self.status = "已批量复制所选工作表".into();
                        return Ok(());
                    }
                    for &id in &d.sheets {
                        let i = self
                            .wb
                            .sheets
                            .iter()
                            .position(|s| s.identity == id)
                            .ok_or_else(|| anyhow::anyhow!("工作表已被删除"))?;
                        ensure!(
                            self.copy_sheet_to(i, self.wb.sheets.len()),
                            "{}",
                            self.status
                        );
                    }
                    self.status = "已批量复制所选工作表".into();
                    return Ok(());
                }
                ensure!(!d.prefix.trim().is_empty(), "请填写名称");
                let ids: HashSet<_> = d.sheets.iter().copied().collect();
                let mut used: HashSet<_> = self
                    .wb
                    .sheets
                    .iter()
                    .map(|s| s.name.to_lowercase())
                    .collect();
                let mut plan = vec![];
                for (i, sh) in self
                    .wb
                    .sheets
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| ids.contains(&s.identity))
                {
                    let proposed = match d.management {
                        1 => format!("{}{}", sh.name, d.prefix),
                        2 => format!("{}{:02}", d.prefix, plan.len() + 1),
                        _ => format!("{}{}", d.prefix, sh.name),
                    };
                    let new = wps_data::unique_sheet_name(&proposed, &mut used);
                    plan.push((i, new));
                }
                let ops: Vec<sheetcore::tx::SheetTabOp> = plan
                    .iter()
                    .filter_map(|(index, new_name)| {
                        let old_name = self.wb.sheets.get(*index)?.name.clone();
                        (old_name != *new_name).then_some(sheetcore::tx::SheetTabOp::Rename {
                            index: *index,
                            old_name,
                            new_name: new_name.clone(),
                        })
                    })
                    .collect();
                if self.net.is_some() {
                    if !ops.is_empty() {
                        self.submit_room_sheet_tab_ops(ops, Some("批量重命名工作表"))
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                    }
                    return Ok(());
                }
                if ops.len() > 1 {
                    let patch = sheetcore::tx::SheetTabPatch::prepare_ops(&self.wb, ops)
                        .ok_or_else(|| anyhow::anyhow!("批量重命名无效或名称冲突"))?;
                    self.execute_local_tx(
                        sheetcore::tx::TxIntent::from_local_sheet_tab_patch(Arc::new(patch)),
                        Some("批量重命名".into()),
                        (self.sheet_idx, self.sel.0, self.sel.1),
                    )
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    self.status = "已批量重命名工作表".into();
                    return Ok(());
                }
                for (index, name) in plan {
                    self.execute_local_tx(
                        sheetcore::tx::TxIntent::from_sheet_tab(
                            sheetcore::tx::SheetTabIntent::Rename { index, name },
                        ),
                        Some("批量重命名".into()),
                        (self.sheet_idx, self.sel.0, self.sel.1),
                    )
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                }
                self.status = "已批量重命名工作表".into();
                Ok(())
            }
            _ => anyhow::bail!("未知工作表工具"),
        }
    }

    fn start_wps_bg_job(&mut self, d: &ToolsDialog) -> Result<WpsBgJob> {
        ensure!(d.document == self.doc_uid, "操作所属工作簿已切换");
        ensure!(self.finish_pending_edit(), "{}", self.status);
        match d.action.as_str() {
            "MergeTables" => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                let title = self.tab_title(self.workspace.active_tab);
                let selected_ids = d.sheets.clone();
                let files = d.files.clone();
                let wb_snap = self.wb.clone();
                let needs_recalc = !wb_snap.calc_manual
                    && (wb_snap.calc_pending || self.tasks.has_pending_calculation(false));
                let (tx, rx) = mpsc::channel();
                let asker = self.data_tool_asker();
                crate::bg_gate::spawn_named("cellan-wps-data-tools", move || {
                    let res = wps_data::merge_workbooks_with_external_files(
                        wb_snap,
                        &title,
                        &selected_ids,
                        &files,
                        needs_recalc,
                        &|path, wrong| asker.ask(path, wrong),
                    )
                    .map(|(sheet, styles, assets)| WpsBgOutput::Merge {
                        sheet,
                        styles,
                        assets,
                    })
                    .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(res);
                });
                Ok(WpsBgJob {
                    rx,
                    label: "正在后台合并多表…".into(),
                })
            }
            _ => anyhow::bail!("不支持后台执行该工作表工具"),
        }
    }

    fn commit_wps_bg_output(&mut self, doc_uid: u64, output: WpsBgOutput) -> Result<()> {
        ensure!(doc_uid == self.doc_uid, "操作所属工作簿已切换");
        match output {
            WpsBgOutput::Merge {
                mut sheet,
                styles,
                assets,
            } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                // Remap output sheet styles into live `self.wb.styles` and merge only new image
                // assets so concurrent styles/images added while the worker ran are never clobbered.
                self.wb.remap_sheet_styles_from(&mut sheet, &styles);
                for (id, asset) in assets {
                    self.wb.cell_images.entry(id).or_insert(asset);
                }
                self.add_tool_sheets(vec![sheet], "已生成合并总表")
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
                let mut dialog = rfd::FileDialog::new();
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
            return Err(self.status.clone());
        }
        panel.start(&self.split_view())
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
                ensure!(self.can_change_sheets(), "{}", self.status);
                // 后台执行期间可能有人加了样式或同名表，按当前状态换算。
                let sheets = sheetcore::sheet_split::settle_sheets(
                    sheets,
                    &styles,
                    &self.wb.sheets,
                    &mut self.wb.styles,
                );
                for (id, image) in images {
                    self.wb.cell_images.entry(id).or_insert(image);
                }
                let count = sheets.len();
                self.execute_local_tx(
                    sheetcore::tx::TxIntent::from_sheet_tab(
                        sheetcore::tx::SheetTabIntent::AppendMany { sheets },
                    ),
                    Some("拆分工作表".into()),
                    (self.sheet_idx, self.sel.0, self.sel.1),
                )
                .map_err(|e| match e {
                    sheetcore::tx::TxError::CollabRejected => anyhow::anyhow!("{}", self.status),
                    e => anyhow::anyhow!("未能加入结果表：{e:?}"),
                })?;
                if self.net.is_none() {
                    self.status = format!("已拆成 {count} 张表，共 {rows} 行");
                }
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
                let mut dialog = rfd::FileDialog::new().add_filter(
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
        let same = |p: &PathBuf| crate::recent::same(p, &path);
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
        // 后台核对期间可能有人加了样式或同名表，按当前状态换算。
        let sheets = if work.report {
            sheetcore::sheet_split::settle_sheets(
                plan.reports.clone(),
                &plan.styles,
                &self.wb.sheets,
                &mut styles,
            )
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
        let append = |app: &mut Self| -> Result<()> {
            if sheets.is_empty() {
                return Ok(());
            }
            let intent = TxIntent::from_sheet_tab(SheetTabIntent::AppendMany { sheets });
            app.execute_local_tx(intent, Some("两表核对结果".into()), focus)
                .map(|_| ())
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
            if let Err(e) = append(self) {
                if !work.mark {
                    self.wb.styles = previous;
                    return Err(e);
                }
                self.status = format!("已在原表标色，结果表没有加上：{e}");
            }
            return Ok(());
        }
        if let Err(e) = append(self) {
            self.wb.styles = previous;
            return Err(e);
        }
        if let Some(prepared) = prepared {
            self.commit_sheet_batches(prepared, LABEL, focus).map_err(|e| explain(self, e))?;
        }
        self.status = done;
        Ok(())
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

    pub(super) fn show_wps_data_tools(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.wps_data_dialog.take() else {
            return;
        };
        if d.document != self.doc_uid {
            return;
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
        if d.text.is_some() {
            return self.show_text_batch_panel(ctx, d);
        }
        if let Some(job) = d.bg_job.take() {
            match job.rx.try_recv() {
                Ok(Ok(output)) => match self.commit_wps_bg_output(d.document, output) {
                    Ok(()) => return,
                    Err(e) => d.error = e.to_string(),
                },
                Ok(Err(msg)) => {
                    d.error = msg;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    d.error = "后台任务意外中断".into();
                }
                Err(mpsc::TryRecvError::Empty) => {
                    d.bg_job = Some(job);
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
            }
        }
        let busy_label = d.bg_job.as_ref().map(|j| j.label.clone());
        let is_busy = busy_label.is_some();
        let en = crate::i18n::is_en();
        let title = if en {
            match d.action.as_str() {
                "MergeTables" => "Merge Worksheets",
                _ => "Batch Worksheet Manager",
            }
        } else {
            match d.action.as_str() {
                "MergeTables" => "合并多表",
                _ => "批量工作表管理",
            }
        };
        let visible: Vec<_> = self
            .wb
            .sheets
            .iter()
            .filter(|s| !s.hidden)
            .map(|s| (s.identity, s.name.as_str()))
            .collect();
        let mut open = true;
        let mut apply = false;
        crate::ui_kit::window(ctx, title, if en { 460.0_f32 } else { 440.0_f32 })
            .open(&mut open)
            .show(ctx, |ui| {
                if matches!(d.action.as_str(), "MergeTables" | "ManageWorksheets") {
                    crate::ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("wps_dt_sheets_scroll")
                        .max_height(170.)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for &(id, name) in &visible {
                                let mut on = d.sheets.contains(&id);
                                if ui.checkbox(&mut on, name).changed() {
                                    if on {
                                        d.sheets.push(id)
                                    } else {
                                        d.sheets.retain(|&old| old != id)
                                    }
                                }
                            }
                        });
                }
                if d.action == "MergeTables" {
                    ui.label(if en {
                        "Merge data by header row column names, including source workbook and sheet name."
                    } else {
                        "按首行字段名合并数据值，附来源工作簿和表名。"
                    });
                    if crate::ui_kit::compact_button(ui, if en { "Add Workbooks..." } else { "添加其他工作簿…" })
                        .clicked()
                    {
                        if let Some(paths) = rfd::FileDialog::new()
                            .add_filter("Excel", &["xlsx", "xlsm", "xls"])
                            .pick_files()
                        {
                            for p in paths {
                                if !d.files.contains(&p) {
                                    d.files.push(p);
                                }
                            }
                        }
                    }
                    let mut remove = None;
                    if !d.files.is_empty() {
                        crate::ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("wps_merge_files_scroll")
                            .max_height(140.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (i, p) in d.files.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.label(p.file_name().unwrap_or_default().to_string_lossy());
                                        if crate::ui_kit::small_action(ui, if en { "Remove" } else { "移除" }).clicked() {
                                            remove = Some(i)
                                        }
                                    });
                                }
                            });
                    }
                    if let Some(i) = remove {
                        d.files.remove(i);
                    }
                } else {
                    let modes = if en {
                        ["Add Prefix", "Add Suffix", "Numbered", "Duplicate Sheets"]
                    } else {
                        ["加前缀", "加后缀", "编号命名", "复制工作表"]
                    };
                    ui.horizontal_wrapped(|ui| {
                        for (i, name) in modes.iter().enumerate() {
                            ui.radio_value(&mut d.management, i as u8, *name);
                        }
                    });
                    if d.management != 3 {
                        ui.label(if en { "Name" } else { "名称" });
                        let resp = crate::ui_kit::text_input(
                            ui,
                            &mut d.prefix,
                            if en {
                                "Enter sheet name prefix / suffix"
                            } else {
                                "输入工作表名称前缀/后缀"
                            },
                        );
                        crate::ui_kit::autofocus(ui, &resp);
                    }
                }
                if let Some(ref msg) = busy_label {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(msg);
                    });
                }
                if !d.error.is_empty() {
                    ui.colored_label(crate::theme::palette().err_fg, &d.error);
                }
                let (ok, cancel) = crate::ui_kit::footer_ok_cancel(
                    ui,
                    if en { "Run" } else { "执行" },
                    !is_busy,
                    if en { "Cancel" } else { "取消" },
                );
                apply = ok && !is_busy;
                if cancel {
                    open = false;
                }
            });
        if apply {
            d.error.clear();
            if d.action == "MergeTables" {
                match self.start_wps_bg_job(&d) {
                    Ok(job) => {
                        d.bg_job = Some(job);
                        ctx.request_repaint_after(std::time::Duration::from_millis(50));
                    }
                    Err(e) => d.error = e.to_string(),
                }
            } else {
                match self.run_data_dialog(&d) {
                    Ok(()) => return,
                    Err(e) => d.error = e.to_string(),
                }
            }
        }
        if open {
            self.dialogs.data.wps_data_dialog = Some(d);
        }
    }
}

#[cfg(test)]
mod lookup_tests;
#[cfg(test)]
mod other_file_tests;
#[cfg(test)]
mod reconcile_tests;
#[cfg(test)]
pub(crate) mod split_tests;
#[cfg(test)]
pub(crate) mod text_batch_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::Workbook;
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
        app.ribbon_action("MergeTables", &ctx);
        let mut dialog = app.dialogs.data.wps_data_dialog.take().unwrap();
        dialog.sheets.clear();
        dialog.files.push(source.clone());
        app.run_data_dialog(&dialog).unwrap();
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
        app.ribbon_action("MergeTables", &ctx);
        let mut dlg = app.dialogs.data.wps_data_dialog.take().unwrap();
        let mut external = Workbook::new_blank();
        external.sheets[0].name = "外部采购".into();
        external.sheets[0].set(0, 0, wps_data::text_cell("金额"));
        external.sheets[0].set(1, 0, wps_data::text_cell("295"));
        let extra = env.path("外部.xlsx");
        sheetcore::xlsx::save_atomic(&extra, &external).unwrap();
        dlg.files.push(extra);
        app.run_data_dialog(&dlg).unwrap();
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
        app.ribbon_action("ManageWorksheets", &ctx);
        let mut manage = app.dialogs.data.wps_data_dialog.take().unwrap();
        manage.sheets = vec![app.wb.sheets[0].identity, app.wb.sheets[1].identity];
        manage.prefix = "台账".into();
        manage.management = 2;
        app.run_data_dialog(&manage).unwrap();
        assert_eq!(
            (&*app.wb.sheets[0].name, &*app.wb.sheets[1].name),
            ("台账01", "台账02")
        );
        manage.management = 3;
        app.run_data_dialog(&manage).unwrap();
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
    }
}
