//! A regular Excel list can write a complete next selection. The hidden sheet
//! recalculates these strings after each edit, with no macros or event handlers.
use super::{
    DataValidation, DvKind, ListPass, inline_items, inline_items_unquoted, lookup_name, parse_rect,
    split_sheet_prefix,
};
use crate::model::{Cell, CellRef, Sheet, Value, Workbook, cell_name, col_label};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashSet;

// An Excel worksheet can contain at most 65,534 validation rules. Each input
// needs its own list, since the next choices depend on that input's current text.
const MAX_RULES: u64 = 65_534;
const MAX_COLS: u32 = 16_384;
const MAX_DROPDOWN: usize = 32_767;

fn quote_sheet(name: &str) -> String {
    format!("'{}'", name.replace('\'', "''"))
}

fn abs_cell(row: u32, col: u32) -> String {
    format!("${}${}", col_label(col), row + 1)
}

fn quote_text(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn qualified_range(wb: &Workbook, si: usize, src: &str) -> Option<String> {
    let (name, address) = split_sheet_prefix(src);
    let actual = match name {
        Some(n) => {
            &wb.sheets
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&n))?
                .name
        }
        None => &wb.sheets[si].name,
    };
    // A bare word such as Cities is a name, not a full-column reference.
    if !address.contains(':') && crate::a1::parse_cell_ignoring_dollar(&address).is_none() {
        return None;
    }
    let (r, c, rr, cc) = parse_rect(&address)?;
    if rr >= 1_048_576 || cc >= MAX_COLS {
        return None;
    }
    let mut range = format!("{}!{}", quote_sheet(actual), abs_cell(r, c));
    if (r, c) != (rr, cc) {
        range.push(':');
        range.push_str(&abs_cell(rr, cc));
    }
    Some(range)
}

fn func_expr(s: &str) -> bool {
    s.split_once('(').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
    })
}

enum Source {
    Items(Vec<String>),
    Reference(String),
}

fn source(wb: &Workbook, si: usize, src: &str) -> Result<Source> {
    let raw = src.trim().trim_start_matches('=').trim();
    ensure!(!raw.is_empty(), "多选来源为空");
    if let Some(items) = inline_items(raw).or_else(|| inline_items_unquoted(raw)) {
        ensure!(!items.is_empty(), "内联列表没有可选项");
        return Ok(Source::Items(items));
    }
    if let Some(args) = super::func_args(raw, "INDIRECT") {
        let arg = args.trim();
        let selector =
            if let Some(literal) = arg.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                quote_text(&literal.replace("\"\"", "\""))
            } else {
                let range = qualified_range(wb, si, arg)
                    .filter(|_| !split_sheet_prefix(arg).1.contains(':'))
                    .context("INDIRECT 需以一个地址单元格或文本常量选择来源")?;
                format!("({range}&\"\")")
            };
        // Try the original sheet for local names and unqualified A1 addresses,
        // then a workbook name or an already sheet-qualified reference.
        let sheet = quote_text(&format!("{}!", quote_sheet(&wb.sheets[si].name)));
        return Ok(Source::Reference(format!(
            "IFERROR(INDIRECT({sheet}&{selector}),INDIRECT({selector}))"
        )));
    }
    if func_expr(raw) {
        let parsed =
            crate::formula::parse(raw).map_err(|_| anyhow::anyhow!("无法解析来源表达式"))?;
        return Ok(Source::Reference(source_expression(wb, si, &parsed)?));
    }
    let (scope, name) = split_sheet_prefix(raw);
    let context = match scope.as_ref() {
        Some(n) => wb
            .sheets
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(n))
            .context("找不到引用的工作表")?,
        None => si,
    };
    if let Some(definition) = lookup_name(wb, context, &name) {
        // Excel evaluates relative defined names at their caller. Moving such
        // a call to the helper would change its meaning.
        let (_, address) = split_sheet_prefix(definition.trim().trim_start_matches('='));
        ensure!(
            absolute_named_range(&address) || absolute_named_expression(definition),
            "名称「{name}」的定义需为绝对区域引用"
        );
        let local = wb
            .names
            .iter()
            .any(|(n, s, _)| n.eq_ignore_ascii_case(&name) && *s == Some(context));
        return Ok(Source::Reference(if local {
            format!("{}!{name}", quote_sheet(&wb.sheets[context].name))
        } else {
            name.to_string()
        }));
    }
    if let Some(range) = qualified_range(wb, si, raw) {
        return Ok(Source::Reference(range));
    }
    let parsed = crate::formula::parse(raw).map_err(|_| anyhow::anyhow!("无法解析来源表达式"))?;
    Ok(Source::Reference(source_expression(wb, si, &parsed)?))
}

