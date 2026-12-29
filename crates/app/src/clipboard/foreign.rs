//! Pasting what another program copied.
//!
//! Excel and WPS only prepare the data when somebody asks for it, and whoever asks waits until
//! they are done. So a worker asks, and the paste command runs again on what it got.

pub(crate) use super::sparse::PasteSpecialBgConfig;
use crate::office_clipboard::{self, RawHtmlRead, RawTextRead};
use crate::wps_menus::PasteMode;
use std::cell::{Cell, RefCell};
use std::sync::mpsc;

/// The paste the user asked for, to be run once the data is here.
#[derive(Clone)]
pub(crate) enum PasteCommand {
    Paste { values_only: bool, text: Option<String> },
    Special(PasteSpecialBgConfig),
    ValuesVisible,
    Variant(PasteMode),
    Link,
    Picture,
}

/// Identifies one copy on the system clipboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Stamp {
    pub(super) seq: Option<u32>,
    /// Window of the program that copied, 0 when it is gone or gave none.
    pub(super) owner: usize,
}

impl Stamp {
    pub(super) fn now() -> Self {
        #[cfg(test)]
        {
            TEST_SOURCE.with(|s| s.borrow().as_ref().map(|s| s.stamp)).unwrap_or_default()
        }
        #[cfg(not(test))]
        {
            Self { seq: super::current_os_clipboard_seq(), owner: office_clipboard::owner_window().0 }
        }
    }

    pub(super) fn read_text_if_current(self) -> Option<RawTextRead> {
        #[cfg(test)]
        { None }
        #[cfg(not(test))]
        {
            let batch = office_clipboard::ReadBatch::open()?;
            if self.seq.is_none() || self != Self::now() {
                return None;
            }
            office_clipboard::read_raw_unicode_text_checked_in(
                super::paste::MAX_TSV_INPUT_BYTES, Some(&batch),
            )
        }
    }

    /// A sequence change is legitimate only while holding this same copy
    /// open (WM_RENDERFORMAT). Waiting for the worker or polling its reply
    /// does not grant that exception, even when the owning HWND is unchanged.
    fn read_locked(self, acquired: Self, read: impl FnOnce() -> (Copied, Self)) -> ReadResult {
        if self.seq.is_none() || acquired != self {
            return Err(changed_message());
        }
        let (got, rendered) = read();
        if rendered == self || (rendered.seq.is_some() && self.owner != 0 && rendered.owner == self.owner) {
            Ok((got, rendered))
        } else {
            Err(changed_message())
        }
    }
}

/// What the worker read. `None` on the outside of a format: nobody asked the other program for it.
#[derive(Clone, Default)]
pub(crate) struct Copied {
    #[cfg(test)]
    pub(super) read_stamps: Option<(Stamp, Stamp)>,
    pub(super) has_xml: bool,
    pub(super) has_html: bool,
    pub(super) xml: Option<Option<Vec<u8>>>,
    pub(super) html: Option<Option<RawHtmlRead>>,
    pub(super) text: Option<Option<RawTextRead>>,
    /// Width, height and PNG data.
    pub(super) picture: Option<(u32, u32, Vec<u8>)>,
}

/// Which formats the paste can use. Every one of them costs the other program time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Wants {
    pub(super) tables: bool,
    /// HTML carries no formulas, so pasting values only never looks at it.
    pub(super) html: bool,
    /// Also when there is a table: the command compares the text with the last copy made here.
    pub(super) text: bool,
    pub(super) picture: bool,
    /// The other formats too, although a table was found.
    pub(super) all: bool,
}

impl Wants {
    pub(super) const TABLES: Self = Self { tables: true, html: true, text: false, picture: false, all: false };
    pub(super) const TEXT: Self = Self { tables: false, html: false, text: true, picture: false, all: false };

