//! 打印页码范围、PDF 导出与外部工作簿/CSV 导入（M2-4b）。

use std::path::{Path, PathBuf};

use eframe::egui;
use sheetcore::Workbook;

use crate::print_studio;

use super::{DocIoHost, save};

pub(crate) fn print_preview_window(host: &mut impl DocIoHost, ctx: &egui::Context) {
    host.draw_print_preview_wps(ctx);
}

/// 打印页码范围（0 基闭区间）。None=全部；单页返回 (p,p)。
#[cfg(test)]
pub(crate) fn print_page_span_for(
    print_range: u8,
    preview_page: usize,
    print_from: u32,
    print_to: u32,
    total: usize,
) -> Option<(usize, usize)> {
    let total = total.max(1);
    match print_range {
        1 => {
            let p = preview_page.min(total - 1);
            Some((p, p))
        }
        2 => {
            let a = (print_from.max(1) as usize - 1).min(total - 1);
            let b = (print_to.max(1) as usize - 1).min(total - 1);
            Some((a.min(b), b.max(a)))
        }
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn print_page_span(host: &impl DocIoHost, total: usize) -> Option<(usize, usize)> {
    let (print_range, preview_page, print_from, print_to) = host.print_range_config();
    print_page_span_for(print_range, preview_page, print_from, print_to, total)
}

pub(crate) fn print_to_printer(host: &mut impl DocIoHost) {
    host.print_to_printer_native();
}

/// Check before prompting for a destination and again before publishing.
pub(crate) fn print_values_ready(host: &mut impl DocIoHost) -> bool {
    let (c, _) = host.io_mut();
    let readiness = crate::recalc_sched::calculation_readiness(c.wb, &c.doc.calc, c.tasks);
    if let Some(reason) = readiness.blocking_reason() {
        *c.status = reason.into();
        return false;
    }
    true
}

pub(crate) fn export_pdf_dialog(host: &mut impl DocIoHost) {
    if !print_values_ready(host) {
        return;
    }
    let title = host.io_mut().0.wb.title();
    let Some(path) = crate::native_dialog::FileDialog::new()
        .set_file_name(format!("{title}.pdf"))
        .add_filter("PDF", &["pdf"])
        .save_file()
    else {
        return;
    };
    if let Some(target) = selected_export_target(host, &path) {
        export_pdf_selected(host, target);
    }
}

fn open_workbook_protected_paths(host: &impl DocIoHost) -> Vec<PathBuf> {
    let (c, _) = host.io_ref();
    let mut paths = save::other_document_paths(host, c.workspace.active_tab);
    paths.extend(c.wb.path.iter().chain(c.tasks.open_path.iter()).cloned());
    paths.extend(
        c.doc
            .collab
            .shared_client_source
            .as_ref()
            .map(|(_, p)| p.clone()),
    );
    paths.extend(c.tasks.saving.iter().map(|s| s.target.clone()));
    paths
}

fn open_workbook_conflict_message() -> &'static str {
    crate::i18n::pick(
        "目标文件正在工作簿中使用，不能覆盖已打开的工作簿，请选择其他路径",
        "The destination matches an open workbook. Choose a different path.",
    )
}

fn conflicts_with_open_workbook_text(host: &impl DocIoHost, path: &Path) -> bool {
    open_workbook_protected_paths(host)
        .iter()
        .any(|p| crate::single_instance::same_path_text(p, path))
}

fn conflicts_with_open_workbook_resolved(protected: &[PathBuf], path: &Path) -> bool {
    let probe = crate::single_instance::PathComparison::new(path);
    protected.iter().any(|p| probe.matches(p))
}

/// 导出当前工作表为 PDF（内嵌常规/粗体 + Windows `.ttc` CJK 回退链零豆腐块；大表交互导出走后台线程）
pub(crate) fn selected_export_target(
    host: &mut impl DocIoHost,
    path: &Path,
) -> Option<sheetcore::xlsx::SaveTarget> {
    if conflicts_with_open_workbook_text(host, path) {
        *host.io_mut().0.status = open_workbook_conflict_message().into();
        return None;
    }
    match save::confirm_export_path(path) {
        Ok(target) => target,
        Err(e) => {
            *host.io_mut().0.status = format!("无法核验导出目标：{e:#}");
            None
        }
    }
}

pub(crate) fn capture_export_target(
    host: &mut impl DocIoHost,
    path: &Path,
) -> Option<sheetcore::xlsx::SaveTarget> {
    let protected = open_workbook_protected_paths(host);
    if conflicts_with_open_workbook_resolved(&protected, path) {
        *host.io_mut().0.status = open_workbook_conflict_message().into();
        return None;
    }
    match sheetcore::xlsx::SaveTarget::capture(path) {
        Ok(target) => Some(target),
        Err(error) => {
            *host.io_mut().0.status = format!("无法核验导出目标：{error:#}");
            None
        }
    }
}

pub(crate) fn export_pdf_to(host: &mut impl DocIoHost, path: &Path) {
    if let Some(target) = capture_export_target(host, path) {
        export_pdf_selected(host, target);
    }
}

pub(crate) fn export_pdf_selected(
    host: &mut impl DocIoHost,
    target: sheetcore::xlsx::SaveTarget,
) {
    if !print_values_ready(host) {
        return;
    }
    let protected = open_workbook_protected_paths(host);
    if protected
        .iter()
        .any(|p| crate::single_instance::same_path_text(p, target.path()))
    {
        *host.io_mut().0.status = open_workbook_conflict_message().into();
        return;
    }
    let path = target.path();
    let (c, app) = host.io_mut();
    let async_eligible = !cfg!(test)
        && std::env::var_os("SC_EXPORT_PDF").is_none()
        && std::env::var_os("SC_EXPORT_PDF_EXIT").is_none();
    if async_eligible {
        let snapshot = c.wb.clone();
        *c.status = format!("正在后台导出 {}…", path.display());
        let scope = crate::output_jobs::PdfScope::Sheet(*c.sheet_idx, None);
        if let Err(msg) = app
            .outputs
            .start_pdf_with_protected(*c.doc_uid, snapshot, target, scope, None, protected)
        {
            *c.status = msg;
        }
        return;
    }
    if conflicts_with_open_workbook_resolved(&protected, path) {
        *c.status = open_workbook_conflict_message().into();
        return;
    }
    match print_studio::build_pdf_font_pack() {
        Ok(pack) => {
            match target.write_export(|stage| {
                sheetcore::print::export_pdf_sheet_with_pack(
                    c.wb,
                    *c.sheet_idx,
                    stage,
                    pack,
                    c.wb.path.as_deref(),
                    None,
                )
            }) {
                Ok(n) => {
                    *c.status = format!("已导出 {}", path.display());
                    eprintln!("[pdf] 已导出 {} 页 {}", n, path.display());
                }
                Err(e) => {
                    *c.status = format!("导出失败：{e:#}");
                    eprintln!("[pdf] 导出失败 {e:#}");
                }
            }
        }
        Err(e) => {
            *c.status = format!("导出失败：内嵌字体解析失败 {e:#}");
            eprintln!("[pdf] 内嵌字体解析失败 {e:#}");
        }
    }
}

/// 导入 CSV/TSV 到当前选区左上角
pub(crate) fn import_csv(host: &mut impl DocIoHost) {
    let Some(path) = crate::native_dialog::FileDialog::new()
        .add_filter("CSV / TSV", &["csv", "tsv", "txt"])
        .pick_file()
    else {
        return;
    };
    host.open_csv_dialog(&path);
}

/// 为复制/导入的工作表准备独立部件身份、唯一表名与可落盘的新图表副本
pub(crate) fn prepare_cloned_sheet_objects(
    wb: &Workbook,
    sheet: &mut sheetcore::Sheet,
    orig_name: &str,
) {
    sheetcore::sheet_ops::prepare_cloned_sheet_objects(wb, sheet, orig_name);
}

fn can_append_import(host: &mut impl DocIoHost) -> bool {
    let (c,_) = host.io_mut();
    if let Some(reason) = crate::structural_ops::sheet_structure_unavailable_reason(
        c.wb,c.doc.collab.room_lost,c.net.as_ref().is_none_or(|n| n.supports_sheet_tab_tx()),
        c.tasks.open_rx.is_some(),
    ) {
        *c.status = reason.into();
        return false;
    }
    true
}

/// 选一个工作簿，把它的每张表复制到当前工作簿末尾（后台读取不冻结界面，值 + 公式 + 样式重映射 + 图表/表格保真）
pub(crate) fn import_workbook(host: &mut impl DocIoHost) {
    {
        let (c, _) = host.io_mut();
        if c.tasks.import_wb_rx.is_some() {
            *c.status = "正在导入外部工作簿，请稍候…".into();
            return;
        }
    }
    let Some(path) = crate::native_dialog::FileDialog::new()
        .add_filter("Excel 工作簿", &["xlsx", "xlsm", "xls"])
        .pick_file()
    else {
        return;
    };
    start_import_workbook(host, path);
}

/// 在后台读取选好的文件。有打开密码时当场问用户。
pub(crate) fn start_import_workbook(host: &mut impl DocIoHost, path: std::path::PathBuf) {
    if !can_append_import(host) || !host.finish_pending_edit() { return; }
    let asker = host.file_password_asker(crate::file_password::Reader::Import);
    let (tx, rx) = std::sync::mpsc::channel();
    let (target_epoch, reserved) = {
        let (c, _) = host.io_mut();
        c.tasks.import_wb_rx = Some((*c.doc_uid, rx));
        *c.status = format!("正在后台读取要导入的工作簿 {}…", path.display());
        (c.wb.date_system, sheetcore::sheet_ops::ImportNames::capture(c.wb))
    };
    crate::bg_gate::spawn_named("cellan-doc-io-export-import", move || {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            sheetcore::other_book::load_workbook(&path, &|path, wrong| asker.ask(path, wrong))
                .and_then(|(book, diag)| {
                    if book.load_incomplete || diag.has_fatal() {
                        anyhow::bail!("没有完整读出这个文件：{}",diag.summary());
                    }
                    let mut book = sheetcore::merge_tables::prepare_sheet_import(book, target_epoch);
                    reserved.bind(&mut book);
                    Ok(book)
                })
                .map_err(|e| format!("导入失败：{e:#}"))
        }))
        .unwrap_or_else(|_| Err("导入工作簿时后台解析线程异常退出".to_string()));
        let _ = tx.send(res);
    });
}



