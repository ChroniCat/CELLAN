//! Which pasted text tables a worker writes into their cells, and what it hands back. The window
//! takes over the finished cells if nothing changed meanwhile.

use super::text::ClipTable;
use sheetcore::matrix_write::{MatrixTarget, StagedMatrix};
use sheetcore::style::StyleTable;
use sheetcore::Sheet;

/// Above this many cells a text table is written in the background.
const WORKER_CELLS: u64 = 100_000;

pub(super) fn is_large(cells: u64) -> bool {
    cells > WORKER_CELLS
}

/// A text table written into a snapshot of its sheet.
pub(super) struct Landed {
    pub(super) cells: StagedMatrix,
    formats_locked: bool,
}

impl Landed {
    /// Text carries no formulas that were declared dynamic.
    pub(super) fn write(
        table: &ClipTable,
        target: MatrixTarget,
        mapping: Option<sheetcore::transfer::MappedRows>,
        before: Sheet,
        styles: StyleTable,
    ) -> Self {
        let text = &table.text;
        let settle = |at: (usize, usize), cell: &mut _, base, styles: &mut _| {
            text.land(at, cell, base, styles)
        };
        Self {
            cells: StagedMatrix::write_mapped(
                before,
                styles,
                target,
                mapping,
                &table.rows,
                settle,
                |_, _| false,
            ),
            formats_locked: text.formats_locked,
        }
    }

    /// Whether writing now would give the same cells.
    pub(super) fn fits(
        &self,
        sh: &Sheet,
        styles: &StyleTable,
        target: &MatrixTarget,
        mapping: Option<&sheetcore::transfer::MappedRows>,
        formats_locked: bool,
    ) -> bool {
        let fits = self.formats_locked == formats_locked
            && self.cells.fits_mapped(sh, styles, target, mapping);
        #[cfg(test)]
        TAKEN_OVER.with(|n| n.set(n.get() + u32::from(fits)));
        fits
    }
}

