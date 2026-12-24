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

/// What besides cells the patch rewrites: a cut moves references inside calculated column
/// definitions, a broken link renumbers them or drops the ones that read it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ColumnRewrite {
    None,
    Cut,
    BrokenLink,
}

/// Whether two tables differ only by such a rewrite, so any number of tables on a sheet may
/// change without a structural table edit.
pub(super) fn only_calculated_text_differs(
    a: &crate::table::Table,
    b: &crate::table::Table,
    rewrite: ColumnRewrite,
) -> bool {
    a.calculated_columns != b.calculated_columns
        && match rewrite {
            ColumnRewrite::None => false,
            ColumnRewrite::Cut => a.calculated_columns.keys().eq(b.calculated_columns.keys()),
            ColumnRewrite::BrokenLink => {
                b.calculated_columns.keys().all(|col| a.calculated_columns.contains_key(col))
            }
        }
        && {
            let mut probe = a.clone();
            probe.calculated_columns.clone_from(&b.calculated_columns);
            probe == *b
        }
}

impl PasteReferences {
    pub(super) fn between(before: &Workbook, after: &Workbook, rewrite: ColumnRewrite) -> Self {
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
                if !only_calculated_text_differs(ta, tb, rewrite) {
                    continue;
                }
                for col in &ta.columns {
                    let Some(x) = ta.calculated_columns.get(col) else { continue };
                    // An empty text stands for a definition that a broken link removed.
                    let y = tb.calculated_columns.get(col).map_or("", String::as_str);
                    if x != y {
                        out.table_calc_cols.push(TableCalcColChange {
                            sheet,
                            table: ta.name.clone(),
                            column: col.clone(),
                            before: x.clone(),
                            after: y.to_owned(),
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

    pub(super) fn valid(&self, rewrite: ColumnRewrite) -> bool {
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
                    && !t.before.is_empty()
                    && valid_name_formula(&t.after)
                    && (!t.after.is_empty() || rewrite == ColumnRewrite::BrokenLink)
                    && table_cols.insert((t.sheet, t.table.to_lowercase(), t.column.to_lowercase()))
            })
    }

    /// On a protected sheet a calculated column may still follow the cells of `moved`.
    pub(super) fn allowed(
        &self,
        wb: &Workbook,
        moved: Option<&crate::xlinks::ExternalRefChange>,
    ) -> bool {
        (self.names.is_empty() || !wb.protection.as_ref().is_some_and(|p| p.lock_structure))
            && self.charts.iter().all(|c| wb.sheets.get(c.sheet).is_some_and(|sh|
                sh.protection.as_ref().is_none_or(|p| p.can(crate::protection::ProtOp::EditObjects))))
            && self.table_calc_cols.iter().all(|t| {
                wb.sheets
                    .get(t.sheet)
                    .is_some_and(|sh| {
                        sh.protection.as_ref().is_none_or(|p| !p.sheet)
                            || moved.is_some_and(|change| {
                                sh.tables.iter().find(|tb| tb.name == t.table).is_some_and(|tb| {
                                    crate::undo::MoveReferences::column_follows_move(
                                        tb,
                                        &sh.name,
                                        &t.column,
                                        (&t.before, &t.after),
                                        change,
                                    )
                                })
                            })
                    })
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
                .is_some_and(|tb| t.after.is_empty() || tb.calculated_columns.contains_key(&t.column))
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
                .map(|tb| tb.calculated_columns.get(&t.column).map_or("", String::as_str))
                == Some(if forward { t.before.as_str() } else { t.after.as_str() })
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
            {
                let value = if forward { &t.after } else { &t.before };
                if value.is_empty() {
                    tb.calculated_columns.remove(&t.column);
                } else {
                    tb.calculated_columns.insert(t.column.clone(), value.clone());
                }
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
    let patch = PasteReferences::between(&original, &after, ColumnRewrite::Cut);
    assert!(patch.valid(ColumnRewrite::Cut));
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

    let refs = PasteReferences::between(&before, &after, ColumnRewrite::Cut);
    assert!(!refs.is_empty());
    assert!(refs.valid(ColumnRewrite::Cut));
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

#[test]
fn v217_only_texts_that_follow_the_cut_are_free_of_sheet_permissions() {
    use super::{ConditionalPastePatch, PortableMoveRange};
    use crate::cf::{CfBlock, CfKind, CfRule, Dxf};
    use crate::model::{Cell, Value};

    let rule = |text: &str| CfRule {
        priority: 1,
        stop: false,
        kind: CfKind::Expr { formula: text.into(), dxf: 0 },
    };
    let mut before = Workbook::new_blank();
    before.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.), formula: None });
    let mut locked = crate::Sheet::new("Locked");
    locked.cf.dxfs.push(Dxf::default());
    locked.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 0, 0)],
        rules: vec![rule("=Sheet1!$A$1>0")],
        pivot: false,
    });
    locked.dv.push(crate::dv::DataValidation {
        ranges: vec![(1, 0, 1, 0)],
        kind: crate::dv::DvKind::Custom,
        f1: "=Sheet1!$A$1>0".into(),
        ..Default::default()
    });
    locked.tables.push(crate::table::Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (5, 0, 7, 0),
        columns: vec!["Sum".into()],
        column_ids: vec![1],
        header_row: true,
        calculated_columns: [("Sum".to_string(), "Sheet1!$A$1*2".to_string())].into(),
        ..Default::default()
    });
    locked.protection = Some(crate::protection::SheetProtection::new_with_password("pw"));
    before.sheets.push(locked);

    let moved = PortableMoveRange {
        src_sheet: "Sheet1".into(),
        src_rect: (0, 0, 0, 0),
        dst_sheet: "Sheet1".into(),
        dr: 0,
        dc: 5,
        rows: None,
        dest_rows: None,
    };
    let patch = |cell: &str| {
        let mut after = before.clone();
        let sh = after.sheet_mut(0);
        sh.set(0, 0, Cell::default());
        sh.set(0, 5, Cell { value: Value::Number(1.), formula: None });
        let sh = after.sheet_mut(1);
        sh.cf.blocks[0].rules[0] = rule(&format!("=Sheet1!{cell}>0"));
        sh.dv[0].f1 = format!("=Sheet1!{cell}>0");
        sh.tables[0].calculated_columns.insert("Sum".into(), format!("Sheet1!{cell}*2"));
        ConditionalPastePatch::between(&before, &after, 0, true, false)
            .and_then(|p| p.with_move_range(Some(moved.clone())))
            .unwrap()
    };

    let follows = patch("$F$1");
    let sheet = follows.sheets.iter().find(|s| s.sheet == 1).unwrap();
    assert!(sheet.rules.is_some() && sheet.validations.is_some());
    let rest = follows.beyond_move(sheet);
    assert!(rest.rules.is_none() && rest.validations.is_none());
    assert!(follows.references_allowed(&before));

    // A patch that points the texts somewhere else is still an edit of the protected sheet.
    let forged = patch("$G$1");
    let sheet = forged.sheets.iter().find(|s| s.sheet == 1).unwrap();
    let rest = forged.beyond_move(sheet);
    assert!(rest.rules.is_some() && rest.validations.is_some());
    assert_eq!(rest.changed_format_ranges(), [(0, 0, 0, 0)]);
    assert!(!forged.references_allowed(&before));
}