    #[cfg(not(test))]
    fn read(self, stamp: Stamp) -> ReadResult {
        // arboard opens the image in its own scope. A concurrent change
        // cannot be attributed to that read, so require an unchanged copy.
        if self.picture {
            if Stamp::now() != stamp {
                return Err(changed_message());
            }
            if let Some(picture) = office_clipboard::read_picture() {
                if Stamp::now() != stamp || stamp.seq.is_none() {
                    return Err(changed_message());
                }
                return Ok((Copied { picture: Some(picture), ..Default::default() }, stamp));
            }
        }
        let batch = office_clipboard::ReadBatch::open().ok_or_else(changed_message)?;
        stamp.read_locked(Stamp::now(), || (self.formats(&batch), Stamp::now()))
    }

    #[cfg(not(test))]
    fn formats(self, batch: &office_clipboard::ReadBatch) -> Copied {
        let mut got = Copied {
            has_xml: office_clipboard::has_xml_spreadsheet(),
            has_html: office_clipboard::has_html_format(),
            ..Default::default()
        };
        let mut found_table = false;
        if self.tables && got.has_xml {
            let raw = office_clipboard::read_raw_xmlss_in(Some(batch));
            found_table = raw.as_ref().is_some_and(|raw| raw.windows(4).any(|w| w == b"Cell"));
            got.xml = Some(raw);
        }
        if self.html && got.has_html && (!found_table || self.all) {
            got.html = Some(office_clipboard::read_raw_html_checked_in(Some(batch)));
        }
        if self.text || !found_table {
            got.text = Some(office_clipboard::read_raw_unicode_text_checked_in(
                super::paste::MAX_TSV_INPUT_BYTES, Some(batch),
            ));
        }
        got
    }
}

pub(super) type ReadResult = Result<(Copied, Stamp), String>;

pub(super) struct Reading {
    pub(super) result: mpsc::Receiver<ReadResult>,
    pub(super) command: PasteCommand,
    pub(super) wants: Wants,
}

impl Reading {
    /// Asks the other program on a worker.
    pub(super) fn start(command: PasteCommand, wants: Wants, stamp: Stamp) -> Self {
        let (tx, result) = mpsc::channel();
        #[cfg(test)]
        let source = TEST_SOURCE.with(|s| s.borrow().clone()).expect("a clipboard to read");
        crate::bg_gate::spawn_named("cellan-clipboard-read", move || {
            #[cfg(test)]
            let read = {
                let copied = (source.read)();
                let (opened, rendered) = copied.read_stamps.unwrap_or((source.stamp, source.stamp));
                stamp.read_locked(opened, || (copied, rendered))
            };
            #[cfg(not(test))]
            let read = wants.read(stamp);
            let _ = tx.send(read);
        });
        Self { result, command, wants }
    }
}

pub(super) fn changed_message() -> String {
    crate::i18n::pick(
        "剪贴板内容已更改，已取消粘贴，请重新粘贴",
        "The clipboard has changed; paste cancelled, please paste again",
    )
    .into()
}

thread_local! {
    /// What the running paste command sees instead of the system clipboard.
    static HELD: RefCell<Option<Copied>> = const { RefCell::new(None) };
    /// The running command wanted a format that was not read.
    static MISSED: Cell<bool> = const { Cell::new(false) };
    /// A later step of a paste that must not overtake local changes is running.
    static ORDERED: Cell<bool> = const { Cell::new(false) };
}

/// Every background step started before this is dropped belongs before later local changes.
pub(super) struct Ordered(bool);

impl Ordered {
    pub(super) fn enter() -> Self {
        Self(ORDERED.with(|ordered| ordered.replace(true)))
    }
}

impl Drop for Ordered {
    fn drop(&mut self) {
        ORDERED.with(|ordered| ordered.set(self.0));
    }
}

pub(super) fn is_ordered() -> bool {
    ORDERED.with(Cell::get)
}

/// Whether the last paste command wanted a format that was not read for it.
pub(super) fn missed_a_format() -> bool {
    MISSED.with(Cell::get)
}

/// Answers a clipboard query from the data read by the worker. Outer `None`: no such paste is
/// running, so the caller asks the system.
pub(crate) fn held<T>(ask: impl FnOnce(&Copied) -> T) -> Option<T> {
    HELD.with(|held| held.borrow().as_ref().map(ask))
}

