//! Defined names and individual chart formulas touched by a cut.
use super::super::{
    MAX_ENTRIES, TableCalcColChange, valid_defined_name, valid_excel_label, valid_name_formula,
};
use crate::{
    charts::{Chart, ChartFormula},
    model::Workbook,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct NameChange {
    name: String,
    scope: Option<usize>,
    before: String,
    after: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ChartChange {
    sheet: usize,
    index: usize,
    part: String,
    // New charts acquire an OOXML part at first save. Their sheet-local ordinal
    // and anchor identify them while the original document has no part path.
    anchor: (u32, u32, u32, u32),
    field: ChartFormula,
    before: String,
    after: String,
}

impl ChartChange {
    fn index_in(&self, charts: &[Chart]) -> Option<usize> {
        let at_index = charts.get(self.index);
        if !self.part.is_empty() {
            if at_index.is_some_and(|ch| ch.part == self.part) {
                return Some(self.index);
            }
            if let Some(found) = charts.iter().position(|ch| ch.part == self.part) {
                return Some(found);
            }
        }
        at_index
            .filter(|ch| (self.part.is_empty() || ch.part.is_empty()) && ch.anchor == self.anchor)
            .map(|_| self.index)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct PasteReferences {
    names: Vec<NameChange>,
    charts: Vec<ChartChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    table_calc_cols: Vec<TableCalcColChange>,
}

/// A cut rewrites references inside calculated column definitions and nothing else, so any
/// number of tables on a sheet may change without a structural table edit.
pub(super) fn only_calculated_text_differs(a: &crate::table::Table, b: &crate::table::Table) -> bool {
    a.calculated_columns != b.calculated_columns
        && a.calculated_columns.keys().eq(b.calculated_columns.keys())
        && {
            let mut probe = a.clone();
            probe.calculated_columns.clone_from(&b.calculated_columns);
            probe == *b
        }
}

impl PasteReferences {
    pub(super) fn between(before: &Workbook, after: &Workbook, cut: bool) -> Self {
        let mut out = Self::default();
        let names: HashMap<_, _> = after
            .names
            .iter()
            .map(|(n, s, f)| ((n.as_str(), *s), f))
            .collect();
        for (name, scope, old) in &before.names {
            if let Some(&new) = names.get(&(name.as_str(), *scope))
                && old != new
            {
                out.names.push(NameChange {
                    name: name.clone(),
                    scope: *scope,
                    before: old.clone(),
                    after: new.clone(),
                });
            }
        }
        for (sheet, (a, b)) in before.sheets.iter().zip(&after.sheets).enumerate() {
            for (index, (old, new)) in a.charts.iter().zip(b.charts.iter()).enumerate() {
                for field in ChartFormula::fields(old) {
                    if let (Some(x), Some(y)) = (field.get(old), field.get(new))
                        && x != y
                    {
                        out.charts.push(ChartChange {
                            sheet,
                            index,
                            part: old.part.clone(),
                            anchor: old.anchor,
                            field,
                            before: x.to_owned(),
                            after: y.to_owned(),
                        });
                    }
                }
            }
            for (ta, tb) in a.tables.iter().zip(&b.tables) {
                // Any other table change already travels as a whole `TableEdit`.
                if !(cut && only_calculated_text_differs(ta, tb)) {
                    continue;
                }
                for col in &ta.columns {
                    if let (Some(x), Some(y)) = (
                        ta.calculated_columns.get(col),
                        tb.calculated_columns.get(col),
                    ) && x != y
                    {
                        out.table_calc_cols.push(TableCalcColChange {
                            sheet,
                            table: ta.name.clone(),
                            column: col.clone(),
                            before: x.clone(),
                            after: y.clone(),
                        });
                    }
                }
            }
        }
        out
    }

    pub(super) fn affected_sheets(&self) -> impl Iterator<Item = usize> + '_ {
        self.names
            .iter()
            .filter_map(|n| n.scope)
            .chain(self.charts.iter().map(|c| c.sheet))
            .chain(self.table_calc_cols.iter().map(|t| t.sheet))
    }
    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty() && self.charts.is_empty() && self.table_calc_cols.is_empty()
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        let names_bytes = self.names.capacity() * size_of::<NameChange>()
            + self
                .names
                .iter()
                .map(|n| n.name.len() + n.before.len() + n.after.len())
                .sum::<usize>();
        let charts_bytes = self.charts.capacity() * size_of::<ChartChange>()
            + self
                .charts
                .iter()
                .map(|c| c.part.len() + c.before.len() + c.after.len())
                .sum::<usize>();
        let table_bytes = self.table_calc_cols.capacity() * size_of::<TableCalcColChange>()
            + self
                .table_calc_cols
                .iter()
                .map(|t| t.table.len() + t.column.len() + t.before.len() + t.after.len())
                .sum::<usize>();
        names_bytes
            .saturating_add(charts_bytes)
            .saturating_add(table_bytes)
    }

    pub(super) fn valid(&self) -> bool {
        let mut names = HashSet::new();
        let mut charts = HashSet::new();
        let mut table_cols = HashSet::new();
        self.names.len() + self.charts.len() + self.table_calc_cols.len() <= MAX_ENTRIES
            && self.names.iter().all(|n| {
                valid_defined_name(&n.name, n.scope)
                    && n.before != n.after
                    && valid_name_formula(&n.before)
                    && valid_name_formula(&n.after)
                    && names.insert((n.scope, n.name.to_lowercase()))
            })
            && self.charts.iter().all(|c| {
                c.sheet <= crate::sync::MAX_SHEET_INDEX
                    && c.index < MAX_ENTRIES
                    && c.part.len() <= crate::sync::MAX_SHORT_TEXT
                    && super::super::valid_rect(&c.anchor)
                    && c.before != c.after
                    && valid_name_formula(&c.before)
                    && valid_name_formula(&c.after)
                    && charts.insert((c.sheet, c.index, c.field))
            })
            && self.table_calc_cols.iter().all(|t| {
                t.sheet < crate::sync::MAX_SHEET_INDEX
                    && valid_excel_label(&t.table)
                    && valid_excel_label(&t.column)
                    && t.before != t.after
                    && valid_name_formula(&t.before)
                    && valid_name_formula(&t.after)
                    && table_cols.insert((t.sheet, t.table.to_lowercase(), t.column.to_lowercase()))
            })
    }

    pub(super) fn allowed(&self, wb: &Workbook) -> bool {
        (self.names.is_empty() || !wb.protection.as_ref().is_some_and(|p| p.lock_structure))
            && self.charts.iter().all(|c| wb.sheets.get(c.sheet).is_some_and(|sh|
                sh.protection.as_ref().is_none_or(|p| p.can(crate::protection::ProtOp::EditObjects))))
            && self.table_calc_cols.iter().all(|t| {
                wb.sheets
                    .get(t.sheet)
                    .is_some_and(|sh| sh.protection.as_ref().is_none_or(|p| !p.sheet))
            })
    }

    pub(super) fn can_install(&self, wb: &Workbook) -> bool {
        self.charts.iter().all(|c| {
            wb.sheets
                .get(c.sheet)
                .and_then(|sh| {
                    c.index_in(&sh.charts)
                        .and_then(|i| c.field.get(&sh.charts[i]))
                })
                .is_some()
        }) && self.table_calc_cols.iter().all(|t| {
            wb.sheets
                .get(t.sheet)
                .and_then(|sh| sh.tables.iter().find(|tb| tb.name == t.table))
                .is_some_and(|tb| tb.calculated_columns.contains_key(&t.column))
        })
    }

    pub(super) fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        let names: HashMap<_, _> = wb
            .names
            .iter()
            .map(|(n, s, f)| ((n.as_str(), *s), f))
            .collect();
        self.names.iter().all(|n| {
            names.get(&(n.name.as_str(), n.scope)).copied()
                == Some(if forward { &n.before } else { &n.after })
        }) && self.charts.iter().all(|c| {
            wb.sheets.get(c.sheet).and_then(|sh| {
                c.index_in(&sh.charts)
                    .and_then(|i| c.field.get(&sh.charts[i]))
            }) == Some(if forward { &c.before } else { &c.after })
        }) && self.table_calc_cols.iter().all(|t| {
            wb.sheets
                .get(t.sheet)
                .and_then(|sh| sh.tables.iter().find(|tb| tb.name == t.table))
                .and_then(|tb| tb.calculated_columns.get(&t.column))
                == Some(if forward { &t.before } else { &t.after })
        })
    }

    pub(super) fn apply(&self, wb: &mut Workbook, forward: bool) {
        if !self.names.is_empty() {
            let positions: HashMap<_, _> = wb
                .names
                .iter()
                .enumerate()
                .map(|(i, (n, s, _))| ((n.clone(), *s), i))
                .collect();
            for n in &self.names {
                let value = if forward { &n.after } else { &n.before };
                if let Some(&i) = positions.get(&(n.name.clone(), n.scope)) {
                    wb.names[i].2.clone_from(value);
                } else {
                    wb.names.push((n.name.clone(), n.scope, value.clone()));
                }
            }
            wb.names_dirty = true;
        }
        for c in &self.charts {
            if let Some(sh) = wb.sheets.get_mut(c.sheet)
                && let Some(i) = c.index_in(&sh.charts)
            {
                let value = if forward { &c.after } else { &c.before };
                if c.field.set(&mut sh.charts[i], value).is_some() {
                    sh.charts_dirty = true;
                }
            }
        }
        for t in &self.table_calc_cols {
            if let Some(sh) = wb.sheets.get_mut(t.sheet)
                && let Some(tb) = sh.tables.iter_mut().find(|tb| tb.name == t.table)
                && let Some(slot) = tb.calculated_columns.get_mut(&t.column)
            {
                let value = if forward { &t.after } else { &t.before };
                slot.clone_from(value);
                sh.tables_dirty = true;
            }
        }
    }
}

#[test]
fn reference_cas_checks_changed_fields_and_preserves_independent_edits() {
    use crate::charts::{Chart, Series};
    let mut original = Workbook::new_blank();
    original
        .names
        .push(("Amount".into(), None, "Sheet1!$A$1".into()));
    original.sheet_mut(0).charts.push(Chart {
        part: "xl/charts/chart1.xml".into(),
        series: vec![Series {
            val_ref: "Sheet1!$A$1".into(),
            cat_ref: "Sheet1!$C$1".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut after = original.clone();
    after.names[0].2 = "Sheet1!$B$1".into();
    after.sheet_mut(0).charts[0].series[0].val_ref = "Sheet1!$B$1".into();
    let patch = PasteReferences::between(&original, &after, true);
    assert!(patch.valid());
    let mut peer = original.clone();
    peer.sheet_mut(0).charts[0].series[0].cat_ref = "Sheet1!$C$4".into();
    peer.sheet_mut(0).charts.insert(0, Chart::default());
    assert!(patch.matches(&peer, true));
    patch.apply(&mut peer, true);
    assert_eq!(peer.sheet(0).charts[1].series[0].val_ref, "Sheet1!$B$1");
    assert_eq!(peer.sheet(0).charts[1].series[0].cat_ref, "Sheet1!$C$4");
    assert!(patch.matches(&peer, false));
    peer.names[0].2 = "other".into();
    assert!(!patch.matches(&peer, false));
    peer.names[0].2 = after.names[0].2.clone();
    peer.sheet_mut(0).charts[1].series[0].val_ref = "other".into();
    assert!(!patch.matches(&peer, false));
}

#[test]
fn ocr_m4_paste_references_tracks_table_calc_cols_with_legacy_serde_compat() {
    use crate::table::Table;

    let mut before = Workbook::new_blank();
    let mut calc = std::collections::BTreeMap::new();
    calc.insert("Sum".into(), "Sheet1!$A$1*2".into());
    before.sheet_mut(0).tables.push(Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (5, 0, 7, 0),
        columns: vec!["Sum".into()],
        column_ids: vec![1],
        header_row: true,
        calculated_columns: calc,
        ..Default::default()
    });
    let mut after = before.clone();
    after.sheet_mut(0).tables[0]
        .calculated_columns
        .insert("Sum".into(), "Sheet1!$D$1*2".into());

    let refs = PasteReferences::between(&before, &after, true);
    assert!(!refs.is_empty());
    assert!(refs.valid());
    let json = serde_json::to_string(&refs).unwrap();
    let decoded: PasteReferences = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, refs);

    let mut live = before.clone();
    assert!(decoded.matches(&live, true));
    decoded.apply(&mut live, true);
    assert_eq!(live.sheet(0).tables[0].calculated_columns["Sum"], "Sheet1!$D$1*2");
    assert!(decoded.matches(&live, false));
    decoded.apply(&mut live, false);
    assert_eq!(live.sheet(0).tables[0].calculated_columns["Sum"], "Sheet1!$A$1*2");

    // Legacy JSON without `table_calc_cols` deserializes cleanly.
    let legacy: PasteReferences = serde_json::from_str(r#"{"names":[],"charts":[]}"#).unwrap();
    assert!(legacy.is_empty());
}

#[test]
fn v216_cut_carries_calculated_text_of_several_tables_without_table_edits() {
    use super::ConditionalPastePatch;
    use crate::table::Table;

    let table = |name: &str, col: u32| Table {
        name: name.into(),
        display: name.into(),
        range: (5, col, 7, col),
        columns: vec!["Sum".into()],
        column_ids: vec![1],
        header_row: true,
        calculated_columns: [("Sum".to_string(), "$A$1*2".to_string())].into(),
        ..Default::default()
    };
    let mut before = Workbook::new_blank();
    before.sheet_mut(0).tables = vec![table("T1", 2), table("T2", 4)];
    let mut after = before.clone();
    for t in &mut after.sheet_mut(0).tables {
        t.calculated_columns.insert("Sum".into(), "$K$1*2".into());
    }
    let patch = ConditionalPastePatch::between(&before, &after, 0, true, false)
        .expect("two tables may follow one cut");
    assert!(patch.sheets.iter().all(|s| s.table_edit.is_none()));
    let mut peer = before.clone();
    assert!(patch.apply(&mut peer, true));
    assert_eq!(peer.sheet(0).tables, after.sheet(0).tables);
    assert!(patch.apply(&mut peer, false));
    assert_eq!(peer.sheet(0).tables, before.sheet(0).tables);

    // A single definition edited in place still travels as one table edit, not twice.
    let mut one = before.clone();
    one.sheet_mut(0).tables[0].calculated_columns.insert("Sum".into(), "$B$1".into());
    let patch = ConditionalPastePatch::between(&before, &one, 0, false, false).unwrap();
    assert!(patch.sheets[0].table_edit.is_some() && patch.references.is_empty());
}
