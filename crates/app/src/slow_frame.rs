//! Slow-frame diagnostics. Only timings and numeric counters enter the bounded queue.
use std::path::Path;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_millis(50);
const LOG_LIMIT: u64 = 1024 * 1024;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_PHASES: std::cell::Cell<Timings> = std::cell::Cell::default();
}

#[cfg_attr(test, derive(Clone, Copy))]
#[derive(Default)]
pub(crate) struct Timings {
    pub(crate) sync: Duration,
    pub(crate) calc: Duration,
    pub(crate) save: Duration,
    pub(crate) open: Duration,
    pub(crate) links: Duration,
    pub(crate) grid: Duration,
    pub(crate) dialogs: Duration,
    pub(crate) waits: Waits,
}

/// Time the UI thread spent waiting for the user or for another program. The phase it happened in
/// contains it as well.
#[derive(Clone, Copy, Default)]
pub(crate) struct Waits {
    pub(crate) native_dialog: Duration,
    pub(crate) clipboard: Duration,
}

thread_local! {
    static WAITS: std::cell::Cell<Waits> = const {
        std::cell::Cell::new(Waits { native_dialog: Duration::ZERO, clipboard: Duration::ZERO })
    };
    static WAITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Copy)]
pub(crate) enum Wait {
    /// A system dialog is open
    NativeDialog,
    /// The clipboard is being read
    Clipboard,
}

impl Wait {
    /// Counts the time until the guard is dropped. A wait inside another one counts only once.
    pub(crate) fn begin(self) -> impl Drop {
        struct Guard(Option<(Wait, Instant)>);
        impl Drop for Guard {
            fn drop(&mut self) {
                let Some((wait, start)) = self.0 else { return };
                WAITING.with(|waiting| waiting.set(false));
                let mut waits = WAITS.with(std::cell::Cell::get);
                *match wait {
                    Wait::NativeDialog => &mut waits.native_dialog,
                    Wait::Clipboard => &mut waits.clipboard,
                } += start.elapsed();
                WAITS.with(|total| total.set(waits));
            }
        }
        let nested = WAITING.with(|waiting| waiting.replace(true));
        Guard((!nested).then(|| (self, Instant::now())))
    }
}

struct Sample {
    at: u64,
    total: Duration,
    phases: Timings,
    books: usize,
    rooms: usize,
    active_users: usize,
    working_set: u64,
    cpu_ms: u64,
    jobs: crate::recalc_sched::Workload,
}

#[cfg(windows)]
pub(crate) fn cpu_ms() -> u64 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut start, mut end, mut kernel, mut user) = Default::default();
    // SAFETY: the pseudo-handle is valid for this process, and all four outputs are writable.
    unsafe {
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut start,
            &mut end,
            &mut kernel,
            &mut user,
        ) == 0
        {
            return 0;
        }
    }
    let ticks = |t: windows_sys::Win32::Foundation::FILETIME| {
        (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
    };
    (ticks(kernel) + ticks(user)) / 10_000
}

#[cfg(windows)]
pub(crate) fn working_set() -> u64 {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let mut info = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of_val(&info) as u32;
    // SAFETY: the output buffer and size describe the same PROCESS_MEMORY_COUNTERS.
    unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size);
    }
    info.WorkingSetSize as u64
}

#[cfg(not(windows))]
pub(crate) fn cpu_ms() -> u64 {
    0
}
#[cfg(not(windows))]
pub(crate) fn working_set() -> u64 {
    0
}

pub(crate) struct Frame {
    start: Instant,
    cpu_start: u64,
    pub(crate) phases: Timings,
}

impl Frame {
    pub(crate) fn begin() -> Self {
        WAITS.with(std::cell::Cell::take);
        Self {
            start: Instant::now(),
            cpu_start: cpu_ms(),
            phases: Timings::default(),
        }
    }

    pub(crate) fn finish(mut self, counts: impl FnOnce() -> (usize, usize, usize)) {
        self.phases.waits = WAITS.with(std::cell::Cell::take);
        #[cfg(test)]
        TEST_PHASES.with(|slot| slot.set(self.phases));
        let total = self.start.elapsed();
        if total < LIMIT {
            return;
        }
        let (books, rooms, active_users) = counts();
        let sample = Sample {
            at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            total,
            phases: self.phases,
            books,
            rooms,
            active_users,
            working_set: working_set(),
            jobs: crate::recalc_sched::workload(),
            cpu_ms: cpu_ms().saturating_sub(self.cpu_start),
        };
        // Tests never leave a detached logger pointing at a later test's profile.
        #[cfg(not(test))]
        enqueue(sample);
        #[cfg(test)]
        let _ = sample;
    }
}

#[cfg(not(test))]
fn enqueue(sample: Sample) {
    use std::sync::{OnceLock, mpsc};
    static SENDER: OnceLock<Option<mpsc::SyncSender<Sample>>> = OnceLock::new();
    if let Some(tx) = SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(32);
        std::thread::Builder::new()
            .name("slow-frames".into())
            .spawn(move || {
                let Some(dir) = std::env::var_os("LOCALAPPDATA")
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("CELLAN"))
                else {
                    return;
                };
                for sample in rx {
                    let _ = append(&dir, sample);
                }
            })
            .ok()
            .map(|_| tx)
    }) {
        let _ = tx.try_send(sample);
    }
}

