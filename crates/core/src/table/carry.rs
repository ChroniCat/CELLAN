//! Settings of a table that a regenerated `tableN.xml` keeps.
//!
//! The model holds what CELLAN edits. Excel stores more in the part: sort state, banding switches,
//! per-area formats, alternative text. The part is written again after any table edit, so whatever
//! the model does not hold is copied from the part being replaced.
use super::{Table, a1, parse_a1, parse_table_xml};
use crate::model::{Sheet, Value};
use roxmltree::{Document, Node};
use std::ops::Range;
use std::path::Path;

const MARKUP_COMPATIBILITY: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
const TABLE_ATTRS: [&str; 11] = [
    "comment",
    "published",
    "headerRowDxfId",
    "dataDxfId",
    "totalsRowDxfId",
    "headerRowBorderDxfId",
    "tableBorderDxfId",
    "totalsRowBorderDxfId",
    "headerRowCellStyle",
    "dataCellStyle",
    "totalsRowCellStyle",
];
const COLUMN_ATTRS: [&str; 6] = [
    "headerRowDxfId",
    "dataDxfId",
    "totalsRowDxfId",
    "headerRowCellStyle",
    "dataCellStyle",
    "totalsRowCellStyle",
];
const STYLE_FLAGS: [(&str, &str); 4] = [
    ("showFirstColumn", "0"),
    ("showLastColumn", "0"),
    ("showRowStripes", "1"),
    ("showColumnStripes", "0"),
];

/// A table as the file held it before this save.
pub(super) struct OldTable {
    table: Table,
    xml: String,
}

pub(super) fn read_old(path: &Path, parts: &[String]) -> Vec<OldTable> {
    parts
        .iter()
        .filter_map(|part| {
            let bytes = crate::patch::stage_read_part(path, part)?;
            let xml = crate::xlsx::patch_xml_text(&bytes, part).ok()?.into_owned();
            Some(OldTable { table: parse_table_xml(&xml)?, xml })
        })
        .collect()
}

/// Pairs each table with its old definition: by name, then a renamed table by its unchanged
/// position and columns. A table that merely took over an old part inherits nothing.
pub(super) fn pair<'a>(tables: &[Table], old: &'a [OldTable]) -> Vec<Option<&'a OldTable>> {
    let same_name = |o: &OldTable, t: &Table| o.table.name.to_lowercase() == t.name.to_lowercase();
    tables
        .iter()
        .map(|t| {
            old.iter().find(|o| same_name(o, t)).or_else(|| {
                old.iter().find(|o| {
                    o.table.range == t.range
                        && o.table.columns == t.columns
                        && !tables.iter().any(|other| same_name(o, other))
                })
            })
        })
        .collect()
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|n| n.is_element() && n.tag_name().name() == name)
}

/// The attribute exactly as written, with its name and quotes and a leading space.
fn raw_attr(xml: &str, node: Node<'_, '_>, name: &str) -> Option<String> {
    let attr = node.attributes().find(|a| a.namespace().is_none() && a.name() == name)?;
    Some(format!(" {}", &xml[attr.range()]))
}

/// Moves a range that lay in the old table's data rows to the same place in the new table.
fn moved_ref(raw: &str, old: &Table, new: &Table) -> Option<String> {
    let data_end = |t: &Table| t.range.2.checked_sub(u32::from(t.totals_row));
    let (r1, c1, r2, c2) = parse_a1(raw)?;
    let shift = |v: u32, from: u32, to: u32| u32::try_from(i64::from(v) + i64::from(to) - i64::from(from)).ok();
    let last = if r2 == data_end(old)? { data_end(new)? } else { shift(r2, old.range.0, new.range.0)? };
    let first = shift(r1, old.range.0, new.range.0)?;
    (first <= last).then_some(())?;
    Some(a1((first, shift(c1, old.range.1, new.range.1)?, last, shift(c2, old.range.1, new.range.1)?)))
}

/// The same columns in another order: a condition follows its column by id.
fn reordered_ref(text: &str, old: &Table, new: &Table) -> Option<String> {
    let (r1, c1, r2, c2) = parse_a1(text)?;
    let moved = moved_ref(text, old, new)?;
    if (c1, c2) == (old.range.1, old.range.3) {
        return Some(moved);
    }
    (c1 == c2).then_some(())?;
    let id = *old.stable_column_ids().get(c1.checked_sub(old.range.1)? as usize)?;
    let at = new.stable_column_ids().iter().position(|v| *v == id)? as u32;
    let (r1, _, r2, _) = parse_a1(&moved).filter(|_| r1 <= r2)?;
    Some(a1((r1, new.range.1 + at, r2, new.range.1 + at)))
}