/// Whether the clipboard can be read at all. Tests never touch the real one.
pub(crate) fn readable() -> bool {
    !cfg!(test) || running()
}

pub(super) fn running() -> bool {
    HELD.with(|held| held.borrow().is_some())
}

impl Copied {
    fn wanted<T: Clone>(format: &Option<Option<T>>) -> Option<T> {
        if format.is_none() {
            MISSED.with(|missed| missed.set(true));
        }
        format.clone().flatten()
    }

    pub(crate) fn has_xml(&self) -> bool { self.has_xml }
    pub(crate) fn has_html(&self) -> bool { self.has_html }
    pub(crate) fn raw_xml(&self) -> Option<Vec<u8>> {
        if self.has_xml { Self::wanted(&self.xml) } else { None }
    }
    pub(crate) fn raw_html(&self) -> Option<RawHtmlRead> {
        if self.has_html { Self::wanted(&self.html) } else { None }
    }
    pub(crate) fn raw_text(&self) -> Option<RawTextRead> { Self::wanted(&self.text) }
    pub(crate) fn picture(&self) -> Option<(u32, u32, Vec<u8>)> { self.picture.clone() }

    pub(super) fn plain_text(&self) -> String {
        match self.raw_text() {
            Some(RawTextRead::Utf16(words)) => String::from_utf16_lossy(&words),
            Some(RawTextRead::TooLarge { .. }) | None => String::new(),
        }
    }
}

/// Long HTML is parsed after the scope that owns the other formats ends.
/// Transfer any text from that same read without cloning a large UTF-16 buffer.
pub(super) fn take_html_fallback() -> Option<RawTextRead> {
    HELD.with(|held| held.borrow_mut().as_mut()?.text.take().flatten())
}

/// Lets clipboard queries on this thread see `copied` until dropped.
pub(super) struct Hold;

impl Hold {
    pub(super) fn new(copied: Copied) -> Self {
        MISSED.with(|missed| missed.set(false));
        HELD.with(|held| *held.borrow_mut() = Some(copied));
        Self
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(copied) = HELD.with(|held| held.borrow_mut().take()) {
            crate::recalc_sched::dispose_large_value(copied);
        }
    }
}

/// Stands in for another program's clipboard.
#[cfg(test)]
#[derive(Clone)]
pub(super) struct TestSource {
    pub(super) stamp: Stamp,
    /// Runs on the worker, like the real reading.
    pub(super) read: std::sync::Arc<dyn Fn() -> Copied + Send + Sync>,
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_SOURCE: RefCell<Option<TestSource>> = const { RefCell::new(None) };
}