fn append(dir: &Path, sample: Sample) -> std::io::Result<()> {
    use std::{fs, io::Write};
    fs::create_dir_all(dir)?;
    let path = dir.join("slow-frames.log");
    let t = sample.phases;
    let rest = sample
        .total
        .saturating_sub(t.sync + t.calc + t.save + t.open + t.links + t.grid + t.dialogs);
    let line = format!(
        "unix_ms={} version={} books={} rooms={} active_users={} rss_mib={} process_cpu_ms={} total_us={} sync_us={} calc_us={} save_us={} open_us={} links_us={} grid_us={} dialogs_us={} other_us={} calc_queued={} calc_running={} calc_finished={} calc_withdrawn={} silent_snapshots={} disposed_batches={} native_dialog_us={} clipboard_us={}\n",
        sample.at,
        crate::update::VERSION,
        sample.books,
        sample.rooms,
        sample.active_users,
        sample.working_set / 1_048_576,
        sample.cpu_ms,
        sample.total.as_micros(),
        t.sync.as_micros(),
        t.calc.as_micros(),
        t.save.as_micros(),
        t.open.as_micros(),
        t.links.as_micros(),
        t.grid.as_micros(),
        t.dialogs.as_micros(),
        rest.as_micros(),
        sample.jobs.queued,
        sample.jobs.running,
        sample.jobs.finished,
        sample.jobs.withdrawn,
        sample.jobs.snapshots,
        sample.jobs.disposed,
        t.waits.native_dialog.as_micros(),
        t.waits.clipboard.as_micros(),
    );
    if fs::metadata(&path).is_ok_and(|m| m.len() + line.len() as u64 > LOG_LIMIT) {
        fs::rename(&path, dir.join("slow-frames.previous.log"))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_only_and_bounded_rotation() {
        let env = crate::test_env::TestEnv::new("slow-frame");
        let dir = env.profile();
        let path = dir.join("slow-frames.log");
        for _ in 0..2 {
            std::fs::File::create(&path)
                .unwrap()
                .set_len(LOG_LIMIT)
                .unwrap();
            append(
                &dir,
                Sample {
                    at: 1,
                    total: LIMIT,
                    phases: Timings {
                        sync: Duration::from_millis(28),
                        waits: Waits {
                            native_dialog: Duration::from_millis(9),
                            clipboard: Duration::from_millis(3),
                        },
                        ..Default::default()
                    },
                    books: 3,
                    rooms: 3,
                    active_users: 2,
                    working_set: 0,
                    cpu_ms: 10,
                    jobs: crate::recalc_sched::Workload {
                        queued: 2, running: 1, finished: 30, withdrawn: 4, snapshots: 3, disposed: 7,
                    },
                },
            )
            .unwrap();
            let line = std::fs::read_to_string(&path).unwrap();
            assert!(line.contains("rooms=3 active_users=2"));
            assert!(line.contains("sync_us=28000") && line.contains("other_us=22000"));
            assert!(line.contains("calc_queued=2 calc_running=1 calc_finished=30 calc_withdrawn=4 silent_snapshots=3 disposed_batches=7"));
            // Added at the end: they are part of the phases above, not of the remaining time.
            assert!(line.ends_with("disposed_batches=7 native_dialog_us=9000 clipboard_us=3000\n"));
            assert!(line.split_whitespace().all(|v| {
                v.split_once('=')
                    .unwrap()
                    .1
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.')
            }));
            assert_eq!(
                std::fs::metadata(dir.join("slow-frames.previous.log"))
                    .unwrap()
                    .len(),
                LOG_LIMIT
            );
        }
    }

    #[test]
    fn waits_count_once_and_belong_to_one_frame() {
        let pause = Duration::from_millis(2);
        drop(Wait::Clipboard.begin());
        std::thread::sleep(pause);
        let frame = Frame::begin();
        {
            let _dialog = Wait::NativeDialog.begin();
            let _inside = Wait::Clipboard.begin();
            std::thread::sleep(pause);
        }
        frame.finish(|| (0, 0, 0));
        let waits = TEST_PHASES.with(std::cell::Cell::get).waits;
        assert!(waits.native_dialog >= pause);
        assert_eq!(waits.clipboard, Duration::ZERO, "part of the dialog's time");

        let frame = Frame::begin();
        {
            let _read = Wait::Clipboard.begin();
            std::thread::sleep(pause);
        }
        // Another thread's wait does not hold this one up.
        std::thread::spawn(|| drop(Wait::NativeDialog.begin())).join().unwrap();
        frame.finish(|| (0, 0, 0));
        let waits = TEST_PHASES.with(std::cell::Cell::get).waits;
        assert_eq!(waits.native_dialog, Duration::ZERO);
        assert!(waits.clipboard >= pause);
    }
}
