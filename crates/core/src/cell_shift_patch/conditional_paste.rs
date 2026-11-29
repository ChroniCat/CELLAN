//! Reversible clipboard changes for a room. Styles and differential formats travel
//! by value because style indices belong to the workbook that interned them.
mod moved_refs;
use super::*;
use crate::cf::CfSheet;
use moved_refs::PasteReferences;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PasteSheet {
    pub sheet: usize,
    name: String,
    pub rules: Option<(CfSheet, CfSheet)>,
    pub merges: Option<(Vec<Rect>, Vec<Rect>)>,
    pub notes: Vec<ShiftPoint<Option<Note>>>,
    pub threads: Vec<ShiftPoint<Option<ThreadedComment>>>,
    rich: Vec<ShiftPoint<Option<Vec<RichRun>>>>,
    pub widths: Vec<(u32, f32, f32)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConditionalPastePatch {
    pub destination: usize,
    references: PasteReferences,
    pub cut: bool,
    pub rich_edit: bool,
    pub cells: Vec<ShiftCell>,
    pub sheets: Vec<PasteSheet>,
}

fn style_parts(
    book: &Workbook,
    sheet: usize,
    r: u32,
    c: u32,
) -> (Option<CellStyle>, Option<StyleExtras>) {
    let id = book.sheet(sheet).explicit_style_of(r, c);
    (
        id.map(|i| book.styles.get(i).clone()),
        id.map(|i| StyleExtras::read(book, i))
            .filter(|v| *v != StyleExtras::default()),
    )
}

fn valid_input(value: &ShiftValue) -> bool {
    let value_ok = match &value.value {
        ValueWire::Number(n) => n.is_finite(),
        ValueWire::Text(s) => s.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES,
        ValueWire::Error(e) => e.len() <= crate::sync::MAX_SHORT_TEXT,
        _ => true,
    };
    value_ok
        && value.formula.as_ref().is_none_or(|f| {
            !f.is_empty() && valid_name_formula(f) && matches!(value.value, ValueWire::Empty)
        })
}

fn valid_style(style: &CellStyle) -> bool {
    style.font.len() <= crate::sync::MAX_SHORT_TEXT
        && style.format.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
        && style.size.is_finite()
        && (0.0..=409.5).contains(&style.size)
        && style.vert_align <= 2
        && style.halign <= 5
        && style.valign <= 3
        && (-90..=90).contains(&style.rotation)
        && style.border.iter().all(|b| b.style < 14)
        && style.diagonal.as_ref().is_none_or(|v| {
            v.style.len() <= crate::sync::MAX_SHORT_TEXT
                && v.color_theme.is_none_or(|(_, t)| (-1.0..=1.0).contains(&t))
        })
}

fn valid_extras(extras: &StyleExtras) -> bool {
    let tint_ok = |t: f32| (-1.0..=1.0).contains(&t);
    [extras.theme.font, extras.theme.fill]
        .into_iter()
        .flatten()
        .all(|v| tint_ok(v.tint))
        && extras.pattern.as_ref().is_none_or(|p| {
            p.kind.len() <= crate::sync::MAX_SHORT_TEXT
                && [p.fg_theme, p.bg_theme]
                    .into_iter()
                    .flatten()
                    .all(|(_, t)| tint_ok(t))
        })
}

fn valid_cell(c: &ShiftCell) -> bool {
    valid_point(c.row, c.col)
        && valid_input(&c.before)
        && valid_input(&c.after)
        && c.before_style.iter().chain(&c.after_style).all(valid_style)
        && c.before_extras
            .iter()
            .chain(&c.after_extras)
            .all(valid_extras)
        && (c.before_extras.is_none() || c.before_style.is_some())
        && (c.after_extras.is_none() || c.after_style.is_some())
}

fn runs_match_value(runs: Option<&Vec<RichRun>>, value: &ShiftValue) -> bool {
    let Some(runs) = runs else { return true };
    let ValueWire::Text(input) = &value.value else {
        return false;
    };
    let mut remaining = input.as_ref();
    if value.formula.is_some() || runs.len() > 32_767 {
        return false;
    }
    for run in runs {
        if run.vert_align > 2
            || run
                .font
                .as_ref()
                .is_some_and(|f| f.len() > crate::sync::MAX_SHORT_TEXT)
            || run
                .size
                .is_some_and(|s| !s.is_finite() || !(0.0..=409.5).contains(&s))
        {
            return false;
        }
        let Some(rest) = remaining.strip_prefix(&run.text) else {
            return false;
        };
        remaining = rest;
    }
    remaining.is_empty()
}

impl PasteSheet {
    pub fn changes_rich_text(&self) -> bool {
        !self.rich.is_empty()
    }

    pub fn changed_format_ranges(&self) -> Vec<Rect> {
        let mut ranges = Vec::new();
        if let Some((before, after)) = &self.rules {
            for i in 0..before.blocks.len().max(after.blocks.len()) {
                let a = before.blocks.get(i);
                let b = after.blocks.get(i);
                if a != b
                    || a.is_some_and(|block| {
                        block
                            .rules
                            .iter()
                            .filter_map(|r| r.kind.dxf_id())
                            .any(|i| before.dxfs.get(i) != after.dxfs.get(i))
                    })
                {
                    ranges.extend(
                        a.into_iter()
                            .chain(b)
                            .flat_map(|v| v.ranges.iter().copied()),
                    );
                }
            }
        }
        if let Some((a, b)) = &self.merges {
            let old: BTreeSet<_> = a.iter().copied().collect();
            let new: BTreeSet<_> = b.iter().copied().collect();
            ranges.extend(old.symmetric_difference(&new).copied());
        }
        ranges.sort_unstable();
        ranges.dedup();
        ranges
    }
}
fn valid_rules(cf: &CfSheet) -> bool {
    cf.dxfs.len() <= MAX_ENTRIES
        && cf.blocks.len() <= MAX_ENTRIES
        && cf.blocks.iter().all(|b| {
            b.ranges.iter().all(valid_rect)
                && b.rules
                    .iter()
                    .all(|r| r.kind.dxf_id().is_none_or(|i| i < cf.dxfs.len()))
        })
}

impl ConditionalPastePatch {
    pub fn between(
        before: &Workbook,
        after: &Workbook,
        destination: usize,
        cut: bool,
        rich_edit: bool,
    ) -> Option<Self> {
        let references = PasteReferences::between(before, after);
        let reference_sheets: BTreeSet<_> = references.affected_sheets().collect();
        let mut cells = Vec::new();
        let mut sheets = Vec::new();
        for (sheet, (a, b)) in before.sheets.iter().zip(&after.sheets).enumerate() {
            if a.row_styles != b.row_styles || a.col_styles != b.col_styles {
                // Clipboard edits set cell overrides. Axis formatting has its own protocol.
                return None;
            }
            let rich = changes(&a.rich, &b.rich);
            let mut touched = CellJournal::default();
            a.cells().diff_into_journal(b.cells(), &mut touched);
            a.styles.diff_into_journal(&b.styles, &mut touched);
            for p in &rich {
                touched.insert(CellRef::new(p.row, p.col));
            }
            if touched.len().saturating_add(cells.len()) > MAX_ENTRIES {
                return None;
            }
            let mut keys: Vec<_> = touched.iter().collect();
            keys.sort_unstable();
            let start = cells.len();
            for k in keys {
                let (r, c) = (k.row, k.col);
                let (before_style, before_extras) = style_parts(before, sheet, r, c);
                let (after_style, after_extras) = style_parts(after, sheet, r, c);
                cells.push(ShiftCell {
                    sheet,
                    row: r,
                    col: c,
                    before: ShiftValue::read(a, r, c),
                    after: ShiftValue::read(b, r, c),
                    before_style,
                    after_style,
                    before_extras,
                    after_extras,
                });
            }
            let notes = changes(&a.notes, &b.notes);
            let threads = changes(&a.threads, &b.threads);
            let rules = (a.cf != b.cf).then(|| (a.cf.clone(), b.cf.clone()));
            let merges = (a.merges != b.merges).then(|| (a.merges.to_vec(), b.merges.to_vec()));
            let widths = if a.cols != b.cols {
                (0..crate::sync::MAX_COLS)
                    .filter_map(|c| {
                        let (x, y) = (a.cols.size(c), b.cols.size(c));
                        (x != y).then_some((c, x, y))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if sheet == destination
                || reference_sheets.contains(&sheet)
                || start != cells.len()
                || rules.is_some()
                || merges.is_some()
                || !notes.is_empty()
                || !threads.is_empty()
                || !rich.is_empty()
                || !widths.is_empty()
            {
                sheets.push(PasteSheet {
                    sheet,
                    name: a.name.clone(),
                    rules,
                    merges,
                    notes,
                    threads,
                    rich,
                    widths,
                });
            }
        }
        let patch = Self {
            destination,
            references,
            cut,
            rich_edit,
            cells,
            sheets,
        };
        patch.wire_valid().then_some(patch)
    }

    pub fn affects_metadata(&self, si: usize, r: u32, c: u32) -> bool {
        let Some(s) = self.sheets.iter().find(|s| s.sheet == si) else {
            return false;
        };
        let covers = |&(r1, c1, r2, c2): &Rect| (r1..=r2).contains(&r) && (c1..=c2).contains(&c);
        s.notes.iter().any(|p| (p.row, p.col) == (r, c))
            || s.threads.iter().any(|p| (p.row, p.col) == (r, c))
            || s.widths.iter().any(|(col, ..)| *col == c)
            || s.changed_format_ranges().iter().any(covers)
    }
    pub fn references_allowed(&self, wb: &Workbook) -> bool {
        self.references.allowed(wb)
    }
    pub fn target_sheet(&self) -> usize {
        self.destination
    }
    pub fn referenced_sheets(&self) -> Vec<usize> {
        self.sheets.iter().map(|s| s.sheet).collect()
    }
    pub fn wire_valid(&self) -> bool {
        let ordered = self.sheets.windows(2).all(|ss| ss[0].sheet < ss[1].sheet);
        ordered
            && self.references.valid()
            && self
                .references
                .affected_sheets()
                .all(|si| self.sheets.binary_search_by_key(&si, |s| s.sheet).is_ok())
            && self.sheets.len() <= crate::sync::MAX_SHEET_INDEX + 1
            && self.sheets.iter().any(|s| s.sheet == self.destination)
            && self.cells.len() <= MAX_ENTRIES
            && self
                .cells
                .windows(2)
                .all(|v| (v[0].sheet, v[0].row, v[0].col) < (v[1].sheet, v[1].row, v[1].col))
            && self.cells.iter().all(|c| {
                self.sheets
                    .binary_search_by_key(&c.sheet, |s| s.sheet)
                    .is_ok()
                    && valid_cell(c)
            })
            && self.sheets.iter().all(|s| {
                s.sheet < crate::sync::MAX_SHEET_INDEX
                    && !s.name.is_empty()
                    && s.name.len() <= crate::sync::MAX_SHORT_TEXT
                    && s.rules
                        .as_ref()
                        .is_none_or(|(a, b)| valid_rules(a) && valid_rules(b))
                    && s.merges.as_ref().is_none_or(|(a, b)| {
                        a.len() <= MAX_ENTRIES
                            && b.len() <= MAX_ENTRIES
                            && a.iter().chain(b).all(valid_rect)
                            && crate::merges::are_disjoint(a)
                            && crate::merges::are_disjoint(b)
                    })
                    && valid_changes(&s.notes, valid_note)
                    && valid_changes(&s.threads, valid_thread)
                    && s.rich
                        .windows(2)
                        .all(|v| (v[0].row, v[0].col) < (v[1].row, v[1].col))
                    && s.rich.iter().all(|p| {
                        self.cells
                            .binary_search_by_key(&(s.sheet, p.row, p.col), |c| {
                                (c.sheet, c.row, c.col)
                            })
                            .is_ok_and(|i| {
                                let c = &self.cells[i];
                                runs_match_value(p.before.as_ref(), &c.before)
                                    && runs_match_value(p.after.as_ref(), &c.after)
                            })
                    })
                    && s.notes
                        .windows(2)
                        .all(|v| (v[0].row, v[0].col) < (v[1].row, v[1].col))
                    && s.threads
                        .windows(2)
                        .all(|v| (v[0].row, v[0].col) < (v[1].row, v[1].col))
                    && s.widths.iter().all(|&(c, a, b)| {
                        c < crate::sync::MAX_COLS
                            && [a, b].iter().all(|x| x.is_finite() && *x >= 0.)
                    })
            })
    }
    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && self.references.can_install(wb)
            && self
                .sheets
                .iter()
                .all(|s| wb.sheets.get(s.sheet).is_some_and(|sh| sh.name == s.name))
    }
    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        self.can_install(wb)
            && self.references.matches(wb, forward)
            && self.cells.iter().all(|c| {
                let (st, ex) = style_parts(wb, c.sheet, c.row, c.col);
                ShiftValue::read(wb.sheet(c.sheet), c.row, c.col)
                    == *pick(&c.before, &c.after, !forward)
                    && st == *pick(&c.before_style, &c.after_style, !forward)
                    && ex == *pick(&c.before_extras, &c.after_extras, !forward)
            })
            && self.sheets.iter().all(|s| {
                let sh = wb.sheet(s.sheet);
                s.rules
                    .as_ref()
                    .is_none_or(|(a, b)| &sh.cf == pick(a, b, !forward))
                    && s.merges.as_ref().is_none_or(|(a, b)| {
                        sh.merges.as_slice() == pick(a, b, !forward).as_slice()
                    })
                    && map_matches(&sh.notes, &s.notes, forward)
                    && map_matches(&sh.threads, &s.threads, forward)
                    && map_matches(&sh.rich, &s.rich, forward)
                    && s.widths
                        .iter()
                        .all(|(c, a, b)| sh.cols.size(*c) == *pick(a, b, !forward))
            })
    }
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        self.matches(wb, true).then(|| self.clone())
    }
    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }
    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }
    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        for c in &self.cells {
            let sh = wb.sheet_mut(c.sheet);
            let value = pick(&c.before, &c.after, forward);
            if ShiftValue::read(sh, c.row, c.col) != *value {
                sh.set(c.row, c.col, value.to_cell());
            }
            c.apply_style(wb, forward);
        }
        self.apply_metadata(wb, forward, |_, _, _| true);
        true
    }
    pub fn apply_metadata(
        &self,
        wb: &mut Workbook,
        forward: bool,
        accepts: impl Fn(usize, u32, u32) -> bool,
    ) {
        for s in &self.sheets {
            let sh = wb.sheet_mut(s.sheet);
            if let Some((a, b)) = &s.rules {
                sh.cf.clone_from(pick(a, b, forward));
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
            }
            if let Some((a, b)) = &s.merges {
                sh.merges = pick(a, b, forward).clone().into();
                sh.merges_dirty = true;
            }
            if !s.notes.is_empty() {
                apply_map(&mut sh.notes, &s.notes, forward);
                sh.notes_dirty = true;
            }
            if !s.threads.is_empty() {
                apply_map(&mut sh.threads, &s.threads, forward);
                sh.threads_dirty = true;
            }
            for p in s.rich.iter().filter(|p| accepts(s.sheet, p.row, p.col)) {
                apply_map(&mut sh.rich, std::slice::from_ref(p), forward);
                sh.rich_dirty = true;
            }
            if !s.widths.is_empty() {
                sh.cols
                    .set_many(s.widths.iter().map(|(c, a, b)| (*c, *pick(a, b, forward))));
                sh.layout_dirty = true;
            }
        }
        self.references.apply(wb, forward);
        wb.dirty = true;
    }
    pub fn is_empty(&self) -> bool {
        self.references.is_empty()
            && self.cells.is_empty()
            && self.sheets.iter().all(|s| {
                s.rules.is_none()
                    && s.merges.is_none()
                    && s.notes.is_empty()
                    && s.threads.is_empty()
                    && s.rich.is_empty()
                    && s.widths.is_empty()
            })
    }
    pub fn label(&self) -> &'static str {
        if self.rich_edit {
            "编辑富文本"
        } else if self.cut {
            "剪切粘贴"
        } else {
            "粘贴"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conditional_paste_wire_binds_runs_to_their_cell_input_and_validates_styles() {
        let mut before = Workbook::new_blank();
        before.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: crate::Value::Text("金额".into()),
                formula: None,
            },
        );
        let mut after = before.clone();
        let mut run = RichRun::plain("金额");
        run.italic = true;
        after.sheet_mut(0).rich.insert((0, 0), vec![run]);
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, true).unwrap();
        assert!(patch.matches(&before, true));
        let mut wrong = patch.clone();
        wrong.sheets[0].rich[0].after.as_mut().unwrap()[0].text = "另一格".into();
        assert!(!wrong.wire_valid());
        let mut wrong = patch.clone();
        wrong.sheets[0].rich[0].row = 1;
        assert!(!wrong.wire_valid());
        let mut wrong = patch.clone();
        wrong.cells[0].after_style = Some(CellStyle {
            size: f32::INFINITY,
            ..Default::default()
        });
        assert!(!wrong.wire_valid());
        let mut wrong = patch;
        wrong.cells[0].before.formula = Some("1+2".into());
        assert!(!wrong.wire_valid());
    }
}
