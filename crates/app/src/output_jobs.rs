//! Outputs which may finish after the source tab is parked or closed.
//! Own one channel and destination per request. Never move results to the
//! currently active document or use its title to describe a previous job.
use sheetcore::{Workbook, print::PdfFontPack, xlsx::SaveTarget};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
};

pub(crate) enum PdfScope {
    Sheet(usize, Option<Vec<usize>>),
    Selection(usize, Option<Vec<usize>>, Vec<sheetcore::print::PrintRect>),
    Workbook,
}

type ResultRx<T> = Receiver<Result<T, String>>;

struct Owner {
    uid: u64,
    title: String,
    // Distinguish repeated submissions to the same destination in status history.
    serial: u64,
}

struct Export<T> {
    owner: Owner,
    dest: PathBuf,
    rx: ResultRx<T>,
}

#[derive(Default)]
pub(crate) struct OutputJobs {
    serial: u64,
    pdf: Vec<Export<(PathBuf, usize)>>,
    clean: Vec<Export<PathBuf>>,
    checks: Vec<Export<(u64, SaveTarget)>>,
    print: Option<(Owner, ResultRx<String>)>,
}

impl OutputJobs {
    pub(crate) fn is_printing(&self) -> bool {
        self.print.is_some()
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.is_printing()
            || !self.pdf.is_empty()
            || !self.clean.is_empty()
            || !self.checks.is_empty()
    }

    /// Files the user asked for that are not complete yet. A print job writes none.
    pub(crate) fn writes_files(&self) -> bool {
        !self.pdf.is_empty() || !self.clean.is_empty() || !self.checks.is_empty()
    }

    fn owner(&mut self, uid: u64, wb: &Workbook) -> Owner {
        self.serial = self.serial.wrapping_add(1);
        Owner {
            uid,
            title: wb.title(),
            serial: self.serial,
        }
    }

    pub(crate) fn register_print(&mut self, uid: u64, wb: &Workbook, rx: ResultRx<String>) {
        debug_assert!(!self.is_printing());
        self.print = Some((self.owner(uid, wb), rx));
    }

    // Limit workbook snapshots retained by queued jobs even if the worker pool is busy.
    fn check_slot(&self) -> Result<(), String> {
        if self.pdf.len() + self.clean.len() + self.checks.len() >= 8 {
            return Err(crate::i18n::pick(
                "后台导出任务已满，请等待现有任务完成后重试",
                "The export queue is full. Wait for a job to finish and try again.",
            )
            .to_owned());
        }
        Ok(())
    }

    pub(crate) fn check_clean_target(
        &mut self,
        uid: u64,
        generation: u64,
        wb: &Workbook,
        selection: SaveTarget,
    ) -> Result<(), String> {
        self.check_slot()?;
        let dest = selection.path().to_owned();
        let (tx, rx) = mpsc::channel();
        crate::recalc_sched::save_worker_pool()
            .submit(move || {
                let result = selection
                    .resolve()
                    .map(|target| (generation, target))
                    .map_err(|err| format!("无法核验导出目标：{err:#}"));
                let _ = tx.send(result);
            })
            .map_err(|err| format!("未能启动副本目标检查：{err}"))?;
        let owner = self.owner(uid, wb);
        self.checks.push(Export { owner, dest, rx });
        Ok(())
    }

    pub(crate) fn take_clean_target(&mut self) -> Option<(u64, Result<(u64, SaveTarget), String>)> {
        let (owner, _, result) = next_result(&mut self.checks)?;
        Some((owner.uid, result))
    }

    pub(crate) fn register_clean(
        &mut self,
        uid: u64,
        wb: &Workbook,
        dest: PathBuf,
        rx: ResultRx<PathBuf>,
    ) -> Result<(), String> {
        self.check_slot()?;
        let owner = self.owner(uid, wb);
        self.clean.push(Export { owner, dest, rx });
        Ok(())
    }

    pub(crate) fn start_pdf(
        &mut self,
        uid: u64,
        wb: Workbook,
        target: SaveTarget,
        scope: PdfScope,
        pack: Option<PdfFontPack>,
    ) -> Result<(), String> {
        self.start_pdf_with_protected(uid, wb, target, scope, pack, Vec::new())
    }