// Evaluate common reference/array expressions on the helper while keeping each
// A1 operand on its original sheet. Unsupported context-dependent functions
// must be reported before creating the destination file.
fn source_expression(wb: &Workbook, si: usize, expr: &crate::formula::Node) -> Result<String> {
    use crate::formula::{BinOp, Node, RefExpr};
    let emit = |n: &Node| source_expression(wb, si, n);
    let at = |r: &RefExpr| -> Result<String> {
        ensure!(
            r.book.is_none()
                && r.sheet2.is_none()
                && (0..1_048_576).contains(&r.row)
                && (0..16_384).contains(&r.col),
            "不能将外部、三维或越界引用用于多选副本"
        );
        Ok(abs_cell(r.row as u32, r.col as u32))
    };
    let reference = |r: &RefExpr| -> Result<String> {
        Ok(format!(
            "{}!{}",
            quote_sheet(r.sheet.as_deref().unwrap_or(&wb.sheets[si].name)),
            at(r)?
        ))
    };
    Ok(match expr {
        Node::Empty => String::new(),
        Node::Text(v) => quote_text(v),
        Node::Number(v) => v.to_string(),
        Node::Bool(v) => if *v { "TRUE" } else { "FALSE" }.into(),
        Node::Ref(r) => reference(r)?,
        Node::Range(a, b) => {
            ensure!(
                b.sheet.is_none() || b.sheet == a.sheet,
                "跨表区域不能作为单个来源"
            );
            format!("{}:{}", reference(a)?, at(b)?)
        }
        Node::DynRange(a, b) => format!("{}:{}", emit(a)?, emit(b)?),
        Node::Binary(op, a, b) => {
            let token = match op {
                BinOp::Add | BinOp::FinalAdd => "+",
                BinOp::Sub | BinOp::FinalSub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Pow => "^",
                BinOp::Concat => "&",
                BinOp::Eq => "=",
                BinOp::Ne => "<>",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                BinOp::Ge => ">=",
            };
            let expr = format!("{}{}{}", emit(a)?, token, emit(b)?);
            if matches!(op, BinOp::FinalAdd | BinOp::FinalSub) { expr } else { format!("({expr})") }
        }
        Node::Unary(negative, n) => format!("({}{})", if *negative { "-" } else { "+" }, emit(n)?),
        Node::Func(name, args) => {
            let f = name.as_str();
            ensure!(source_function(f), "无法保留来源函数 {f} 的工作表上下文");
            let arguments = args.iter().map(emit).collect::<Result<Vec<_>>>()?;
            format!("{f}({})", arguments.join(","))
        }
        Node::Name(name) if lookup_name(wb, si, name).is_some() => {
            let Source::Reference(s) = source(wb, si, name)? else {
                bail!("名称不是区域")
            };
            s
        }
        _ => bail!("无法安全转换此来源表达式，请使用区域、绝对定义名称或 INDIRECT 等列表来源"),
    })
}

pub(super) fn absolute_named_range(s: &str) -> bool {
    parse_rect(s).is_some()
        && s.split(':').all(|part| {
            let Some(s) = part.strip_prefix('$') else {
                return false;
            };
            let letters = s.bytes().take_while(u8::is_ascii_alphabetic).count();
            if letters == s.len() {
                return true;
            }
            let tail = if letters == 0 {
                s
            } else {
                let Some(tail) = s[letters..].strip_prefix('$') else {
                    return false;
                };
                tail
            };
            !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())
        })
}

