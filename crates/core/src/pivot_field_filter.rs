//! Standard caption and aggregate predicates for worksheet PivotTable fields.

use crate::sort_filter::{CmpOp, Criterion, filter_numbers_equal, wildcard_match_ci};

#[path = "pivot_date_filter.rs"]
pub mod date;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PivotPredicate {
    pub rule: Criterion,
    /// OOXML also has negative forms of Between, BeginsWith and EndsWith.
    pub inverted: bool,
}

pub const OPERATORS: &[(CmpOp, bool, &str, &str)] = &[
    (CmpOp::Eq, false, "等于", "Equal"),
    (CmpOp::Ne, false, "不等于", "NotEqual"),
    (CmpOp::Contains, false, "包含", "Contains"),
    (CmpOp::NotContains, false, "不包含", "NotContains"),
    (CmpOp::Begins, false, "开头是", "BeginsWith"),
    (CmpOp::Begins, true, "开头不是", "NotBeginsWith"),
    (CmpOp::Ends, false, "结尾是", "EndsWith"),
    (CmpOp::Ends, true, "结尾不是", "NotEndsWith"),
    (CmpOp::Gt, false, "大于", "GreaterThan"),
    (CmpOp::Ge, false, "大于或等于", "GreaterThanOrEqual"),
    (CmpOp::Lt, false, "小于", "LessThan"),
    (CmpOp::Le, false, "小于或等于", "LessThanOrEqual"),
    (CmpOp::Between, false, "介于", "Between"),
    (CmpOp::Between, true, "不介于", "NotBetween"),
];

pub fn operator_label(op: CmpOp, inverted: bool, en: bool) -> &'static str {
    if !en {
        return OPERATORS
            .iter()
            .find(|e| e.0 == op && e.1 == inverted)
            .map_or("", |e| e.2);
    }
    match (op, inverted) {
        (CmpOp::Eq, false) => "Equals",
        (CmpOp::Ne, false) => "Does Not Equal",
        (CmpOp::Contains, false) => "Contains",
        (CmpOp::NotContains, false) => "Does Not Contain",
        (CmpOp::Begins, false) => "Begins With",
        (CmpOp::Begins, true) => "Does Not Begin With",
        (CmpOp::Ends, false) => "Ends With",
        (CmpOp::Ends, true) => "Does Not End With",
        (CmpOp::Gt, false) => "Greater Than",
        (CmpOp::Ge, false) => "Greater Than Or Equal To",
        (CmpOp::Lt, false) => "Less Than",
        (CmpOp::Le, false) => "Less Than Or Equal To",
        (CmpOp::Between, false) => "Between",
        (CmpOp::Between, true) => "Not Between",
        _ => "",
    }
}

impl PivotPredicate {
    pub fn new(op: CmpOp, value: impl Into<String>) -> Self {
        Self {
            rule: Criterion::new(op, value),
            inverted: false,
        }
    }

    pub fn valid(&self, value_filter: bool) -> bool {
        let valid_operand = |s: &str| {
            if value_filter {
                s.trim().parse::<f64>().is_ok_and(f64::is_finite)
            } else {
                !s.is_empty()
            }
        };
        if (value_filter && self.rule.op.is_text())
            || !valid_operand(&self.rule.val)
            || self.rule.second.is_some()
        {
            return false;
        }
        if self.rule.op != CmpOp::Between {
            return true;
        }
        let Some(end) = self.rule.val2.as_deref().filter(|v| valid_operand(v)) else {
            return false;
        };
        match (
            self.rule.val.trim().parse::<f64>(),
            end.trim().parse::<f64>(),
        ) {
            (Ok(lo), Ok(hi)) => lo <= hi,
            _ => self.rule.val.to_lowercase() <= end.to_lowercase(),
        }
    }

    pub fn matches_caption(&self, text: &str) -> bool {
        // Caption equality preserves identifiers such as "001" versus "1".
        let matched = match self.rule.op {
            CmpOp::Eq => wildcard_match_ci(text, &self.rule.val),
            CmpOp::Ne => !wildcard_match_ci(text, &self.rule.val),
            _ => self.rule.matches(text),
        };
        matched != self.inverted
    }

    pub fn matches_number(&self, value: f64) -> bool {
        if !value.is_finite() {
            return false;
        }
        if let Some(prepared) = self.prepare_number() {
            return prepared.matches(value);
        }
        self.rule.matches(&crate::sort_filter::filter_number_text(self.rule.op, value)) != self.inverted
    }

