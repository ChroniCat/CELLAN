//! Outputs which may finish after the source tab is parked or closed.
//! Own one channel and destination per request. Never move results to the
//! currently active document or use its title to describe a previous job.
use crate::{NoticeBanner, NoticeLevel, SheetApp, TabSlot, app_state::StatusLevel};
use sheetcore::{Workbook, print::PdfFontPack, xlsx::SaveTarget};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
};

pub(crate) enum PdfScope {
    Sheet(usize, Option<Vec<usize>>),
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
    print: Option<(Owner, ResultRx<String>)>,
}

impl OutputJobs {
    pub(crate) fn is_printing(&self) -> bool {
        self.print.is_some()
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.is_printing() || !self.pdf.is_empty() || !self.clean.is_empty()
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
        if self.pdf.len() + self.clean.len() >= 8 {
            return Err(crate::i18n::pick(
                "后台导出任务已满，请等待现有任务完成后重试",
                "The export queue is full. Wait for a job to finish and try again.",
            )
            .to_owned());
        }
        Ok(())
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
        let (tx, rx) = mpsc::channel();
        self.register_pdf(uid, &wb, target.path().to_owned(), rx)?;
        let tx_err = tx.clone();
        if let Err(err) = crate::recalc_sched::save_worker_pool().submit(move || {
            let result = match pack.map_or_else(crate::print_studio::build_pdf_font_pack, Ok) {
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

impl SheetApp {
    pub(crate) fn poll_output_jobs(&mut self) {
        let en = crate::i18n::is_en();
        while let Some((owner, dest, result)) = next_result(&mut self.app.outputs.pdf) {
            let path = dest.display();
            let msg = match result {
                Ok((_, pages)) if en => format!("Exported {path} ({pages} pages)"),
                Ok((_, pages)) => format!("已导出 {path}（共 {pages} 页）"),
                Err(ref error) if en => format!("Failed to export {path}: {error}"),
                Err(ref error) => format!("导出失败 {path}：{error}"),
            };
            self.record_output(&owner, result.is_ok(), msg);
        }
        while let Some((owner, dest, result)) = next_result(&mut self.app.outputs.clean) {
            let path = dest.display();
            let msg = match &result {
                Ok(_) if en => format!("Exported a clean copy (no audit history): {path}"),
                Ok(_) => format!("已导出对外干净副本（不含审计记录）：{path}"),
                Err(error) if en => format!("Failed to export clean copy {path}: {error}"),
                Err(error) => format!("导出干净副本失败 {path}：{error}"),
            };
            if owner.uid == self.doc_uid {
                self.dialogs.review.audit_archive_msg = Some((result.is_ok(), msg.clone()));
            }
            self.record_output(&owner, result.is_ok(), msg);
        }
        if let Some((_, rx)) = &self.app.outputs.print
            && let Some(result) = receive(rx)
        {
            let (owner, _) = self.app.outputs.print.take().unwrap();
            match result {
                Ok(msg) => self.record_output(&owner, true, msg),
                Err(detail) => {
                    let title = crate::i18n::pick("打印失败", "Print failed");
                    self.record_output(&owner, false, format!("{title}：{detail}"));
                    let mut banner = NoticeBanner {
                        level: NoticeLevel::Error,
                        title: format!("{title} · {}", owner.title),
                        detail,
                        actions: Vec::new(),
                        tag: Some("print_err"),
                        target_doc_uid: Some(owner.uid),
                    };
                    if owner.uid != self.doc_uid {
                        for tab in &mut self.workspace.tabs {
                            if let TabSlot::Parked(doc) = tab
                                && doc.core.doc_uid == owner.uid
                            {
                                doc.state.load.push_notice(banner);
                                return;
                            }
                        }
                        // No open document owns the result any more.
                        banner.target_doc_uid = None;
                    }
                    self.doc.load.push_notice(banner);
                }
            }
        }
    }

    fn record_output(&mut self, owner: &Owner, ok: bool, msg: String) {
        // Record each result immediately: several channels can be ready in the same frame.
        self.set_status_with_level(
            if ok {
                StatusLevel::Info
            } else {
                StatusLevel::Error
            },
            format!("[{} · #{}] {msg}", owner.title, owner.serial),
        );
    }
}
