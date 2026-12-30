//! The external link that a room edit broke. Formulas, names and rules travel in the patch
//! itself; this part removes the link, renumbers the later ones, and puts it back on undo.
use crate::model::Workbook;
use crate::peer_meta::{external_links_cache_budget_ok, valid_external_links_list};
use crate::xlinks::ExternalBook;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct BrokenLink {
    /// 0-based position of the broken link among the links before the edit.
    position: usize,
    book: ExternalBook,
    /// `(part, target)` of the links that stay, in order. Their cached values may be refreshed
    /// by anyone at any time and are not part of the edit.
    kept: Vec<(String, String)>,
    /// `links_removed` before the edit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    removed_before: bool,
}

fn renumber(links: &mut [ExternalBook]) {
    for (i, link) in links.iter_mut().enumerate() {
        link.index = i + 1;
    }
}

fn same_book((part, target): (&str, &str), link: &ExternalBook) -> bool {
    (!part.is_empty() && part == link.part) || target.eq_ignore_ascii_case(&link.target)
}

/// Changing the source keeps the part, so only the stored path tells the two apart.
fn same_source(a: &ExternalBook, b: &ExternalBook) -> bool {
    match (&a.abs, &b.abs) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => a.target.eq_ignore_ascii_case(&b.target),
    }
}

impl BrokenLink {
    pub(super) fn between(before: &Workbook, after: &Workbook, position: usize) -> Option<Self> {
        let book = before.links.get(position)?.clone();
        let mut rest = before.links.clone();
        rest.remove(position);
        renumber(&mut rest);
        if rest != after.links || !after.links_removed {
            return None;
        }
        Some(Self {
            position,
            book,
            kept: rest.into_iter().map(|l| (l.part, l.target)).collect(),
            removed_before: before.links_removed,
        })
    }

    pub(super) fn valid(&self) -> bool {
        self.position <= self.kept.len()
            && self.kept.len() < crate::peer_meta::MAX_EXTERNAL_LINKS
            && self.book.index == self.position + 1
            && self.kept.iter().all(|(part, target)| {
                part.len() <= crate::sync::MAX_SHORT_TEXT && target.len() <= 4_096
            })
            && valid_external_links_list(std::slice::from_ref(&self.book))
            && external_links_cache_budget_ok(std::iter::once(&self.book))
    }

    /// The formulas become the numbers that the link had when the edit was made, so the link
    /// still has to lead to the same workbook and hold the same values.
    pub(super) fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        self.lists_same_links(wb, forward)
            && (!forward || wb.links.get(self.position).is_some_and(|link| {
                same_source(&self.book, link)
                    && self.book.sheets == link.sheets
                    && self.book.defined_names == link.defined_names
                    && self.book.cache == link.cache
            }))
    }

    /// The workbook still lists the same links in the same order.
    fn lists_same_links(&self, wb: &Workbook, forward: bool) -> bool {
        let mut expected: Vec<(&str, &str)> =
            self.kept.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        if forward {
            expected.insert(self.position, (&self.book.part, &self.book.target));
        }
        wb.links.len() == expected.len()
            && wb.links.iter().zip(expected).all(|(link, id)| same_book(id, link))
    }

    /// `after` is the workbook once the whole edit has been replayed on `before`.
    pub(super) fn leaves_stale_number(&self, before: &Workbook, after: &Workbook, forward: bool) -> bool {
        crate::xlinks::leaves_stale_link_number(before, after, self.position, forward)
    }

    pub(super) fn apply(&self, wb: &mut Workbook, forward: bool) {
        if !self.lists_same_links(wb, forward) {
            return;
        }
        if forward {
            wb.links.remove(self.position);
            wb.links_removed = true;
        } else {
            wb.links.insert(self.position, self.book.clone());
            wb.links_removed = self.removed_before;
        }
        renumber(&mut wb.links);
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.book.cache.len() * 48
            + self.book.sheets.iter().map(String::len).sum::<usize>()
            + self.book.defined_names.len() * 64
            + self.kept.iter().map(|(p, t)| p.len() + t.len() + 48).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::super::ConditionalPastePatch;
    use crate::cf::{CfBlock, CfKind, CfRule, Dxf};
    use crate::model::{Cell, Value, Workbook};
    use crate::xlinks::ExternalBook;

    fn book() -> Workbook {
        let mut wb = Workbook::new_blank();
        for (i, (target, value)) in [("A.xlsx", 3.0), ("B.xlsx", 5.0)].into_iter().enumerate() {
            let mut link = ExternalBook {
                index: i + 1,
                target: target.into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link.cache.insert((0, 0, 0), Value::Number(value));
            wb.links.push(link);
        }
        wb.names = vec![
            ("RateA".into(), None, "=[1]Sheet1!$A$1".into()),
            ("RateB".into(), None, "=[2]Sheet1!$A$1".into()),
        ];
        let sh = wb.sheet_mut(0);
        for (r, f) in ["=[1]Sheet1!A1*2", "=[2]Sheet1!A1*2"].into_iter().enumerate() {
            sh.set(r as u32, 0, Cell { value: Value::Empty, formula: Some(f.into()) });
        }
        sh.cf.dxfs.push(Dxf::default());
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 1, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::Expr { formula: "=A1>[2]Sheet1!$A$1".into(), dxf: 0 },
            }],
            pivot: false,
        });
        sh.dv.push(crate::dv::DataValidation {
            ranges: vec![(0, 0, 1, 0)],
            kind: crate::dv::DvKind::Custom,
            f1: "=A1>[1]Sheet1!$A$1".into(),
            ..Default::default()
        });
        sh.tables.push(crate::table::Table {
            name: "T".into(),
            display: "T".into(),
            range: (4, 0, 6, 1),
            columns: vec!["FromA".into(), "FromB".into()],
            column_ids: vec![1, 2],
            header_row: true,
            calculated_columns: [
                ("FromA".to_string(), "[1]Sheet1!$A$1+1".to_string()),
                ("FromB".to_string(), "[2]Sheet1!$A$1+1".to_string()),
            ]
            .into(),
            ..Default::default()
        });
        crate::formula::recalc_all_force(&mut wb);
        wb
    }

    #[test]
    fn v217_broken_link_patch_moves_names_rules_and_columns_with_the_link() {
        let before = book();
        let mut after = before.clone();
        assert_eq!(crate::xlinks::break_link(&mut after, 0), 1);
        let patch = ConditionalPastePatch::between_broken_link(&before, &after, 0, 0).unwrap();
        assert!(patch.needs_arrays_links_gen13() && patch.breaks_link());
        assert_eq!(patch.label(), "断开外部链接");
        let patch: ConditionalPastePatch =
            serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();

        // Someone refreshed the other link meanwhile. That value stays.
        let mut peer = before.clone();
        peer.links[1].cache.insert((0, 0, 0), Value::Number(9.0));
        for forward in [true, false, true] {
            assert!(patch.apply(&mut peer, forward), "forward={forward}");
            let expected = if forward { &after } else { &before };
            assert_eq!(peer.names, expected.names);
            assert_eq!(peer.sheet(0).cf, expected.sheet(0).cf);
            assert_eq!(peer.sheet(0).dv, expected.sheet(0).dv);
            assert_eq!(peer.sheet(0).tables, expected.sheet(0).tables);
            assert_eq!(peer.links_removed, forward);
            assert_eq!(peer.links.len(), if forward { 1 } else { 2 });
            let b = peer.links.last().unwrap();
            assert_eq!((b.index, b.target.as_str()), (peer.links.len(), "B.xlsx"));
            assert_eq!(b.cache.get(&(0, 0, 0)), Some(&Value::Number(9.0)));
            for r in 0..2 {
                assert_eq!(peer.sheet(0).formula_of(r, 0), expected.sheet(0).formula_of(r, 0));
            }
        }
        assert_eq!(peer.sheet(0).value(0, 0), Value::Number(6.0));

        // Links that were added, dropped or reordered meanwhile make the numbers wrong.
        let mut changed = before.clone();
        changed.links.swap(0, 1);
        assert!(!patch.matches(&changed, true));
        changed = before.clone();
        changed.links.push(ExternalBook { index: 3, target: "C.xlsx".into(), ..Default::default() });
        assert!(!patch.matches(&changed, true));
    }

    #[test]
    fn v217_a_removed_column_formula_is_only_valid_with_a_broken_link() {
        let before = book();
        let mut after = before.clone();
        crate::xlinks::break_link(&mut after, 0);
        let mut patch = ConditionalPastePatch::between_broken_link(&before, &after, 0, 0).unwrap();
        patch.broken_link = None;
        assert!(!patch.wire_valid());
    }
}

