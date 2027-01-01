//! What a formula written by AI names, checked before it becomes a defined
//! name or the value of a rule. Such a formula has no cell to show an error in.
use sheetcore::Workbook;
use sheetcore::formula::{self, Node, RefExpr};
use sheetcore::input_parse::parse_cell_input;
use sheetcore::model::Value;

/// Refuse a formula that cannot be read or names a sheet, table or name that
/// the workbook does not have.
pub(super) fn check(wb: &Workbook, body: &str) -> Result<(), String> {
    let body = body.trim().trim_start_matches('=').trim();
    let expanded = sheetcore::table::expand_structured(wb, 0, body);
    let node = formula::parse(expanded.as_deref().unwrap_or(body))
        .map_err(|_| format!("公式或引用无效：{body}"))?;
    let mut check = Check { wb, binds_names: false };
    check.node(&node)
}

struct Check<'a> {
    wb: &'a Workbook,
    /// LET and LAMBDA bring their own names.
    binds_names: bool,
}

impl Check<'_> {
    fn sheet(&self, name: Option<&str>) -> Result<(), String> {
        match name {
            Some(name) if !self.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(name)) => {
                Err(format!("引用的工作表不存在：{name}"))
            }
            _ => Ok(()),
        }
    }

    fn reference(&self, r: &RefExpr) -> Result<(), String> {
        if r.book.is_some() {
            return Ok(());
        }
        self.sheet(r.sheet.as_deref())?;
        self.sheet(r.sheet2.as_deref())
    }

    fn name(&self, name: &str) -> Result<(), String> {
        let known = self.binds_names
            || self.wb.defined_names().iter().any(|(n, _, _)| n.eq_ignore_ascii_case(name))
            || self.wb.sheets.iter().flat_map(|s| &s.tables).any(|t| {
                t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name)
            });
        if known { Ok(()) } else { Err(format!("引用的名称不存在：{name}")) }
    }

    fn node(&mut self, node: &Node) -> Result<(), String> {
        match node {
            Node::Name(name) => self.name(name),
            Node::ScopedName { book: None, sheet, .. } => self.sheet(sheet.as_deref()),
            Node::Ref(r) | Node::Spill(r) => self.reference(r),
            Node::Range(a, b) => {
                self.reference(a)?;
                self.reference(b)
            }
            Node::Err(_) => Err("公式里包含错误值".into()),
            Node::Func(name, args) => {
                let outer = self.binds_names;
                self.binds_names |= ["LET", "LAMBDA"]
                    .iter()
                    .any(|f| name.as_str().trim_start_matches("_xlfn.").eq_ignore_ascii_case(f));
                let result = args.iter().try_for_each(|arg| self.node(arg));
                self.binds_names = outer;
                result
            }
            Node::Union(items) => items.iter().try_for_each(|item| self.node(item)),
            Node::Unary(_, n) | Node::Implicit(n) | Node::Percent(n) => self.node(n),
            Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
                self.node(a)?;
                self.node(b)
            }
            Node::ScopedName { .. }
            | Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Array(..) => Ok(()),
        }
    }
}

/// A limit or list source of a data validation. `literals` allows plain numbers, dates and
/// times, which the validation engine reads itself.
pub(super) fn validation_operand(wb: &Workbook, raw: &str, literals: bool) -> Result<(), String> {
    let text = raw.trim();
    if literals
        && !text.starts_with('=')
        && matches!(parse_cell_input(text, "", wb.date_system).value, Value::Number(_) | Value::Bool(_))
    {
        return Ok(());
    }
    check(wb, text)
}

/// The value of a "cell is" rule as the rule engine reads it. Plain words and
/// dates are what a person would type into the dialog, not formulas: left as
/// they are, 财务 is an unknown name and 2026-01-05 a subtraction.
pub(super) fn rule_operand(wb: &Workbook, raw: &str, may_be_formula: bool) -> Result<String, String> {
    let text = raw.trim();
    if text.starts_with('=') {
        check(wb, text)?;
        return Ok(text.to_owned());
    }
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        return Ok(text.to_owned());
    }
    match parse_cell_input(text, "", wb.date_system).value {
        Value::Number(n) => return Ok(n.to_string()),
        Value::Bool(b) => return Ok(if b { "TRUE" } else { "FALSE" }.to_owned()),
        _ => {}
    }
    if may_be_formula && check(wb, text).is_ok() {
        return Ok(text.to_owned());
    }
    Ok(format!("\"{}\"", text.replace('"', "\"\"")))
}