    pub(crate) fn prepare_number(&self) -> Option<PreparedNumericPredicate> {
        if self.rule.second.is_some() || self.rule.op.is_text() {
            return None;
        }
        if matches!(self.rule.op, CmpOp::Eq | CmpOp::Ne)
            && (self.rule.val.contains('*') || self.rule.val.contains('?'))
        {
            return None;
        }
        let a = crate::sort_filter::filter_operand_number(self.rule.op, &self.rule.val)?;
        let (lo, hi) = if self.rule.op == CmpOp::Between {
            let b = self
                .rule
                .val2
                .as_deref()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(a);
            (a.min(b), a.max(b))
        } else {
            (a, a)
        };
        Some(PreparedNumericPredicate {
            op: self.rule.op,
            a: lo,
            b: hi,
            inverted: self.inverted,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PreparedNumericPredicate {
    op: CmpOp,
    a: f64,
    b: f64,
    inverted: bool,
}

impl PreparedNumericPredicate {
    #[inline]
    pub(crate) fn matches(self, value: f64) -> bool {
        if !value.is_finite() {
            return false;
        }
        let matched = match self.op {
            CmpOp::Eq => filter_numbers_equal(value, self.a),
            CmpOp::Ne => !filter_numbers_equal(value, self.a),
            CmpOp::Gt => value > self.a,
            CmpOp::Ge => value >= self.a,
            CmpOp::Lt => value < self.a,
            CmpOp::Le => value <= self.a,
            CmpOp::Between => value >= self.a && value <= self.b,
            _ => true,
        };
        matched != self.inverted
    }
}

pub(crate) fn read_filter(
    node: roxmltree::Node<'_, '_>,
) -> Option<(Option<usize>, PivotPredicate)> {
    let name = node.attribute("type")?;
    let (value_filter, suffix) = if let Some(s) = name.strip_prefix("caption") {
        (false, s)
    } else {
        (true, name.strip_prefix("value")?)
    };
    let &(op, inverted, _, _) = OPERATORS.iter().find(|entry| entry.3 == suffix)?;
    let mut operands = node
        .descendants()
        .filter(|n| n.has_tag_name("customFilter") || n.has_tag_name("filter"))
        .filter_map(|n| n.attribute("val"));
    let first = if value_filter {
        operands.next()?
    } else {
        node.attribute("stringValue1")?
    };
    let mut rule = Criterion::new(op, first);
    if op == CmpOp::Between {
        rule.val2 = Some(
            if value_filter {
                operands.next()?
            } else {
                node.attribute("stringValue2")?
            }
            .to_owned(),
        );
    }
    let measure = if value_filter {
        Some(node.attribute("iMeasureFld")?.parse().ok()?)
    } else {
        None
    };
    let pred = PivotPredicate { rule, inverted };
    pred.valid(value_filter).then_some((measure, pred))
}

pub(crate) fn write_filter(
    fld: usize,
    id: usize,
    measure: Option<usize>,
    pred: &PivotPredicate,
) -> Option<String> {
    if !pred.valid(measure.is_some()) {
        return None;
    }
    let rule = &pred.rule;
    let (_, _, _, suffix) = OPERATORS
        .iter()
        .find(|entry| entry.0 == rule.op && entry.1 == pred.inverted)?;
    let escape = |s: &str| quick_xml::escape::escape(s).into_owned();
    let a = escape(&rule.val);
    let b = escape(rule.val2.as_deref().unwrap_or(""));
    let (kind, attrs) = if let Some(vi) = measure {
        ("value", format!(r#" iMeasureFld="{vi}""#))
    } else {
        let mut attrs = format!(r#" stringValue1="{a}""#);
        if rule.op == CmpOp::Between {
            attrs.push_str(&format!(r#" stringValue2="{b}""#));
        }
        ("caption", attrs)
    };
    let child = match rule.op {
        CmpOp::Eq => format!(r#"<filters><filter val="{a}"/></filters>"#),
        CmpOp::Between => {
            let (and, lo, hi) = if pred.inverted {
                ("", "lessThan", "greaterThan")
            } else {
                (r#" and="1""#, "greaterThanOrEqual", "lessThanOrEqual")
            };
            format!(
                r#"<customFilters{and}><customFilter operator="{lo}" val="{a}"/><customFilter operator="{hi}" val="{b}"/></customFilters>"#
            )
        }
        op => {
            let (cmp, val) = match op {
                CmpOp::Begins => (
                    if pred.inverted { CmpOp::Ne } else { CmpOp::Eq },
                    format!("{a}*"),
                ),
                CmpOp::Ends => (
                    if pred.inverted { CmpOp::Ne } else { CmpOp::Eq },
                    format!("*{a}"),
                ),
                CmpOp::Contains => (CmpOp::Eq, format!("*{a}*")),
                CmpOp::NotContains => (CmpOp::Ne, format!("*{a}*")),
                _ => (op, a),
            };
            format!(
                r#"<customFilters><customFilter operator="{}" val="{val}"/></customFilters>"#,
                cmp.xml_operator()
            )
        }
    };
    Some(format!(
        r#"<filter evalOrder="-1" fld="{fld}" id="{id}" type="{kind}{suffix}"{attrs}><autoFilter ref="A1"><filterColumn colId="0">{child}</filterColumn></autoFilter></filter>"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_operator_pairs_and_escaped_operands_roundtrip() {
        for &(op, inverse, _, _) in OPERATORS {
            for measure in [None, Some(2)] {
                if measure.is_some() && op.is_text() {
                    continue;
                }
                let first = if measure.is_some() { "2" } else { "A&B<\"" };
                let mut predicate = PivotPredicate::new(op, first);
                predicate.inverted = inverse;
                if op == CmpOp::Between {
                    predicate.rule.val2 =
                        Some(if measure.is_some() { "4" } else { "Z > 'M'" }.into());
                }
                let xml = write_filter(3, 1, measure, &predicate).unwrap();
                let root = roxmltree::Document::parse(&xml).unwrap();
                assert_eq!(read_filter(root.root_element()), Some((measure, predicate)));
            }
        }
        let eq = PivotPredicate::new(CmpOp::Eq, "001");
        assert!(eq.matches_caption("001"));
        assert!(!eq.matches_caption("1"));
        assert!(PivotPredicate::new(CmpOp::Contains, "a?b").matches_caption("X A1b Y"));
    }
}