/// Whether another running program copied what is on the clipboard now. Without an owner the
/// data is complete already and reading it takes no longer than copying it.
pub(super) fn copied_elsewhere() -> bool {
    #[cfg(test)]
    {
        TEST_SOURCE.with(|s| s.borrow().is_some())
    }
    #[cfg(not(test))]
    {
        office_clipboard::owner_window().1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SheetApp;
    use crate::clipboard::sparse::BackgroundPaste;
    use crate::test_env::TestEnv;
    use eframe::egui;
    use sheetcore::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const EXCEL: Stamp = Stamp { seq: Some(10), owner: 77 };

    /// Another program that hands over `copied` only once the test lets it.
    struct Program {
        release: mpsc::Sender<Stamp>,
        asked: Arc<AtomicUsize>,
    }

    impl Program {
        fn copies(copied: Copied) -> Self {
            let (release, wait) = mpsc::channel::<Stamp>();
            let wait = Mutex::new(wait);
            let asked = Arc::new(AtomicUsize::new(0));
            let count = asked.clone();
            let read = move || {
                assert_eq!(std::thread::current().name(), Some("cellan-clipboard-read"));
                count.fetch_add(1, Ordering::SeqCst);
                let rendered = wait.lock().unwrap().recv().unwrap_or(EXCEL);
                // The immutable input was already locked. The owner may
                // render another representation while answering.
                Copied { read_stamps: Some((EXCEL, rendered)), ..copied.clone() }
            };
            TEST_SOURCE.with(|s| {
                *s.borrow_mut() = Some(TestSource { stamp: EXCEL, read: Arc::new(read) });
            });
            Self { release, asked }
        }

        fn stamp(&self, stamp: Stamp) {
            TEST_SOURCE.with(|s| s.borrow_mut().as_mut().unwrap().stamp = stamp);
        }

        fn answers(&self, app: &mut SheetApp) {
            self.release.send(Stamp::now()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.clipboard.bg_paste.as_ref().is_some_and(BackgroundPaste::is_reading) {
                assert!(Instant::now() < deadline, "the clipboard was never read");
                std::thread::sleep(Duration::from_millis(2));
                app.poll_background_paste();
            }
        }
    }

    impl Drop for Program {
        fn drop(&mut self) {
            TEST_SOURCE.with(|s| *s.borrow_mut() = None);
        }
    }

    fn xml(cells: &str) -> Vec<u8> {
        format!(
            r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table>{cells}</Table></Worksheet></Workbook>"#
        )
        .into_bytes()
    }

    fn table(number: &str) -> Copied {
        let cell = format!(r#"<Row><Cell><Data ss:Type="Number">{number}</Data></Cell></Row>"#);
        Copied { has_xml: true, xml: Some(Some(xml(&cell))), ..Default::default() }
    }

    fn text(text: &str) -> Copied {
        Copied {
            text: Some(Some(RawTextRead::Utf16(text.encode_utf16().collect()))),
            ..Default::default()
        }
    }

    fn app() -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app
    }

    fn select(app: &mut SheetApp, cell: (u32, u32)) {
        app.sel = cell;
        app.sel_end = cell;
    }

    fn edit(app: &mut SheetApp, cell: (u32, u32), text: &str) {
        select(app, cell);
        app.begin_edit(Some(text.into()));
        app.commit_edit(None);
    }

    #[test]
    fn another_programs_copy_is_read_by_the_worker_and_lands_where_it_was_asked_for() {
        let _env = TestEnv::new("foreign-paste");
        let mut app = app();
        let excel = Program::copies(table("42"));
        select(&mut app, (1, 1));
        app.clip_paste(false, None);
        assert!(app.clipboard.bg_paste.as_ref().unwrap().is_pending());
        assert!(app.status.contains("Esc"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);

        // Walking on to another cell neither moves the paste nor gets moved by it.
        select(&mut app, (5, 3));
        excel.answers(&mut app);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(42.0));
        assert_eq!(app.wb.sheet(0).value(5, 3), Value::Empty);
        assert_eq!((app.sel, app.sel_end), ((5, 3), (5, 3)));
        assert_eq!(excel.asked.load(Ordering::SeqCst), 1);
        assert!(!running(), "later pastes see the real clipboard again");
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
    }

    #[test]
    fn delayed_excel_parse_uses_request_selection_and_preserves_later_ctrl_selection() {
        let _env = TestEnv::new("excel-parsing-ctrl-click");
        let mut app = app();
        edit(&mut app, (3, 3), "900");
        let row = r#"<Row><Cell><Data ss:Type="Number">42</Data></Cell></Row>"#;
        let bytes = xml(&format!("{}{row}", " ".repeat(1_001_000)));
        let excel = Program::copies(Copied { has_xml: true, xml: Some(Some(bytes)), ..Default::default() });
        let depth = app.undo.depth().0;
        select(&mut app, (0, 0));
        app.clip_paste(false, None);
        excel.answers(&mut app);
        assert!(app.clipboard.bg_paste.is_some(), "large XML should finish on a worker");
        app.doc.view.extra_sel.push((0, 0, 0, 0));
        app.doc.view.bump_extra_sel_rev();
        select(&mut app, (3, 3));
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.clipboard.bg_paste.is_some() {
            assert!(Instant::now() < deadline, "{}", app.status);
            app.poll_background_paste();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
        assert_eq!(app.wb.sheet(0).value(3, 3), Value::Number(900.0));
        assert_eq!(app.wb.sheet(0).len(), 2);
        assert_eq!(app.sel_rects(), vec![(0, 0, 0, 0), (3, 3, 3, 3)]);
        assert_eq!(app.undo.depth().0, depth + 1);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(3, 3), Value::Number(900.0));
    }

    #[test]
    fn a_paste_still_reading_is_dropped_after_an_edit_or_a_newer_copy() {
        let _env = TestEnv::new("foreign-paste-stale");
        let mut app = app();
        {
            let excel = Program::copies(table("42"));
            select(&mut app, (1, 1));
            app.clip_paste(false, None);
            edit(&mut app, (1, 1), "7");
            excel.answers(&mut app);
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(7.0), "the later edit stays");
            assert!(app.status.contains("已取消"), "{}", app.status);
        }
        let excel = Program::copies(table("42"));
        let depth = app.undo.depth();
        select(&mut app, (2, 1));
        app.clip_paste(false, None);
        excel.stamp(Stamp { seq: Some(11), owner: 88 });
        excel.answers(&mut app);
        assert_eq!(app.wb.sheet(0).value(2, 1), Value::Empty);
        assert!(app.status.contains("剪贴板内容已更改"), "{}", app.status);
        assert_eq!(app.undo.depth(), depth);

        // Preparing the data raises the number too. That is still the same copy.
        excel.stamp(EXCEL);
        app.clip_paste(false, None);
        excel.stamp(Stamp { seq: Some(14), ..EXCEL });
        excel.answers(&mut app);
        assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(42.0));
    }

    #[test]
    fn escape_gives_up_the_wait_and_a_second_paste_does_not_replace_the_first() {
        let _env = TestEnv::new("foreign-paste-cancel");
        let ctx = egui::Context::default();
        let mut app = app();
        let excel = Program::copies(table("42"));
        select(&mut app, (0, 0));
        app.clip_paste(false, None);
        select(&mut app, (3, 0));
        app.clip_paste(false, None);
        assert!(app.status.contains("上一次粘贴"), "{}", app.status);
        excel.answers(&mut app);
        assert_eq!(excel.asked.load(Ordering::SeqCst), 1);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
        assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);

        app.clip_paste(false, None);
        assert!(app.clipboard.bg_paste.is_some());
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let input = egui::RawInput { events: vec![escape], ..Default::default() };
        let _ = ctx.run(input, |ctx| app.handle_keys(ctx));
        assert!(app.clipboard.bg_paste.is_none());
        assert_eq!(app.status, "已取消粘贴");
        excel.release.send(Stamp::now()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
    }

    #[test]
    fn paste_special_and_its_shortcuts_keep_their_options_while_waiting() {
        let _env = TestEnv::new("foreign-paste-special");
        let ctx = egui::Context::default();
        let mut app = app();
        edit(&mut app, (0, 0), "5");
        select(&mut app, (0, 0));
        {
            let excel = Program::copies(table("42"));
            app.dialogs.cell_sheet.ps_kind = 1;
            app.dialogs.cell_sheet.ps_op = 1;
            app.paste_special_apply(&ctx);
            app.dialogs.cell_sheet.ps_kind = 0;
            app.dialogs.cell_sheet.ps_op = 0;
            excel.answers(&mut app);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(47.0), "{}", app.status);
            assert_eq!(app.dialogs.cell_sheet.ps_op, 0);
        }
        for (row, paste) in [
            (2, SheetApp::paste_values_visible as fn(&mut SheetApp, &egui::Context)),
            (3, |app, ctx| app.paste_mode_exec(PasteMode::Values, ctx)),
        ] {
            let excel = Program::copies(Copied { text: Some(None), ..table("8") });
            select(&mut app, (row, 0));
            paste(&mut app, &ctx);
            assert_eq!(app.wb.sheet(0).value(row, 0), Value::Empty);
            excel.answers(&mut app);
            assert_eq!(app.wb.sheet(0).value(row, 0), Value::Number(8.0), "{}", app.status);
        }
    }

    #[test]
    fn text_and_unusable_tables_are_pasted_from_what_the_worker_read() {
        let _env = TestEnv::new("foreign-paste-text");
        let mut app = app();
        {
            let editor = Program::copies(text("1\t2\r\n3\t4"));
            app.clip_paste(false, None);
            editor.answers(&mut app);
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(4.0));
        }
        // No cell in the table: the other formats are fetched by the worker as well.
        let first = Copied { has_xml: true, xml: Some(Some(xml("Cell"))), ..Default::default() };
        let excel = Program::copies(first);
        select(&mut app, (4, 0));
        app.clip_paste(false, None);
        excel.release.send(Stamp::now()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while excel.asked.load(Ordering::SeqCst) < 2 {
            assert!(Instant::now() < deadline, "{}", app.status);
            std::thread::sleep(Duration::from_millis(2));
            app.poll_background_paste();
        }
        excel.answers(&mut app);
        assert_eq!(excel.asked.load(Ordering::SeqCst), 2, "and only once more");
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
    }

    #[test]
    fn a_copy_made_here_is_pasted_in_the_same_frame() {
        let _env = TestEnv::new("own-paste");
        let ctx = egui::Context::default();
        let mut app = app();
        edit(&mut app, (0, 0), "9");
        select(&mut app, (0, 0));
        app.clip_copy(false, &ctx);
        select(&mut app, (0, 2));
        app.clip_paste(false, None);
        assert!(app.clipboard.bg_paste.is_none());
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(9.0));
    }

    #[test] // #623
    fn xml_values_paste_checks_merges_for_dense_and_sparse_table_dimensions() {
        let env = TestEnv::new("m2x04-xml");
        env.sc("SC_AUTO_SHARE", "0");
        for count in [1, 20_000] {
            for merged in [false, true] {
                crate::clear_test_clipboard();
                let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
                a.workspace.show_start = false;
                a.workspace.has_open_workbook = true;
                a.app.autosave = false;
                a.app.prefs.backup_enabled = false;
                a.doc.collab.auto_share = false;
                let sh = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0);
                sh.set(
                    4,
                    0,
                    sheetcore::Cell {
                        value: Value::Number(99.),
                        formula: None,
                    },
                );
                if merged {
                    sh.merge_range(4, 0, 4, 1);
                }
                crate::cell_shift_band_tests::select(&mut a, (4, 0, 4, 0));
                let xml = format!(
                    r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table ss:ExpandedRowCount="{count}"><Row><Cell><Data ss:Type="Number">11</Data></Cell><Cell><Data ss:Type="Number">22</Data></Cell></Row></Table></Worksheet></Workbook>"#
                );
                let _hold = Hold::new(Copied {
                    has_xml: true,
                    xml: Some(Some(xml.into_bytes())),
                    ..Default::default()
                });
                let stamp = |a: &SheetApp| {
                    (
                        a.undo.depth(),
                        a.doc_gen,
                        a.wb.dirty,
                        a.doc.collab.outbox.is_empty(),
                    )
                };
                let before = stamp(&a);
                let status = a.status.clone();
                a.clip_paste(true, None);
                let deadline = Instant::now() + Duration::from_secs(10);
                while a.clipboard.bg_paste.is_some() {
                    assert!(Instant::now() < deadline, "{}", a.status);
                    a.poll_background_paste();
                    std::thread::sleep(Duration::from_millis(2));
                }
                let both = |a: &SheetApp| [0, 1].map(|c| a.wb.sheet(0).value(4, c));
                let prior = [Value::Number(99.), Value::Empty];
                crate::edit_regression_tests::m204_probe_file(
                    &env,
                    &a.wb,
                    &format!("xml-{count}-{merged}"),
                );
                if merged {
                    assert_eq!(both(&a), prior);
                    assert!(a.wb.sheet(0).get(4, 1).is_none());
                    assert!(a.wb.sheet(0).merge_at(4, 1).is_some());
                    assert_eq!(stamp(&a), before);
                    assert!(!a.status.is_empty() && a.status != status);
                } else {
                    assert_eq!(
                        both(&a),
                        [Value::Number(11.), Value::Number(22.)],
                        "count={count} {}",
                        a.status
                    );
                    assert_eq!(a.undo.depth(), (1, 0));
                    assert!(a.apply_undo(false));
                    assert_eq!(both(&a), prior);
                }
            }
        }
    }
}

