use crate::SheetApp;
use anyhow::{Result, ensure};
use eframe::egui;
use sheetcore::model::{Sheet, Value, Workbook};
use sheetcore::wps_data;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};

enum WpsBgOutput {
    Merge {
        sheet: Sheet,
        styles: sheetcore::style::StyleTable,
        assets: sheetcore::cell_images::Assets,
    },
    SplitInsert {
        sheets: Vec<Sheet>,
        styles: sheetcore::style::StyleTable,
    },
    SplitExport {
        count: usize,
        loc: PathBuf,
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
    folder: Option<PathBuf>,
    left: u64,
    right: u64,
    key: u32,
    other_key: u32,
    split_files: bool,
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
        let left = self.wb.sheets[self.sheet_idx].identity;
        self.dialogs.data.wps_data_dialog = Some(ToolsDialog {
            document: self.doc_uid,
            action: action.into(),
            left,
            right: visible
                .iter()
                .copied()
                .find(|&id| id != left)
                .unwrap_or(left),
            sheets: visible,
            key: self.sel.1,
            other_key: self.sel.1,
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
                    sheet,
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
        let sheet_index = |id| {
            self.wb
                .sheets
                .iter()
                .position(|s| s.identity == id && !s.hidden)
                .ok_or_else(|| anyhow::anyhow!("所选工作表已被删除或隐藏"))
        };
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
            "SplitTable" => {
                let idx = sheet_index(d.left)?;
                let mut assets = self.wb.cell_images.clone();
                let sh = wps_data::image_value_sheet(&self.wb, idx, &mut assets);
                let mut styles = self.wb.styles.clone();
                let mut names = HashSet::new();
                let sheets =
                    wps_data::split_table(&sh, d.key, &self.wb.styles, &mut styles, &mut names)?;
                if d.split_files {
                    let folder = d
                        .folder
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("请选择输出目录"))?;
                    let count = sheets.len();
                    let loc = export_sheets(folder, sheets, &styles, self.wb.date_system, &assets)?;
                    self.status = format!("已导出 {count} 个文件到 {}", loc.display());
                    Ok(())
                } else {
                    ensure!(self.can_change_sheets(), "{}", self.status);
                    self.wb.styles = styles;
                    self.add_tool_sheets(sheets, "已按列拆分工作表")
                }
            }
            "ReconcileTables" => {
                let (a, b) = (sheet_index(d.left)?, sheet_index(d.right)?);
                ensure!(a != b, "请选择两张不同的工作表");
                ensure!(self.can_change_sheets(), "{}", self.status);
                let mut styles = self.wb.styles.clone();
                let report = wps_data::reconcile(
                    &self.wb.sheets[a],
                    d.key,
                    &self.wb.sheets[b],
                    d.other_key,
                    &mut styles,
                )?;
                self.wb.styles = styles;
                self.add_tool_sheets(vec![report], "已生成核对差异")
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
                std::thread::spawn(move || {
                    let res = wps_data::merge_workbooks_with_external_files(
                        wb_snap,
                        &title,
                        &selected_ids,
                        &files,
                        needs_recalc,
                    )
                    .map(|(sheet, styles, assets)| WpsBgOutput::Merge {
                        sheet,
                        styles,
                        assets,
                    })
                    .map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                Ok(WpsBgJob {
                    rx,
                    label: "正在后台合并多表…".into(),
                })
            }
            "SplitTable" => {
                let idx = self
                    .wb
                    .sheets
                    .iter()
                    .position(|s| s.identity == d.left && !s.hidden)
                    .ok_or_else(|| anyhow::anyhow!("所选工作表已被删除或隐藏"))?;
                if d.split_files {
                    ensure!(d.folder.is_some(), "请选择输出目录");
                } else {
                    ensure!(self.can_change_sheets(), "{}", self.status);
                }
                let wb_snap = self.wb.clone();
                let key = d.key;
                let split_files = d.split_files;
                let folder = d.folder.clone();
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let res = (|| -> Result<WpsBgOutput> {
                        let mut assets = wb_snap.cell_images.clone();
                        let sh = wps_data::image_value_sheet(&wb_snap, idx, &mut assets);
                        let mut styles = wb_snap.styles.clone();
                        let mut names = HashSet::new();
                        let sheets = wps_data::split_table(
                            &sh,
                            key,
                            &wb_snap.styles,
                            &mut styles,
                            &mut names,
                        )?;
                        if split_files {
                            let folder = folder.ok_or_else(|| anyhow::anyhow!("请选择输出目录"))?;
                            let count = sheets.len();
                            let loc = export_sheets(
                                &folder,
                                sheets,
                                &styles,
                                wb_snap.date_system,
                                &assets,
                            )?;
                            Ok(WpsBgOutput::SplitExport { count, loc })
                        } else {
                            Ok(WpsBgOutput::SplitInsert { sheets, styles })
                        }
                    })()
                    .map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                Ok(WpsBgJob {
                    rx,
                    label: if d.split_files {
                        "正在后台拆分并导出文件…".into()
                    } else {
                        "正在后台按列拆分工作表…".into()
                    },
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
            WpsBgOutput::SplitInsert { mut sheets, styles } => {
                ensure!(self.can_change_sheets(), "{}", self.status);
                for sh in sheets.iter_mut() {
                    self.wb.remap_sheet_styles_from(sh, &styles);
                }
                self.add_tool_sheets(sheets, "已按列拆分工作表")
            }
            WpsBgOutput::SplitExport { count, loc } => {
                self.status = format!("已导出 {count} 个文件到 {}", loc.display());
                Ok(())
            }
        }
    }

    pub(super) fn show_wps_data_tools(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.wps_data_dialog.take() else {
            return;
        };
        if d.document != self.doc_uid {
            return;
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
                "SplitTable" => "Split by Column",
                "ReconcileTables" => "Reconcile Two Sheets",
                _ => "Batch Worksheet Manager",
            }
        } else {
            match d.action.as_str() {
                "MergeTables" => "合并多表",
                "SplitTable" => "按列拆分",
                "ReconcileTables" => "两表核对",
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
                } else if d.action == "ManageWorksheets" {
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
                } else {
                    let select =
                        |ui: &mut egui::Ui, label: &str, id: &mut u64, col: &mut u32| {
                            let current = visible.iter().find(|(i, _)| i == id).map_or("", |v| v.1);
                            ui.horizontal(|ui| {
                                ui.label(label);
                                let _ = crate::ui_kit::combo_box_custom(
                                    ui,
                                    ("wps_dt_sheet", label),
                                    current,
                                    240.0,
                                    |ui, close| {
                                        for &(i, n) in &visible {
                                            if crate::ui_kit::combo_option_row(ui, n, *id == i, 228.0)
                                                .clicked()
                                            {
                                                *id = i;
                                                *close = true;
                                            }
                                        }
                                    },
                                );
                            });
                            if let Some(sh) = self.wb.sheets.iter().find(|s| s.identity == *id) {
                                if let Some((row, first, _, last)) = sh.used_bounds() {
                                    *col = (*col).clamp(first, last);
                                    let caption = |c| {
                                        format!(
                                            "{} · {}",
                                            sheetcore::model::col_label(c),
                                            sheetcore::style::format_cell_display(
                                                sh,
                                                &self.wb.styles,
                                                self.wb.date_system,
                                                row,
                                                c,
                                            )
                                        )
                                    };
                                    let cur_cap = caption(*col);
                                    ui.horizontal(|ui| {
                                        ui.label(if en {
                                            format!("{label} Column")
                                        } else {
                                            format!("{label}列")
                                        });
                                        let _ = crate::ui_kit::combo_box_custom(
                                            ui,
                                            ("wps_dt_col", label),
                                            &cur_cap,
                                            240.0,
                                            |ui, close| {
                                                for c in first..=last {
                                                    let cap = caption(c);
                                                    if crate::ui_kit::combo_option_row(
                                                        ui,
                                                        &cap,
                                                        *col == c,
                                                        228.0,
                                                    )
                                                    .clicked()
                                                    {
                                                        *col = c;
                                                        *close = true;
                                                    }
                                                }
                                            },
                                        );
                                    });
                                }
                            }
                        };
                    select(
                        ui,
                        if d.action == "SplitTable" {
                            if en { "Source Sheet" } else { "源表" }
                        } else if en {
                            "Left Sheet"
                        } else {
                            "左表"
                        },
                        &mut d.left,
                        &mut d.key,
                    );
                    if d.action == "ReconcileTables" {
                        select(
                            ui,
                            if en { "Right Sheet" } else { "右表" },
                            &mut d.right,
                            &mut d.other_key,
                        );
                    } else {
                        ui.radio_value(
                            &mut d.split_files,
                            false,
                            if en {
                                "Split into worksheets in this workbook"
                            } else {
                                "拆分到本工作簿的多个工作表"
                            },
                        );
                        ui.radio_value(
                            &mut d.split_files,
                            true,
                            if en {
                                "Split into separate XLSX files"
                            } else {
                                "拆分成多个 XLSX 文件"
                            },
                        );
                        if d.split_files
                            && crate::ui_kit::compact_button(ui, if en {
                                    "Choose Output Folder..."
                                } else {
                                    "选择输出目录…"
                                })
                                .clicked()
                        {
                            d.folder = rfd::FileDialog::new().pick_folder();
                        }
                        if let Some(p) = &d.folder {
                            ui.label(p.display().to_string());
                        }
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
            if matches!(d.action.as_str(), "MergeTables" | "SplitTable") {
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

/// All files are written into a fresh directory, so existing customer files are never replaced.
fn export_sheets(
    folder: &Path,
    sheets: Vec<Sheet>,
    styles: &sheetcore::style::StyleTable,
    date: sheetcore::model::DateSystem,
    assets: &sheetcore::cell_images::Assets,
) -> Result<PathBuf> {
    sheetcore::xlsx::export_folder(folder, "拆分结果", 1, |stage| {
        for (i, sh) in sheets.into_iter().enumerate() {
            let safe: String = sh
                .name
                .chars()
                .map(|c| {
                    if r#"<>:"/\|?*"#.contains(c) || c.is_control() {
                        '_'
                    } else {
                        c
                    }
                })
                .collect();
            let file = stage.join(format!(
                "{:03}-{}.xlsx",
                i + 1,
                safe.trim_end_matches([' ', '.'])
            ));
            let mut book = Workbook::new_blank();
            book.cell_images = assets.clone();
            book.styles = styles.clone();
            book.date_system = date;
            book.sheets = vec![sh];
            if !book.cell_images.is_empty() {
                let ids = sheetcore::cell_images::formula_image_ids(&book);
                book.cell_images.retain(|id, _| ids.contains(id));
            }
            sheetcore::xlsx::save_atomic(&file, &book)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
        dlg.key = 0;
        dlg.other_key = 0;
        app.run_data_dialog(&dlg).unwrap();
        assert_eq!(app.wb.sheets.last().unwrap().value(1, 2).display(), "金额");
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
        app.ribbon_action("SplitTable", &ctx);
        let mut dlg = app.dialogs.data.wps_data_dialog.take().unwrap();
        dlg.key = 1;
        dlg.split_files = true;
        dlg.folder = Some(env.root().to_owned());
        app.run_data_dialog(&dlg).unwrap();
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
        dlg.key = 0;
        dlg.split_files = false;
        let job = app.start_wps_bg_job(&dlg).unwrap();
        // Simulate a concurrent style added to live `app.wb.styles` while the bg worker is in flight.
        let concurrent_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([12, 34, 56]),
            ..Default::default()
        });
        app.wb.sheets[0].set_style(0, 0, concurrent_sid);
        let output = job
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        app.commit_wps_bg_output(dlg.document, output).unwrap();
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