pub(crate) fn finish_import_workbook(host: &mut impl DocIoHost, other: Workbook) {
    if !can_append_import(host) { return; }
    if host.is_editing() || host.is_note_editing() || host.workbook_draft_window(Some(host.io_ref().0.doc_uid)).is_some() {
        *host.io_mut().0.status = "有尚未提交的编辑。请完成编辑后重新导入".into();
        return;
    }
    if other.load_incomplete {
        *host.io_mut().0.status = "工作簿没有完整读出，未导入".into();
        return;
    }
    if host.io_mut().0.net.is_none() && (!other.pivots.is_empty() || !other.external_pivots.is_empty()) {
        *host.io_mut().0.status = "导入不能保留数据透视表的定义，请直接打开原工作簿。未导入".into();
        return;
    }
    // Also accept callers that already hold an in-memory source. Normal
    // async imports are in the correct epoch before the UI takes the receipt.
    let mut other =
        sheetcore::merge_tables::prepare_sheet_import(other, host.io_mut().0.wb.date_system);
    // Cover in-memory callers and names occupied while the worker was busy.
    // The normal path has no remaining collisions and does not revisit any formulas.
    sheetcore::sheet_ops::ImportNames::capture(host.io_mut().0.wb).bind(&mut other);
    if !other.names.is_empty() {
        let (c,_) = host.io_mut();
        if c.net.is_some() {
            *c.status = "协作插入不能保留来源名称，未导入。请在本地副本中导入".into();
            return;
        }
        if let Err(reason) = sheetcore::sheet_ops::prepare_import_definitions(c.wb,&mut other) {
            *c.status = reason.into();
            return;
        }
    }
    let collab_check = {
        let (c, _) = host.io_mut();
        if c.net.is_some() {
            let mut blocked_details = Vec::new();
            for (si, src) in other.sheets.iter().enumerate() {
                let mut unmodeled = sheetcore::tx::PortableNewSheet::unmodeled_collab_objects(src);
                let has_pivot = other.pivots.iter().any(|p| p.target_sheet == si)
                    || other
                        .external_pivots
                        .iter()
                        .any(|p| p.sheet_id == src.identity);
                if has_pivot {
                    unmodeled.push("数据透视表");
                }
                if !unmodeled.is_empty() {
                    blocked_details.push(format!("「{}」（含{}）", src.name, unmodeled.join("、")));
                }
            }
            if !blocked_details.is_empty() {
                Some(Err(format!(
                    "无法导入到协作工作簿：{}包含协作插入暂不支持的对象，已中止导入以避免丢失内容",
                    blocked_details.join("，")
                )))
            } else {
                let mut ops = Vec::with_capacity(other.sheets.len());
                let mut next_idx = c.wb.sheets.len();
                let mut staged_images = c.wb.cell_images.clone();
                let mut used_img_ids: std::collections::HashSet<String> = c
                    .wb
                    .cell_images
                    .keys()
                    .chain(c.wb.cell_image_catalog.iter())
                    .chain(c.wb.retired_cell_images.iter())
                    .chain(other.cell_images.keys())
                    .cloned()
                    .collect();
                for src in other.sheets.iter() {
                    let mut captured = sheetcore::tx::PortableNewSheet::capture(&other, src);
                    captured.remap_colliding_image_ids(&staged_images, &mut used_img_ids);
                    for (id, asset) in &captured.cell_images {
                        staged_images
                            .entry(id.clone())
                            .or_insert_with(|| asset.clone());
                    }
                    ops.push(sheetcore::tx::SheetTabOp::Insert {
                        index: next_idx,
                        sheet: Box::new(captured),
                    });
                    next_idx += 1;
                }
                Some(Ok(ops))
            }
        } else {
            None
        }
    };
    if let Some(res) = collab_check {
        match res {
            Err(msg) => *host.io_mut().0.status = msg,
            Ok(ops) if ops.is_empty() => {
                *host.io_mut().0.status = "目标文件里没有工作表".into();
            }
            Ok(ops) => {
                if let Err(reason) = host.submit_room_sheet_tab_ops(ops, Some("导入工作表")) {
                    *host.io_mut().0.status = reason;
                }
            }
        }
        return;
    }
    let (added, first_added) = {
        let (c, _) = host.io_mut();
        let mut added: Vec<String> = Vec::new();
        let mut style_map: std::collections::HashMap<u16, u16> = std::collections::HashMap::new();
        let mut map_sid = |dst_styles: &mut sheetcore::style::StyleTable, sid: u16| -> u16 {
            if sid == 0 {
                return 0;
            }
            *style_map
                .entry(sid)
                .or_insert_with(|| dst_styles.copy_from(&other.styles, sid))
        };
        let mut other_media = other
            .sheets
            .iter()
            .any(|s| s.pictures.iter().any(|p| p.data.is_none() && !p.part.is_empty()))
            .then(|| other.open_media_zip_source())
            .flatten();
        let needed_img_ids = sheetcore::cell_images::formula_image_ids(&other);
        let (img_remap, _) = sheetcore::cell_images::import_cell_images_into_workbook(
            c.wb,
            &other.cell_images,
            &needed_img_ids,
        );
        for src in other.sheets.iter() {
            let name = src.name.clone();
            let mut sheet = src.clone();
            if !img_remap.is_empty() {
                sheetcore::cell_images::rewrite_sheet_image_ids(&mut sheet, &img_remap);
            }
            if let Some(zip_src) = other_media.as_mut() {
                const HYDRATE_CAP: usize = 64 * 1024 * 1024;
                for pic in &mut sheet.pictures {
                    if pic.data.is_none()
                        && !pic.part.is_empty()
                        && let Some(bytes) = zip_src.read_part(&pic.part, HYDRATE_CAP)
                    {
                        pic.data = Some(std::sync::Arc::new(bytes));
                    }
                }
            }
            // 重映射全部单元格、行、列样式到目标工作簿样式表，避免跨簿样式号错乱。
            // 沿压缩区间与均匀列页运行重映射，避免百万行/整列样式在 UI 线程逐格展开。
            if !sheet.styles.is_empty() {
                sheet.styles.remap_ids(|sid| map_sid(&mut c.wb.styles, sid));
            }
            if !sheet.row_styles.is_empty() {
                let row_ranges: Vec<(u32, u32, u16)> = sheet
                    .row_styles
                    .spans()
                    .iter()
                    .filter_map(|sp| {
                        let new_sid = map_sid(&mut c.wb.styles, sp.style_id);
                        (new_sid != 0).then_some((sp.start, sp.end, new_sid))
                    })
                    .collect();
                sheet.row_styles.clear();
                if !row_ranges.is_empty() {
                    sheet.set_row_styles_ranges(row_ranges);
                }
            }
            if !sheet.col_styles.is_empty() {
                let col_ranges: Vec<(u32, u32, u16)> = sheet
                    .col_styles
                    .spans()
                    .iter()
                    .filter_map(|sp| {
                        let new_sid = map_sid(&mut c.wb.styles, sp.style_id);
                        (new_sid != 0).then_some((sp.start, sp.end, new_sid))
                    })
                    .collect();
                sheet.col_styles.clear();
                if !col_ranges.is_empty() {
                    sheet.set_col_styles_ranges(col_ranges);
                }
            }
            // Source workbook `xl/metadata.xml` vm indices cannot alias into destination workbook.
            sheet.rich_vm.clear();
            sheetcore::sheet_ops::prepare_bound_sheet_objects(c.wb, &mut sheet);
            let at = c.wb.sheets.len();
            if sheetcore::sheet_ops::insert_sheet(c.wb, at, sheet) {
                added.push(name);
            }
        }
        let n = added.len();
        let first_added = c.wb.sheets.len().checked_sub(n);
        if n == other.sheets.len() && n != 0 {
            let offset = c.wb.sheets.len() - n;
            sheetcore::sheet_ops::append_import_definitions(c.wb,&mut other,offset);
        }
        (added, first_added)
    };
    let n = added.len();
    if let Some(first) = first_added {
        let _ = host.switch_sheet_view(first);
    }
    {
        let (c, _) = host.io_mut();
        *c.sel = (0, 0);
        *c.sel_end = *c.sel;
    }
    if n > 0 {
        host.finish_sheet_change();
    }
    *host.io_mut().0.status = if n == 0 {
        "目标文件里没有工作表".into()
    } else {
        format!("已导入 {n} 张表：{}", added.join("、"))
    };
}

