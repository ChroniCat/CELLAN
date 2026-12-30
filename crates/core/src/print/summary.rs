use super::*;
use crate::model::CellRef;
pub(super) const INLINE_LIMIT: usize = 24;

// Mark only keys outside the inline windows. Lazy grids can cover millions
// of empty pages, so count notes by occupied axis pairs instead.
fn overflow_notes(keys: &mut Vec<CellRef>, layout: &Layout) {
    if keys.len() <= INLINE_LIMIT {
        keys.clear();
        return;
    }
    let mut extra = std::collections::HashSet::new();
    let mut inline = std::collections::HashSet::new();
    let mut consider = |key, index| {
        if index >= INLINE_LIMIT {
            extra.insert(key);
        } else {
            inline.insert(key);
        }
    };
    for span in &layout.pages {
        let start = keys.partition_point(|k| k.row < span.rows.0);
        for (index, &key) in keys[start..]
            .iter()
            .take_while(|k| k.row <= span.rows.1)
            .filter(|k| span.cols.0 <= k.col && k.col <= span.cols.1)
            .enumerate()
        {
            consider(key, index);
        }
    }
    for grid in &layout.grids {
        let mut counts = std::collections::HashMap::new();
        let locate = |spans: &[(u32, u32)], value| {
            let i = spans.partition_point(|&(_, end)| end < value);
            spans.get(i).filter(|span| span.0 <= value).map(|_| i)
        };
        for &key in keys.iter() {
            if let (Some(row), Some(col)) = (locate(&grid.rows, key.row), locate(&grid.cols, key.col)) {
                let i = counts.entry((row, col)).or_insert(0);
                consider(key, *i);
                *i += 1;
            }
        }
    }
    keys.retain(|k| extra.contains(k) && !inline.contains(k));
}

// Keep the page boundaries and text runs, not the drawing lists. Previews,
// native streaming and PDF can then address a single summary page directly.
#[derive(Clone, Debug, Default)]
pub(super) struct Summary {
    count: usize,
    pages: Vec<Vec<Line>>,
}

#[derive(Clone, Debug)]
enum Line {
    Heading(f32, CellRef, String),
    Body(f32, String),
    Rule(f32),
}

impl Summary {
    pub(super) fn plan(sheet: &Sheet, layout: &Layout) -> Self {
        let setup = layout.setup();
        let (pw, ph) = layout.page_size;
        if !matches!(setup.print_comments, 1 | 2) || (sheet.notes.is_empty() && sheet.threads.is_empty()) {
            return Self::default();
        }
        let areas = setup.print_areas();
        let mut keys: Vec<_> = sheet
            .notes
            .keys()
            .chain(sheet.threads.keys())
            .copied()
            .filter(|k| {
                (areas.is_empty()
                    || areas.iter().any(|&(r, c, rr, cc)| {
                        r <= k.row && k.row <= rr && c <= k.col && k.col <= cc
                    }))
                    && !sheet.hidden_rows.contains(&k.row)
                    && !sheet.hidden_rows_user.contains(&k.row)
                    && !sheet.hidden_cols.contains(&k.col)
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();
        if setup.print_comments == 2 {
            overflow_notes(&mut keys, layout);
        }
        let (ml, mr, mt, mb) = margins_pt(setup);
        let width = (pw - ml - mr).max(80.) - 16.;
        let start_y = ph - mt - 40.;
        let mut y = start_y;
        let mut plan = Self {
            count: keys.len(),
            pages: Vec::new(),
        };
        let mut page = Vec::new();
        for (idx, k) in keys.into_iter().enumerate() {
            let cell = crate::model::cell_name(k.row, k.col);
            let (head, lines) = if let Some(tc) = sheet.threads.get(&k) {
                let status = if tc.resolved {
                    "已解决"
                } else {
                    "未解决"
                };
                let mut lines = Vec::new();
                for e in &tc.entries {
                    let full = if e.timestamp.is_empty() {
                        format!("{}: {}", e.author, e.text)
                    } else {
                        format!("{} ({}): {}", e.author, e.timestamp, e.text)
                    };
                    lines.extend(display::wrap_lines(&full, width, 9.5));
                }
                (
                    format!(
                        "{}. 单元格 {cell} [线程·{status} · {} 条]",
                        idx + 1,
                        tc.entries.len()
                    ),
                    lines,
                )
            } else if let Some(note) = sheet.notes.get(&k) {
                let author = if note.author.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", note.author)
                };
                (
                    format!("{}. 单元格 {cell}{author}", idx + 1),
                    display::wrap_lines(&note.text, width, 9.5),
                )
            } else {
                continue;
            };
            let block_h = 15. + lines.len().max(1) as f32 * 13. + 12.;
            if y - block_h < mb && !page.is_empty() {
                plan.pages.push(std::mem::take(&mut page));
                y = start_y;
            }
            page.push(Line::Heading(y, k, head));
            y -= 14.;
            for line in lines {
                if y < mb + 14. {
                    plan.pages.push(std::mem::take(&mut page));
                    y = start_y;
                }
                page.push(Line::Body(y, line));
                y -= 13.;
            }
            page.push(Line::Rule(y + 3.));
            y -= 8.;
        }
        if !page.is_empty() {
            plan.pages.push(page);
        }
        plan
    }

    pub(super) fn len(&self) -> usize {
        self.pages.len()
    }

    pub(super) fn render(&self, wb: &Workbook, si: usize, layout: &Layout, index: usize) -> Out {
        let mut out = Out::default();
        let (pw, ph) = layout.page_size;
        let (ml, mr, mt, _) = margins_pt(layout.setup());
        let top = ph - mt - 18.;
        let name = &wb.sheet(si).name;
        out.texts.push(TextOp::simple(
            ml,
            top,
            12.,
            format!("{name} — 批注汇总（共 {} 条）", self.count),
            [30, 41, 59],
            true,
            false,
            0.,
        ));
        out.lines
            .push((ml, top - 5., pw - mr, top - 5., 0.8, [180, 190, 204]));
        for line in &self.pages[index] {
            match line {
                Line::Heading(y, k, head) => {
                    let mut label = head.clone();
                    let value = wb.display_cell(si, k.row, k.col);
                    if !value.is_empty() {
                        label.push_str("  ·  格值: ");
                        label.extend(value.chars().take(28));
                    }
                    out.texts.push(TextOp::simple(
                        ml,
                        *y,
                        10.,
                        label,
                        [24, 34, 52],
                        true,
                        false,
                        0.,
                    ));
                }
                Line::Body(y, text) => out.texts.push(TextOp::simple(
                    ml + 12.,
                    *y,
                    9.5,
                    text.clone(),
                    [60, 70, 85],
                    false,
                    false,
                    0.,
                )),
                Line::Rule(y) => out.lines.push((ml, *y, pw - mr, *y, 0.35, [226, 232, 240])),
            }
        }
        emit_watermarks(layout.setup(), pw, ph, &mut out);
        out
    }
}