/// `None` when columns were added or removed: a sort condition could then point at another column.
fn sort_state(old_xml: &str, node: Node<'_, '_>, old: &Table, new: &Table) -> Option<String> {
    let mut out = old_xml[node.range()].to_string();
    let (before, after) = (old.stable_column_ids(), new.stable_column_ids());
    let same = before == after;
    if same && old.range == new.range && old.totals_row == new.totals_row {
        return Some(out);
    }
    if !same {
        let sorted = |ids: &[u32]| {
            let mut ids = ids.to_vec();
            ids.sort_unstable();
            ids
        };
        (sorted(&before) == sorted(&after)).then_some(())?;
    }
    let base = node.range().start;
    let mut refs: Vec<(Range<usize>, String)> = Vec::new();
    for n in node.descendants().filter(|n| n.is_element()) {
        if let Some(attr) = n.attribute_node("ref") {
            refs.push((attr.range_value(), if same {
                moved_ref(attr.value(), old, new)?
            } else {
                reordered_ref(attr.value(), old, new)?
            }));
        }
    }
    refs.sort_unstable_by_key(|(range, _)| range.start);
    for (range, value) in refs.into_iter().rev() {
        out.replace_range(range.start - base..range.end - base, &value);
    }
    Some(out)
}

/// What the totals row shows below one column.
enum TotalsCell {
    Unknown,
    Label(String),
    Formula(String),
    Other,
}

fn totals_cell(sheet: Option<&Sheet>, table: &Table, column: usize) -> TotalsCell {
    let Some(sheet) = sheet else { return TotalsCell::Unknown };
    let (row, col) = (table.range.2, table.range.1 + column as u32);
    if let Some(formula) = sheet.formula_of(row, col) {
        return TotalsCell::Formula(formula.trim_start_matches('=').to_string());
    }
    match sheet.value(row, col) {
        Value::Text(text) if !text.is_empty() => TotalsCell::Label(text.to_string()),
        _ => TotalsCell::Other,
    }
}

/// Completes the generated `xml` of `table`. Returns it unchanged if the result would not parse.
pub(super) fn complete(
    xml: String,
    table: &Table,
    old: Option<&OldTable>,
    sheet: Option<&Sheet>,
    names: &crate::FormulaNames,
) -> String {
    match completed(&xml, table, old, sheet, names) {
        Some(out) if Document::parse(&out).is_ok() => out,
        _ => xml,
    }
}

