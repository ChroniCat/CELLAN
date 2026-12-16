//! On-demand read-only workbook snapshot cache and live Python export recorder.
use super::*;
use crate::ai_sandbox::CreatedOutputFile;
use sheetcore::Workbook;
use std::path::{Path, PathBuf};

pub(crate) struct PythonSnapshot {
    pub(crate) revision: (u64, u64, u64),
    pub(crate) calculated: bool,
    pub(crate) wb: Arc<Workbook>,
}

impl PythonSnapshot {
    pub(super) fn matches(
        &self,
        revision: (u64, u64, u64),
        calculated: bool,
        wb: &Workbook,
        live: &Workbook,
    ) -> bool {
        self.revision == revision
            && self.calculated == calculated
            && self.wb.coord_epoch() == wb.coord_epoch()
            && self.wb.path == wb.path
            && self.wb.decrypted == live.decrypted
            && self.wb.sheets.iter().zip(&live.sheets).all(|(a, b)| {
                a.identity == b.identity
                    && a.freeze == b.freeze
                    && a.rows.revision() == b.rows.revision()
                    && a.cols.revision() == b.cols.revision()
            })
            && self.wb.sheets.len() == wb.sheets.len()
            && self.wb.sheets.iter().zip(&wb.sheets).all(|(a, b)| {
                a.identity == b.identity
                    && a.name == b.name
                    && a.cell_version() == b.cell_version()
                    && a.display_style_revision() == b.display_style_revision()
            })
    }
}

pub(crate) struct PythonExports {
    pub(super) index: usize,
    pub(super) rx: mpsc::Receiver<(PathBuf, CreatedOutputFile)>,
}

impl AiState {
    pub(crate) fn record_python_exports(
        &mut self,
        root: Option<&Path>,
        files: &[CreatedOutputFile],
    ) {
        let (Some(root), Some(last)) = (root, self.messages.last_mut()) else {
            return;
        };
        Self::append_python_exports(last, root, files);
    }

    fn append_python_exports(last: &mut AiMessage, root: &Path, files: &[CreatedOutputFile]) {
        for file in files {
            let host_path = root.join(&file.relative_path);
            if last
                .exported_files
                .iter()
                .any(|other| other.host_path == host_path)
            {
                continue;
            }
            last.exported_files.push(AiExportedFile {
                host_path,
                display_name: file
                    .relative_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&file.relative_path)
                    .to_owned(),
                virtual_path: file.virtual_path.clone(),
                bytes_written: file.bytes_written,
            });
        }
    }

    pub(crate) fn record_live_python_exports(&mut self) {
        let messages = &mut self.messages;
        self.pending_python_exports.retain(|pending| {
            let Some(message) = messages.get_mut(pending.index) else {
                return false;
            };
            loop {
                match pending.rx.try_recv() {
                    Ok((root, file)) => Self::append_python_exports(message, &root, &[file]),
                    Err(TryRecvError::Empty) => return true,
                    Err(TryRecvError::Disconnected) => return false,
                }
            }
        });
    }
}

#[cfg(test)]
#[path = "python_run_tests.rs"]
mod tests;
