//! Tables inside table cells of an HTML file saved as `.xls`.
//!
//! Excel gives every nested cell its own place in the grid: the outer row and column grow to the
//! size of the inner table, and their other cells are merged over that space. `1001` and `5000`
//! in an inner table thus stay two amounts. The nested markup is rewritten as one flat table
//! before the ordinary importer reads it.

use super::{
    Hidden, html_col_width, MAX_HTML_ROWSPAN, extract_html_cell_inner, find_ascii_ci, find_html_tag_close, html_attr_value,
    is_close_tag, is_open_tag,
};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

/// Deeper tables stay text of their cell.
const MAX_DEPTH: usize = 24;
/// Set on cells whose own table has a border.
pub(super) const BORDER_MARK: &str = "x-cellan-border";

#[derive(Default)]
struct Table {
    tag: Range<usize>,
    rows: Vec<Row>,
    /// Width of every column that has one.
    widths: BTreeMap<usize, f32>,
    nested: bool,
}

#[derive(Default)]
struct Row {
    tag: Range<usize>,
    cells: Vec<Cell>,
}

struct Cell {
    tag: Range<usize>,
    parts: Vec<Part>,
}

enum Part {
    Markup(Range<usize>),
    Table(Table),
}

/// `html` with every table that contains tables rewritten, unless there is none.
pub(super) fn flatten<'a>(html: &'a str, hidden: &Hidden<'_>) -> Cow<'a, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(tag) = next_tag(html, at) {
        at = tag.end;
        if !is_open_tag(&html.as_bytes()[tag.clone()], b"table") {
            continue;
        }
        let (table, end) = parse(html, tag.clone(), 0);
        at = end;
        if table.nested {
            let grid = layout(html, &table, hidden);
            // A page larger than a worksheet keeps its inner tables as text.
            if grid.rows <= crate::sync::MAX_ROWS as usize && grid.cols <= crate::sync::MAX_COLS as usize {
                out.push_str(&html[copied..tag.start]);
                write(html, grid, &mut out);
                copied = end;
            }
        }
    }
    if copied == 0 {
        return Cow::Borrowed(html);
    }
    out.push_str(&html[copied..]);
    Cow::Owned(out)
}

/// The next tag from `at` on, outside comments, scripts and styles.
fn next_tag(html: &str, mut at: usize) -> Option<Range<usize>> {
    let bytes = html.as_bytes();
    loop {
        at += bytes[at..].iter().position(|&b| b == b'<')?;
        let rest = &bytes[at..];
        if rest.starts_with(b"<!--") {
            at += 4 + html[at + 4..].find("-->")? + 3;
            continue;
        }
        let skipped: Option<&[u8]> = [(&b"style"[..], &b"</style"[..]), (b"script", b"</script"), (b"xml", b"</xml")]
            .into_iter()
            .find_map(|(name, end)| is_open_tag(rest, name).then_some(end));
        if let Some(end) = skipped {
            at += 1 + find_ascii_ci(&html[at + 1..], end)?;
            at += find_html_tag_close(&html[at..])? + 1;
            continue;
        }
        if !matches!(rest.get(1), Some(b'/' | b'a'..=b'z' | b'A'..=b'Z')) {
            at += 1;
            continue;
        }
        return Some(at..at + find_html_tag_close(&html[at..])? + 1);
    }
}

/// The table opened by `tag`, and where it ends.
fn parse(html: &str, tag: Range<usize>, depth: usize) -> (Table, usize) {
    fn close(row: &mut Row, open: &mut bool, from: usize, to: usize) {
        if std::mem::take(open)
            && let Some(cell) = row.cells.last_mut()
        {
            cell.parts.push(Part::Markup(from..to));
        }
    }
    let bytes = html.as_bytes();
    let mut table = Table { tag: tag.clone(), ..Default::default() };
    let mut row = Row::default();
    let mut in_cell = false;
    let mut from = tag.end;
    let mut at = tag.end;
    let mut end = html.len();
    let mut columns = 0usize;
    // Tables beyond the depth limit, skipped as text.
    let mut skipped = 0usize;
    while let Some(tag) = next_tag(html, at) {
        at = tag.end;
        let text = &bytes[tag.clone()];
        if is_open_tag(text, b"table") {
            if depth >= MAX_DEPTH {
                skipped += 1;
                continue;
            }
            if in_cell {
                if let Some(cell) = row.cells.last_mut() {
                    cell.parts.push(Part::Markup(from..tag.start));
                }
            } else {
                // A table between two rows takes a row of its own.
                if !row.cells.is_empty() {
                    table.rows.push(std::mem::take(&mut row));
                }
                row.cells.push(Cell { tag: 0..0, parts: Vec::new() });
                in_cell = true;
            }
            let (inner, after) = parse(html, tag, depth + 1);
            if let Some(cell) = row.cells.last_mut() {
                cell.parts.push(Part::Table(inner));
            }
            table.nested = true;
            at = after;
            from = after;
        } else if is_close_tag(text, b"table") {
            if skipped > 0 {
                skipped -= 1;
                continue;
            }
            close(&mut row, &mut in_cell, from, tag.start);
            end = tag.end;
            from = end;
            break;
        } else if skipped > 0 {
            continue;
        } else if is_open_tag(text, b"col") {
            let (span, width) = html_col_width(&html[tag]);
            if let Some(width) = width {
                table.widths.extend((columns..columns + span as usize).map(|c| (c, width)));
            }
            columns = (columns + span as usize).min(crate::sync::MAX_COLS as usize);
        } else if is_open_tag(text, b"tr") || is_close_tag(text, b"tr") {
            close(&mut row, &mut in_cell, from, tag.start);
            if !row.cells.is_empty() {
                table.rows.push(std::mem::take(&mut row));
            }
            row.tag = if text[1] == b'/' { 0..0 } else { tag };
        } else if is_open_tag(text, b"td") || is_open_tag(text, b"th") {
            close(&mut row, &mut in_cell, from, tag.start);
            from = tag.end;
            row.cells.push(Cell { tag, parts: Vec::new() });
            in_cell = true;
        } else if is_close_tag(text, b"td") || is_close_tag(text, b"th") {
            close(&mut row, &mut in_cell, from, tag.start);
        }
    }
    close(&mut row, &mut in_cell, from, end);
    if !row.cells.is_empty() {
        table.rows.push(row);
    }
    (table, end)
}

