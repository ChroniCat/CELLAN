use super::{SheetApp, egui, ui_kit};
use sheetcore::structural::Structural;

pub(super) enum AxisEdit {
    Structural(Structural),
    DeleteVisibleRows(u32, u32),
    DeleteIntervals {
        is_col: bool,
        intervals: Vec<(u32, u32)>,
    },
    InsertPositions {
        is_col: bool,
        positions: Vec<u32>,
        label: String,
    },
}

pub(super) struct PrivatePartEdit {
    owner: u64,
    sheet: u64,
    generation: u64,
    action: AxisEdit,
}

impl SheetApp {
    /// Pause the first structural edit to a native workbook that carries opaque content.
    pub(super) fn confirm_native_edit(&mut self, action: AxisEdit) -> bool {
        if self.tasks.private_part_edit_consent == Some(self.doc_uid)
            || !self
                .wb
                .office_source
                .as_ref()
                .is_some_and(|s| s.has_private_parts())
        {
            return false;
        }
        self.dialogs.security.native_edit_dialog = Some(PrivatePartEdit {
            owner: self.doc_uid,
            sheet: self.wb.sheet(self.sheet_idx).identity,
            generation: self.doc_gen,
            action,
        });
        true
    }

    pub(super) fn draw_native_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.dialogs.security.native_edit_dialog.take() else {
            return;
        };
        if pending.owner != self.doc_uid
            || pending.sheet != self.wb.sheet(self.sheet_idx).identity
            || pending.generation != self.doc_gen
        {
            self.status = "工作表已变化，请重新选择需要插删的行列".into();
            return;
        }
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut proceed = false;
        let mut cancel = false;
        ui_kit::window(
            ctx,
            if en {
                "Workbook Contains Preserved Native Parts"
            } else {
                "此文件包含原样保留的部件"
            },
            480.0,
        )
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(if en {
                "Worksheet formulas and defined names will adjust when inserting or deleting rows/columns. Hard-coded cell addresses inside vendor attachments or VBA macros remain unchanged."
            } else {
                "插删行列时，工作表公式和名称会随位置调整。厂商附件或 VBA 代码中写死的单元格地址会保留原值。"
            });
            // 继续编辑需要显式操作，避免将打开窗口的 Enter 当作同意。
            ui_kit::footer(ui, |ui| {
                cancel = ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" }).clicked();
                proceed = ui_kit::secondary_button(ui, if en {
                    "Keep Parts & Continue"
                } else {
                    "保留部件并继续编辑"
                }).clicked();
            });
        });
        if proceed {
            self.apply_confirmed_native_edit(pending);
        } else if open && !cancel {
            self.dialogs.security.native_edit_dialog = Some(pending);
        }
    }

    fn apply_confirmed_native_edit(&mut self, pending: PrivatePartEdit) {
        self.tasks.private_part_edit_consent = Some(self.doc_uid);
        match pending.action {
            AxisEdit::Structural(op) => self.structural(op),
            AxisEdit::DeleteVisibleRows(first, last) => self.delete_rows_range(first, last),
            AxisEdit::DeleteIntervals { is_col, intervals } => {
                crate::structural_ops::delete_axis_intervals(self, is_col, intervals);
            }
            AxisEdit::InsertPositions {
                is_col,
                positions,
                label,
            } => {
                crate::structural_ops::execute_multi_insert_axis(self, is_col, positions, label);
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use sheetcore::{office_compat, xlsx};
    use std::{
        io::{Read, Write},
        path::Path,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn confirmed_disjoint_axis_edit_uses_the_frozen_bands_only_in_its_current_owner() {
        use crate::test_env::{FixtureSheets, TestEnv};
        use sheetcore::{Cell, Value};
        let env = TestEnv::new("axis-edit-confirmation");
        env.sc("SC_AUTO_SHARE", "0");
        for stale in ["owner", "sheet", "generation", ""] {
            for insert in [true, false] {
                let ctx = egui::Context::default();
                let mut a = SheetApp::new_with_context(&ctx, None);
                a.workspace.has_open_workbook = true;
                a.workspace.show_start = false;
                a.app.autosave = false;
                a.app.prefs.backup_enabled = false;
                a.doc.collab.auto_share = false;
                a.wb.fixture_sheet_mut(0).set(
                    5,
                    5,
                    Cell {
                        value: Value::Number(91.),
                        formula: None,
                    },
                );
                let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
                let pending = PrivatePartEdit {
                    owner: a.doc_uid.wrapping_add(u64::from(stale == "owner")),
                    sheet: a
                        .wb
                        .sheet(0)
                        .identity
                        .wrapping_add(u64::from(stale == "sheet")),
                    generation: a.doc_gen.wrapping_add(u64::from(stale == "generation")),
                    action: if insert {
                        AxisEdit::InsertPositions {
                            is_col: false,
                            positions: vec![1, 3],
                            label: "插入行".into(),
                        }
                    } else {
                        AxisEdit::DeleteIntervals {
                            is_col: false,
                            intervals: vec![(1, 1), (3, 3)],
                        }
                    },
                };
                crate::cell_shift_band_tests::select(
                    &mut a,
                    (8, 0, 8, sheetcore::sync::MAX_COLS - 1),
                );
                if stale.is_empty() {
                    a.apply_confirmed_native_edit(pending);
                    assert_eq!(
                        a.wb.sheet(0).value(if insert { 7 } else { 3 }, 5),
                        Value::Number(91.),
                        "{}",
                        a.status
                    );
                    assert_eq!(a.undo.depth(), (before.0.0 + 1, 0));
                } else {
                    a.dialogs.security.native_edit_dialog = Some(pending);
                    let _ = ctx.run(Default::default(), |ctx| a.draw_native_edit_dialog(ctx));
                    assert!(a.dialogs.security.native_edit_dialog.is_none());
                    assert!(a.tasks.private_part_edit_consent.is_none());
                    assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
                    assert_eq!(a.wb.sheet(0).value(5, 5), Value::Number(91.));
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a private WPS automation instance"]
    fn first_structural_edit_waits_for_confirmation_and_ctrl_s_keeps_the_attachment() {
        let env = crate::test_env::TestEnv::new("native-edit-confirmation");
        let path = env.path("ledger.et");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/office-compat/native.et");
        std::fs::copy(fixture, &path).unwrap();
        let metadata_stream = format!("{}:cellan-test", path.display());
        let has_named_streams = std::fs::write(&metadata_stream, b"archive id").is_ok();
        let data = b"Vendor worksheet setting A1";
        {
            let mut file = cfb::open_rw(&path).unwrap();
            file.create_stream("DepartmentSetup")
                .unwrap()
                .write_all(data)
                .unwrap();
        }
        office_compat::enable();
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb = xlsx::load(&path).unwrap();
        check_first_native_axis_commands(&app.wb);
        let old = app.wb.sheet(0).value(0, 0);
        assert!(!matches!(old, sheetcore::Value::Empty));
        app.structural(Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(app.wb.sheet(0).value(0, 0), old);
        let pending = app.dialogs.security.native_edit_dialog.take().unwrap();
        app.apply_confirmed_native_edit(pending);
        assert_eq!(app.wb.sheet(0).value(1, 0), old);
        assert!(app.dialogs.security.native_edit_dialog.is_none());
        app.save(false);
        assert!(app.tasks.saving.is_some(), "{}", app.status);
        let deadline = Instant::now() + Duration::from_secs(150);
        while app.tasks.saving.is_some() && Instant::now() < deadline {
            app.poll_save();
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !app.wb.dirty && app.tasks.saving.is_none(),
            "{}",
            app.status
        );
        assert_eq!(xlsx::load(&path).unwrap().sheet(0).value(1, 0), old);
        let mut bytes = Vec::new();
        cfb::open(&path)
            .unwrap()
            .open_stream("DepartmentSetup")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, data);
        if has_named_streams {
            assert_eq!(std::fs::read(metadata_stream).unwrap(), b"archive id");
        }
    }

    // Reuse the workbook with the original container and a synthetic private attachment.
    fn check_first_native_axis_commands(w: &sheetcore::Workbook) {
        use sheetcore::{
            Cell, Value,
            sync::{MAX_COLS, MAX_ROWS},
        };
        assert!(
            w.office_source
                .as_ref()
                .is_some_and(|s| s.has_private_parts())
        );
        for cols in [false, true] {
            for delete in [false, true] {
                for multi in [false, true] {
                    let ctx = egui::Context::default();
                    let mut a = SheetApp::new_with_context(&ctx, None);
                    a.workspace.has_open_workbook = true;
                    a.workspace.show_start = false;
                    a.app.autosave = false;
                    a.app.prefs.backup_enabled = false;
                    a.doc.collab.auto_share = false;
                    a.wb = w.clone();
                    let band = |i| {
                        if cols {
                            (0, i, MAX_ROWS - 1, i)
                        } else {
                            (i, 0, i, MAX_COLS - 1)
                        }
                    };
                    crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                        5,
                        5,
                        Cell {
                            value: Value::Number(91.),
                            formula: None,
                        },
                    );
                    crate::cell_shift_band_tests::select(&mut a, band(1));
                    if multi {
                        a.doc.view.extra_sel.push(band(3));
                        a.doc.view.bump_extra_sel_rev();
                    }
                    let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
                    let modifiers = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
                    let key = if delete {
                        egui::Key::Minus
                    } else {
                        egui::Key::Plus
                    };
                    let input = egui::RawInput {
                        modifiers,
                        events: vec![egui::Event::Key {
                            key,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers,
                        }],
                        ..Default::default()
                    };
                    let _ = ctx.run(input, |ctx| a.handle_keys(ctx));
                    assert!(a.tasks.private_part_edit_consent.is_none());
                    assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
                    assert_eq!(a.wb.sheet(0).value(5, 5), Value::Number(91.));
                    let pending=a.dialogs.security.native_edit_dialog.take()
                        .unwrap_or_else(||panic!("missing native warning cols={cols}, delete={delete}, multi={multi}, {}",a.status));
                    // Change what is selected before consuming the original, frozen command.
                    crate::cell_shift_band_tests::select(&mut a, band(8));
                    a.apply_confirmed_native_edit(pending);
                    let n = if multi { 2 } else { 1 };
                    let i = if delete { 5 - n } else { 5 + n };
                    let (r, c) = if cols { (5, i) } else { (i, 5) };
                    assert_eq!(
                        a.wb.sheet(0).value(r, c),
                        Value::Number(91.),
                        "{}",
                        a.status
                    );
                    assert_eq!(a.undo.depth(), (before.0.0 + 1, 0));
                }
            }
        }
    }
}
