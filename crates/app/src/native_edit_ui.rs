use super::{SheetApp, egui, ui_kit};
use sheetcore::structural::Structural;

pub(super) enum AxisEdit {
    Structural(Structural),
    DeleteVisibleRows(u32, u32),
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
}
