//! Whether every picture of a document can still be found, answered without holding up the window.
//!
//! Pictures that were not loaded stay in the document's package. Checking them opens, and for an
//! encrypted file decrypts, that package, possibly on a share that does not respond. A worker
//! does it once and the names it saw answer later questions, also for pictures added meanwhile.
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use sheetcore::Workbook;
use sheetcore::model::{MediaPackages, MediaPackagesId, PackagePictures};

/// "Something is missing" is looked up again after this time: a share comes back, or the host
/// saves the pictures into the shared file.
const MISSING_VALID: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PictureState {
    Complete,
    Missing,
    /// Not known yet. Never treat this as complete: wait, or let the [`PictureGate`] of the
    /// worker decide before anything is written.
    Checking,
}

struct Answer {
    package: MediaPackagesId,
    found: PackagePictures,
    at: Instant,
}

/// One document's knowledge about its package. Travels with the tab.
#[derive(Default)]
pub(crate) struct PictureCheck {
    answer: Option<Answer>,
    running: Option<(MediaPackagesId, Receiver<PackagePictures>)>,
    /// What the worker of the save in flight sees. It may look only after a long calculation.
    saving: Option<(MediaPackagesId, Receiver<PackagePictures>)>,
    refused: Option<Arc<AtomicBool>>,
    /// How many look-ups were started for the window. Each opens the package once.
    #[cfg(test)]
    pub(crate) lookups: u32,
}

/// Excel's own placeholder for a lost picture. It is kept as it is, so nothing is missing.
pub(crate) fn is_lost_picture(part: &str) -> bool {
    part.rsplit('/').next().unwrap_or(part).eq_ignore_ascii_case("NULL")
}

fn wanted(wb: &Workbook) -> impl Iterator<Item = &str> {
    wb.unloaded_picture_parts().filter(|part| !is_lost_picture(part))
}

fn state_of(found: &PackagePictures, wb: &Workbook) -> PictureState {
    let mut state = PictureState::Complete;
    for part in wanted(wb) {
        match found.holds(part) {
            Some(true) => {}
            Some(false) => return PictureState::Missing,
            None => state = PictureState::Checking,
        }
    }
    state
}

impl PictureCheck {
    /// The current answer, starting a look-up when there is none. Reads nothing itself.
    pub(crate) fn state(&mut self, wb: &Workbook) -> PictureState {
        let state = self.known(wb);
        if state != PictureState::Checking {
            return state;
        }
        let packages = wb.media_packages();
        let package = packages.id();
        if self.running.as_ref().is_none_or(|(running, _)| *running != package) {
            #[cfg(test)]
            {
                self.lookups += 1;
            }
            let parts = wanted(wb).map(str::to_owned).collect::<BTreeSet<_>>();
            let (tx, rx) = mpsc::channel();
            self.running = Some((package, rx));
            crate::bg_gate::spawn_named("cellan-picture-check", move || {
                let _ = tx.send(packages.find_pictures(&parts));
            });
        }
        state
    }

    /// What earlier look-ups say. For work whose worker runs a [`PictureGate`] anyway.
    pub(crate) fn known(&mut self, wb: &Workbook) -> PictureState {
        if wanted(wb).next().is_none() {
            return PictureState::Complete;
        }
        self.collect();
        let packages = wb.media_packages();
        if packages.is_empty() {
            return PictureState::Missing;
        }
        let package = packages.id();
        let Some(answer) = self.answer.as_ref().filter(|a| a.package == package) else {
            return PictureState::Checking;
        };
        match state_of(&answer.found, wb) {
            PictureState::Missing if answer.at.elapsed() >= MISSING_VALID => PictureState::Checking,
            state => state,
        }
    }

    /// Like [`Self::state`], but keeps reporting missing pictures while they are looked up again,
    /// so that buttons do not come and go.
    pub(crate) fn shown_state(&mut self, wb: &Workbook) -> PictureState {
        let state = self.state(wb);
        if state != PictureState::Checking {
            return state;
        }
        match &self.answer {
            Some(a) if a.package == wb.media_packages().id()
                && state_of(&a.found, wb) == PictureState::Missing => PictureState::Missing,
            _ => PictureState::Checking,
        }
    }

    fn collect(&mut self) {
        for slot in [&mut self.running, &mut self.saving] {
            let Some((package, rx)) = slot else { continue };
            match rx.try_recv() {
                Ok(found) => {
                    self.answer = Some(Answer { package: package.clone(), found, at: Instant::now() });
                    *slot = None;
                }
                Err(TryRecvError::Disconnected) => *slot = None,
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    /// The package on disk was replaced, for example by a save.
    pub(crate) fn forget(&mut self) {
        (self.answer, self.running, self.saving, self.refused) = (None, None, None, None);
    }

    /// The last word for a save that is about to start: its worker looks before writing, however
    /// old the answer shown to the user is.
    pub(crate) fn gate(&mut self, wb: &Workbook) -> PictureGate {
        (self.saving, self.refused) = (None, None);
        let mut gate = PictureGate::new(wb);
        if !gate.parts.is_empty() {
            let (tx, rx) = mpsc::channel();
            let refused = Arc::new(AtomicBool::new(false));
            self.saving = Some((gate.packages.id(), rx));
            self.refused = Some(refused.clone());
            gate.report = Some((tx, refused));
        }
        gate
    }

    /// Whether the save that just failed was stopped by its gate.
    pub(crate) fn take_refused(&mut self) -> bool {
        self.refused.take().is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) fn settle(&mut self) {
        if let Some((package, rx)) = self.running.take()
            && let Ok(found) = rx.recv_timeout(Duration::from_secs(20))
        {
            self.answer = Some(Answer { package, found, at: Instant::now() });
        }
    }
}

/// Runs on the worker that writes a file and refuses when a picture would be lost.
pub(crate) struct PictureGate {
    packages: MediaPackages,
    parts: BTreeSet<String>,
    report: Option<(Sender<PackagePictures>, Arc<AtomicBool>)>,
}

impl PictureGate {
    pub(crate) fn new(wb: &Workbook) -> Self {
        Self {
            packages: wb.media_packages(),
            parts: wanted(wb).map(str::to_owned).collect(),
            report: None,
        }
    }

    pub(crate) fn has_missing(self) -> bool {
        if self.parts.is_empty() {
            return false;
        }
        let found = self.packages.find_pictures(&self.parts);
        let missing = self.parts.iter().any(|part| found.holds(part) != Some(true));
        if let Some((tx, refused)) = self.report {
            refused.store(missing, Ordering::Release);
            let _ = tx.send(found);
        }
        missing
    }
}