#[cfg(test)]
thread_local! {
    /// Pastes that used what the worker wrote.
    static TAKEN_OVER: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use crate::SheetApp;
    use sheetcore::{Cell, Value};
    use std::time::{Duration, Instant};

    const ROWS: u32 = 600;
    const COLS: u32 = 200;

    fn app() -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sh = app.wb.sheet_mut(0);
        sh.set(2, 1, Cell { value: Value::Text("old".into()), formula: None });
        sh.set(3, 1, Cell { value: Value::Empty, formula: Some("=1+1".into()) });
        sh.set(900, 0, Cell { value: Value::Empty, formula: Some("=A2*10".into()) });
        app.recalc_all_and_deps_adaptive();
        app.sel = (1, 0);
        app.sel_end = app.sel;
        app
    }

    /// Numbers, a date that needs a format, a formula and gaps.
    fn text() -> String {
        let mut out = String::new();
        for r in 0..ROWS {
            for c in 0..COLS {
                match (r, c) {
                    (0, 0) => out.push('5'),
                    (0, 1) => out.push_str("2024-05-06"),
                    (0, 2) => out.push_str("=A2+1"),
                    (_, 3) => {}
                    _ => out.push('7'),
                }
                out.push(if c + 1 == COLS { '\n' } else { '\t' });
            }
        }
        out
    }

    fn settle(app: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while app.clipboard.bg_paste.is_some() {
            assert!(Instant::now() < deadline, "{}", app.status);
            std::thread::sleep(Duration::from_millis(2));
            app.poll_background_paste();
        }
    }

    fn taken_over() -> u32 {
        TAKEN_OVER.with(std::cell::Cell::get)
    }

    #[test]
    fn a_large_text_table_is_written_by_a_worker_with_the_same_result() {
        let _env = TestEnv::new("land-large-text");
        let mut app = app();
        // What writing cell by cell gives.
        let (mut expected, mut styles) = (app.wb.sheet(0).clone(), app.wb.styles.clone());
        let table = SheetApp::parse_clip_text(&text(), app.wb.date_system);
        let target =
            MatrixTarget { sheet: 0, at: (1, 0), writes_styles: false, settles: true };
        sheetcore::matrix_write::write_matrix(
            &mut expected,
            &mut styles,
            &target,
            &table.rows,
            |at, cell, base, styles| table.text.land(at, cell, base, styles),
            |_, _| false,
        );

        let (depth, formulas) = (app.undo.depth().0, app.wb.sheet(0).formula_revision());
        app.clip_paste(false, Some(text()));
        assert!(app.clipboard.bg_paste.as_ref().is_some_and(|p| p.is_pending()));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty, "nothing is written meanwhile");
        settle(&mut app);
        assert_eq!(taken_over(), 1);
        assert_eq!(app.undo.depth().0, depth + 1);
        assert_ne!(app.wb.sheet(0).formula_revision(), formulas);
        for r in 0..=ROWS + 1 {
            for c in 0..=COLS {
                let (got, want) = (app.wb.sheet(0), &expected);
                assert_eq!(got.formula_of(r, c), want.formula_of(r, c), "{r} {c}");
                if want.formula_of(r, c).is_none() {
                    assert_eq!(got.value(r, c), want.value(r, c), "{r} {c}");
                }
                assert_eq!(
                    app.wb.styles.get(got.style_of(r, c)),
                    styles.get(want.style_of(r, c)),
                    "{r} {c}"
                );
            }
        }
        assert!(app.status.contains("600 行 × 200 列"), "{}", app.status);

        app.do_undo(false);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(2, 1), Value::Text("old".into()));
        assert_eq!(sh.formula_of(3, 1).as_deref(), Some("=1+1"));
        assert_eq!(sh.value(300, 50), Value::Empty);
    }

    #[test]
    fn external_source_is_rebound_if_a_link_arrives_during_background_paste() {
        let env = TestEnv::new("external-text-worker");
        let mut app = app();
        app.wb.path = Some(env.path("dst.xlsx"));
        let table = text().replacen('5', "=[src.xlsx]Data!A1", 1);
        app.clip_paste(false, Some(table));
        assert!(app.clipboard.bg_paste.as_ref().is_some_and(|p| p.is_pending()));
        assert!(app.wb.links.is_empty());
        app.wb.links.push(sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "other.xlsx".into(),
            ..Default::default()
        });
        settle(&mut app);
        assert_eq!(app.wb.links.len(), 2, "{}", app.status);
        assert_eq!(app.wb.links[0].target, "other.xlsx");
        assert!(app.wb.links[1].target.ends_with("src.xlsx"));
        assert_eq!(app.wb.sheet(0).formula_of(1, 0).unwrap().trim_start_matches('='), "[2]Data!A1");
        assert_eq!(app.wb.sheet(0).value(ROWS, COLS - 1), Value::Number(7.));
    }

    #[test]
    fn a_change_while_the_worker_writes_keeps_its_pages_out() {
        let _env = TestEnv::new("land-stale");
        let mut app = app();
        app.clip_paste(false, Some(text()));
        // Outside the pasted area, so it has to survive.
        app.wb.sheet_mut(0).set(2000, 2, Cell { value: Value::Number(3.0), formula: None });
        settle(&mut app);
        assert_eq!(taken_over(), 0);
        assert_eq!(app.wb.sheet(0).value(2000, 2), Value::Number(3.0));
        assert_eq!(app.wb.sheet(0).value(300, 50), Value::Number(7.0), "{}", app.status);

        // The same for the format table alone.
        app.sel = (1, 0);
        app.clip_paste(false, Some(text()));
        let bold = sheetcore::style::CellStyle { bold: true, ..Default::default() };
        let id = app.wb.styles.intern(bold);
        settle(&mut app);
        assert_eq!(taken_over(), 0);
        assert!(app.wb.styles.get(id).bold);
    }

    #[test]
    fn escape_drops_a_table_that_is_still_being_written() {
        let _env = TestEnv::new("land-cancel");
        let mut app = app();
        let depth = app.undo.depth();
        app.clip_paste(false, Some(text()));
        assert!(app.cancel_waiting_paste());
        std::thread::sleep(Duration::from_millis(20));
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(300, 50), Value::Empty);
        assert_eq!(app.undo.depth(), depth);
    }
}
