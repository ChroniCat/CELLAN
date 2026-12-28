//! Recognize expressions whose value can be called as an Excel LAMBDA.
use super::{formula_call_args, formula_id_char};
use std::ops::Range;

type Arg = (usize, usize);
type Binding = (String, Range<usize>, bool);

pub(super) fn expression_is_callable(
    chars: &[char],
    mask: &[bool],
    arg: Arg,
    params: &[Binding],
) -> bool {
    if arg.0 >= arg.1 || arg.1 > chars.len() || chars.len() != mask.len() || arg.1 - arg.0 > 32_768
    {
        return false;
    }
    Parser {
        chars,
        mask,
        params,
    }
    .callable(arg, 0, &mut Vec::new())
}

struct Parser<'a> {
    chars: &'a [char],
    mask: &'a [bool],
    params: &'a [Binding],
}

impl Parser<'_> {
    fn trim(&self, (mut a, mut b): Arg) -> Arg {
        while a < b && self.chars[a].is_whitespace() {
            a += 1;
        }
        while a < b && self.chars[b - 1].is_whitespace() {
            b -= 1;
        }
        (a, b)
    }

    fn args(&self, open: usize, end: usize) -> Option<Vec<Arg>> {
        if self.chars[open] != '(' || self.chars[end - 1] != ')' || !self.mask[end - 1] {
            return None;
        }
        let args = formula_call_args(&self.chars[..end], &self.mask[..end], open);
        // Reject postfix invocation, operators, or any other tokens after the call.
        (args.last()?.1 == end - 1).then_some(args)
    }

    fn literal(&self, arg: Arg) -> Option<f64> {
        let (a, b) = self.trim(arg);
        if a == b || !self.mask[a..b].iter().all(|v| *v) {
            return None;
        }
        let text = self.chars[a..b].iter().collect::<String>();
        match text.to_ascii_uppercase().as_str() {
            "TRUE" | "TRUE()" => Some(1.0),
            "FALSE" | "FALSE()" => Some(0.0),
            _ => text.parse::<f64>().ok().filter(|n| n.is_finite()),
        }
    }

    fn name(&self, arg: Arg) -> Option<String> {
        let (s, e) = self.trim(arg);
        if s == e
            || self.chars[s].is_ascii_digit()
            || self.chars[s] == '.'
            || !self.mask[s..e].iter().all(|v| *v)
            || !self.chars[s..e].iter().copied().all(formula_id_char)
        {
            return None;
        }
        let text = self.chars[s..e]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase();
        let name = text.strip_prefix("_XLPM.").unwrap_or(&text);
        (!name.is_empty()).then(|| name.to_owned())
    }

    fn binding(&self, name: &str, at: usize, locals: &[(String, bool)]) -> Option<bool> {
        locals
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| *v)
            .or_else(|| {
                self.params
                    .iter()
                    .rev()
                    .find(|(n, scope, _)| scope.contains(&at) && name.eq_ignore_ascii_case(n))
                    .map(|(_, _, v)| *v)
            })
    }

    fn callable(&self, arg: Arg, depth: usize, locals: &mut Vec<(String, bool)>) -> bool {
        if depth >= 64 {
            return false;
        }
        let (a, b) = self.trim(arg);
        if a == b || !self.mask[a] {
            return false;
        }
        let next = depth + 1;
        if self.chars[a] == '(' {
            return self
                .args(a, b)
                .is_some_and(|v| v.len() == 1 && self.callable(v[0], next, locals));
        }
        let mut i = a;
        while i < b && self.mask[i] && formula_id_char(self.chars[i]) {
            i += 1;
        }
        let Some(name) = self.name((a, i)) else {
            return false;
        };
        let bound = self.binding(&name, a, locals);
        let (open, _) = self.trim((i, b));
        if open == b {
            return bound == Some(true);
        }
        let Some(args) = self.args(open, b) else {
            return false;
        };
        // Calling a locally bound function does not establish its return type.
        let local_call = i - a >= 6
            && self.chars[a..a + 6]
                .iter()
                .zip("_xlpm.".chars())
                .all(|(actual, expected)| actual.eq_ignore_ascii_case(&expected));
        if bound == Some(true) || local_call {
            return false;
        }
        let function = name.strip_prefix("_XLFN.").unwrap_or(&name);
        match function {
            "LAMBDA" => {
                let mut optional = false;
                !args.is_empty()
                    && args.len() <= 254
                    && args[..args.len() - 1].iter().all(|p| {
                        self.name(*p).is_some_and(|raw| {
                            let name = if let Some(name) = raw.strip_prefix("_XLOP.") {
                                optional = true;
                                name.strip_prefix("_XLPM.").unwrap_or(name)
                            } else if optional {
                                return false;
                            } else {
                                &raw
                            };
                            !name.is_empty() && !name.contains('.')
                                && name != "R"
                                && name != "C"
                                && !super::looks_like_a1_cell_name(name)
                        })
                    })
                    && {
                        let (s, e) = self.trim(*args.last().unwrap());
                        s < e
                    }
            }
            "LET" if args.len() >= 3 && args.len() % 2 == 1 => {
                let outer = locals.len();
                for pair in args[..args.len() - 1].chunks_exact(2) {
                    let Some(name) = self.name(pair[0]) else {
                        locals.truncate(outer);
                        return false;
                    };
                    let value = self.callable(pair[1], next, locals);
                    locals.push((name, value));
                }
                let result = self.callable(*args.last().unwrap(), next, locals);
                locals.truncate(outer);
                result
            }
            "IF" if (2..=3).contains(&args.len()) => match self.literal(args[0]) {
                Some(0.0) => args.get(2).is_some_and(|p| self.callable(*p, next, locals)),
                Some(_) => self.callable(args[1], next, locals),
                None => {
                    args.len() == 3 && args[1..].iter().all(|p| self.callable(*p, next, locals))
                }
            },
            "IFERROR" | "IFNA" if args.len() == 2 => {
                args.iter().all(|p| self.callable(*p, next, locals))
            }
            "IFS" if args.len() % 2 == 0 => {
                for pair in args.chunks_exact(2) {
                    let test = self.literal(pair[0]);
                    if test == Some(0.0) {
                        continue;
                    }
                    if !self.callable(pair[1], next, locals) {
                        return false;
                    }
                    if test.is_some() {
                        return true;
                    }
                }
                false
            }
            // A trailing default covers cases whose labels we cannot evaluate.
            "SWITCH" if args.len() >= 4 && args.len() % 2 == 0 => args[2..args.len() - 1]
                .iter()
                .step_by(2)
                .chain(args.last())
                .all(|p| self.callable(*p, next, locals)),
            "CHOOSE" if args.len() >= 2 => match self.literal(args[0]) {
                Some(n) if n >= 1.0 && n.trunc() < (args.len() as f64) => {
                    self.callable(args[n as usize], next, locals)
                }
                Some(_) => false,
                None => args[1..].iter().all(|p| self.callable(*p, next, locals)),
            },
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::formula_code_mask;
    use super::*;

    fn check(input: &str, params: &[Binding]) -> bool {
        let chars: Vec<_> = input.chars().collect();
        expression_is_callable(&chars, &formula_code_mask(&chars), (0, chars.len()), params)
    }

    #[test]
    fn scope_and_complete_expression() {
        let outer = [("f".into(), 0..200, true)];
        for formula in [
            " (( f )) ",
            "(_xlpm.F)",
            "LAMBDA(x,x+1)",
            "LET(g,f,g)",
            "LET(g,f,LET(h,g,h))",
        ] {
            assert!(check(formula, &outer), "{formula}");
        }
        for formula in [
            "'f'",
            "\"f\"",
            "f(1)",
            "Sheet1!f",
            "(f)(2)",
            "(f)+(f)",
            "(f,f)",
            "_xlfn.LAMBDA(x,x+1)(2)",
            "LET(f,2,f)",
            "LAMBDA()",
            "LAMBDA(x,)",
            "LAMBDA(A1,4)",
            "_xLpm.LAMBDA(x,x)",
        ] {
            assert!(!check(formula, &outer), "{formula}");
        }
        assert!(!check(
            "f",
            &[("f".into(), 0..1, true), ("F".into(), 0..1, false)]
        ));
        assert!(!check("f", &[("f".into(), 2..4, true)]));
    }

    #[test]
    fn conditional_results_and_boundaries() {
        let outer = [("f".into(), 0..900, true)];
        for f in [
            "IF(TRUE,f,8)",
            "IF(FALSE(),8,f)",
            "IF(x,f,LAMBDA(y,y))",
            "IFNA(f,f)",
            "IFS(0,42,x,f,TRUE,f)",
            "SWITCH(x,1,f,2,f,f)",
            "CHOOSE(2.5,3,f)",
            "CHOOSE(x,f,f)",
            "IFERROR(IF(x,f,f),f)",
            "IF(1,f)",
        ] {
            assert!(check(f, &outer), "{f}");
        }
        for f in [
            "IF(x,f,0)",
            "IF(x,f)",
            "IF(FALSE,f)",
            "IFERROR(f,8)",
            "IFS(x,f)",
            "IFS(x,8,TRUE,f)",
            "SWITCH(x,1,f,2,f)",
            "SWITCH(x,1,8,f)",
            "CHOOSE(0,f)",
            "CHOOSE(x,1,f)",
            "IF(TRUE,f,3)(2)",
            "IF(\"TRUE\",f,3)",
        ] {
            assert!(!check(f, &outer), "{f}");
        }
        assert!(!check(
            &format!("{}f{}", "(".repeat(500), ")".repeat(500)),
            &outer
        ));
    }
}
