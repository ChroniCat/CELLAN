use sheetcore::model::Sheet;
use std::{cmp::Reverse, collections::HashMap};

// Keep the work on the typing frame independent of the workbook's used range.
const ROW_RADIUS: u32 = 2048;
pub(super) const MAX_QUERY_BYTES: usize = 384;
const MAX_CHOICES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    Exact,
    Prefix,
    WordStart,
    Substring,
}

fn match_kind(text: &str, query: &str, allow_substring: bool) -> Option<Match> {
    if text == query {
        return Some(Match::Exact);
    }
    if text.starts_with(query) {
        return Some(Match::Prefix);
    }
    let mut result = None;
    for (index, _) in text.match_indices(query) {
        if text[..index]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_alphanumeric())
        {
            return Some(Match::WordStart);
        }
        if allow_substring {
            result = Some(Match::Substring);
        }
    }
    result
}

struct Candidate<'a> {
    kind: Match,
    count: u32,
    distance: u32,
    original: &'a str,
}

fn eligible(text: &str) -> bool {
    text.len() <= MAX_QUERY_BYTES
        && !text.trim().is_empty()
        && !text.trim_start().starts_with(['=', '\''])
        && !text.chars().any(char::is_control)
}

fn hidden_row(sheet: &Sheet, row: u32) -> bool {
    sheet.hidden_rows.contains(&row)
        || sheet.hidden_rows_user.contains(&row)
        || sheet.rows.size(row) <= 0.0
}

/// Suggest original literal text from the active column, including across blank rows.
/// No text from previous edits or other workbooks is retained.
pub(super) fn suggest(sheet: &Sheet, (row, col): (u32, u32), query: &str) -> Vec<String> {
    if !eligible(query)
        || sheet.hidden_cols.contains(&col)
        || sheet.cols.size(col) <= 0.0
        || hidden_row(sheet, row)
    {
        return Vec::new();
    }
    let folded_query = query.to_lowercase();
    // A single Latin letter in the middle of a word usually adds unrelated hits.
    let allow_substring = query.len() > 1;
    let rect = (
        row.saturating_sub(ROW_RADIUS),
        col,
        row.saturating_add(ROW_RADIUS),
        col,
    );
    let mut matches = HashMap::new();
    for (at, cell) in sheet.iter_rect_views(rect) {
        let Some(text) = cell.as_str() else { continue };
        if at.row == row
            || hidden_row(sheet, at.row)
            || cell.has_formula()
            || sheet.spilled.contains(&at)
            || !eligible(text)
        {
            continue;
        }
        let folded = text.to_lowercase();
        let Some(kind) = match_kind(&folded, &folded_query, allow_substring) else {
            continue;
        };
        let distance = at.row.abs_diff(row);
        let candidate = matches.entry(folded).or_insert(Candidate {
            kind,
            count: 0,
            distance,
            original: text,
        });
        candidate.count += 1;
        if distance < candidate.distance {
            candidate.original = text;
            candidate.distance = distance;
        }
    }
    let mut ranked: Vec<_> = matches.into_values().collect();
    ranked.sort_unstable_by_key(|c| (c.kind, Reverse(c.count), c.distance, c.original));
    // The exact spelling alone adds no completion. Alongside longer alternatives,
    // retaining it keeps an already complete input from being replaced by accident.
    if ranked.len() == 1 && ranked[0].original == query {
        return Vec::new();
    }
    ranked
        .into_iter()
        .take(MAX_CHOICES)
        .map(|c| c.original.to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, CellRef, Value};

    fn put(sheet: &mut Sheet, row: u32, col: u32, text: &str) {
        sheet.set(
            row,
            col,
            Cell {
                value: Value::Text(text.into()),
                formula: None,
            },
        );
    }

    #[test]
    fn predictive_input_ranks_visible_column_literals_across_gaps() {
        let mut sheet = Sheet::new("Ports");
        for (row, port) in [
            (1, "Conakry-Guinea"),
            (2, "Conakry"),
            (3, "CONAKRY"),
            (4, "Cotonou"),
            (11, "Conakry"),
            (28, "Port Caldera"),
            (29, "Accra"),
            (30, "Cartagena"),
        ] {
            put(&mut sheet, row, 0, port);
        }
        put(&mut sheet, 29, 1, "Cairo");
        put(&mut sheet, 27, 0, "Casablanca");
        sheet.hidden_rows_user.insert(27);
        put(&mut sheet, 26, 0, "Cebu");
        sheet.hidden_rows.insert(26);
        sheet.set(
            25,
            0,
            Cell {
                value: Value::Text("Colombo".into()),
                formula: Some("A1".into()),
            },
        );
        put(&mut sheet, 24, 0, "Chiba");
        sheet.spilled.insert(CellRef::new(24, 0));
        put(&mut sheet, 23, 0, " =CONCAT(A1)");
        put(&mut sheet, 22, 0, "C\nembedded newline");
        put(&mut sheet, 21, 0, "Callao");
        sheet.rows.set(21, 0.0);

        assert_eq!(
            suggest(&sheet, (30, 0), "c"),
            ["Conakry", "Cotonou", "Conakry-Guinea", "Port Caldera"]
        );
        assert_eq!(
            suggest(&sheet, (30, 0), "Conakry"),
            ["Conakry", "Conakry-Guinea"]
        );
        assert_eq!(suggest(&sheet, (30, 0), "cr"), ["Accra"]);
        assert!(suggest(&sheet, (30, 0), "=C").is_empty());
        assert!(suggest(&sheet, (30, 0), "Cotonou").is_empty());
        assert!(suggest(&sheet, (21, 0), "c").is_empty());
        sheet.cols.set(0, 0.0);
        assert!(suggest(&sheet, (30, 0), "c").is_empty());
        sheet.cols.set(0, 80.0);
        assert!(!suggest(&sheet, (30, 0), "c").is_empty());
        sheet.hidden_cols.insert(0);
        assert!(suggest(&sheet, (30, 0), "c").is_empty());
    }

    #[test]
    fn predictive_input_bounds_sparse_lookup_and_unicode_matches() {
        let mut sheet = Sheet::new("地区");
        let row = 1_000_000;
        put(&mut sheet, 0, 7, "宁波港");
        put(&mut sheet, row - ROW_RADIUS - 1, 7, "港口外");
        put(&mut sheet, row + ROW_RADIUS, 7, "中国香港");
        put(&mut sheet, row + 1, 7, "青岛-港区");
        put(&mut sheet, row + 2, 7, &"港".repeat(MAX_QUERY_BYTES));
        for i in 0..12 {
            put(&mut sheet, row - (12 - i), 7, &format!("海运 {i:02}"));
        }
        assert_eq!(suggest(&sheet, (row, 7), "港"), ["青岛-港区", "中国香港"]);
        for (index, bytes) in [MAX_QUERY_BYTES - 1, MAX_QUERY_BYTES, MAX_QUERY_BYTES + 1]
            .into_iter()
            .enumerate()
        {
            let name = "Z".repeat(bytes);
            put(&mut sheet, row + ROW_RADIUS - 1, index as u32, &name);
            assert_eq!(
                !suggest(&sheet, (row, index as u32), "z").is_empty(),
                bytes <= MAX_QUERY_BYTES
            );
        }
        let choices = suggest(&sheet, (row, 7), "海");
        assert_eq!(choices.len(), MAX_CHOICES);
        assert_eq!(choices.first().unwrap(), "海运 11");
        assert_eq!(choices.last().unwrap(), "海运 04");
    }
}
