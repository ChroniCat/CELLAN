//! 打印页码范围、PDF 导出与外部工作簿/CSV 导入（M2-4b）。

use std::path::Path;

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

pub(crate) fn export_pdf_dialog(host: &mut impl DocIoHost) {
    let title = host.io_mut().0.wb.title();
    let Some(path) = rfd::FileDialog::new()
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

/// 导出当前工作表为 PDF（内嵌常规/粗体 + Windows `.ttc` CJK 回退链零豆腐块；大表交互导出走后台线程）
pub(crate) fn selected_export_target(
    host: &mut impl DocIoHost,
    path: &Path,
) -> Option<sheetcore::xlsx::SaveTarget> {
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
    let path = target.path();
    let (c, _) = host.io_mut();
    let async_eligible = !cfg!(test)
        && std::env::var_os("SC_EXPORT_PDF").is_none()
        && std::env::var_os("SC_EXPORT_PDF_EXIT").is_none();
    if async_eligible {
        let snapshot = c.wb.clone();
        *c.status = format!("正在后台导出 {}…", path.display());
        c.tasks
            .start_pdf_export_async(snapshot, *c.sheet_idx, target, None);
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
    let Some(path) = rfd::FileDialog::new()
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

/// 选一个工作簿，把它的每张表复制到当前工作簿末尾（后台读取不冻结界面，值 + 公式 + 样式重映射 + 图表/表格保真）
pub(crate) fn import_workbook(host: &mut impl DocIoHost) {
    {
        let (c, _) = host.io_mut();
        if c.tasks.import_wb_rx.is_some() {
            *c.status = "正在导入外部工作簿，请稍候…".into();
            return;
        }
    }
    let Some(path) = rfd::FileDialog::new()
        .add_filter("Excel 工作簿", &["xlsx", "xlsm", "xls"])
        .pick_file()
    else {
        return;
    };
    start_import_workbook(host, path);
}

/// 在后台读取选好的文件。有打开密码时当场问用户。
pub(crate) fn start_import_workbook(host: &mut impl DocIoHost, path: std::path::PathBuf) {
    let asker = host.file_password_asker(crate::file_password::Reader::Import);
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let (c, _) = host.io_mut();
        c.tasks.import_wb_rx = Some((*c.doc_uid, rx));
        *c.status = format!("正在后台读取要导入的工作簿 {}…", path.display());
    }
    crate::bg_gate::spawn_named("cellan-doc-io-export-import", move || {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            sheetcore::other_book::load_workbook(&path, &|path, wrong| asker.ask(path, wrong))
                .map(|(book, _)| book)
                .map_err(|e| format!("导入失败：{e:#}"))
        }))
        .unwrap_or_else(|_| Err("导入工作簿时后台解析线程异常退出".to_string()));
        let _ = tx.send(res);
    });
}

pub(crate) fn finish_import_workbook(host: &mut impl DocIoHost, other: Workbook) {
    let collab_ops = {
        let (c, _) = host.io_mut();
        if c.net.is_some() {
            let mut taken: Vec<String> = c.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let mut ops = Vec::with_capacity(other.sheets.len());
            let mut next_idx = c.wb.sheets.len();
            for src in other.sheets.iter() {
                let base = src.name.clone();
                let mut name = base.clone();
                let mut n = 2;
                while taken.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                    let suffix = format!(" ({n})");
                    let prefix: String = base
                        .chars()
                        .take(31usize.saturating_sub(suffix.chars().count()))
                        .collect();
                    name = format!("{prefix}{suffix}");
                    n += 1;
                }
                taken.push(name.clone());
                let mut captured = sheetcore::tx::PortableNewSheet::capture(&other, src);
                captured.name = name;
                ops.push(sheetcore::tx::SheetTabOp::Insert {
                    index: next_idx,
                    sheet: Box::new(captured),
                });
                next_idx += 1;
            }
            Some(ops)
        } else {
            None
        }
    };
    if let Some(ops) = collab_ops {
        if ops.is_empty() {
            *host.io_mut().0.status = "目标文件里没有工作表".into();
        } else if let Err(reason) = host.submit_room_sheet_tab_ops(ops, Some("导入工作表")) {
            *host.io_mut().0.status = reason;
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
        for src in other.sheets.iter() {
            let base = src.name.clone();
            let mut name = base.clone();
            let mut n = 2;
            while c.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
                let suffix = format!(" ({n})");
                let prefix: String = base
                    .chars()
                    .take(31usize.saturating_sub(suffix.chars().count()))
                    .collect();
                name = format!("{prefix}{suffix}");
                n += 1;
            }
            let mut sheet = src.clone();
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
            sheet.name = name.clone();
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
            prepare_cloned_sheet_objects(c.wb, &mut sheet, &base);
            let at = c.wb.sheets.len();
            if sheetcore::sheet_ops::insert_sheet(c.wb, at, sheet) {
                added.push(name);
            }
        }
        let n = added.len();
        let first_added = c.wb.sheets.len().checked_sub(n);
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
        finish_import_workbook(host, other);
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}

pub(crate) fn import_csv_from(host: &mut impl DocIoHost, path: &Path) {
    host.import_csv_choice(path, ',', false, None, '"', &[]);
}