fn absolute_named_expression(def: &str) -> bool {
    use crate::formula::{Node, RefExpr};
    fn absolute(r: &RefExpr) -> bool {
        r.row_abs && r.col_abs && r.book.is_none() && r.sheet2.is_none()
    }
    fn stable(n: &Node) -> bool {
        match n {
            Node::Ref(r) => absolute(r) && r.sheet.is_some(),
            Node::Range(a, b) => absolute(a) && absolute(b) && a.sheet.is_some(),
            Node::Empty | Node::Number(_) | Node::Text(_) | Node::Bool(_) => true,
            Node::DynRange(a, b) | Node::Binary(_, a, b) => stable(a) && stable(b),
            Node::Unary(_, n) | Node::Percent(n) => stable(n),
            Node::Func(name, args) => source_function(name.as_str()) && args.iter().all(stable),
            _ => false,
        }
    }
    crate::formula::parse(def.trim().trim_start_matches('=')).is_ok_and(|n| stable(&n))
}

fn source_function(f: &str) -> bool {
    matches!(
        f,
        "OFFSET"
            | "COUNT"
            | "COUNTA"
            | "ROWS"
            | "COLUMNS"
            | "FILTER"
            | "SORT"
            | "UNIQUE"
            | "INDEX"
            | "MATCH"
            | "XMATCH"
            | "IF"
            | "IFERROR"
            | "CHOOSE"
            | "SUBSTITUTE"
            | "TRIM"
            | "MIN"
            | "MAX"
    )
}

fn text(v: &str) -> Value {
    Value::Text(v.into())
}

fn formula(sh: &mut Sheet, row: u32, col: u32, expr: &str, cached: Value, spill: bool) {
    sh.set(
        row,
        col,
        Cell {
            value: cached,
            formula: Some(expr.into()),
        },
    );
    if spill {
        // Excel expands this anchor at calculation time, including when a live
        // source grows after export. No artificial blank options are reserved.
        sh.spill_shapes.insert(CellRef::new(row, col), (1, 1));
    }
}

fn key(expr: &str) -> String {
    format!(
        r#"SUBSTITUTE(SUBSTITUTE(SUBSTITUTE(SUBSTITUTE({expr},"%","%p"),"|","%v"),"\","%b"),";","%s")"#
    )
}

fn decode(expr: &str) -> String {
    format!(
        r#"SUBSTITUTE(SUBSTITUTE(SUBSTITUTE(SUBSTITUTE(SUBSTITUTE({expr},"|","; "),"%s","\;"),"%b","\\"),"%v","|"),"%p","%")"#
    )
}

fn populated(col: &str, start: u32) -> String {
    format!("${col}${start}:INDEX(${col}:${col},MAX({start},COUNTA(${col}:${col})))")
}

