//! Validate a fixed array once at its real anchor, including covered cells.
use super::*;
use sheetcore::dv::{DataValidation, DvIndex, DvKind};

#[derive(Clone, PartialEq)]
pub(crate) struct CseReview {
    generation: u64,
    source_revision: u64,
    rect: grid::CellRect,
    // Inline rules and adjacent repeated values stay compressed. Never store
    // a proposed workbook in a modal dialog.
    rules: std::collections::BTreeMap<usize, DataValidation>,
    ranges: Vec<(u32, u32, u32, usize, Value)>,
}

impl CseReview {
    pub(super) fn current(&self, generation: u64, sheet: Option<&sheetcore::Sheet>) -> bool {
        let Some(sh) = sheet else {
            return false;
        };
        self.generation == generation
            && self.source_revision == sh.cell_revision()
            && self
                .rules
                .iter()
                .all(|(i, rule)| sh.dv.get(*i) == Some(rule))
    }

    fn record(
        &mut self,
        row: u32,
        col: u32,
        id: usize,
        rule: &DataValidation,
        value: Value,
    ) -> bool {
        self.rules.entry(id).or_insert_with(|| rule.clone());
        if let Some((r, _, end, key, last)) = self.ranges.last_mut()
            && *r == row
            && end.checked_add(1) == Some(col)
            && *key == id
            && *last == value
        {
            *end = col;
            return true;
        }
        if self.ranges.len() >= sheetcore::undo::MAX_DENSE_RECT_KEYS {
            return false;
        }
        self.ranges.push((row, col, col, id, value));
        true
    }
}

pub(super) struct CseValidation {
    pub(super) warning: Option<(DvAlert, Box<CseReview>)>,
    pub(super) note: Option<String>,
}

impl CseValidation {
    pub(super) fn inspect(
        wb: &Workbook,
        generation: u64,
        active: (u32, u32),
        rect: grid::CellRect,
        registration: &sheetcore::undo::ArrayEdit,
        plan_input: impl FnOnce() -> (Cell, PlannedInputStyle, Option<String>),
        validate: impl Fn(
            &Workbook,
            &DataValidation,
            u32,
            u32,
            Value,
            &mut Option<String>,
        ) -> Result<(), (Option<String>, Option<DvAlert>)>,
    ) -> Result<CseValidation, String> {
        let si = registration.sheet;
        let sh = wb.sheet(si);
        let (top, left, bottom, right) = rect;
        let mut result = CseValidation {
            warning: None,
            note: None,
        };
        let mut raw = Vec::new();
        let mut read_sheet = false;
        for rule in &sh.dv {
            let start = raw.len();
            for &(a, b, z, k) in &rule.ranges {
                let bounds = (top.max(a), left.max(b), bottom.min(z), right.min(k));
                if bounds.0 <= bounds.2 && bounds.1 <= bounds.3 {
                    raw.push(bounds);
                }
            }
            if raw.len() != start {
                read_sheet |= rule.needs_formula_eval(wb.date_system)
                    || (rule.kind == DvKind::List
                        && sheetcore::dv::inline_list_literal(&rule.f1).is_none());
            }
        }
        if raw.is_empty() {
            return Ok(result);
        }

        let incomplete = || {
            crate::i18n::pick(
            "无法完成数组结果验证，已保留草稿。请核实引用或缩小区域。",
            "The array could not be fully validated. The draft was kept. Check references or reduce the range.",
        ).to_owned()
        };
        let (cell, style, external) = plan_input();
        // A new external slot is created only at the real commit. Do not
        // evaluate against a guessed slot or mutate the open link collection.
        if let Some(raw) = &external
            && sheetcore::xlinks::books_in_formula(raw)
                .iter()
                .any(|book| sheetcore::xlinks::resolve_book(wb, book).is_none())
        {
            return Err(incomplete());
        }
        let mut preview = wb.clone();
        let outcome = (|| {
            let format =
                style.map(|(fmt, quote)| (active, preview.styles.intern_with_quote(fmt, quote)));
            preview.apply_cse_entry(registration, rect, cell, format);
            let regions = sheetcore::transfer::disjoint_union_rects(&raw);
            let cells = regions
                .iter()
                .map(|&(a, b, z, k)| (u64::from(z - a) + 1) * (u64::from(k - b) + 1))
                .sum::<u64>();
            let large = cells > 4_096
                || read_sheet
                || preview.sheets.iter().map(|s| s.len() as u64).sum::<u64>() > 4_096;
            let deadline =
                large.then(|| std::time::Instant::now() + std::time::Duration::from_millis(50));
            let proposed = sheetcore::formula::preview_proposed_cse(
                &mut preview,
                si,
                rect,
                read_sheet,
                deadline,
            )
            .ok_or_else(incomplete)?;
            let index = DvIndex::new(&sh.dv);
            let mut warnings = 0_u64;
            let mut visited = 0_u64;
            for (a, b, z, k) in regions {
                for r in a..=z {
                    for c in b..=k {
                        visited += 1;
                        if visited % 128 == 0
                            && deadline.is_some_and(|d| std::time::Instant::now() >= d)
                        {
                            return Err(incomplete());
                        }
                        let idx = index.find_idx(r, c).ok_or_else(incomplete)?;
                        let rule = &sh.dv[idx];
                        let value = proposed.value(r, c).ok_or_else(incomplete)?;
                        let checked = validate(
                            proposed.book(),
                            rule,
                            r,
                            c,
                            value.clone(),
                            &mut result.note,
                        );
                        let Err((stop, warning)) = checked else {
                            continue;
                        };
                        let location = |msg: &str| {
                            format!("{}!{}  {msg}", sh.name, sheetcore::cell_name(r, c))
                        };
                        if let Some(msg) = stop {
                            return Err(location(&msg));
                        }
                        if let Some(mut alert) = warning {
                            warnings += 1;
                            let info = alert.info_only;
                            let (first, review) = result.warning.get_or_insert_with(|| {
                                alert.msg = location(&alert.msg);
                                (
                                    alert,
                                    Box::new(CseReview {
                                        generation,
                                        source_revision: sh.cell_revision(),
                                        rect,
                                        rules: Default::default(),
                                        ranges: Vec::new(),
                                    }),
                                )
                            });
                            first.info_only &= info;
                            if !review.record(r, c, idx, rule, value) {
                                return Err(incomplete());
                            }
                        }
                    }
                }
            }
            if warnings > 1
                && let Some((alert, _)) = &mut result.warning
            {
                if crate::i18n::is_en() {
                    alert.msg.push_str(&format!(" ({warnings} cells)"));
                } else {
                    alert.msg.push_str(&format!("（共 {warnings} 格）"));
                }
            }
            Ok(result)
        })();
        crate::drop_large_workbook_and_collect(preview);
        outcome
    }
}