    pub(crate) fn start_pdf_with_protected(
        &mut self,
        uid: u64,
        wb: Workbook,
        target: SaveTarget,
        scope: PdfScope,
        pack: Option<PdfFontPack>,
        mut protected: Vec<PathBuf>,
    ) -> Result<(), String> {
        let in_use = crate::i18n::pick(
            "目标文件正在工作簿中使用，不能覆盖已打开的工作簿，请选择其他路径",
            "The destination matches an open workbook. Choose a different path.",
        );
        if let Some(wb_path) = wb.path.as_ref() {
            protected.push(wb_path.clone());
        }
        if protected
            .iter()
            .any(|p| crate::single_instance::same_path_text(p, target.path()))
        {
            return Err(in_use.to_owned());
        }
        let (tx, rx) = mpsc::channel();
        self.register_pdf(uid, &wb, target.path().to_owned(), rx)?;
        let tx_err = tx.clone();
        let in_use_owned = in_use.to_owned();
        if let Err(err) = crate::recalc_sched::save_worker_pool().submit(move || {
            let probe = crate::single_instance::PathComparison::new(target.path());
            let result = if protected.iter().any(|p| probe.matches(p)) {
                Err(in_use_owned)
            } else {
                match pack.map_or_else(crate::print_studio::build_pdf_font_pack, Ok) {
                    Ok(pack) => target
                        .write_export(|stage| match scope {
                            PdfScope::Sheet(index, pages) => {
                                sheetcore::print::export_pdf_sheet_with_pack(
                                    &wb,
                                    index,
                                    stage,
                                    pack,
                                    wb.path.as_deref(),
                                    pages.as_deref(),
                                )
                            }
                            PdfScope::Selection(index, pages, regions) => {
                                sheetcore::print::export_pdf_areas_with_pack(
                                    &wb,
                                    index,
                                    stage,
                                    pack,
                                    wb.path.as_deref(),
                                    pages.as_deref(),
                                    &regions,
                                )
                            }
                            PdfScope::Workbook => sheetcore::print::export_workbook_pdf_with_pack(
                                &wb,
                                stage,
                                pack,
                                wb.path.as_deref(),
                            ),
                        })
                        .map(|n| (target.path().to_owned(), n))
                        .map_err(|e| format!("{e:#}")),
                    Err(e) => Err(format!("内嵌字体解析失败 {e:#}")),
                }
            };
            crate::recalc_sched::drop_large_workbook_and_collect(wb);
            let _ = tx.send(result);
        }) {
            let _ = tx_err.send(Err(format!("无法启动后台 PDF 导出线程：{err}")));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn take_pdf_receiver(&mut self) -> ResultRx<(PathBuf, usize)> {
        self.pdf.pop().unwrap().rx
    }

    #[cfg(test)]
    pub(crate) fn defer_pdf(
        &mut self,
        rx: ResultRx<(PathBuf, usize)>,
    ) -> ResultRx<(PathBuf, usize)> {
        std::mem::replace(&mut self.pdf.last_mut().unwrap().rx, rx)
    }

    pub(crate) fn register_pdf(
        &mut self,
        uid: u64,
        wb: &Workbook,
        dest: PathBuf,
        rx: ResultRx<(PathBuf, usize)>,
    ) -> Result<(), String> {
        self.check_slot()?;
        let owner = self.owner(uid, wb);
        self.pdf.push(Export { owner, dest, rx });
        Ok(())
    }
}

fn receive<T>(rx: &ResultRx<T>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(crate::i18n::pick(
            "后台任务异常中止",
            "Worker disconnected",
        )
        .to_owned())),
    }
}

fn next_result<T>(jobs: &mut Vec<Export<T>>) -> Option<(Owner, PathBuf, Result<T, String>)> {
    let (index, result) = jobs
        .iter()
        .enumerate()
        .find_map(|(i, job)| Some((i, receive(&job.rx)?)))?;
    let job = jobs.remove(index);
    Some((job.owner, job.dest, result))
}

pub(crate) struct OutputReceipt {
    pub(crate) uid: u64,
    pub(crate) text: String,
    pub(crate) ok: bool,
    pub(crate) clean_copy: bool,
    pub(crate) print_failure: Option<(String, String)>,
}

impl Owner {
    fn receipt(self, ok: bool, msg: String) -> OutputReceipt {
        OutputReceipt {
            uid: self.uid,
            text: format!("[{} · #{}] {msg}", self.title, self.serial),
            ok,
            clean_copy: false,
            print_failure: None,
        }
    }
}

impl OutputJobs {
    // Drain one available result at a time. A delayed export doesn't block
    // results which are already available from a different worker.
    pub(crate) fn poll_next(&mut self) -> Option<OutputReceipt> {
        let en = crate::i18n::is_en();
        if let Some((owner, dest, result)) = next_result(&mut self.pdf) {
            let path = dest.display();
            let msg = match &result {
                Ok((_, pages)) if en => format!("Exported {path} ({pages} pages)"),
                Ok((_, pages)) => format!("已导出 {path}（共 {pages} 页）"),
                Err(error) if en => format!("Failed to export {path}: {error}"),
                Err(error) => format!("导出失败 {path}：{error}"),
            };
            return Some(owner.receipt(result.is_ok(), msg));
        }
        if let Some((owner, dest, result)) = next_result(&mut self.clean) {
            let path = dest.display();
            let msg = match &result {
                Ok(_) if en => format!("Exported a clean copy (no audit history): {path}"),
                Ok(_) => format!("已导出对外干净副本（不含审计记录）：{path}"),
                Err(error) if en => format!("Failed to export clean copy {path}: {error}"),
                Err(error) => format!("导出干净副本失败 {path}：{error}"),
            };
            let mut receipt = owner.receipt(result.is_ok(), msg);
            receipt.clean_copy = true;
            return Some(receipt);
        }
        let result = receive(&self.print.as_ref()?.1)?;
        let (owner, _) = self.print.take()?;
        Some(match result {
            Ok(msg) => owner.receipt(true, msg),
            Err(detail) => {
                let title = crate::i18n::pick("打印失败", "Print failed");
                let header = format!("{title} · {}", owner.title);
                let mut receipt = owner.receipt(false, format!("{title}：{detail}"));
                receipt.print_failure = Some((header, detail));
                receipt
            }
        })
    }
}