fn configure(sh: &mut Sheet, col: u32, target: &str, current: &str, src: Source) -> Result<()> {
    let opts = col_label(col);
    let memo = col_label(col + 2);
    match src {
        Source::Items(items) => {
            ensure!(items.len() < MAX_DROPDOWN, "候选超过 Excel 下拉容量");
            for (i, item) in items.into_iter().enumerate() {
                sh.set(
                    i as u32,
                    col,
                    Cell {
                        value: text(&item),
                        formula: None,
                    },
                );
            }
        }
        Source::Reference(src) => {
            let expr = format!(
                r#"LET(raw,{src},input,IF(raw="","",raw&""),opts,IF(ROWS(raw)=1,TRANSPOSE(input),IF(COLUMNS(raw)=1,input,LET(width,COLUMNS(raw),idx,SEQUENCE(ROWS(raw)*width)-1,INDEX(input,1+INT(idx/width),1+MOD(idx,width))))),IFERROR(LET(filtered,FILTER(opts,opts<>""),IF(ROWS(filtered)>32766,NA(),filtered)),""))"#
            );
            formula(sh, 0, col, &expr, Value::Empty, true);
        }
    }
    let options = populated(&opts, 1);
    let keys = format!("${memo}$3:INDEX(${memo}:${memo},2+MAX(1,COUNTA(${opts}:${opts})))");
    let bag = format!("${memo}$1");
    let valid = format!("${memo}$2");
    let first = format!("${opts}$1");
    // Percent-encode the two metacharacters before encoding backslashes and
    // semicolons. FIND is case-sensitive and treats * and ? literally.
    let packed = format!(
        r#""|"&SUBSTITUTE(SUBSTITUTE(SUBSTITUTE(SUBSTITUTE(SUBSTITUTE(SUBSTITUTE({target}&"","%","%p"),"|","%v"),"\\","%b"),"\;","%s"),"; ","|"),";","|")&"|""#
    );
    formula(sh, 0, col + 2, &packed, Value::Empty, false);
    let allowed = format!(r#"LET(items,{options},{} )"#, key("items"));
    formula(sh, 2, col + 2, &allowed, Value::Empty, true);

    // Each distinct matched position is one selected token. This checks every
    // token, even if the source contains duplicates or differs only by case.
    let check = format!(
        r#"IFERROR(LET(bag,{bag},keys,{keys},hits,IFERROR(FIND("|"&keys&"|",bag),0),found,ROWS(UNIQUE(FILTER(hits,(hits>0)*(keys<>"")))),AND({target}<>"",found=LEN(bag)-LEN(SUBSTITUTE(bag,"|",""))-1)),FALSE)"#
    );
    formula(sh, 1, col + 2, &check, Value::Bool(false), true);
    let first_choice = format!(r#"SUBSTITUTE(SUBSTITUTE({first},"\","\\"),";","\;")"#);
    formula(
        sh,
        0,
        col + 1,
        &format!(r#"IF({first}="",NA(),IF({valid},{target}&"",{first_choice}))"#),
        text(current),
        false,
    );
    let display = decode("result");
    // Excel's IgnoreBlank permits unrelated text when the source contains a
    // blank entry. Repeat the current choice on last-item removal; Delete clears
    // the cell without putting a blank option into a populated list.
    let toggles = format!(
        r#"LET(old,IF({valid},{target}&"",""),bag,{bag},keys,{keys},needle,"|"&keys&"|",remainder,SUBSTITUTE(bag,needle,"|"),inner,MID(remainder,2,IF(LEN(remainder)<2,0,LEN(remainder)-2)),result,IF((old<>"")*ISNUMBER(FIND(needle,bag)),inner,IF(old="","",MID(bag,2,LEN(bag)-2)&"|")&keys),answer,IFERROR({display},old),IF(keys="",NA(),IF(answer="",old,answer)))"#
    );
    formula(sh, 1, col + 1, &toggles, Value::Empty, true);
    Ok(())
}

fn helper_name(taken: &mut HashSet<String>, number: &mut usize) -> String {
    loop {
        *number += 1;
        let name = format!("CELLAN_选项_{}", *number);
        if taken.insert(name.to_uppercase()) {
            return name;
        }
    }
}

const CHOICES: &str = "_CELLAN_NextChoice_";
const ORIGINAL: &str = "_CELLAN_ChoiceSource_";

fn original_definition(book: &Workbook, si: usize, expr: &str, source: &Source) -> Result<String> {
    let expr = expr.trim().trim_start_matches('=').trim();
    if let Some(arg) = super::func_args(expr, "INDIRECT") {
        let arg = arg.trim();
        if !arg.starts_with('"') {
            return Ok(format!(
                "INDIRECT({})",
                qualified_range(book, si, arg).context("无效的 INDIRECT 地址")?
            ));
        }
        return Ok(expr.into());
    }
    Ok(match source {
        Source::Items(_) if !expr.starts_with('"') => quote_text(expr),
        Source::Items(_) => expr.into(),
        Source::Reference(reference) => reference.clone(),
    })
}

pub(super) fn original<'a>(wb: &'a Workbook, si: usize, rule: &DataValidation) -> Option<&'a str> {
    let prefix = rule.f1.trim_start_matches('=');
    let number = prefix.get(CHOICES.len()..)?;
    if !prefix.get(..CHOICES.len())?.eq_ignore_ascii_case(CHOICES)
        || number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    lookup_name(wb, si, &format!("{ORIGINAL}{number}"))
}

fn source_options(
    pass: &mut ListPass<'_>,
    si: usize,
    source: &str,
    row: u32,
    col: u32,
) -> Option<Vec<String>> {
    // Helpers::rule already shifted the source for this target. Resolve names
    // in their definition scope, without translating the references again.
    super::resolve_list(pass, si, source, (row, col), (0, 0)).or_else(|| {
        use crate::formula::FValue;
        match pass.portable_values(si, (row, col), source) {
            FValue::Array(values) => Some(
                values
                    .data
                    .iter()
                    .filter(|v| !v.is_error())
                    .map(FValue::display)
                    .filter(|v| !v.is_empty())
                    .collect(),
            ),
            FValue::Error(_) | FValue::Empty | FValue::Lambda(_) => None,
            other => Some(vec![other.display()]),
        }
    })
}

pub(super) fn next_choices(
    pass: &mut ListPass<'_>,
    si: usize,
    source: &str,
    row: u32,
    col: u32,
) -> Option<Vec<String>> {
    let options = source_options(pass, si, source, row, col)?;
    if options.len() >= MAX_DROPDOWN {
        return None;
    }
    let current = pass.wb.sheets[si].value(row, col).display();
    let selected = super::selected_items(&current);
    let allowed: HashSet<&str> = options.iter().map(String::as_str).collect();
    let valid = super::valid_selected_items(&selected, |item| allowed.contains(item));
    let mut choices = Vec::with_capacity(options.len() + 1);
    if valid {
        choices.push(current.clone());
    }
    for item in options {
        let next = super::toggle_selected(if valid { &current } else { "" }, &item);
        choices.push(if next.is_empty() {
            current.clone()
        } else {
            next
        });
    }
    Some(choices)
}

struct Helpers {
    sheets: Vec<Sheet>,
    taken: HashSet<String>,
    names: HashSet<String>,
    definitions: Vec<(String, Option<usize>, String)>,
    checked_sources: HashSet<(usize, String)>,
    ordinal: usize,
    sequence: usize,
    column: u32,
}

impl Helpers {
    fn new(book: &Workbook) -> Self {
        Self {
            sheets: Vec::new(),
            taken: book.sheets.iter().map(|s| s.name.to_uppercase()).collect(),
            names: book
                .names
                .iter()
                .map(|(n, _, _)| n.to_uppercase())
                .collect(),
            definitions: Vec::new(),
            checked_sources: HashSet::new(),
            ordinal: 0,
            sequence: 0,
            column: MAX_COLS,
        }
    }

    fn rule(
        &mut self,
        pass: &mut ListPass<'_>,
        si: usize,
        rule: &DataValidation,
        row: u32,
        col: u32,
        anchor: (u32, u32),
    ) -> Result<DataValidation> {
        let book = pass.wb;
        let sheet = &book.sheets[si];
        let raw = crate::refs::translate(
            &rule.f1,
            i64::from(row - anchor.0),
            i64::from(col - anchor.1),
            &sheet.name,
        );
        let src = source(book, si, &raw)?;
        let original = original_definition(book, si, &raw, &src)?;
        if matches!(src, Source::Reference(_))
            && self.checked_sources.insert((si, original.clone()))
        {
            // The helper spills FILTER(raw,raw<>"") before forming the selection.
            // Count occupied rows, including repeated values, without expanding a
            // sparse whole-column reference into a dense formula array.
            let mut origin = super::ListOrigin::cell(si);
            let expr = origin.expand(book, &original);
            let count = match super::list_reference(pass, origin, expr, (row, col), (0, 0)) {
                super::ListSrc::Reference(sheet, rect) => sheet.iter_rect(rect)
                    .filter(|(_, cell)| !matches!(&cell.value, Value::Empty)
                        && !matches!(&cell.value, Value::Text(s) if s.is_empty()))
                    .take(MAX_DROPDOWN)
                    .count(),
                _ => match pass.portable_values(si, (row, col), &original) {
                    crate::formula::FValue::Array(values) => values.data.iter()
                        .filter(|v| !v.is_error() && !v.display().is_empty()).take(MAX_DROPDOWN).count(),
                    _ => source_options(pass, si, &original, row, col).map_or(0, |items| items.len()),
                },
            };
            ensure!(
                count < MAX_DROPDOWN,
                "来源超过 32766 个选项，Excel 下拉还需为当前选择保留一项"
            );
        }
        if self.column + 3 > MAX_COLS {
            let mut helper = Sheet::new_blank(helper_name(&mut self.taken, &mut self.ordinal));
            helper.hidden = true;
            helper.very_hidden = true;
            self.sheets.push(helper);
            self.column = 0;
        }
        let helper = self.sheets.last_mut().unwrap();
        let target = format!("{}!{}", quote_sheet(&sheet.name), abs_cell(row, col));
        configure(
            helper,
            self.column,
            &target,
            &sheet.value(row, col).display(),
            src,
        )?;
        let label = col_label(self.column + 1);
        let memo = col_label(self.column + 2);
        let hname = quote_sheet(&helper.name);
        let column = format!("{hname}!${label}:${label}");
        let named_range = format!(
            "INDEX({column},IF({hname}!${memo}$2,1,2)):INDEX({column},MAX(2,COUNTA({column})))"
        );
        let (name, source_name) = loop {
            self.sequence += 1;
            let name = format!("{CHOICES}{}", self.sequence);
            let source_name = format!("{ORIGINAL}{}", self.sequence);
            if !self.names.contains(&name.to_uppercase())
                && !self.names.contains(&source_name.to_uppercase())
            {
                break (name, source_name);
            }
        };
        // Both names use a strictly increasing suffix. The companion stores
        // ordinary Excel references, so structural edits can update them too.
        self.definitions.push((name.clone(), None, named_range));
        self.definitions.push((source_name, None, original));
        self.column += 3;
        let mut updated = rule.clone();
        updated.multi_select = false;
        updated.f1 = name;
        updated.ranges = vec![(row, col, row, col)];
        Ok(updated)
    }
}

/// Make an independent XLSX export model. The original rules stay on the
/// original workbook. A plain list in the copy prevents a separately installed
/// picker from toggling the already-combined values again.
pub fn excel_multiselect_copy(book: &Workbook) -> Result<(Workbook, usize)> {
    ensure!(
        !book.protection.as_ref().is_some_and(|p| p.lock_structure),
        "工作簿结构受保护，无法添加多选辅助表"
    );
    let mut copy = book.clone();
    copy.calc_manual = false;
    let mut helpers = Helpers::new(book);
    let mut pass = ListPass::new(book);
    let mut count = 0;
    for (si, sheet) in book.sheets.iter().enumerate() {
        if !sheet
            .dv
            .iter()
            .any(|v| v.multi_select && v.kind == DvKind::List)
        {
            continue;
        }
        ensure!(
            !sheet.protection.as_ref().is_some_and(|p| p.sheet),
            "「{}」受保护，无法改写其验证规则",
            sheet.name
        );
        let mut total = 0u64;
        for v in &sheet.dv {
            if !v.multi_select || v.kind != DvKind::List {
                total += 1;
                continue;
            }
            for &(r, c, rr, cc) in &v.ranges {
                ensure!(
                    r <= rr && c <= cc && rr < 1_048_576 && cc < MAX_COLS,
                    "「{}」有无效的多选范围",
                    sheet.name
                );
                total += u64::from(rr - r + 1) * u64::from(cc - c + 1);
            }
        }
        ensure!(
            total <= MAX_RULES,
            "「{}」展开后有 {total} 条验证，超过 Excel 每页 65534 条限制；请缩小多选范围",
            sheet.name
        );
        let mut replacement = Vec::new();
        for rule in &sheet.dv {
            if !rule.multi_select || rule.kind != DvKind::List {
                replacement.push(rule.clone());
                continue;
            }
            for &(ar, ac, rr, cc) in &rule.ranges {
                for r in ar..=rr {
                    for c in ac..=cc {
                        let updated =
                            helpers
                                .rule(&mut pass, si, rule, r, c, (ar, ac))
                                .with_context(|| {
                                    format!(
                                        "「{}」{} 的多选规则无法转换",
                                        sheet.name,
                                        cell_name(r, c)
                                    )
                                })?;
                        replacement.push(updated);
                        count += 1;
                    }
                }
            }
        }
        copy.sheets[si].dv = replacement;
        copy.sheets[si].dv_dirty = true;
    }
    if count == 0 {
        bail!("工作簿中没有多选列表规则");
    }
    copy.sheets.extend(helpers.sheets);
    copy.names.extend(helpers.definitions);
    copy.names_dirty = true;
    copy.dirty = true;
    Ok((copy, count))
}