#[cfg(test)]
mod m3x_h_links_break {
    use super::*;

    #[test]
    fn m3x442_reinserting_a_book_cannot_rebind_an_unrecorded_formula() {
        use crate::cell_shift_patch::ConditionalPastePatch;
        use crate::model::{Cell, Value};

        for late in ["=[1]Sheet1!A1", "=2+3"] {
            let mut wb = Workbook::new_blank();
            for (i, (target, value)) in [("A.xlsx", 3.), ("B.xlsx", 5.)].into_iter().enumerate() {
                let mut link = ExternalBook {
                    index: i + 1,
                    target: target.into(),
                    sheets: vec!["Sheet1".into()],
                    ..Default::default()
                };
                link.cache.insert((0, 0, 0), Value::Number(value));
                wb.links.push(link);
            }
            wb.names = vec![
                ("RateA".into(), None, "=[1]Sheet1!$A$1".into()),
                ("RateB".into(), None, "=[2]Sheet1!$A$1".into()),
            ];
            for (i, s) in ["=[1]Sheet1!A1*2", "=[2]Sheet1!A1*2"].into_iter().enumerate() {
                wb.sheet_mut(0).set(i as u32, 0, Cell { value: Value::Empty, formula: Some(s.into()) });
            }
            crate::formula::recalc_all_force(&mut wb);
            let mut after = wb.clone();
            crate::xlinks::break_link(&mut after, 0);
            let patch = ConditionalPastePatch::between_broken_link(&wb, &after, 0, 0).unwrap();
            let patch: ConditionalPastePatch =
                serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
            assert!(patch.apply(&mut wb, true));
            wb.sheet_mut(0).set(0, 3, Cell { value: Value::Empty, formula: Some(late.into()) });
            crate::formula::recalc_all_force(&mut wb);

            let read = |w: &Workbook| w.sheet(0).value(0, 3);
            assert_eq!(read(&wb), Value::Number(5.));
            assert_eq!(wb.links.len(), 1);
            let accepted = patch.matches(&wb, false);
            assert_eq!(patch.apply(&mut wb, false), accepted);
            crate::formula::recalc_all_force(&mut wb);
            if accepted {
                assert_eq!(wb.links.len(), 2);
                if late.starts_with("=[") {
                    assert_eq!(wb.sheet(0).formula_of(0, 3), Some("=[2]Sheet1!A1"));
                }
            } else {
                assert!(late.starts_with("=["));
                assert_eq!(wb.links.len(), 1);
                assert_eq!(wb.links[0].target, "B.xlsx");
            }
            assert_eq!(read(&wb), Value::Number(5.));
        }
    }
}
