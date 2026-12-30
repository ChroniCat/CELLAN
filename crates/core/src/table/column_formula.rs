//! Excel reads current-row references in the long form in both the worksheet and table.
//! Keep the short form for standalone table definitions and name-qualified references
//! whose displayed table name may have been remapped during export.
use super::{row_selectors, structured};

const MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
const SHORT_ROWS: &str = "urn:cellan:structured-row";

fn element(out: &mut String, body: &str) {
    out.push_str("<calculatedColumnFormula>");
    out.push_str(&crate::xml_text::text(body));
    out.push_str("</calculatedColumnFormula>");
}

pub(super) fn write(out: &mut String, formula: &str, names: &crate::FormulaNames, standalone: bool) {
    let body = formula.trim_start_matches('=');
    let stored = crate::add_fn_prefixes_with_names(body, names);
    if body.contains('@')
        && (standalone || structured::template(body).iter().any(|r| {
            r.start < r.open && r.spec.as_ref().is_some_and(|s| s.this_row)
        }))
        && let Some(short) = row_selectors(&stored, false)
        && row_selectors(&short, true).as_deref() == Some(stored.as_str())
    {
        out.push_str(&format!(
            r#"<mc:AlternateContent xmlns:mc="{MC}" xmlns:rsel="{SHORT_ROWS}"><mc:Choice Requires="rsel">"#
        ));
        element(out, &short);
        out.push_str("</mc:Choice><mc:Fallback>");
        element(out, &stored);
        out.push_str("</mc:Fallback></mc:AlternateContent>");
    } else {
        element(out, &stored);
    }
}

fn direct<'a>(node: roxmltree::Node<'a, '_>) -> Option<&'a str> {
    node.children().find(|n| n.has_tag_name("calculatedColumnFormula"))?.text()
}

pub(super) fn read<'a>(column: roxmltree::Node<'a, '_>) -> Option<&'a str> {
    if let Some(formula) = direct(column) {
        return Some(formula);
    }
    for alt in column.children().filter(|n| n.has_tag_name((MC, "AlternateContent"))) {
        let Some(stored) = alt.children().find(|n| n.has_tag_name((MC, "Fallback"))).and_then(direct)
        else { continue };
        // If another editor changed just the fallback, never replay a stale expression.
        for choice in alt.children().filter(|n| n.has_tag_name((MC, "Choice"))) {
            if let Some(prefix) = choice.attribute("Requires")
                && choice.lookup_namespace_uri(Some(prefix)) == Some(SHORT_ROWS)
                && let Some(short) = direct(choice)
                && row_selectors(short, true).as_deref() == Some(stored)
            {
                return Some(short);
            }
        }
        return Some(stored);
    }
    None
}