fn completed(
    xml: &str,
    table: &Table,
    old: Option<&OldTable>,
    sheet: Option<&Sheet>,
    names: &crate::FormulaNames,
) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    let root = doc.root_element();
    let old_doc = match old {
        Some(o) => Some(Document::parse(&o.xml).ok()?),
        None => None,
    };
    let old = old.zip(old_doc.as_ref().map(|d| d.root_element()));
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let columns = child(root, "tableColumns")?;

    if let Some((old, old_root)) = old {
        let mut attrs = String::new();
        for ns in old_root.namespaces() {
            if let Some(prefix) = ns.name().filter(|p| *p != "xml") {
                attrs.push_str(&format!(" xmlns:{prefix}=\"{}\"", crate::xml_text::attr(ns.uri())));
            }
        }
        if let Some(a) = old_root.attribute_node((MARKUP_COMPATIBILITY, "Ignorable")) {
            attrs.push_str(&format!(" {}", &old.xml[a.range()]));
        }
        attrs.extend(TABLE_ATTRS.iter().filter_map(|name| raw_attr(&old.xml, old_root, name)));
        let at = root.range().start + "<table".len();
        edits.push((at..at, attrs));
        if !table.totals_row
            && let Some(a) = root.attribute_node("totalsRowShown")
        {
            // Omitted means "was shown before", which lets Excel bring the old totals back.
            let kept = raw_attr(&old.xml, old_root, "totalsRowShown").unwrap_or_default();
            edits.push((a.range(), kept.trim_start().to_string()));
        }
        if let Some(state) = child(old_root, "sortState")
            .and_then(|n| sort_state(&old.xml, n, &old.table, table))
        {
            let at = columns.range().start;
            edits.push((at..at, state));
        }
        let style = child(root, "tableStyleInfo")?;
        let same_style = old.table.style_name == table.style_name;
        match child(old_root, "tableStyleInfo") {
            Some(info) => {
                let name = if same_style {
                    raw_attr(&old.xml, info, "name").unwrap_or_default()
                } else {
                    raw_attr(xml, style, "name")?
                };
                let flags: String = STYLE_FLAGS
                    .iter()
                    .map(|(flag, default)| {
                        raw_attr(&old.xml, info, flag).unwrap_or_else(|| format!(" {flag}=\"{default}\""))
                    })
                    .collect();
                edits.push((style.range(), format!("<tableStyleInfo{name}{flags}/>")));
            }
            None if same_style => edits.push((style.range(), String::new())),
            None => {}
        }
        if let Some(ext) = child(old_root, "extLst") {
            let at = style.range().end;
            edits.push((at..at, old.xml[ext.range()].to_string()));
        }
    }

    let saved_display = root.attribute("displayName").unwrap_or_default();
    let same_names = old.is_some_and(|(o, _)| {
        o.table.name == table.name
            && o.table.display == saved_display
            && o.table.columns == table.columns
    });
    for (i, column) in columns.children().filter(|n| n.is_element()).enumerate() {
        let old_column = old.and_then(|(old, old_root)| {
            let id = column.attribute("id")?;
            let found = child(old_root, "tableColumns")?
                .children()
                .find(|n| n.is_element() && n.attribute("id") == Some(id))?;
            Some((old, found))
        });
        let mut attrs = String::new();
        let mut body = String::new();
        if let Some((old, found)) = old_column {
            attrs.extend(COLUMN_ATTRS.iter().filter_map(|name| raw_attr(&old.xml, found, name)));
        }
        let function = column.attribute("totalsRowFunction");
        let old_formula = old_column
            .filter(|_| same_names)
            .and_then(|(old, found)| child(found, "totalsRowFormula").map(|n| &old.xml[n.range()]));
        if table.totals_row {
            let cell = totals_cell(sheet, table, i);
            if function == Some("custom") {
                match (cell, old_formula) {
                    (TotalsCell::Formula(formula), _) => {
                        let formula = crate::add_fn_prefixes_with_names(&formula, names);
                        body = format!("<totalsRowFormula>{}</totalsRowFormula>", crate::xml_text::text(&formula));
                    }
                    (_, Some(raw)) => body = raw.to_string(),
                    _ => {}
                }
            } else if function.is_none() {
                let label = match cell {
                    TotalsCell::Label(text) => format!(" totalsRowLabel=\"{}\"", crate::xml_text::xstring_attr(&text)),
                    TotalsCell::Unknown => match old_column.and_then(|(old, found)| raw_attr(&old.xml, found, "totalsRowLabel")) {
                        Some(raw) => raw,
                        None => column.attribute_node("totalsRowLabel").map(|a| format!(" {}", &xml[a.range()])).unwrap_or_default(),
                    },
                    TotalsCell::Formula(_) | TotalsCell::Other => String::new(),
                };
                if let Some(a) = column.attribute_node("totalsRowLabel") {
                    edits.push((a.range(), String::new()));
                }
                attrs.push_str(&label);
            }
        } else if let Some((old, found)) = old_column {
            // Hidden totals: Excel remembers them for the next time the row is shown.
            let custom = found.attribute("totalsRowFunction") == Some("custom");
            if !custom || old_formula.is_some() {
                attrs.extend(raw_attr(&old.xml, found, "totalsRowFunction"));
                body.extend(old_formula);
            }
            attrs.extend(raw_attr(&old.xml, found, "totalsRowLabel"));
        }
        let range = column.range();
        let name_end = range.start + "<tableColumn".len();
        edits.push((name_end..name_end, attrs));
        if !body.is_empty() {
            if xml[range.clone()].ends_with("/>") {
                edits.push((range.end - 2..range.end, format!(">{body}</tableColumn>")));
            } else {
                let at = range.end - "</tableColumn>".len();
                edits.push((at..at, body));
            }
        }
    }

    edits.sort_by_key(|(range, _)| range.start);
    let mut out = String::with_capacity(xml.len() + 512);
    let mut pos = 0;
    for (range, text) in edits {
        out.push_str(xml.get(pos..range.start)?);
        out.push_str(&text);
        pos = range.end;
    }
    out.push_str(&xml[pos..]);
    Some(out)
}