/// A cell of the flat table.
struct Placed {
    row: usize,
    col: usize,
    rows: usize,
    cols: usize,
    tag: Range<usize>,
    row_tag: Range<usize>,
    markup: Range<usize>,
    border: bool,
    hidden_row: bool,
}

struct Grid {
    rows: usize,
    cols: usize,
    widths: BTreeMap<usize, f32>,
    cells: Vec<Placed>,
}

fn has_border(tag: &str) -> bool {
    html_attr_value(tag, b"border").is_some_and(|b| {
        let b = b.trim().to_ascii_lowercase();
        !b.is_empty() && b != "0" && b != "0px" && b != "none"
    })
}

fn layout(html: &str, table: &Table, hidden: &Hidden<'_>) -> Grid {
    struct Block<'a> {
        cell: &'a Cell,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        /// Stacked contents with their heights, when the cell holds a table.
        parts: Vec<(usize, Result<Grid, Range<usize>>)>,
    }
    let max_cols = crate::sync::MAX_COLS as usize;
    let border = has_border(&html[table.tag.clone()]);
    let mut blocks: Vec<Block<'_>> = Vec::new();
    // Rows still covered from above, per column.
    let mut covered: Vec<usize> = Vec::new();
    for (r, row) in table.rows.iter().enumerate() {
        let mut c = 0;
        for cell in &row.cells {
            while covered.get(c).is_some_and(|&until| until > r) {
                c += 1;
            }
            let span = |name: &[u8], max: usize| {
                html_attr_value(&html[cell.tag.clone()], name)
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, max.max(1))
            };
            let rows = span(b"rowspan", (table.rows.len() - r).min(MAX_HTML_ROWSPAN as usize));
            let mut cols = span(b"colspan", max_cols.saturating_sub(c));
            if let Some(free) = (c..c + cols).position(|c| covered.get(c).is_some_and(|&until| until > r)) {
                cols = free.max(1);
            }
            if covered.len() < c + cols {
                covered.resize(c + cols, 0);
            }
            covered[c..c + cols].fill(r + rows);
            let mut parts = Vec::new();
            if cell.parts.iter().any(|part| matches!(part, Part::Table(_))) {
                for part in &cell.parts {
                    match part {
                        Part::Table(inner) => {
                            let grid = layout(html, inner, hidden);
                            if grid.rows > 0 {
                                parts.push((grid.rows, Ok(grid)));
                            }
                        }
                        Part::Markup(span) => {
                            if !extract_html_cell_inner(&html[span.clone()], hidden).text.is_empty() {
                                parts.push((1, Err(span.clone())));
                            }
                        }
                    }
                }
            }
            blocks.push(Block { cell, row: r, col: c, rows, cols, parts });
            c += cols;
        }
    }

    // Each outer row and column is as large as the largest table in it.
    let mut heights = vec![1usize; table.rows.len()];
    let mut widths = vec![1usize; covered.len()];
    let grow = |sizes: &mut [usize], need: usize| {
        let have: usize = sizes.iter().sum();
        if let Some(last) = sizes.last_mut()
            && need > have
        {
            *last += need - have;
        }
    };
    blocks.sort_by_key(|b| (b.rows.max(b.cols), b.row, b.col));
    for block in &blocks {
        let height = block.parts.iter().map(|(rows, _)| rows).sum();
        let width = block
            .parts
            .iter()
            .map(|(_, part)| part.as_ref().map_or(1, |grid| grid.cols))
            .max()
            .unwrap_or(1);
        grow(&mut heights[block.row..block.row + block.rows], height);
        grow(&mut widths[block.col..block.col + block.cols], width);
    }
    let starts = |sizes: &[usize]| {
        let mut at = 0;
        let mut out = vec![0];
        out.extend(sizes.iter().map(|size| {
            at += size;
            at
        }));
        out
    };
    let (tops, lefts) = (starts(&heights), starts(&widths));

    // An outer column shares its width among the columns it has become.
    let mut spread = BTreeMap::new();
    for (&c, &width) in table.widths.iter().filter(|(c, _)| **c < widths.len()) {
        if widths[c] <= crate::sync::MAX_COLS as usize {
            spread.extend((lefts[c]..lefts[c + 1]).map(|at| (at, width / widths[c] as f32)));
        }
    }

    let mut cells = Vec::new();
    for block in blocks {
        let row_tag = table.rows[block.row].tag.clone();
        let hidden_row = row_tag.end > 0 && hidden.tag(&html[row_tag.clone()]);
        let (top, left) = (tops[block.row], lefts[block.col]);
        let cols = lefts[block.col + block.cols] - left;
        let own = |row, rows, markup| Placed {
            row,
            col: left,
            rows,
            cols,
            tag: block.cell.tag.clone(),
            row_tag: row_tag.clone(),
            markup,
            border,
            hidden_row,
        };
        if block.parts.is_empty() {
            let markup = block.cell.parts.iter().find_map(|part| match part {
                Part::Markup(span) => Some(span.clone()),
                Part::Table(_) => None,
            });
            cells.push(own(top, tops[block.row + block.rows] - top, markup.unwrap_or(0..0)));
            continue;
        }
        let mut row = top;
        for (rows, part) in block.parts {
            match part {
                Err(markup) => cells.push(own(row, 1, markup)),
                Ok(grid) => {
                    spread.extend(grid.widths.into_iter().map(|(c, width)| (left + c, width)));
                    cells.extend(grid.cells.into_iter().map(|mut cell| {
                        cell.row += row;
                        cell.col += left;
                        cell.hidden_row |= hidden_row;
                        cell
                    }));
                }
            }
            row += rows;
        }
    }
    Grid { rows: *tops.last().unwrap_or(&0), cols: *lefts.last().unwrap_or(&0), widths: spread, cells }
}

