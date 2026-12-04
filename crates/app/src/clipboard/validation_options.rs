//! Data validation retained while the user switches paste options.
use super::CopiedValidations;
use crate::SheetApp;
use sheetcore::{Sheet, dv::DataValidation};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct LastPasteValidations {
    source: CopiedValidations,
    original: Arc<Vec<DataValidation>>,
    expected: Arc<Vec<DataValidation>>,
    tile: (u32, u32),
}

impl LastPasteValidations {
    pub(crate) fn record_applied(&mut self, sh: &Sheet) {
        self.expected = Arc::new(sh.dv.clone());
    }

    pub(crate) fn is_current(&self, sh: &Sheet) -> bool {
        self.expected.as_ref() == &sh.dv
    }

    fn tile(&self, transpose: bool) -> (u32, u32) {
        if transpose { (self.tile.1, self.tile.0) } else { self.tile }
    }

    pub(crate) fn changes(
        &self,
        sh: &Sheet,
        col: u32,
        size: (u32, u32),
        rows: &super::PasteRows,
        transpose: bool,
        paste: bool,
    ) -> bool {
        self.expected != self.original || (paste && self.source.touches(
            sh, col, self.tile(transpose), size, |i| rows.at(i), transpose, None,
        ))
    }

    pub(crate) fn reapply(
        &mut self,
        sh: &mut Sheet,
        col: u32,
        size: (u32, u32),
        rows: &super::PasteRows,
        transpose: bool,
        paste: bool,
    ) {
        if sh.dv.as_slice() != self.original.as_slice() {
            sh.dv.clone_from(&self.original);
            sh.dv_dirty = true;
        }
        if paste {
            self.source.paste(sh, col, self.tile(transpose), size, |i| rows.at(i), transpose, None);
            self.record_applied(sh);
        } else {
            self.expected = self.original.clone();
        }
    }
}

impl SheetApp {
    pub(crate) fn last_paste_validations(
        &self,
        internal: bool,
        tile: (u32, u32),
    ) -> Option<LastPasteValidations> {
        let sh = self.wb.sheet(self.sheet_idx);
        if !internal || !self.clipboard.clip_metadata_captured || (self.clipboard.clip_dv.is_empty() && sh.dv.is_empty()) {
            return None;
        }
        let original = Arc::new(sh.dv.clone());
        Some(LastPasteValidations {
            source: self.clipboard.clip_dv.clone(),
            expected: original.clone(),
            original,
            tile,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wps_menus::PasteMode;
    use eframe::egui;
    use sheetcore::dv::{self, DvKind};

    #[test]
    fn copy_values_as_text_preserves_target_validation_in_paste_and_options() {
        let _env = crate::test_env::TestEnv::new("text-copy-target-validation");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let validation = DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::List,
            f1: r#""yes,no""#.into(),
            ..Default::default()
        };
        app.wb.sheet_mut(0).dv = vec![validation.clone()];
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.copy_values_text_only(&ctx);
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.clip_paste(false, app.clipboard.clip_stamp.clone());
        assert_eq!(app.wb.sheet(0).dv, [validation.clone()]);
        app.reapply_last_paste(0);
        assert_eq!(app.wb.sheet(0).dv, [validation]);
    }

    #[test]
    fn paste_options_restore_destination_validation_and_keep_copy_time_rule() {
        let _env = crate::test_env::TestEnv::new("validation-paste-options");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let list = |col, text: &str| DataValidation {
            ranges: vec![(0, col, 0, col)],
            kind: DvKind::List,
            f1: text.into(),
            ..Default::default()
        };
        app.wb.sheet_mut(0).dv = vec![list(0, r#""red,green""#), list(1, r#""yes,no""#)];
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.clip_copy(false, &ctx);
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.wb.sheet_mut(0).dv[0].f1 = r#""later""#.into();
        let target_list = |app: &SheetApp| dv::find(&app.wb.sheet(0).dv, 0, 1).unwrap().f1.clone();
        app.apply_wps_paste_variant_rich(PasteMode::Values, app.clipboard.clip_stamp.clone(), None);
        assert_eq!(target_list(&app), r#""yes,no""#);
        app.reapply_last_paste(0);
        assert_eq!(target_list(&app), r#""red,green""#);
        app.reapply_last_paste(1);
        assert_eq!(target_list(&app), r#""yes,no""#);
        app.do_undo(false);
        assert_eq!(target_list(&app), r#""red,green""#);
        app.do_undo(true);
        assert_eq!(target_list(&app), r#""yes,no""#);
    }
}