#[cfg(test)]
mod paste_generation_tests {
    use super::*;
    use crate::SheetApp;
    use crate::clipboard::sparse::BackgroundPaste;
    use sheetcore::Value;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            TEST_SOURCE.with(|s| *s.borrow_mut() = None);
            crate::clear_test_clipboard();
        }
    }
    fn isolated(ctx: &eframe::egui::Context) -> Box<SheetApp> {
        crate::clear_test_clipboard();
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.sel = (2, 1);
        a.sel_end = a.sel;
        a
    }
    fn settle(a: &mut SheetApp, read_only: bool) {
        let start = Instant::now();
        while a
            .clipboard
            .bg_paste
            .as_ref()
            .is_some_and(|bg| !read_only || bg.is_reading())
        {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", a.status);
            a.poll_background_paste();
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn long_html_without_cells_uses_text_from_the_same_read() {
        let env = crate::test_env::TestEnv::new("html-origin");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = eframe::egui::Context::default();
        for (long, replace) in [(false, false), (true, false), (true, true)] {
            let _clear = Clear;
            let mut a = isolated(&ctx);
            let html = format!(
                "<html><body><p>{}</p></body></html>",
                "x".repeat(if long { 257 * 1024 } else { 50 })
            );
            let original = Copied {
                has_html: true,
                html: Some(Some(RawHtmlRead::Bytes(html.into_bytes()))),
                text: Some(Some(RawTextRead::Utf16("10".encode_utf16().collect()))),
                ..Default::default()
            };
            TEST_SOURCE.with(|s| {
                *s.borrow_mut() = Some(TestSource {
                    stamp: Stamp {
                        owner: 77,
                        seq: Some(10),
                    },
                    read: Arc::new(move || original.clone()),
                })
            });
            let depth = a.undo.depth();
            a.clip_paste(false, None);
            assert!(
                a.clipboard
                    .bg_paste
                    .as_ref()
                    .is_some_and(BackgroundPaste::is_reading)
            );
            settle(&mut a, true);
            if long {
                assert!(a.clipboard.bg_paste.is_some(), "{}", a.status);
            }
            if replace {
                TEST_SOURCE.with(|s| {
                    *s.borrow_mut() = Some(TestSource {
                        stamp: Stamp {
                            owner: 88,
                            seq: Some(12),
                        },
                        read: Arc::new(|| Copied {
                            text: Some(Some(RawTextRead::Utf16("20".encode_utf16().collect()))),
                            ..Default::default()
                        }),
                    })
                });
            }
            settle(&mut a, false);
            let value = a.wb.sheet(0).value(2, 1);
            if replace && value == Value::Empty {
                assert_eq!(a.undo.depth(), depth);
                assert!(!a.status.is_empty());
            } else {
                assert_eq!(value, Value::Number(10.), "{}", a.status);
                assert_eq!(a.undo.depth().0, depth.0 + 1);
                a.do_undo(false);
                assert_eq!(a.wb.sheet(0).value(2, 1), Value::Empty);
            }
        }
    }

    #[test]
    fn the_same_owner_can_publish_a_different_copy_before_reading() {
        let env = crate::test_env::TestEnv::new("new-sequence-old-window");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = eframe::egui::Context::default();
        let request = Stamp { owner: 77, seq: Some(10) };
        let later = Stamp { owner: 77, seq: Some(12) };
        assert!(request.read_locked(later, || panic!("changed before acquiring the copy")).is_err());
        let (_, observed) = request.read_locked(request, || (Copied::default(), later)).unwrap();
        assert_eq!(observed, later);
        for owner in [None, Some(88), Some(77)] {
            let _clear = Clear;
            let mut a = isolated(&ctx);
            let value = Arc::new(Mutex::new("10"));
            let current = value.clone();
            let (go, rx) = std::sync::mpsc::channel::<Stamp>();
            let rx = Mutex::new(rx);
            TEST_SOURCE.with(|s| {
                *s.borrow_mut() = Some(TestSource {
                    stamp: Stamp {
                        owner: 77,
                        seq: Some(10),
                    },
                    read: Arc::new(move || {
                        let acquired = rx.lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                        let v = *current.lock().unwrap();
                        Copied {
                            read_stamps: Some((acquired, acquired)),
                            text: Some(Some(RawTextRead::Utf16(v.encode_utf16().collect()))),
                            ..Default::default()
                        }
                    }),
                })
            });
            let depth = a.undo.depth();
            a.clip_paste(false, None);
            assert!(
                a.clipboard
                    .bg_paste
                    .as_ref()
                    .is_some_and(BackgroundPaste::is_reading)
            );
            if let Some(owner) = owner {
                *value.lock().unwrap() = "20";
                TEST_SOURCE.with(|t| {
                    t.borrow_mut().as_mut().unwrap().stamp = Stamp {
                        seq: Some(12),
                        owner,
                    }
                });
            }
            go.send(Stamp::now()).unwrap();
            settle(&mut a, false);
            if owner.is_some() {
                assert_eq!(a.wb.sheet(0).value(2, 1), Value::Empty);
                assert_eq!(a.undo.depth(), depth);
                assert!(!a.status.is_empty());
            } else {
                assert_eq!(a.wb.sheet(0).value(2, 1), Value::Number(10.));
                assert_eq!(a.undo.depth().0, depth.0 + 1);
            }
        }
    }
    #[test]
    fn paste_as_picture_uses_the_new_copy_instead_of_the_cached_picture() {
        let _env = crate::test_env::TestEnv::new("qcpic-stale");
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let mut cursor = std::io::Cursor::new(vec![]);
        image::RgbaImage::from_pixel(4, 4, image::Rgba([20u8, 110, 180, 255]))
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let incoming = cursor.into_inner();
        let seq = crate::clipboard::TestOsClipSeqGuard::set(Some(100));
        for (cached, current_seq) in [(false, 101), (true, 101), (true, 100)] {
            crate::clear_test_clipboard();
            let _clear = Clear;
            let ctx = eframe::egui::Context::default();
            let mut a = crate::SheetApp::new_with_context(&ctx, None);
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            if cached {
                a.copy_selection_as_picture(&ctx);
            }
            let old = a.clipboard.clip_pic.clone();
            let reads = Arc::new(AtomicUsize::new(0));
            let (counter, bytes) = (reads.clone(), incoming.clone());
            seq.update(Some(current_seq));
            TEST_SOURCE.with(|s| {
                *s.borrow_mut() = Some(TestSource {
                    stamp: Stamp {
                        seq: Some(current_seq),
                        owner: 77,
                    },
                    read: Arc::new(move || {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Copied {
                            picture: Some((4, 4, bytes.clone())),
                            ..Default::default()
                        }
                    }),
                })
            });
            a.sel = (3, 3);
            a.sel_end = a.sel;
            a.paste_as_picture(&ctx);
            settle(&mut a, false);
            let got = a.wb.sheets[0]
                .pictures
                .first()
                .and_then(|p| p.data.as_deref());
            if cached && current_seq == 100 {
                assert!(old.is_some());
                assert_eq!(got, old.as_ref().map(|x| &x.2));
                assert_eq!(reads.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(got, Some(&incoming));
                assert!(reads.load(Ordering::SeqCst) > 0);
                assert_ne!(got, old.as_ref().map(|x| &x.2));
            }
            assert_eq!(a.wb.sheet(0).pictures.len(), 1);
            a.do_undo(false);
            assert!(a.wb.sheet(0).pictures.is_empty());
            TEST_SOURCE.with(|s| *s.borrow_mut() = None);
            seq.update(Some(100));
        }
    }
}