fn write(html: &str, mut grid: Grid, out: &mut String) {
    grid.cells.sort_by_key(|cell| (cell.row, cell.col));
    let mut cells = grid.cells.into_iter().peekable();
    // Columns covered by merged cells above, per column.
    let mut covered = vec![0usize; grid.cols];
    out.push_str("<table>");
    for c in 0..grid.widths.last_key_value().map_or(0, |(&c, _)| c + 1) {
        match grid.widths.get(&c) {
            Some(width) => out.push_str(&format!("<col width=\"{width}\">")),
            None => out.push_str("<col>"),
        }
    }
    for r in 0..grid.rows {
        let mut row = Vec::new();
        while let Some(cell) = cells.next_if(|cell| cell.row == r) {
            row.push(cell);
        }
        // Attributes of `<tr>` apply to a whole row, so all its cells have to share them.
        let shared = row
            .first()
            .filter(|first| row.iter().all(|cell| cell.row_tag == first.row_tag))
            .map(|first| &html[first.row_tag.clone()])
            .filter(|tag| !tag.is_empty());
        if !row.is_empty() && row.iter().all(|cell| cell.hidden_row) {
            out.push_str("<tr style=\"display:none\">");
        } else {
            out.push_str(shared.unwrap_or("<tr>"));
        }
        if row.is_empty() {
            // The importer leaves out rows without cells.
            out.push_str("<td></td>");
        }
        let mut c = 0;
        let fill = |out: &mut String, c: &mut usize, to: usize, covered: &[usize]| {
            while *c < to {
                if covered[*c] <= r {
                    out.push_str("<td></td>");
                }
                *c += 1;
            }
        };
        for cell in row {
            fill(out, &mut c, cell.col, &covered);
            let tag = &html[cell.tag.clone()];
            let name = if is_open_tag(tag.as_bytes(), b"th") { "th" } else { "td" };
            out.push_str(&format!("<{name} rowspan=\"{}\" colspan=\"{}\"", cell.rows, cell.cols));
            if cell.border {
                out.push(' ');
                out.push_str(BORDER_MARK);
            }
            // The first of two equal attributes counts, so the original spans have no effect.
            out.push_str(tag.get(3..).filter(|rest| !rest.is_empty()).unwrap_or(">"));
            out.push_str(&html[cell.markup]);
            out.push_str("</");
            out.push_str(name);
            out.push('>');
            covered[cell.col..cell.col + cell.cols].fill(r + cell.rows);
            c = cell.col + cell.cols;
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
}
