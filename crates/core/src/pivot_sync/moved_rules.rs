//! Conditional formats, data validation and calculated columns whose texts follow a moved
//! pivot report. They travel with the move, so every member ends up with the same rules.
use super::{PivotSyncPatch, PortablePivotModel};
use crate::cell_shift_patch::{valid_rules, valid_validations};
use crate::cf::CfSheet;
use crate::dv::DataValidation;
use crate::model::{Sheet, Workbook};
use crate::sync::{MAX_SHEET_INDEX, MAX_SHORT_TEXT, MAX_THREAD_ENTRY_TEXT_BYTES};
use crate::undo::{MoveReferences, ReportMove};
use serde::{Deserialize, Serialize};

/// The rules of one sheet before and after the move, in post-move sheet coordinates.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MovedSheetRules {
    pub sheet: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formats: Option<Box<(CfSheet, CfSheet)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validations: Option<(Vec<DataValidation>, Vec<DataValidation>)>,
    /// `(table, column, before, after)`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<(String, String, String, String)>,
}

impl MovedSheetRules {
    pub(super) fn item_count(&self) -> usize {
        self.columns.len()
            + self.formats.as_ref().map_or(0, |f| f.0.blocks.len() + f.1.blocks.len())
            + self.validations.as_ref().map_or(0, |(a, b)| a.len() + b.len())
    }

    pub(super) fn valid(&self) -> bool {
        self.sheet < MAX_SHEET_INDEX
            && self.formats.as_ref().is_none_or(|f| valid_rules(&f.0) && valid_rules(&f.1))
            && self
                .validations
                .as_ref()
                .is_none_or(|(a, b)| valid_validations(a) && valid_validations(b))
            && self.columns.iter().all(|(table, column, before, after)| {
                table.len() <= MAX_SHORT_TEXT
                    && column.len() <= MAX_SHORT_TEXT
                    && [before, after]
                        .iter()
                        .all(|f| !f.is_empty() && f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            })
    }

    /// The sheet still has the rules this change starts from.
    pub fn matches(&self, sheet: &Sheet) -> bool {
        self.formats.as_ref().is_none_or(|f| f.0 == sheet.cf)
            && self.validations.as_ref().is_none_or(|(before, _)| *before == sheet.dv)
            && self.columns.iter().all(|(table, column, before, _)| {
                sheet
                    .tables
                    .iter()
                    .find(|t| t.name == *table)
                    .and_then(|t| t.calculated_columns.get(column))
                    == Some(before)
            })
    }

    pub(super) fn apply(&self, sheet: &mut Sheet) {
        if let Some(formats) = &self.formats {
            sheet.cf.clone_from(&formats.1);
            sheet.cf_dirty = true;
            sheet.bump_display_style_revision();
        }
        if let Some((_, after)) = &self.validations {
            sheet.dv.clone_from(after);
            sheet.dv_dirty = true;
        }
        for (table, column, _, after) in &self.columns {
            if let Some(slot) = sheet
                .tables
                .iter_mut()
                .find(|t| t.name == *table)
                .and_then(|t| t.calculated_columns.get_mut(column))
            {
                slot.clone_from(after);
                sheet.tables_dirty = true;
            }
        }
    }

    /// The same change backwards.
    fn reversed(&self) -> Self {
        Self {
            sheet: self.sheet,
            formats: self.formats.as_ref().map(|f| Box::new((f.1.clone(), f.0.clone()))),
            validations: self.validations.as_ref().map(|(a, b)| (b.clone(), a.clone())),
            columns: self
                .columns
                .iter()
                .map(|(t, c, a, b)| (t.clone(), c.clone(), b.clone(), a.clone()))
                .collect(),
        }
    }
}

impl PivotSyncPatch {
    /// The rules that follow a moved report.
    pub fn moved_rules(&self) -> &[MovedSheetRules] {
        self.relocation.as_ref().map_or(&[], |r| r.rules.as_slice())
    }

    pub fn needs_extended_layout(&self) -> bool {
        self.moved_rules().iter().any(|r| {
            r.formats.as_deref().is_some_and(|(a, b)| {
                crate::sync::extended_cf(a) || crate::sync::extended_cf(b)
            })
        })
    }

    /// True when a client below [`crate::sync::PROTOCOL_GEN_PASTE_ARRAYS_LINKS`] would drop a
    /// part of this patch.
    pub fn needs_moved_rules_gen13(&self) -> bool {
        !self.moved_rules().is_empty()
    }

    /// Whether every sheet still has the rules the patch starts from. `wb` is the workbook
    /// before the patch.
    pub fn moved_rules_match(&self, wb: &Workbook) -> bool {
        self.moved_rules().iter().all(|rules| {
            self.map_post_sheet_to_pre(rules.sheet)
                .and_then(|si| wb.sheets.get(si))
                .is_some_and(|sheet| rules.matches(sheet))
        })
    }

    /// On a protected sheet rule texts may only follow the moved report. Anything else needs
    /// the permission to edit the rules. `wb` is the workbook before the patch.
    pub fn moved_rules_allowed(&self, wb: &Workbook) -> bool {
        self.moved_rules().iter().all(|rules| {
            let Some(sheet) =
                self.map_post_sheet_to_pre(rules.sheet).and_then(|si| wb.sheets.get(si))
            else {
                return false;
            };
            sheet.protection.as_ref().is_none_or(|p| !p.sheet)
                || self.pivots.iter().any(|to| {
                    let Some(from) = wb.pivots.iter().find(|p| p.id == to.id) else {
                        return false;
                    };
                    let from = PortablePivotModel::from_model(from, wb);
                    let Some(there) = self.report_move(wb, &from, to) else { return false };
                    // Undo restores the texts from before the move, which moving forward turns
                    // into the current ones.
                    MoveReferences::rules_follow(sheet, rules, &there)
                        || MoveReferences::rules_follow(
                            sheet,
                            &rules.reversed(),
                            &there.back(to.rect),
                        )
                })
        })
    }

    fn report_move(
        &self,
        wb: &Workbook,
        from: &PortablePivotModel,
        to: &PortablePivotModel,
    ) -> Option<ReportMove> {
        let target = match self.inserted_sheets.iter().find(|s| s.index == to.target_sheet) {
            Some(new) => &new.name,
            None => &wb.sheets.get(self.map_post_sheet_to_pre(to.target_sheet)?)?.name,
        };
        let source = &wb.sheets.get(from.target_sheet)?.name;
        (source != target || from.anchor != to.anchor).then(|| ReportMove {
            source_sheet: source.clone(),
            source: from.rect,
            target_sheet: target.clone(),
            rows: i64::from(to.anchor.0) - i64::from(from.anchor.0),
            cols: i64::from(to.anchor.1) - i64::from(from.anchor.1),
        })
    }
}