pub(crate) fn poll_bg_import_and_macro(host: &mut impl DocIoHost, ctx: &egui::Context) {
    super::tabs::poll_file_association(host, ctx);
    let imported = {
        let (c, a) = host.io_mut();
        let mut imported = None;
        // A parked tab keeps its receiver until reactivation. A replaced document
        // must never consume its predecessor's result, including error messages.
        if let Some((uid, rx)) = c.tasks.import_wb_rx.take()
            && uid == *c.doc_uid
        {
            match rx.try_recv() {
                Ok(Ok(other)) => imported = Some(other),
                Ok(Err(e)) => {
                    *c.status = e;
                    ctx.request_repaint();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    *c.status = "导入工作簿任务意外中断".into();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    c.tasks.import_wb_rx = Some((uid, rx));
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        }
        if let Some(rx) = &*a.macro_run_rx {
            match rx.try_recv() {
                Ok(Ok((status, copy_path))) => {
                    *a.macro_run_rx = None;
                    *c.status = status.clone();
                    *a.macro_result_dlg = Some((status, copy_path));
                    ctx.request_repaint();
                }
                Ok(Err(err)) if err.starts_with(MACRO_STILL_PENDING) => {
                    *c.status = err[MACRO_STILL_PENDING.len()..].to_string();
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                }
                Ok(Err(err)) => {
                    *a.macro_run_rx = None;
                    *c.status = err;
                    ctx.request_repaint();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    *a.macro_run_rx = None;
                    *c.status = "宏执行后台线程意外中断".into();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                }
            }
        }
        imported
    };
    if let Some(other) = imported {
        if other.date_system != host.io_mut().0.wb.date_system {
            *host.io_mut().0.status = "目标工作簿的日期体系已更改，请重新导入".into();
        } else {
            finish_import_workbook(host, other);
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_local_rate_survives_shadow_undo_and_xlsx() {
        use crate::test_env::{FixtureSheets, TestEnv};
        use sheetcore::{Cell, Sheet, Value, xlsx, formula::recalc_all_force};
        let env = TestEnv::new("m3-rate-copy");
        env.sc("SC_AUTO_SHARE", "0");
        for shadow in [true, false] {
            let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.app.autosave = false;
            app.doc.collab.auto_share = false;
            let wb = &mut app.wb;
            wb.fixture_sheet_mut(0).name = "Rates".into();
            wb.sheets.push(Sheet::new("Other"));
            if shadow { wb.names.push(("LocalRate".into(),None,"0.03".into())); }
            wb.names.push(("LocalRate".into(),Some(0),"Rates!$B$1".into()));
            wb.mark_name_hidden("LocalRate",Some(0));
            wb.names.push(("LocalRate".into(),Some(1),"0.06".into()));
            wb.names_dirty = true;
            wb.fixture_sheet_mut(0).set(0,1,Cell { value:Value::Number(0.10), formula:None });
            for i in 0..2 {
                wb.fixture_sheet_mut(i).set(0,0,Cell { value:Value::Empty, formula:Some("=1000*LocalRate".into()) });
            }
            recalc_all_force(wb);
            let inspect = |w: &mut Workbook, copy_rate: f64| {
                recalc_all_force(w);
                assert_eq!(w.sheets.len(),3);
                for (i,expected) in [100.,copy_rate,60.].into_iter().enumerate() {
                    assert_eq!(w.sheet(i).value(0,0),Value::Number(expected));
                    assert_eq!(w.names.iter().filter(|(n,s,_)| n == "LocalRate" && *s==Some(i)).count(),1);
                }
                assert!(w.is_name_hidden("LocalRate",Some(1)) && !w.is_name_hidden("LocalRate",Some(2)));
            };
            app.duplicate_sheet(0);
            inspect(&mut app.wb,100.);
            assert!(app.apply_undo_single(false));
            assert_eq!(app.wb.sheets.len(),2);
            assert!(app.apply_undo_single(true));
            inspect(&mut app.wb,100.);
            app.wb.fixture_sheet_mut(1).set(0,1,Cell { value:Value::Number(0.17), formula:None });
            inspect(&mut app.wb,170.);
            let path = env.path(&format!("rate-{shadow}.xlsx"));
            xlsx::save_atomic(&path,&app.wb).unwrap();
            inspect(&mut xlsx::load(&path).unwrap(),170.);
        }
    }

    #[test]
    fn import_preserves_the_source_name_scope_and_destination_rate() {
        use crate::test_env::{FixtureSheets, TestEnv};
        use sheetcore::{Cell, Value, xlsx, formula::recalc_all_force};
        let env = TestEnv::new("m3-names-import");
        env.sc("SC_AUTO_SHARE", "0");
        for clash in [true,false] {
            let mut app = crate::SheetApp::new_with_context(&egui::Context::default(),None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.app.autosave = false;
            app.doc.collab.auto_share = false;
            app.wb.fixture_sheet_mut(0).name = "Foreign".into();
            if clash {
                app.wb.names.push(("Factor_Tax".into(),None,"90".into()));
                app.wb.names_dirty = true;
                app.wb.fixture_sheet_mut(0).set(0,0,Cell { value:Value::Empty,formula:Some("=Factor_Tax+1".into()) });
            }
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).name = "Foreign".into();
            w.names.push(("Factor_Tax".into(),None,"10".into()));
            w.names.push(("Local_Tax".into(),Some(0),"Foreign!$C$1".into()));
            w.names_dirty = true;
            w.fixture_sheet_mut(0).set(0,2,Cell { value:Value::Number(12.),formula:None });
            for (j,name) in ["Factor_Tax","Local_Tax"].into_iter().enumerate() {
                w.fixture_sheet_mut(0).set(0,j as u32,Cell { value:Value::Empty,formula:Some(format!("={name}+1").into()) });
            }
            recalc_all_force(&mut w);
            finish_import_workbook(&mut *app,w);
            assert_eq!(app.wb.sheets.len(),2,"{}",app.status);
            recalc_all_force(&mut app.wb);
            let path = env.path(&format!("import-{clash}.xlsx"));
            xlsx::save_atomic(&path,&app.wb).unwrap();
            let mut back = xlsx::load(&path).unwrap();
            recalc_all_force(&mut back);
            for w in [&app.wb,&back] {
                if clash { assert_eq!(w.sheet(0).value(0,0),Value::Number(91.)); }
                assert_eq!(w.sheet(1).value(0,0),Value::Number(11.));
                assert_eq!(w.sheet(1).value(0,1),Value::Number(13.));
            }
        }
    }

    #[test]
    fn import_checks_receipt_completeness_structure_and_pivot_before_append() {
        use crate::test_env::{FixtureSheets, TestEnv};
        use sheetcore::{Cell, Value, xlsx};
        let env = TestEnv::new("m3-import-check");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx,None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        let mut w = Workbook::new_blank();
        w.fixture_sheet_mut(0).name = "Orig".into();
        w.fixture_sheet_mut(0).set(0,0,Cell { value:Value::text("check20"),formula:None });
        let path = env.path("normal.xlsx");
        xlsx::save_atomic(&path,&w).unwrap();
        let mut incomplete = w.clone();
        incomplete.load_incomplete = true;
        finish_import_workbook(&mut *app,incomplete);
        assert!(app.status.contains("完整"),"{}",app.status);
        assert_eq!(app.wb.sheets.len(),1);
        let mut wb = w.clone();
        let model = sheetcore::pivot_engine::PivotTableModel::new(
                "PivotTable1".into(),
                "Orig".into(),
                Some(wb.sheet(0).identity),
                0,
                (0, 0),
                sheetcore::pivot_multi::PivotSpec2 {
                    source: (0, 0, 5, 2),
                    rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
                    cols: Vec::new(),
                    values: vec![sheetcore::pivot_multi::ValueField {
                        col: 1,
                        agg: sheetcore::pivot::Agg::Sum,
                        label: None,
                        show_as: sheetcore::pivot_multi::ShowAs::Normal,
                        base: None,
                    }],
                    filters: Vec::new(),
                    layout: sheetcore::pivot_multi::PivotLayout::default(),
                },
            );
        wb.pivots.push(model);
        finish_import_workbook(&mut *app,wb);
        assert!(app.status.contains("透视"),"{}",app.status);
        assert_eq!(app.wb.sheets.len(),1);
        let lock = sheetcore::protection::WorkbookProtection { lock_structure:true,..Default::default() };
        app.wb.protection = Some(lock.clone());
        start_import_workbook(&mut *app,path.clone());
        assert!(app.tasks.import_wb_rx.is_none());
        assert_eq!(app.wb.sheets.len(),1);
        app.wb.protection = None;
        start_import_workbook(&mut *app,path);
        assert!(app.tasks.import_wb_rx.is_some());
        app.wb.protection = Some(lock);
        let start = std::time::Instant::now();
        while app.tasks.import_wb_rx.is_some() {
            poll_bg_import_and_macro(&mut *app,&ctx);
            crate::open_formula_tests::recalc_receipts::wait_step(start);
        }
        assert_eq!(app.wb.sheets.len(),1);
        assert!(app.status.contains("结构"));
        assert!(!app.undo.can_undo());
        app.wb.protection = None;
        finish_import_workbook(&mut *app,w);
        assert_eq!(app.wb.sheets.len(),2);
        assert_eq!(app.wb.sheet(1).value(0,0),Value::text("check20"));
    }

    fn imported_sibling_order(room: bool, reverse: bool) {
        use crate::test_env::{FixtureSheets, TestEnv};
        use sheetcore::{Cell, Sheet, Value, Workbook, formula::recalc_all_force, xlsx};
        let env = TestEnv::new("m3-sibling-import");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        env.sc("SC_AUTO_SHARE", "0");
        let mut src = Workbook::new_blank();
        let number = |n| Cell { value: Value::Number(n), formula: None };
        let formula = |f: &str| Cell { value: Value::Empty, formula: Some(f.into()) };
        src.fixture_sheet_mut(0).name = "Data".into();
        src.fixture_sheet_mut(0).set(0,0,number(10.));
        src.sheets.push(Sheet::new("Data (2)"));
        src.fixture_sheet_mut(1).set(0,0,number(20.));
        // Both directions depend on the other original sheet, without a circular cell.
        src.fixture_sheet_mut(0).set(0,1,formula("='Data (2)'!A1"));
        src.fixture_sheet_mut(1).set(0,1,formula("=Data!A1"));
        let mut report = Sheet::new("Report");
        report.set(0, 0, formula("=Data!A1"));
        report.set(0, 1, formula("='Data (2)'!A1"));
        report.set(0, 2, formula("=Data!A1*100+'Data (2)'!A1"));
        report.set(0, 3, formula("=\"Data!A1\""));
        report.hyperlinks.insert((0, 3), sheetcore::hyperlinks::Hyperlink {
            location: "Data!$A$1".into(), ..Default::default()
        });
        report.hyperlinks_dirty = true;
        src.sheets.push(report);
        if reverse { src.sheets.reverse(); }
        let verify = |w: &Workbook, first: f64| {
            let s = w.sheets.iter().find(|s| s.name == "Report").unwrap();
            for (col, expected) in [(0,first),(1,20.),(2,first * 100. + 20.)] {
                assert!(s.formula_of(0,col).is_some(), "cannot freeze an imported sibling");
                assert_eq!(s.value(0,col), Value::Number(expected), "{:?}", s.formula_of(0,col));
            }
            assert_eq!(s.value(0,3), Value::text("Data!A1"));
            let find = |amount| w.sheets.iter()
                .find(|sheet| sheet.name != "Report" && sheet.value(0, 0) == Value::Number(amount))
                .expect("original data");
            let main = find(first);
            let other = find(20.);
            assert_eq!(main.value(0, 1), Value::Number(20.));
            assert_eq!(other.value(0, 1), Value::Number(first));
            let location = &s.hyperlinks[&(0, 3)].location;
            let Ok(sheetcore::formula::Node::Ref(addr)) =
                sheetcore::formula::parse(location.trim_start_matches('#'))
            else { panic!("missing jump: {location}"); };
            assert_eq!(addr.sheet.as_deref(), Some(main.name.as_str()));
            assert_eq!((addr.row, addr.col), (0, 0));
        };
        recalc_all_force(&mut src);
        let input = env.path("input.xlsx");
        xlsx::save_atomic(&input, &src).unwrap();
        let original = std::fs::read(&input).unwrap();
        let mut captured = xlsx::load(&input).unwrap();
        recalc_all_force(&mut captured);
        verify(&captured,10.);
        let inspect = |role: &str, imported: &Workbook| {
            let mut copy = imported.clone();
            assert_eq!(copy.sheets.len(),4);
            assert_eq!(copy.sheet(0).name,"Data");
            assert_eq!(copy.sheet(0).value(0,0),Value::Number(2.));
            let mut names: Vec<_> = copy.sheets.iter().map(|s| s.name.to_lowercase()).collect();
            names.sort();
            names.dedup();
            assert_eq!(names.len(),4);
            recalc_all_force(&mut copy);
            let out = env.path(&format!("{role}.xlsx"));
            xlsx::save_atomic(&out, &copy).unwrap();
            let mut re = xlsx::load(&out).unwrap();
            verify(&copy,10.);
            verify(&re,10.);
            recalc_all_force(&mut re);
            verify(&re,10.);
            let idx = re.sheets.iter().position(|s| s.value(0,0)==Value::Number(10.)
                && s.name!="Report").unwrap();
            re.fixture_sheet_mut(idx).set(0,0,number(47.));
            recalc_all_force(&mut re);
            verify(&re,47.);
            assert_eq!(re.sheet(0).value(0,0),Value::Number(2.));
        };
        if room {
            let (mut h, mut g) = crate::data_reorder::sort_apps_with_baseline(&env, |w| {
                w.fixture_sheet_mut(0).name = "Data".into();
            });
            finish_import_workbook(&mut *h, captured);
            crate::data_reorder::until(&mut h, &mut g, |x,y| {
                x.wb.sheets.len() == 4 && y.wb.sheets.len() == 4
            });
            inspect("receiver", &g.wb);
            inspect("sender", &h.wb);
        } else {
            let ctx = eframe::egui::Context::default();
            let mut a = crate::SheetApp::new_with_context(&ctx, None);
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.wb.fixture_sheet_mut(0).name = "Data".into();
            a.wb.fixture_sheet_mut(0).set(0,0,number(2.));
            start_import_workbook(&mut *a, input.clone());
            assert!(a.tasks.import_wb_rx.is_some());
            let start = std::time::Instant::now();
            while a.tasks.import_wb_rx.is_some() {
                poll_bg_import_and_macro(&mut *a, &ctx);
                crate::open_formula_tests::recalc_receipts::wait_step(start);
            }
            inspect("local", &a.wb);
        }
        assert_eq!(std::fs::read(&input).unwrap(), original);
    }

    #[test]
    fn import_binds_all_sibling_names_once_in_both_orders() {
        for reverse in [false,true] { imported_sibling_order(false, reverse); }
    }

    #[test]
    fn room_import_binds_sibling_formulas_before_the_portable_insert() {
        for reverse in [false,true] { imported_sibling_order(true, reverse); }
    }

    use sheetcore::style::CellStyle;

    #[test]
    fn finish_import_workbook_remaps_compressed_million_row_styles_fast() {
        let _env = crate::test_env::TestEnv::new("export_import_styles");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let _occupy = app.wb.styles.intern(CellStyle {
            italic: true,
            ..Default::default()
        });

        let mut other = sheetcore::Workbook::new_blank();
        let src_cell = other.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let src_row = other.styles.intern(CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        let src_col = other.styles.intern(CellStyle {
            fill: Some([230, 240, 250]),
            ..Default::default()
        });
        {
            let sh = &mut other.sheets[0];
            sh.name = "ImportedBig".into();
            sh.set_style_rect(0, 0, 999_999, 0, src_cell);
            sh.row_styles.set_range(10, 999_999, src_row);
            sh.col_styles.set_range(2, 100, src_col);
        }

        let t0 = std::time::Instant::now();
        finish_import_workbook(&mut *app, other);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(200),
            "compressed remap of 1M styled rows/cells must run in O(runs), took {:?}",
            t0.elapsed()
        );
        let imported = app
            .wb
            .sheets
            .iter()
            .find(|s| s.name == "ImportedBig")
            .expect("imported sheet present");
        assert!(app.wb.styles.get(imported.style_of(500_000, 0)).bold);
        assert_eq!(app.wb.styles.get(imported.style_of(500_000, 1)).format, "#,##0.00");
        assert_eq!(app.wb.styles.get(imported.style_of(5, 50)).fill, Some([230, 240, 250]));
    }

    #[test]
    fn c2_finish_import_workbook_offline_imports_cell_images_with_collision_remap_and_clears_retired()
    {
        let _env = crate::test_env::TestEnv::new("c2-import-offline-cell-images");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let dst_img = sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 1, 1, 1, 1]),
            ext: "png".into(),
            alt: "dst-keep".into(),
            width: 10,
            height: 10,
        };
        app.wb.cell_images.insert("ID_COLLIDE".into(), dst_img.clone());
        app.wb.cell_image_catalog.insert("ID_COLLIDE".into());
        app.wb.retired_cell_images.insert("ID_REVIVE".into());

        let mut other = sheetcore::Workbook::new_blank();
        other.sheets[0].name = "ImpImg".into();
        other.cell_images.insert(
            "ID_COLLIDE".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 2, 2, 2, 2]),
                ext: "png".into(),
                alt: "src-diff".into(),
                width: 12,
                height: 12,
            },
        );
        other.cell_image_catalog.insert("ID_COLLIDE".into());
        other.cell_images.insert(
            "ID_REVIVE".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 3, 3, 3, 3]),
                ext: "png".into(),
                alt: "revived".into(),
                width: 12,
                height: 12,
            },
        );
        other.cell_image_catalog.insert("ID_REVIVE".into());
        other.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Empty,
                formula: Some(r#"=DISPIMG("ID_COLLIDE",1)"#.into()),
            },
        );
        other.sheets[0].set(
            1,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Empty,
                formula: Some(r#"=_xlfn.DISPIMG("ID_REVIVE",1)"#.into()),
            },
        );

        finish_import_workbook(&mut *app, other);
        let imported = app
            .wb
            .sheets
            .iter()
            .find(|s| s.name == "ImpImg")
            .expect("imported sheet present");
        assert_eq!(app.wb.cell_images.get("ID_COLLIDE"), Some(&dst_img));
        assert_eq!(
            app.wb.cell_images.get("ID_COLLIDE_2").map(|i| i.alt.as_str()),
            Some("src-diff")
        );
        assert!(app.wb.cell_image_catalog.contains("ID_COLLIDE_2"));
        assert!(!app.wb.retired_cell_images.contains("ID_REVIVE"));
        assert!(app.wb.cell_images.contains_key("ID_REVIVE"));
        assert!(app.wb.cell_image_catalog.contains("ID_REVIVE"));
        assert_eq!(
            imported.formula_of(0, 0),
            Some(r#"=DISPIMG("ID_COLLIDE_2",1)"#)
        );
        assert_eq!(
            imported.formula_of(1, 0),
            Some(r#"=_xlfn.DISPIMG("ID_REVIVE",1)"#)
        );
    }

    #[test]
    fn c2_finish_import_workbook_collab_rejects_unmodeled_objects_without_dropping() {
        let env = crate::test_env::TestEnv::new("c2-import-collab-reject");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        let mut host = crate::SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.start_host();
        host.poll_net();
        assert!(host.net.is_some());

        let mut other = sheetcore::Workbook::new_blank();
        other.sheets[0].name = "WithChart".into();
        other.sheets[0].charts.push(sheetcore::charts::Chart::default());

        let sheets_before = host.wb.sheets.len();
        finish_import_workbook(&mut *host, other);
        assert_eq!(
            host.wb.sheets.len(),
            sheets_before,
            "collab import must refuse sheets with unmodeled charts instead of silently dropping them"
        );
        assert!(
            host.status.contains("无法导入到协作工作簿") && host.status.contains("图表"),
            "status must explain rejected objects: {}",
            host.status
        );
        host.leave_session();
    }
}

pub(crate) fn import_csv_from(host: &mut impl DocIoHost, path: &Path) {
    host.import_csv_choice(path, ',', false, None, '"', &[]);
}

// Keep the existing channel ABI. Only the producer can emit this private
// control prefix; all terminal errors are prefixed with ordinary text.
pub(crate) const MACRO_STILL_PENDING: &str = "\u{1e}macro-pending:";
