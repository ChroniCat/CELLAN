pub mod a1;
pub(crate) mod biff_text;
pub mod capacity;
mod cell_text;
pub mod cell_writers;
pub mod font_subset;
pub mod formula;
pub mod parallel_budget;
mod formula_callable;
mod lambda_optional;
pub mod dbnum;
pub mod wps_data;
pub mod mem;
pub mod errors;
pub mod scenarios;
pub mod zhconv;
pub mod proof;
pub mod cf;
pub mod chart_engine;
pub mod chart_svg;
pub mod chart_write;
pub mod charts;
pub mod collate;
pub mod cfb;
pub mod vba_src;
pub mod arr;
pub mod atomic_file;
pub mod backup;
pub mod pic;
mod pic_look;
pub mod pic_write;
pub mod picture_origin;
pub mod sparse;
pub mod table;
pub mod data_tools;
pub mod external;
pub mod csv;
#[cfg(test)]
mod m5p2a_text;
pub mod fixups;
pub mod dv;
mod excel_multiselect;
pub mod excel_multiselect_file;
pub mod layout;
pub mod merges;
pub mod notes;
pub mod page;
pub mod patch;
pub mod pdf;
pub mod pdf_import;
pub mod display;
pub mod image_embed;
pub mod cell_images;
pub mod image_batch;
pub mod workbook_slim;
pub mod cascade_dv;
pub mod diagonal_header;
pub mod print;
pub mod protection;
pub mod file_sharing;
pub mod band_delete;
mod band_rules;
pub mod band_delete_sync;
pub mod path_norm;
pub mod cells;
pub mod cell_shift_patch;
pub mod search;
pub mod crypto;
pub mod hyperlinks;
pub mod sparkline;
pub mod textbox;
pub mod shape_path;
pub mod forecast;
pub mod subtotal;
pub mod flashfill;
pub mod consolidate;
pub mod numeric_total;
pub mod solver_report;
pub mod a11y;
pub mod richtext;
pub mod pivot;
pub mod pivot_multi;
mod pivot_groups;
pub mod pivot_source;
mod pivot_row_layout;
mod pivot_empty_items;
pub mod pivot_engine;
pub mod pivot_field_filter;
pub mod pivot_parse;
pub mod refs;
pub mod sheet_ops;
pub mod lookup_fill;
pub mod merge_tables;
pub mod other_book;
pub mod payslip;
pub mod reconcile;
pub mod row_col_clean;
pub mod row_ranges;
pub mod sheet_manage;
pub mod batch_convert;
pub mod table_reshape;
pub mod text_batch;
pub mod translate_cells;
pub mod vision_table;
pub mod sheet_split;
pub mod pivot_parts2;
pub mod pivot_sync;
pub mod pivot_xml;
pub mod qtable;
pub mod matrix_write;
pub mod model;
pub mod currency;
pub mod number_format_catalog;
pub mod input_parse;
pub mod style;
pub mod style_ext;
pub mod pattern;
pub mod style_theme;
pub mod sort_filter;
mod table_filters;
mod peer_meta;
pub mod store;
pub(crate) mod anchor_shift;
pub mod structural;
pub mod participant;
pub mod canvas_sync;
pub mod table_sync;
pub mod axis_structural_sync;
pub mod room_tx;
#[cfg(test)]
mod m4x_11;
#[cfg(test)]
mod m5p2a_l;
#[cfg(test)]
mod m5p1_filter_move;
#[cfg(test)]
mod m5p1_table_fills;
#[cfg(test)]
mod m5p1_guest_saves;
#[cfg(test)]
mod m5p1_edit_pivot;
#[cfg(test)]
mod m5p3a_formula;
#[cfg(test)]
mod m5p3a_core_pivot;
#[cfg(test)]
mod m5p3a_biff_io;
#[cfg(test)]
mod m5p3a_filter;
#[cfg(test)]
mod m5p3b_core_sparse;
#[cfg(test)]
mod m5p3b_formula_io;
#[cfg(test)]
mod m5p3b_convert;
#[cfg(test)]
mod m5p3c_print_chart;
pub mod transform;
pub mod transfer;
pub mod tx;
pub mod undo;
pub mod vba;
pub mod clipboard_xmlss;
pub mod revision;
pub mod p256_ecdsa;
pub mod audit;
pub mod audit_ops;
pub mod xlinks;
pub(crate) mod implicit_cells;
pub(crate) mod xml_scope;
mod xml_text;
mod package_rels;
pub(crate) mod xls_array;
pub mod xls_layout;
mod xls_hyperlink;
pub mod xls_style;
pub mod ole_write;
pub(crate) mod xls_autofilter;
pub(crate) mod xls_cf;
pub mod xls_formula;
pub(crate) mod xls_print_names;
pub(crate) mod xls_pseudo;
pub mod xls_read;
pub(crate) mod xls_table;
pub(crate) mod xls_validation;
pub mod xls_write;
pub mod wire;
pub mod wire_lz4;
pub mod sync;
pub mod xlsx;
pub(crate) use xlsx::biff8_reloc;
pub(crate) use xlsx::biff8_rowblock;
pub(crate) mod biff8_cfb;
pub(crate) mod biff8_added_sheets;
pub(crate) mod biff8_note_add;
pub(crate) mod biff8_results;
pub(crate) mod biff8_pivot;
pub(crate) mod biff8_pivot_read;
pub(crate) mod biff8_pivot_extra;
pub(crate) mod biff8_structural;
pub mod office_compat;
pub mod document_sign;
pub mod write_guard;
mod xml_legal;

pub use model::*;

/// OOXML 把新函数写成 _xlfn.XLOOKUP、_xlfn._xlws.FILTER，LAMBDA 参数写成 _xlpm.x。
/// 我们的函数表里没有这些前缀，统一剥掉。

fn col_letters_in_range(s: &str) -> bool {
    // XFD is the last Excel column. Long defined names can reach this check too.
    if s.len() > 3 {
        return false;
    }
    let mut c = 0u32;
    for &b in s.as_bytes() {
        if !b.is_ascii_alphabetic() {
            return false;
        }
        c = c * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1);
    }
    (1..=16_384).contains(&c)
}

/// 整列引用 `A:C` / `$A:$C` 的匹配（仅匹配 `<= XFD` 的合法列标，避免把 `YTD:ZZZ` 等自定义名称误改写）。
pub(crate) fn match_cols_bytes<'a>(text: &'a str, i: usize) -> Option<(usize, &'a str, &'a str)> {
    let bytes = text.as_bytes();
    let mut j = i;
    if bytes.get(j) == Some(&b'$') {
        j += 1;
    }
    let ls = j;
    while j < bytes.len() && bytes[j].is_ascii_alphabetic() && j - ls < 3 {
        j += 1;
    }
    if j == ls || bytes.get(j) != Some(&b':') {
        return None;
    }
    let first = &text[ls..j];
    j += 1;
    if bytes.get(j) == Some(&b'$') {
        j += 1;
    }
    let ls2 = j;
    while j < bytes.len() && bytes[j].is_ascii_alphabetic() && j - ls2 < 3 {
        j += 1;
    }
    if j == ls2 {
        return None;
    }
    let second = &text[ls2..j];
    if let Some(&next) = bytes.get(j)
        && (next.is_ascii_alphanumeric() || matches!(next, b'$' | b'(' | b'!' | b'_' | b'.'))
    {
        return None;
    }
    if !col_letters_in_range(first) || !col_letters_in_range(second) {
        return None;
    }
    Some((j, first, second))
}

/// Excel 2010 之后新增、在 OOXML 文件里必须写成 `_xlfn.名字` 的函数。
/// 加载时这些前缀被剥掉（见 `normalize_formula`），保存时必须加回去：
/// 不带前缀的 `XLOOKUP(...)` 在 Excel 里打开就是 `#NAME?`。
/// 名单取自微软「_xlfn 前缀」文档列出的函数，按字母序，便于二分查找。
const XLFN_FUNCTIONS: &[&str] = &[
    "ACOT", "ACOTH", "AGGREGATE", "ANCHORARRAY", "ARABIC", "ARRAYTOTEXT", "BASE", "BETA.DIST",
    "BETA.INV", "BINOM.DIST", "BINOM.DIST.RANGE", "BINOM.INV", "BITAND", "BITLSHIFT", "BITOR",
    "BITRSHIFT", "BITXOR", "BYCOL", "BYROW", "CEILING.MATH", "CEILING.PRECISE", "CHISQ.DIST",
    "CHISQ.DIST.RT", "CHISQ.INV", "CHISQ.INV.RT", "CHISQ.TEST", "CHOOSECOLS", "CHOOSEROWS",
    "COMBINA", "CONCAT", "CONFIDENCE.NORM", "CONFIDENCE.T", "COT", "COTH", "COVARIANCE.P",
    "COVARIANCE.S", "CSC", "CSCH", "DAYS", "DECIMAL", "DISPIMG", "DROP", "ENCODEURL", "ERF.PRECISE",
    "ERFC.PRECISE", "EXPAND", "EXPON.DIST", "F.DIST", "F.DIST.RT", "F.INV", "F.INV.RT", "F.TEST",
    "FIELDVALUE", "FILTER", "FILTERXML", "FLOOR.MATH", "FLOOR.PRECISE", "FORECAST.ETS",
    "FORECAST.ETS.CONFINT", "FORECAST.ETS.SEASONALITY", "FORECAST.ETS.STAT", "FORECAST.LINEAR",
    "FORMULATEXT", "GAMMA", "GAMMA.DIST", "GAMMA.INV", "GAMMALN.PRECISE", "GAUSS", "GROUPBY",
    "HSTACK", "HYPGEOM.DIST", "IFNA", "IFS", "IMAGE", "IMCOSH", "IMCOT", "IMCSC", "IMCSCH",
    "IMSEC", "IMSECH", "IMSINH", "IMTAN", "ISFORMULA", "ISOMITTED", "ISOWEEKNUM", "LAMBDA", "LET",
    "LOGNORM.DIST", "LOGNORM.INV", "MAKEARRAY", "MAP", "MAXIFS", "MINIFS", "MODE.MULT",
    "MODE.SNGL", "MUNIT", "NEGBINOM.DIST", "NETWORKDAYS.INTL", "NORM.DIST", "NORM.INV",
    "NORM.S.DIST", "NORM.S.INV", "NUMBERVALUE", "PDURATION", "PERCENTILE.EXC", "PERCENTILE.INC",
    "PERCENTOF", "PERCENTRANK.EXC", "PERCENTRANK.INC", "PERMUTATIONA", "PHI", "PIVOTBY",
    "POISSON.DIST", "QUARTILE.EXC", "QUARTILE.INC", "QUERYSTRING", "RANDARRAY", "RANK.AVG",
    "RANK.EQ", "REDUCE", "REGEXEXTRACT", "REGEXREPLACE", "REGEXTEST", "RRI", "SCAN", "SEC", "SECH",
    "SEQUENCE", "SHEET", "SHEETS", "SINGLE", "SKEW.P", "SORT", "SORTBY", "STDEV.P", "STDEV.S",
    "STOCKHISTORY", "SWITCH", "T.DIST", "T.DIST.2T", "T.DIST.RT", "T.INV", "T.INV.2T", "T.TEST",
    "TAKE", "TEXTAFTER", "TEXTBEFORE", "TEXTJOIN", "TEXTSPLIT", "TOCOL", "TOROW", "TRIMRANGE",
    "UNICHAR", "UNICODE", "UNIQUE", "VALUETOTEXT", "VAR.P", "VAR.S", "VSTACK", "WEBSERVICE",
    "WEIBULL.DIST", "WORKDAY.INTL", "WRAPCOLS", "WRAPROWS", "XLOOKUP", "XMATCH", "XOR", "Z.TEST",
];

/// 这两个函数在文件里是 `_xlfn._xlws.名字`
const XLWS_FUNCTIONS: &[&str] = &["FILTER", "SORT"];

fn formula_id_start(c: char) -> bool {
    c.is_ascii_alphabetic()
        || matches!(c, '_' | '\\')
        || (c > '\u{7f}' && formula::is_unicode_ident_start(c))
}

fn formula_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '_' | '.' | '\\' | '?')
        || (c > '\u{7f}' && formula::is_unicode_ident_continue(c))
}

/// The start of a call is a token boundary even when whitespace separates
/// the identifier from the opening parenthesis. All offsets here are bytes.
#[inline]
pub(crate) fn call_follows(rest: &str) -> bool {
    rest.trim_start().starts_with('(')
}

/// Names of calls in source order, excluding literals, quoted sheets and
/// structured fields. No argument parsing, allocation or name resolution.
pub fn formula_call_names(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        while let Some(first) = text.chars().next() {
            let bytes = text.as_bytes();
            if matches!(first, '"' | '\'') {
                text = &text[refs::quoted_end(bytes, 0, bytes[0])..];
            } else if first == '[' {
                text = &text[refs::skip_bracket_group(bytes, text, 0)..];
            } else if formula_id_char(first) || first == '$' {
                let end = text.find(|ch| !formula_id_char(ch) && ch != '$').unwrap_or(text.len());
                let token = &text[..end];
                text = &text[end..];
                if formula_id_start(first) && call_follows(text) {
                    return Some(lambda_optional::unprefix(token, "_xlfn.").unwrap_or(token));
                }
            } else {
                text = &text[first.len_utf8()..];
            }
        }
        None
    })
}

/// 引号外、方括号外的字符位置（`[`…`]` 是结构化引用里的列名）
fn formula_code_mask(chars: &[char]) -> Vec<bool> {
    let mut mask = vec![false; chars.len()];
    let mut quote: Option<char> = None;
    let mut bracket = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                if c == q {
                    if chars.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
            }
            None if bracket > 0 && c == '\'' => {
                // Inside structured references `[...]`, `'` escapes the following character.
                i += 2;
                continue;
            }
            None if bracket == 0 && (c == '"' || c == '\'') => quote = Some(c),
            None if c == '[' => bracket += 1,
            None if c == ']' => bracket = bracket.saturating_sub(1),
            None => mask[i] = bracket == 0,
        }
        i += 1;
    }
    mask
}

/// 从 `open`（左括号）开始，按顶层逗号切出各参数的 [起, 止) 位置
fn formula_call_args(chars: &[char], mask: &[bool], open: usize) -> Vec<(usize, usize)> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = open + 1;
    let mut i = open;
    while i < chars.len() {
        if mask[i] {
            match chars[i] {
                '(' | '{' => depth += 1,
                ')' | '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        args.push((start, i));
                        return args;
                    }
                }
                ',' if depth == 1 => {
                    args.push((start, i));
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    args.push((start, chars.len()));
    args
}

pub(crate) fn is_group_reducer(name: &str) -> bool {
    matches!(
        name,
        "SUM" | "AVERAGE" | "COUNT" | "COUNTA" | "MAX" | "MIN" | "MEDIAN" |
        "PRODUCT" | "STDEV.S" | "STDEV.P" | "VAR.S" | "VAR.P" | "PERCENTOF" |
        "ARRAYTOTEXT" | "CONCAT" | "MODE.SNGL"
    )
}

fn is_known_builtin_func(upper: &str) -> bool {
    static BUILTINS: std::sync::LazyLock<std::collections::HashSet<&'static str>> =
        std::sync::LazyLock::new(|| {
            let mut set: std::collections::HashSet<&'static str> =
                crate::formula::functions::implemented().into_iter().collect();
            set.extend(XLFN_FUNCTIONS.iter().copied());
            set.extend(XLWS_FUNCTIONS.iter().copied());
            set.extend(["TTEST", "FTEST", "CHITEST", "TDIST", "STDEVPA", "VARPA", "REPLACEB", "DBCS", "BAHTTEXT"]);
            set
        });
    BUILTINS.contains(upper)
}

fn lambda_literal(chars: &[char], mask: &[bool], range: (usize, usize)) -> Option<usize> {
    let mut s = range.0;
    let mut e = range.1;
    while s < e && chars[s].is_whitespace() {
        s += 1;
    }
    while e > s && chars[e - 1].is_whitespace() {
        e -= 1;
    }
    while e > s + 1 && chars[s] == '(' && chars[e - 1] == ')' {
        s += 1;
        e -= 1;
        while s < e && chars[s].is_whitespace() {
            s += 1;
        }
        while e > s && chars[e - 1].is_whitespace() {
            e -= 1;
        }
    }
    let mut j = s;
    while j < e && formula_id_char(chars[j]) {
        j += 1;
    }
    if j == s {
        return None;
    }
    let head: String = chars[s..j].iter().collect::<String>().to_ascii_uppercase();
    let head = head.strip_prefix("_XLFN.").unwrap_or(&head);
    let mut k = j;
    while k < e && chars[k].is_whitespace() {
        k += 1;
    }
    if head != "LAMBDA" || k >= e || chars[k] != '(' {
        return None;
    }
    let args = formula_call_args(chars, mask, k);
    (args.last()?.1 + 1 == e && chars[e - 1] == ')').then_some(s)
}

fn mark_group_reducers(
    chars: &[char],
    mask: &[bool],
    range: (usize, usize),
    positions: &mut std::collections::HashSet<usize>,
) {
    let mut pending = vec![range];
    while let Some((mut start, end)) = pending.pop() {
        while start < end && chars[start].is_whitespace() {
            start += 1;
        }
        let mut j = start;
        while j < end && mask[j] && formula_id_char(chars[j]) {
            j += 1;
        }
        let ident = chars[start..j].iter().collect::<String>().to_ascii_uppercase();
        let k = j + chars[j..end].iter().take_while(|c| c.is_whitespace()).count();
        if k == end && is_group_reducer(&ident) {
            positions.insert(start);
        } else if k < end && chars[k] == '('
            && matches!(ident.strip_prefix("_XLFN.").unwrap_or(&ident), "HSTACK" | "VSTACK")
        {
            pending.extend(formula_call_args(chars, mask, k).into_iter().filter(|arg| arg.1 <= end));
        }
    }
}

fn looks_like_a1_cell_name(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0usize;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 0 || i == b.len() || !col_letters_in_range(&s[..i]) {
        return false;
    }
    let digits = &b[i..];
    if digits.len() > 7 || digits[0] == b'0' || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    std::str::from_utf8(digits)
        .ok()
        .and_then(|d| d.parse::<u32>().ok())
        .is_some_and(|r| r >= 1 && r <= crate::sync::MAX_ROWS)
}

/// Worksheet table names and defined names that affect formula serialization.
#[derive(Clone, Debug, Default)]
pub(crate) struct FormulaNames {
    pub tables: Vec<String>,
    /// Case-insensitive alias -> saved OOXML `displayName` for tables whose
    /// in-memory `name` or `display` differs from the sanitized `displayName`
    /// written to `xl/tables/tableN.xml` (e.g. `T1` -> `T1_`, `R1C1` -> `R1C1_`,
    /// or `T1` -> `T1__` when `T1_` is already used by another table).
    pub table_rewrites: Vec<(String, String)>,
    defined_reducers: std::collections::HashSet<String>,
}

impl FormulaNames {
    pub(crate) fn resolve_table_display(&self, alias: &str) -> Option<&str> {
        self.table_rewrites
            .iter()
            .find(|(from, _)| from.eq_ignore_ascii_case(alias))
            .map(|(_, to)| to.as_str())
    }
}

pub(crate) fn formula_names_for_tables<'a>(
    tables: impl IntoIterator<Item = &'a crate::table::Table>,
) -> FormulaNames {
    let table_list: Vec<&crate::table::Table> = tables.into_iter().collect();
    let mut used_displays: std::collections::HashSet<String> = std::collections::HashSet::new();
    for t in &table_list {
        let raw_display = if t.display.is_empty() { t.name.as_str() } else { t.display.as_str() };
        if !raw_display.is_empty() && !crate::table::looks_like_cell_ref(raw_display) {
            used_displays.insert(raw_display.to_lowercase());
        }
    }

    let mut resolved_tables: Vec<(&crate::table::Table, String)> = Vec::with_capacity(table_list.len());
    for t in table_list {
        let raw_display = if t.display.is_empty() { t.name.as_str() } else { t.display.as_str() };
        let resolved = if !raw_display.is_empty() && crate::table::looks_like_cell_ref(raw_display) {
            let mut cand = format!("{raw_display}_");
            while used_displays.contains(&cand.to_lowercase()) {
                cand.push('_');
            }
            used_displays.insert(cand.to_lowercase());
            cand
        } else {
            raw_display.to_string()
        };
        resolved_tables.push((t, resolved));
    }

    let all_resolved_lower: std::collections::HashSet<String> = resolved_tables
        .iter()
        .filter(|(_, resolved)| !resolved.is_empty())
        .map(|(_, resolved)| resolved.to_lowercase())
        .collect();

    let mut out = Vec::new();
    let mut table_rewrites: Vec<(String, String)> = Vec::new();
    for (t, resolved) in &resolved_tables {
        if !resolved.is_empty()
            && !looks_like_a1_cell_name(resolved)
            && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(resolved))
        {
            out.push(resolved.clone());
        }
    }
    // The saved display name decides which table an alias means, so every display name is mapped
    // before any internal name. Otherwise a table with name "T1" and display "Foo" would take the
    // alias from the table shown as "T1", and both would be written with displayName "Foo".
    let shown = resolved_tables.iter().map(|(t, resolved)| {
        (if t.display.is_empty() { t.name.as_str() } else { t.display.as_str() }, resolved)
    });
    let internal = resolved_tables.iter().map(|(t, resolved)| (t.name.as_str(), resolved));
    for (alias, resolved) in shown.chain(internal) {
        if alias.is_empty() || resolved.is_empty() || alias.eq_ignore_ascii_case(resolved) {
            continue;
        }
        if all_resolved_lower.contains(&alias.to_lowercase()) {
            continue;
        }
        if !table_rewrites.iter().any(|(from, _)| from.eq_ignore_ascii_case(alias)) {
            table_rewrites.push((alias.to_string(), resolved.clone()));
        }
        if !looks_like_a1_cell_name(alias)
            && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(alias))
        {
            out.push(alias.to_string());
        }
    }

    FormulaNames {
        tables: out,
        table_rewrites,
        defined_reducers: std::collections::HashSet::new(),
    }
}

pub(crate) fn collect_formula_names(wb: &crate::model::Workbook) -> FormulaNames {
    let mut names = formula_names_for_tables(wb.sheets.iter().flat_map(|s| s.tables.iter()));
    // Keep unqualified references when this workbook defines the same name.
    // Scope is resolved on the calling sheet; writing a built-in qualifier
    // would discard the binding both here and after moving the formula.
    names.defined_reducers = wb.defined_names().iter()
        .map(|(name, _, _)| name.to_ascii_uppercase())
        .filter(|name| is_group_reducer(name))
        .collect();
    names
}

/// Returns `true` when `raw` (with or without leading `=`) contains a structured or bare
/// reference to a table alias that must be rewritten to its sanitized OOXML `displayName`.
pub(crate) fn formula_needs_table_rewrite(raw: &str, formula_names: &FormulaNames) -> bool {
    if formula_names.table_rewrites.is_empty() {
        return false;
    }
    let text = raw.strip_prefix('=').unwrap_or(raw);
    let bytes = text.as_bytes();
    let len = bytes.len();
    #[inline]
    fn is_id_start(b: u8) -> bool {
        b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
    }
    #[inline]
    fn is_id_char(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80
    }
    let mut quote = 0u8;
    let mut bracket = 0usize;
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                quote = 0;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\'' {
                i += 1;
                if i < len {
                    i += text[i..].chars().next().map_or(1, char::len_utf8);
                }
                continue;
            }
            match b {
                b'[' => bracket += 1,
                b']' => bracket -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
            i += 1;
            continue;
        }
        if b == b'[' {
            bracket += 1;
            i += 1;
            continue;
        }
        if is_id_start(b) {
            let at_boundary = i == 0 || !(is_id_char(bytes[i - 1]) || bytes[i - 1] == b'$');
            if at_boundary {
                let mut j = i + 1;
                while j < len && is_id_char(bytes[j]) {
                    j += 1;
                }
                let mut k = j;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let is_call = k < len && bytes[k] == b'(';
                let ident = &text[i..j];
                let before_sheet_bang = bytes.get(j) == Some(&b'!');
                let after_sheet_bang = i > 0 && bytes[i - 1] == b'!';
                let after_ext_bracket = i > 0 && bytes[i - 1] == b']';
                let already_xl = ident.len() >= 3
                    && ident.as_bytes()[..3].eq_ignore_ascii_case(b"_XL");
                if !is_call
                    && !already_xl
                    && !before_sheet_bang
                    && !after_sheet_bang
                    && !after_ext_bracket
                    && formula_names.resolve_table_display(ident).is_some()
                {
                    if bytes.get(j) == Some(&b'[') {
                        return true;
                    }
                    let has_brackets = k < len && bytes[k] == b'[';
                    let in_col_range =
                        bytes.get(j) == Some(&b':') || (i > 0 && bytes[i - 1] == b':');
                    if !has_brackets
                        && !in_col_range
                        && formula_names.tables.iter().any(|t| t.eq_ignore_ascii_case(ident))
                    {
                        return true;
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    false
}

pub(crate) fn sheet_cells_need_table_rewrite(
    sheet: &crate::model::Sheet,
    formula_names: &FormulaNames,
) -> bool {
    if formula_names.table_rewrites.is_empty() {
        return false;
    }
    sheet
        .formula_cells()
        .any(|(_, view)| view.formula().is_some_and(|f| formula_needs_table_rewrite(f, formula_names)))
}

pub(crate) fn sheet_cf_needs_table_rewrite(
    sheet: &crate::model::Sheet,
    formula_names: &FormulaNames,
) -> bool {
    if formula_names.table_rewrites.is_empty() {
        return false;
    }
    sheet.cf.blocks.iter().any(|blk| {
        blk.rules.iter().any(|rule| match &rule.kind {
            crate::cf::CfKind::Expr { formula, .. } => {
                formula_needs_table_rewrite(formula, formula_names)
            }
            crate::cf::CfKind::CellIs { a, b, .. } => {
                formula_needs_table_rewrite(a, formula_names)
                    || formula_needs_table_rewrite(b, formula_names)
            }
            crate::cf::CfKind::Scale { points } => points.iter().any(|(c, _)| {
                c.kind == crate::cf::CfvoKind::Formula
                    && formula_needs_table_rewrite(&c.formula, formula_names)
            }),
            crate::cf::CfKind::Bar { min, max, .. } => {
                (min.kind == crate::cf::CfvoKind::Formula
                    && formula_needs_table_rewrite(&min.formula, formula_names))
                    || (max.kind == crate::cf::CfvoKind::Formula
                        && formula_needs_table_rewrite(&max.formula, formula_names))
            }
            crate::cf::CfKind::IconSet { thresholds, .. } => thresholds.iter().any(|c| {
                c.kind == crate::cf::CfvoKind::Formula
                    && formula_needs_table_rewrite(&c.formula, formula_names)
            }),
            _ => false,
        })
    })
}

pub(crate) fn sheet_dv_needs_table_rewrite(
    sheet: &crate::model::Sheet,
    formula_names: &FormulaNames,
) -> bool {
    if formula_names.table_rewrites.is_empty() {
        return false;
    }
    sheet.dv.iter().any(|dv| {
        formula_needs_table_rewrite(&dv.f1, formula_names)
            || formula_needs_table_rewrite(&dv.f2, formula_names)
    })
}

pub(crate) fn workbook_names_need_table_rewrite(
    wb: &crate::model::Workbook,
    formula_names: &FormulaNames,
) -> bool {
    if formula_names.table_rewrites.is_empty() {
        return false;
    }
    wb.names
        .iter()
        .any(|(_, _, f)| formula_needs_table_rewrite(f, formula_names))
}

pub(crate) fn workbook_has_rewritten_table_formulas(
    wb: &crate::model::Workbook,
    formula_names: &FormulaNames,
) -> bool {
    if formula_names.table_rewrites.is_empty() {
        return false;
    }
    workbook_names_need_table_rewrite(wb, formula_names)
        || wb.sheets.iter().any(|s| {
            sheet_cells_need_table_rewrite(s, formula_names)
                || sheet_cf_needs_table_rewrite(s, formula_names)
                || sheet_dv_needs_table_rewrite(s, formula_names)
        })
}

fn spill_ref_start(text: &str, hash: usize, last_squote: Option<(usize, usize)>) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut p = hash;
    while p > 0 && bytes[p - 1].is_ascii_digit() {
        p -= 1;
    }
    let row_bytes = &bytes[p..hash];
    if row_bytes.is_empty() || row_bytes.len() > 7 || row_bytes[0] == b'0' {
        return None;
    }
    let row_num: u32 = std::str::from_utf8(row_bytes).ok()?.parse().ok()?;
    if row_num == 0 || row_num > crate::sync::MAX_ROWS {
        return None;
    }
    if p > 0 && bytes[p - 1] == b'$' {
        p -= 1;
    }
    let col_end = p;
    while p > 0 && bytes[p - 1].is_ascii_alphabetic() {
        p -= 1;
    }
    if !col_letters_in_range(&text[p..col_end]) {
        return None;
    }
    if p > 0 && bytes[p - 1] == b'$' {
        p -= 1;
    }
    let ref_start = p;
    if ref_start > 0 && bytes[ref_start - 1] == b'!' {
        let bang = ref_start - 1;
        if bang > 0 && bytes[bang - 1] == b'\'' {
            let (sq_s, sq_e) = last_squote?;
            return (sq_e == bang).then_some(sq_s);
        }
        let mut q = bang;
        while q > 0 {
            let prev = text[..q].chars().next_back()?;
            if prev.is_alphanumeric() || matches!(prev, '_' | '.') {
                q -= prev.len_utf8();
            } else {
                break;
            }
        }
        if q == bang {
            return None;
        }
        if q > 0 && bytes[q - 1] == b']' {
            let mut bstart = q - 1;
            while bstart > 0 && bytes[bstart] != b'[' {
                bstart -= 1;
            }
            if bytes.get(bstart) == Some(&b'[') {
                q = bstart;
            }
        }
        if q > 0 {
            let before = text[..q].chars().next_back()?;
            if before.is_alphanumeric() || matches!(before, '_' | '.' | '$' | '\'') {
                return None;
            }
        }
        return Some(q);
    }
    if ref_start > 0 {
        let before = text[..ref_start].chars().next_back()?;
        if before.is_alphanumeric() || matches!(before, '_' | '.' | '$' | '\'') {
            return None;
        }
    }
    Some(ref_start)
}

/// 将溢出引用 `<ref>#`（如 `E1#`、`'My Sheet'!$A$1#`、`[1]Sheet1!A1#`）改写为 OOXML 文件形式
/// `_xlfn.ANCHORARRAY(<ref>)`，避免 Microsoft Excel 拒绝打开含裸 `#` 的 `.xlsx`。
fn rewrite_spill_to_anchorarray(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('#') {
        return std::borrow::Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut sq_start = 0usize;
    let mut last_squote: Option<(usize, usize)> = None;
    let mut bracket_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_dquote {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_dquote = false;
            }
            i += 1;
            continue;
        }
        if in_squote {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_squote = false;
                last_squote = Some((sq_start, i + 1));
            }
            i += 1;
            continue;
        }
        if bracket_depth > 0 {
            if b == b'\'' {
                i += 1;
                if i < bytes.len() {
                    i += text[i..].chars().next().map_or(1, char::len_utf8);
                }
                continue;
            }
            match b {
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_dquote = true,
            b'\'' => {
                in_squote = true;
                sq_start = i;
            }
            b'[' => bracket_depth += 1,
            b'#' => {
                let next_ok = !bytes
                    .get(i + 1)
                    .is_some_and(|&nb| nb.is_ascii_alphanumeric() || nb == b'_' || nb >= 0x80);
                if next_ok
                    && let Some(full_start) = spill_ref_start(text, i, last_squote)
                    && full_start >= copied
                {
                    let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 24));
                    buf.push_str(&text[copied..full_start]);
                    buf.push_str("_xlfn.ANCHORARRAY(");
                    buf.push_str(&text[full_start..i]);
                    buf.push(')');
                    copied = i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

fn has_anchorarray_call(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() < 14 {
        return false;
    }
    let mut i = 11usize;
    while i < b.len() {
        if b[i] == b'(' {
            let mut end = i;
            while end > 0 && b[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            if end >= 11 && b[end - 11..end].eq_ignore_ascii_case(b"anchorarray") {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// 将 OOXML 加载剥离 `_xlfn.` 后的 `ANCHORARRAY(<ref>)` 还原为公式模型形式 `<ref>#`。
fn rewrite_anchorarray_to_spill(text: &str) -> std::borrow::Cow<'_, str> {
    if !has_anchorarray_call(text) {
        return std::borrow::Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut bracket_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_dquote {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_dquote = false;
            }
            i += 1;
            continue;
        }
        if in_squote {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_squote = false;
            }
            i += 1;
            continue;
        }
        if bracket_depth > 0 {
            if b == b'\'' {
                i += 1;
                if i < bytes.len() {
                    i += text[i..].chars().next().map_or(1, char::len_utf8);
                }
                continue;
            }
            match b {
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dquote = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_squote = true;
            i += 1;
            continue;
        }
        if b == b'[' {
            bracket_depth += 1;
            i += 1;
            continue;
        }
        let boundary = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric()
                || matches!(bytes[i - 1], b'_' | b'.' | b'$')
                || bytes[i - 1] >= 0x80);
        if boundary
            && (b == b'A' || b == b'a')
            && bytes[i..].len() >= 13
            && bytes[i..i + 11].eq_ignore_ascii_case(b"anchorarray")
        {
            let mut open = i + 11;
            while open < bytes.len() && bytes[open].is_ascii_whitespace() {
                open += 1;
            }
            if bytes.get(open) == Some(&b'(') {
                // Find matching closing ')' tracking quotes/brackets/nested parens
                let mut j = open + 1;
                let mut depth = 1usize;
                let mut dq = false;
                let mut sq = false;
                let mut br = 0usize;
                let mut has_top_comma = false;
                while j < bytes.len() && depth > 0 {
                    let c = bytes[j];
                    if dq {
                        if c == b'"' {
                            if bytes.get(j + 1) == Some(&b'"') {
                                j += 2;
                                continue;
                            }
                            dq = false;
                        }
                        j += 1;
                        continue;
                    }
                    if sq {
                        if c == b'\'' {
                            if bytes.get(j + 1) == Some(&b'\'') {
                                j += 2;
                                continue;
                            }
                            sq = false;
                        }
                        j += 1;
                        continue;
                    }
                    if br > 0 {
                        if c == b'\'' {
                            j += 1;
                            if j < bytes.len() {
                                j += text[j..].chars().next().map_or(1, char::len_utf8);
                            }
                            continue;
                        }
                        match c {
                            b'[' => br += 1,
                            b']' => br -= 1,
                            _ => {}
                        }
                        j += 1;
                        continue;
                    }
                    match c {
                        b'"' => dq = true,
                        b'\'' => sq = true,
                        b'[' => br += 1,
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        b',' if depth == 1 => has_top_comma = true,
                        _ => {}
                    }
                    j += 1;
                }
                if depth == 0 && !has_top_comma {
                    let inner = text[open + 1..j].trim();
                    if !inner.is_empty() {
                        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
                        buf.push_str(&text[copied..i]);
                        // The formula grammar accepts a direct reference before '#'.
                        // Keep the definition itself intact when an Office save drops hints.
                        buf.push_str(&refs::name_reference_targets(inner));
                        buf.push('#');
                        copied = j + 1;
                        i = j + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// 保存前把公式写回 OOXML 的函数名形式（`normalize_formula` 剥前缀的逆操作）：
/// 新函数加 `_xlfn.`（FILTER/SORT 是 `_xlfn._xlws.`），LET/LAMBDA 的参数名加 `_xlpm.`，
/// 溢出引用 `<ref>#` 写为 `_xlfn.ANCHORARRAY(<ref>)`。
/// 只改引号与结构化引用方括号之外的标识符；已带前缀的不再重复加。传入的公式不带开头的 `=`。
pub fn add_fn_prefixes(text: &str) -> String {
    add_fn_prefixes_with_names(text, &FormulaNames::default())
}

/// 与 `add_fn_prefixes` 相同，额外把工作簿内裸表名（如 `SUM(Table1)`）规范为 OOXML 要求的
/// `Table1[]`（Excel 16 对不带 `[]` 的裸表名会直接报 `#NAME?`）。
pub(crate) fn add_fn_prefixes_with_names(text: &str, formula_names: &crate::FormulaNames) -> String {
    add_fn_prefixes_with_names_cow(text, formula_names).into_owned()
}

/// Zero-allocation fast path for `add_fn_prefixes_with_tables`: returns `Cow::Borrowed(text)`
/// when no `_xlfn.`/`_xlws.`/`_xlpm.`/`_xleta.` prefix, `ANCHORARRAY`, or bare table qualifier
/// needs to be inserted, and rewrites simple `_xlfn.`/`_xlws.`/table additions in one byte pass
/// without `Vec<char>`/`HashSet` allocations.
pub(crate) fn add_fn_prefixes_with_names_cow<'a>(
    text: &'a str,
    formula_names: &crate::FormulaNames,
) -> std::borrow::Cow<'a, str> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    if let std::borrow::Cow::Owned(stored) = crate::implicit_cells::ooxml_text(text) {
        return std::borrow::Cow::Owned(add_fn_prefixes_with_names(&stored, formula_names));
    }
    if let Some(stored) = crate::table::row_selectors(text, true) {
        return std::borrow::Cow::Owned(add_fn_prefixes_with_names(&stored, formula_names));
    }

    #[inline]
    fn is_id_start_byte(b: u8) -> bool {
        b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
    }

    #[inline]
    fn is_id_char_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80
    }

    enum FastEdit<'b> {
        Prefix(usize, &'static str),
        TableSuffix(usize),
        Replace(usize, usize, &'b str),
        ReplaceWithBrackets(usize, usize, &'b str),
    }

    let mut edits: Vec<FastEdit<'_>> = Vec::new();
    let mut quote: u8 = 0;
    let mut bracket: usize = 0;
    let mut i = 0usize;
    let len = bytes.len();

    while i < len {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                quote = 0;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\'' {
                i += 1;
                if i < len {
                    i += text[i..].chars().next().map_or(1, char::len_utf8);
                }
                continue;
            }
            match b {
                b'[' => bracket += 1,
                b']' => bracket -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
            i += 1;
            continue;
        }
        if b == b'[' {
            bracket += 1;
            i += 1;
            continue;
        }
        if b == b'#' {
            return std::borrow::Cow::Owned(qualify_formula(text, formula_names, true));
        }
        if is_id_start_byte(b) {
            // A non-ASCII whitespace character would be consumed as part
            // of the name by this ASCII-first scanner.
            if b >= 0x80 && text.is_char_boundary(i) && text[i..].starts_with(char::is_whitespace) {
                return std::borrow::Cow::Owned(qualify_formula(text, formula_names, true));
            }
            let at_boundary = i == 0 || !(is_id_char_byte(bytes[i - 1]) || bytes[i - 1] == b'$');
            if at_boundary {
                let mut j = i + 1;
                while j < len && is_id_char_byte(bytes[j]) {
                    if bytes[j] >= 0x80 && text.is_char_boundary(j) && text[j..].starts_with(char::is_whitespace) {
                        return std::borrow::Cow::Owned(qualify_formula(text, formula_names, true));
                    }
                    j += 1;
                }
                let mut k = j;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && bytes[k] >= 0x80 && text[k..].chars().next().is_some_and(char::is_whitespace) {
                    return std::borrow::Cow::Owned(qualify_formula(text, formula_names, true));
                }
                let is_call = k < len && bytes[k] == b'(';
                let ident = &text[i..j];
                if is_call {
                    if ident.len() <= 32 && ident.is_ascii() {
                        let mut up_buf = [0u8; 32];
                        for (dst, &src) in up_buf[..ident.len()].iter_mut().zip(ident.as_bytes()) {
                            *dst = src.to_ascii_uppercase();
                        }
                        let up = std::str::from_utf8(&up_buf[..ident.len()]).unwrap_or("");
                        let func = up.strip_prefix("_XLFN.").unwrap_or(up);
                        if matches!(func, "LET" | "LAMBDA" | "GROUPBY" | "PIVOTBY") {
                            return std::borrow::Cow::Owned(qualify_formula(text, formula_names, true));
                        }
                        if !up.starts_with("_XL") {
                            if XLWS_FUNCTIONS.contains(&up) {
                                edits.push(FastEdit::Prefix(i, "_xlfn._xlws."));
                            } else if XLFN_FUNCTIONS.binary_search(&up).is_ok() {
                                edits.push(FastEdit::Prefix(i, "_xlfn."));
                            }
                        }
                    }
                    if k != j {
                        edits.push(FastEdit::Replace(j, k, ""));
                    }
                } else if !formula_names.tables.is_empty() || !formula_names.table_rewrites.is_empty() {
                    let has_adjacent_bracket = bytes.get(j) == Some(&b'[');
                    let has_brackets = k < len && bytes[k] == b'[';
                    let before_sheet_bang = bytes.get(j) == Some(&b'!');
                    let after_sheet_bang = i > 0 && bytes[i - 1] == b'!';
                    let after_ext_bracket = i > 0 && bytes[i - 1] == b']';
                    let in_col_range =
                        bytes.get(j) == Some(&b':') || (i > 0 && bytes[i - 1] == b':');
                    let already_xl = ident.len() >= 3
                        && ident.as_bytes()[..3].eq_ignore_ascii_case(b"_XL");
                    if !already_xl && !before_sheet_bang && !after_sheet_bang && !after_ext_bracket {
                        if has_adjacent_bracket {
                            if let Some(target) = formula_names.resolve_table_display(ident) {
                                edits.push(FastEdit::Replace(i, j, target));
                            }
                        } else if !has_brackets
                            && !in_col_range
                            && formula_names.tables.iter().any(|t| t.eq_ignore_ascii_case(ident))
                        {
                            if let Some(target) = formula_names.resolve_table_display(ident) {
                                edits.push(FastEdit::ReplaceWithBrackets(i, j, target));
                            } else {
                                edits.push(FastEdit::TableSuffix(j));
                            }
                        }
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }

    if edits.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }

    let extra: usize = edits
        .iter()
        .map(|e| match e {
            FastEdit::Prefix(_, p) => p.len(),
            FastEdit::TableSuffix(_) => 2,
            FastEdit::Replace(s, e, t) => t.len().saturating_sub(e - s),
            FastEdit::ReplaceWithBrackets(s, e, t) => (t.len() + 2).saturating_sub(e - s),
        })
        .sum();
    let mut out = String::with_capacity(text.len() + extra);
    let mut copied = 0usize;
    for edit in edits {
        match edit {
            FastEdit::Prefix(pos, prefix) => {
                out.push_str(&text[copied..pos]);
                out.push_str(prefix);
                copied = pos;
            }
            FastEdit::TableSuffix(pos) => {
                out.push_str(&text[copied..pos]);
                out.push_str("[]");
                copied = pos;
            }
            FastEdit::Replace(start, end, target) => {
                out.push_str(&text[copied..start]);
                out.push_str(target);
                copied = end;
            }
            FastEdit::ReplaceWithBrackets(start, end, target) => {
                out.push_str(&text[copied..start]);
                out.push_str(target);
                out.push_str("[]");
                copied = end;
            }
        }
    }
    out.push_str(&text[copied..]);
    std::borrow::Cow::Owned(out)
}

fn qualify_formula(text: &str, formula_names: &crate::FormulaNames, qualify_reducers: bool) -> String {
    let stored = crate::table::row_selectors(text, true);
    let text = stored.as_deref().unwrap_or(text);
    let text = lambda_optional::encode(text);
    let chars: Vec<char> = text.chars().collect();
    let mask = formula_code_mask(&chars);
    let at_boundary = |i: usize| {
        i == 0 || !(formula_id_char(chars[i - 1]) || chars[i - 1] == '$')
    };
    // 标识符 [i, j) 及其后（跳过空白）是否紧跟左括号
    let ident_end = |i: usize| {
        let mut j = i;
        while j < chars.len() && mask[j] && formula_id_char(chars[j]) {
            j += 1;
        }
        j
    };
    let next_non_space = |mut k: usize| {
        while k < chars.len() && chars[k].is_whitespace() {
            k += 1;
        }
        k
    };

    // 1. 收集 LET / LAMBDA 的参数名：(name, scope, is_callable_lambda)
    let mut params: Vec<(String, std::ops::Range<usize>, bool)> = Vec::new();
    // A LET-bound function can itself receive another function as an argument.
    let mut named_lambdas = Vec::new();
    let mut named_calls = Vec::new();
    let mut callback_params = Vec::new();
    let mut protected_optionals = std::collections::HashSet::new();
    let mut group_reducers = std::collections::HashSet::new();
    let mut i = 0;
    while i < chars.len() {
        if mask[i] && formula_id_start(chars[i]) && at_boundary(i) {
            let j = ident_end(i);
            let name: String = chars[i..j].iter().collect::<String>().to_ascii_uppercase();
            let k = next_non_space(j);
            let function = name.strip_prefix("_XLFN.").unwrap_or(&name);
            if chars.get(k) == Some(&'(') && !named_lambdas.is_empty() {
                named_calls.push((i, k, name.clone()));
            }
            if qualify_reducers && k < chars.len() && chars[k] == '(' && matches!(function, "GROUPBY" | "PIVOTBY") {
                let args = formula_call_args(&chars, &mask, k);
                if let Some(&arg) = args.get(if function == "GROUPBY" { 2 } else { 3 }) {
                    mark_group_reducers(&chars, &mask, arg, &mut group_reducers);
                }
            }
            if k < chars.len() && chars[k] == '(' && (function == "LET" || function == "LAMBDA") {
                let args = formula_call_args(&chars, &mask, k);
                let n = args.len();
                for (idx, (s, e)) in args.iter().enumerate() {
                    let is_param = if function == "LET" { idx % 2 == 0 && idx + 1 < n } else { idx + 1 < n };
                    if !is_param {
                        continue;
                    }
                    let decl = chars[*s..*e].iter().collect::<String>();
                    let decl = decl.trim();
                    let p = if function == "LAMBDA" {
                        if lambda_optional::unprefix(decl, "_xlop._xlpm.").is_some() {
                            protected_optionals.insert(next_non_space(*s));
                        }
                        lambda_optional::unprefix(decl, "_xlop.").unwrap_or(decl)
                    } else { decl }.to_owned();
                    let valid = p.chars().next().is_some_and(formula_id_start)
                        && p.chars().all(formula_id_char)
                        && !p.to_ascii_lowercase().starts_with("_xlpm.");
                    if valid {
                        let initializer = (function == "LET")
                            .then(|| lambda_literal(&chars, &mask, args[idx + 1])).flatten();
                        let callable = function == "LET" && (initializer.is_some()
                            || formula_callable::expression_is_callable(&chars, &mask, args[idx + 1], &params));
                        params.push((p.clone(), *s..*e, callable));
                        // LET binds after evaluating the initializer. A LAMBDA parameter
                        // is in scope in the body, and neither binding escapes the call.
                        let first_use = if function == "LET" { idx + 2 } else { n - 1 };
                        if let (Some(first), Some(last)) = (args.get(first_use), args.last()) {
                            let binding = params.len();
                            if let Some(lambda) = initializer {
                                named_lambdas.push((lambda, binding));
                            }
                            if function == "LAMBDA" && is_known_builtin_func(&p.to_ascii_uppercase()) {
                                callback_params.push((i, next_non_space(last.1 + 1), idx, binding));
                            }
                            params.push((p, first.0..last.1, callable));
                        }
                    }
                }
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }

    for (lambda, after_lambda, arg_index, binding) in callback_params {
        let direct = (chars.get(after_lambda) == Some(&'(')).then_some(after_lambda);
        let named = named_lambdas.iter().find(|(start, _)| *start == lambda);
        let observed = named_calls.iter().filter_map(|(pos, open, name)| {
            let (_, owner) = named?;
            let param = &params[*owner];
            if !param.0.eq_ignore_ascii_case(name) || !param.1.contains(pos) {
                return None;
            }
            let nearest = params.iter().rposition(|(p, scope, _)| scope.contains(pos) && p.eq_ignore_ascii_case(name));
            (nearest == Some(*owner)).then_some(*open)
        });
        let mut sites = direct.into_iter().chain(observed).peekable();
        let callable = sites.peek().is_some() && sites.all(|open| {
            let args = formula_call_args(&chars, &mask, open);
            let Some(&arg) = args.get(arg_index) else { return false; };
            formula_callable::expression_is_callable(&chars, &mask, arg, &params)
        });
        params[binding].2 = callable;
    }

    // 2. 重写
    let mut out = String::with_capacity(text.len() + 16);
    let mut i = 0;
    while i < chars.len() {
        if mask[i] && formula_id_start(chars[i]) && at_boundary(i) {
            let j = ident_end(i);
            let name: String = chars[i..j].iter().collect();
            let upper = name.to_ascii_uppercase();
            let k = next_non_space(j);
            let is_call = k < chars.len() && chars[k] == '(';
            let has_adjacent_bracket = chars.get(j) == Some(&'[');
            let has_brackets = k < chars.len() && chars[k] == '[';
            // `Sheet!A1` 的表名、`Sheet1!x` 的工作表作用域名称、`A:C` 整列引用里的列字母都不是参数名
            let before_sheet_bang = chars.get(j) == Some(&'!');
            let after_sheet_bang = i > 0 && chars[i - 1] == '!';
            let after_ext_bracket = i > 0 && chars[i - 1] == ']';
            let in_col_range = chars.get(j) == Some(&':') || (i > 0 && chars[i - 1] == ':');
            let matched_param = if !has_brackets && !before_sheet_bang && !after_sheet_bang && !in_col_range {
                params
                    .iter()
                    .rev()
                    .find(|(p, scope, _)| scope.contains(&i) && p.eq_ignore_ascii_case(&name))
            } else {
                None
            };
            // Inside LET/LAMBDA, a call `MAX(...)` / `SORT(...)` to a known built-in function
            // must NOT be prefixed as `_xlpm.MAX(...)` unless the parameter itself is a bound
            // LAMBDA shadowing that name (e.g. `LET(f, LAMBDA(v, v*2), f(3))`).
            let is_param = match matched_param {
                Some((_, _, callable)) => {
                    if is_call && is_known_builtin_func(&upper) && !*callable {
                        false
                    } else {
                        true
                    }
                }
                None => false,
            };
            let mut emitted_name: Option<&str> = None;
            let mut qualify_bare_table = false;
            if protected_optionals.contains(&i) {
                let name = &name["_xlop._xlpm.".len()..];
                // A loaded optional callback can retain an explicit local binding.
                out.push_str("_xlop.");
                out.push_str(name);
                i = j;
                continue;
            } else if upper.starts_with("_XL") {
                // 已经是文件形式
            } else if is_param {
                out.push_str("_xlpm.");
            } else if group_reducers.contains(&i) && !formula_names.defined_reducers.contains(&upper) {
                if XLWS_FUNCTIONS.contains(&upper.as_str()) {
                    out.push_str("_xleta._xlfn._xlws.");
                } else if XLFN_FUNCTIONS.binary_search(&upper.as_str()).is_ok() {
                    out.push_str("_xleta._xlfn.");
                } else {
                    out.push_str("_xleta.");
                }
            } else if is_call && XLWS_FUNCTIONS.contains(&upper.as_str()) {
                out.push_str("_xlfn._xlws.");
            } else if is_call && XLFN_FUNCTIONS.binary_search(&upper.as_str()).is_ok() {
                out.push_str("_xlfn.");
            } else if has_adjacent_bracket
                && !is_call
                && !before_sheet_bang
                && !after_sheet_bang
                && !after_ext_bracket
                && let Some(target) = formula_names.resolve_table_display(&name)
            {
                emitted_name = Some(target);
            } else if !formula_names.tables.is_empty()
                && !is_call
                && !has_brackets
                && !before_sheet_bang
                && !after_sheet_bang
                && !after_ext_bracket
                && !in_col_range
                && formula_names.tables.iter().any(|t| t.eq_ignore_ascii_case(&name))
            {
                emitted_name = formula_names.resolve_table_display(&name);
                qualify_bare_table = true;
            }
            out.push_str(emitted_name.unwrap_or(&name));
            if qualify_bare_table {
                out.push_str("[]");
            }
            // Excel treats a space here as the intersection operator.
            i = if is_call { k } else { j };
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    match rewrite_spill_to_anchorarray(&out) {
        std::borrow::Cow::Borrowed(_) => out,
        std::borrow::Cow::Owned(rewritten) => rewritten,
    }
}

/// 把公式按引号切成 `(是否在引号内, 片段)`。
///
/// Excel 的引号规则：`"` 包住字符串，串内用 `""` 表示一个引号；
/// `'` 包住工作表名/外部工作簿名，串内用 `''` 表示一个引号。
/// 所有「改写公式」的步骤都必须只动引号外的片段——引号里是数据，不是公式。
pub fn split_quoted(text: &str) -> Vec<(bool, &str)> {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'"') && !bytes.contains(&b'\'') {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![(false, text)]
        };
    }
    let mut out: Vec<(bool, &str)> = Vec::new();
    let mut quote: Option<u8> = None;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            None if b == b'"' || b == b'\'' => {
                if i > start {
                    out.push((false, &text[start..i]));
                }
                quote = Some(b);
                start = i;
            }
            Some(q) if b == q => {
                if bytes.get(i + 1) == Some(&q) {
                    i += 2; // `""` / `''`：成对跳过，仍在串内
                    continue;
                }
                let end = i + 1;
                out.push((true, &text[start..end]));
                quote = None;
                start = end;
            }
            _ => {}
        }
        i += 1;
    }
    if start < text.len() {
        out.push((quote.is_some(), &text[start..]));
    }
    out
}

#[cfg(test)]
/// 整列引用 `A:C`（可带表名前缀）在 OOXML 里不带行号，
/// 加载时改写成 `$A$1:$C$1048576`，求值时再按实际使用范围裁剪。
pub(crate) fn expand_whole_cols(text: &str) -> String {
    expand_whole_cols_cow(text).into_owned()
}

pub(crate) fn expand_whole_cols_cow(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(':') {
        return std::borrow::Cow::Borrowed(text);
    }
    let segs = split_quoted(text);
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut offset = 0usize;
    for (in_quote, seg) in segs {
        if !in_quote {
            let bytes = seg.as_bytes();
            let mut i = 0usize;
            let mut bracket_depth = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'[' {
                    bracket_depth += 1;
                } else if b == b']' {
                    bracket_depth = bracket_depth.saturating_sub(1);
                }
                let boundary = bracket_depth == 0
                    && (i == 0
                        || !(bytes[i - 1].is_ascii_alphanumeric()
                            || matches!(bytes[i - 1], b'$' | b'.' | b'_')));
                if boundary
                    && (b == b'$' || b.is_ascii_alphabetic())
                    && let Some((end, first, second)) = match_cols_bytes(seg, i)
                {
                    let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 24));
                    buf.push_str(&text[copied..offset + i]);
                    buf.push('$');
                    buf.push_str(first);
                    buf.push_str("$1:$");
                    buf.push_str(second);
                    buf.push_str("$1048576");
                    copied = offset + end;
                    i = end;
                    continue;
                }
                i += 1;
            }
        }
        offset += seg.len();
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// 整行引用 `1:3` / `$1:$3` 的匹配。返回 (结束字节下标, 起始行, 结束行, 是否绝对行)。
pub(crate) fn match_rows_bytes(bytes: &[u8], i: usize) -> Option<(usize, u32, u32, bool, bool)> {
    let mut j = i;
    let a_abs = bytes.get(j) == Some(&b'$');
    if a_abs {
        j += 1;
    }
    let start = j;
    while j < bytes.len() && bytes[j].is_ascii_digit() && j - start < 7 {
        j += 1;
    }
    if j == start || bytes.get(j) != Some(&b':') {
        return None;
    }
    let first: u32 = std::str::from_utf8(&bytes[start..j]).ok()?.parse().ok()?;
    j += 1;
    let b_abs = bytes.get(j) == Some(&b'$');
    if b_abs {
        j += 1;
    }
    let start2 = j;
    while j < bytes.len() && bytes[j].is_ascii_digit() && j - start2 < 7 {
        j += 1;
    }
    if j == start2 {
        return None;
    }
    let second: u32 = std::str::from_utf8(&bytes[start2..j]).ok()?.parse().ok()?;
    // `1:3` 后面不能紧跟字母/数字/`$`/`(`/`!`，否则不是完整的整行引用（如数字表名三维区间 1:3!A1）。
    if let Some(&next) = bytes.get(j)
        && (next.is_ascii_alphanumeric() || matches!(next, b'$' | b'(' | b'!'))
    {
        return None;
    }
    if first == 0 || second == 0 {
        return None;
    }
    Some((j, first, second, a_abs, b_abs))
}

#[cfg(test)]
/// 整行/整列引用在解析前临时展开（模型与 OOXML 保留 `1:3`、`A:C` 原文，求值时再按实际使用区裁剪）。
pub(crate) fn expand_whole_rows(text: &str) -> String {
    expand_whole_rows_cow(text).into_owned()
}

pub(crate) fn expand_whole_rows_cow(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(':') {
        return std::borrow::Cow::Borrowed(text);
    }
    let segs = split_quoted(text);
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut offset = 0usize;
    for (in_quote, seg) in segs {
        if !in_quote {
            let bytes = seg.as_bytes();
            let mut i = 0usize;
            let mut bracket_depth = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'[' {
                    bracket_depth += 1;
                } else if b == b']' {
                    bracket_depth = bracket_depth.saturating_sub(1);
                }
                let boundary = bracket_depth == 0
                    && (i == 0
                        || !(bytes[i - 1].is_ascii_alphanumeric()
                            || matches!(bytes[i - 1], b'$' | b'.' | b'_')));
                if boundary
                    && (b == b'$' || b.is_ascii_digit())
                    && let Some((end, a, b_row, a_abs, b_abs)) = match_rows_bytes(bytes, i)
                {
                    let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 24));
                    buf.push_str(&text[copied..offset + i]);
                    use std::fmt::Write;
                    let da = if a_abs { "$" } else { "" };
                    let db = if b_abs { "$" } else { "" };
                    let _ = write!(buf, "A{da}{a}:XFD{db}{b_row}");
                    copied = offset + end;
                    i = end;
                    continue;
                }
                i += 1;
            }
        }
        offset += seg.len();
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            match expand_whole_cols_cow(&buf) {
                std::borrow::Cow::Borrowed(_) => std::borrow::Cow::Owned(buf),
                std::borrow::Cow::Owned(both) => std::borrow::Cow::Owned(both),
            }
        }
        None => expand_whole_cols_cow(text),
    }
}

/// Excel's user-facing formula text, with file-format qualifiers removed.
pub fn normalize_formula(text: &str) -> String {
    let canonical = if text.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"[_xlpm.")) {
        lambda_optional::encode(text)
    } else { std::borrow::Cow::Borrowed(text) };
    normalize_formula_impl(&canonical, false).into_owned()
}

/// Decode an OOXML formula for calculation and subsequent serialization.
/// A qualified callback and a worksheet function can share the same spelling.
pub fn formula_from_ooxml(text: &str) -> String {
    normalize_formula_cow(text).into_owned()
}

pub(crate) fn normalize_formula_cow(text: &str) -> std::borrow::Cow<'_, str> {
    if let Some(display) = crate::table::row_selectors(text, false) {
        return std::borrow::Cow::Owned(normalize_formula_impl(&display, true).into_owned());
    }
    normalize_formula_impl(text, true)
}

fn normalize_formula_impl(text: &str, preserve_bindings: bool) -> std::borrow::Cow<'_, str> {
    let has_xl = text.as_bytes().contains(&b'_')
        && text.as_bytes().windows(3).any(|w| w.eq_ignore_ascii_case(b"_xl"));
    let stripped = if has_xl {
        strip_file_qualifiers(text, preserve_bindings)
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    match rewrite_anchorarray_to_spill(&stripped) {
        std::borrow::Cow::Borrowed(_) => stripped,
        std::borrow::Cow::Owned(rewritten) => std::borrow::Cow::Owned(rewritten),
    }
}

fn strip_file_qualifiers(text: &str, preserve_bindings: bool) -> std::borrow::Cow<'_, str> {
    let chars: Vec<char> = text.chars().collect();
    let mask = formula_code_mask(&chars);
    let track_bindings = preserve_bindings
        && text.as_bytes().windows(6).any(|w| w.eq_ignore_ascii_case(b"_xlpm.") || w.eq_ignore_ascii_case(b"_xlop."));
    let optionals = if text.as_bytes().windows(6).any(|w| w.eq_ignore_ascii_case(b"_xlop.")) {
        lambda_optional::declarations(&chars, &mask)
    } else { Vec::new() };
    // It is safe to hide a local qualifier only if every use is bound and the
    // formula does not also use that spelling for a workbook name.
    let mut protected = std::collections::HashSet::new();
    let mut local_scopes = std::collections::HashMap::<String, Vec<std::ops::Range<usize>>>::new();
    let mut prefixes = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !mask[i] || !formula_id_start(chars[i])
            || (i > 0 && (formula_id_char(chars[i - 1]) || chars[i - 1] == '$'))
        {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && mask[i] && formula_id_char(chars[i]) {
            i += 1;
        }
        let next = chars[i..].iter().find(|c| !c.is_whitespace());
        if matches!(next, Some('!' | '[')) || (start > 0 && chars[start - 1] == '!') {
            continue;
        }
        let is_call = next == Some(&'(');
        if chars[start] != '_' && !track_bindings {
            continue;
        }
        let token = chars[start..i].iter().collect::<String>().to_ascii_uppercase();
        if track_bindings {
            let function = token.strip_prefix("_XLFN.").unwrap_or(&token);
            if is_call && matches!(function, "LET" | "LAMBDA") {
                let open = i + chars[i..].iter().take_while(|c| c.is_whitespace()).count();
                let args = formula_call_args(&chars, &mask, open);
                if let Some(&(_, end)) = args.last() {
                    for (pos, &(s, e)) in args.iter().take(args.len() - 1).enumerate() {
                        if function == "LET" && pos % 2 != 0 { continue; }
                        let decl: String = chars[s..e].iter().collect();
                        let decl = decl.trim().to_ascii_uppercase();
                        let name = decl.strip_prefix("_XLOP.").unwrap_or(&decl);
                        let name = name.strip_prefix("_XLPM.").unwrap_or(name);
                        let scopes = local_scopes.entry(name.to_owned()).or_default();
                        scopes.push(s..e);
                        let first_use = if function == "LET" { pos + 2 } else { args.len() - 1 };
                        if let Some(&(first, _)) = args.get(first_use) { scopes.push(first..end); }
                    }
                }
            }
            if !token.starts_with("_XLPM.") && !token.starts_with("_XLOP.") {
                protected.insert(token.clone());
            }
        }
        if token.starts_with("_XLOP.") && optionals.binary_search(&(start, i)).is_ok() {
            let prefix = if token.starts_with("_XLOP._XLPM.") { 12 } else { 6 };
            prefixes.push((start, start + prefix, Some(token[prefix..].to_owned()), Some(i)));
            continue;
        }
        let local = token.strip_prefix("_XLPM.");
        let eta = token.strip_prefix("_XLETA.");
        if preserve_bindings && let Some(name) = local && is_known_builtin_func(name) {
            // Raw SUM, _xlpm.SUM and _xleta.SUM can coexist in the same input.
            // Keep the explicit local declaration and uses distinct from both.
            continue;
        }
        // An explicitly qualified reducer still means the built-in when a
        // same-named LET binding or workbook name is visible at this call.
        if eta.is_some() && preserve_bindings {
            continue;
        }
        let mut name = local.or(eta).unwrap_or(&token);
        if local.is_none() {
            while let Some(inner) = name.strip_prefix("_XLFN.")
                .or_else(|| name.strip_prefix("_XLWS."))
                .or_else(|| name.strip_prefix("_XLUDF."))
            {
                name = inner;
            }
        }
        if !name.chars().next().is_some_and(formula_id_start) {
            continue;
        }
        if track_bindings && is_call && is_known_builtin_func(name) {
            protected.insert(name.to_owned());
        }
        if token.len() != name.len() && (local.is_some() || eta.is_some() || is_call) {
            // All removed prefixes are ASCII, so their byte and character lengths agree.
            prefixes.push((start, start + token.len() - name.len(), local.map(str::to_owned), None));
        }
    }
    if prefixes.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    if track_bindings {
        for (start, _, name, _) in &prefixes {
            if let Some(name) = name
                && !local_scopes.get(name).is_some_and(|ranges| ranges.iter().any(|r| r.contains(start)))
            {
                protected.insert(name.clone());
            }
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, end, local, optional_end) in prefixes {
        if let Some(last) = optional_end {
            out.extend(&chars[copied..start]);
            out.push('[');
            if local.as_ref().is_some_and(|name| protected.contains(name)) { out.push_str("_xlpm."); }
            out.extend(&chars[end..last]);
            out.push(']');
            copied = last;
            continue;
        }
        // Retain the declaration and every explicitly local use of a colliding
        // name, including definitions whose eventual callers are in other cells.
        if local.as_ref().is_some_and(|name| protected.contains(name)) {
            continue;
        }
        out.extend(&chars[copied..start]);
        copied = end;
    }
    if copied == 0 {
        return std::borrow::Cow::Borrowed(text);
    }
    out.extend(&chars[copied..]);
    std::borrow::Cow::Owned(out)
}

/// Replace structured table references with shape-equivalent A1 placeholders (`A1` for `@`/`#This Row`,
/// `A1:A2` for column/table ranges) strictly for dynamic-array AST shape analysis.
fn replace_structured_for_shape(body: &str) -> std::borrow::Cow<'_, str> {
    if !body.contains('[') {
        return std::borrow::Cow::Borrowed(body);
    }
    let mut out = String::with_capacity(body.len());
    let mut changed = false;
    for (in_quote, seg) in split_quoted(body) {
        if in_quote || !seg.contains('[') {
            out.push_str(seg);
            continue;
        }
        let bytes = seg.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                // Find balanced closing bracket (respecting structured-ref `'` escapes)
                let mut depth = 0usize;
                let mut j = i;
                while j < bytes.len() {
                    if bytes[j] == b'\'' {
                        j += 1;
                        if j < bytes.len() {
                            j += seg[j..].chars().next().map_or(1, char::len_utf8);
                        }
                        continue;
                    }
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth = depth.saturating_sub(1);
                            j += 1;
                            if depth == 0 {
                                break;
                            }
                            continue;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if depth == 0 && j > i + 1 {
                    let after = seg[j..].trim_start();
                    let looks_ext = after.starts_with('!')
                        || after.starts_with('\'')
                        || after.chars().next().is_some_and(|ch| ch.is_alphabetic() || ch == '_');
                    if !looks_ext {
                        let inner = &seg[i + 1..j - 1];
                        let trimmed_inner = inner.trim();
                        let is_this_row = trimmed_inner.starts_with('@')
                            || inner
                                .as_bytes()
                                .windows(9)
                                .any(|w| w.eq_ignore_ascii_case(b"#THIS ROW"));
                        let is_multi_col = !is_this_row
                            && (trimmed_inner.is_empty()
                                || trimmed_inner.contains("]:[")
                                || trimmed_inner.eq_ignore_ascii_case("#DATA")
                                || trimmed_inner.eq_ignore_ascii_case("#ALL")
                                || trimmed_inner.eq_ignore_ascii_case("#HEADERS")
                                || trimmed_inner.eq_ignore_ascii_case("#TOTALS"));
                        // Strip any immediately preceding table identifier written into `out`
                        let mut trim_len = out.len();
                        while trim_len > 0 {
                            let ch = out[..trim_len].chars().next_back().unwrap();
                            if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '\\') {
                                trim_len -= ch.len_utf8();
                            } else {
                                break;
                            }
                        }
                        out.truncate(trim_len);
                        out.push_str(if is_this_row {
                            "A1"
                        } else if is_multi_col {
                            "A1:B2"
                        } else {
                            "A1:A2"
                        });
                        changed = true;
                        i = j;
                        continue;
                    }
                }
            }
            let ch = seg[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    if changed {
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(body)
    }
}

#[inline]
fn is_native_dynamic_fn_name(up: &str) -> bool {
    matches!(
        up,
        "FILTER"
            | "SORT"
            | "SORTBY"
            | "UNIQUE"
            | "SEQUENCE"
            | "RANDARRAY"
            | "VSTACK"
            | "HSTACK"
            | "TAKE"
            | "DROP"
            | "CHOOSEROWS"
            | "CHOOSECOLS"
            | "TOCOL"
            | "TOROW"
            | "WRAPROWS"
            | "WRAPCOLS"
            | "EXPAND"
            | "TEXTSPLIT"
            | "GROUPBY"
            | "PIVOTBY"
            | "MAP"
            | "SCAN"
            | "BYROW"
            | "BYCOL"
            | "MAKEARRAY"
            | "ANCHORARRAY"
            | "REGEXEXTRACT"
    )
}

#[inline]
fn is_array_returning_fn_name(up: &str) -> bool {
    matches!(
        up,
        "TRANSPOSE"
            | "MMULT"
            | "MINVERSE"
            | "FREQUENCY"
            | "LINEST"
            | "LOGEST"
            | "TREND"
            | "GROWTH"
            | "MODE.MULT"
    )
}

/// Fast zero-alloc check for formulas containing none of `:`, `{`, `#`, `[`.
/// Returns `true` if the formula definitely cannot require dynamic metadata.
fn fast_no_range_is_scalar(body: &str) -> bool {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut quote: u8 = 0;
    while i < len {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let boundary = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'_' | b'.' | b'$')
                    || bytes[i - 1] >= 0x80);
            let mut j = i + 1;
            while j < len
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'.')
            {
                j += 1;
            }
            if boundary && j < len && bytes[j] < 0x80 {
                let mut k = j;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && bytes[k] == b'(' {
                    let ident = &bytes[i..j];
                    if ident.len() <= 36 {
                        let mut up_buf = [0u8; 36];
                        for (dst, &src) in up_buf[..ident.len()].iter_mut().zip(ident) {
                            *dst = src.to_ascii_uppercase();
                        }
                        let raw_up = std::str::from_utf8(&up_buf[..ident.len()]).unwrap_or("");
                        let up = raw_up
                            .strip_prefix("_XLFN._XLWS.")
                            .or_else(|| raw_up.strip_prefix("_XLFN."))
                            .unwrap_or(raw_up);
                        if is_native_dynamic_fn_name(up) || is_array_returning_fn_name(up) {
                            return false;
                        }
                    }
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    true
}

#[inline]
fn parse_a1_ref_at(bytes: &[u8], start: usize) -> Option<(usize, u32, u32)> {
    let len = bytes.len();
    let mut i = start;
    if i < len && bytes[i] == b'$' {
        i += 1;
    }
    let col_start = i;
    let mut col = 0u32;
    while i < len && bytes[i].is_ascii_alphabetic() && i - col_start < 3 {
        col = col * 26 + u32::from(bytes[i].to_ascii_uppercase() - b'A' + 1);
        i += 1;
    }
    if i == col_start || !(1..=16_384).contains(&col) {
        return None;
    }
    if i < len && bytes[i] == b'$' {
        i += 1;
    }
    if i >= len || !(b'1'..=b'9').contains(&bytes[i]) {
        return None;
    }
    let mut row = 0u32;
    while i < len && bytes[i].is_ascii_digit() {
        row = row.checked_mul(10)?.checked_add(u32::from(bytes[i] - b'0'))?;
        if row > 1_048_576 {
            return None;
        }
        i += 1;
    }
    if row == 0 {
        return None;
    }
    if let Some(&next) = bytes.get(i)
        && (next.is_ascii_alphanumeric()
            || matches!(next, b'_' | b'.' | b'$' | b'(' | b'!')
            || next >= 0x80)
    {
        return None;
    }
    Some((i, row, col))
}

#[inline]
fn parse_whole_row_range_at(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let len = bytes.len();
    let mut i = start;
    if i < len && bytes[i] == b'$' {
        i += 1;
    }
    if i >= len || !(b'1'..=b'9').contains(&bytes[i]) {
        return None;
    }
    let mut r1 = 0u32;
    while i < len && bytes[i].is_ascii_digit() {
        r1 = r1.checked_mul(10)?.checked_add(u32::from(bytes[i] - b'0'))?;
        if r1 > 1_048_576 {
            return None;
        }
        i += 1;
    }
    if i >= len || bytes[i] != b':' {
        return None;
    }
    i += 1;
    if i < len && bytes[i] == b'$' {
        i += 1;
    }
    if i >= len || !(b'1'..=b'9').contains(&bytes[i]) {
        return None;
    }
    let mut r2 = 0u32;
    while i < len && bytes[i].is_ascii_digit() {
        r2 = r2.checked_mul(10)?.checked_add(u32::from(bytes[i] - b'0'))?;
        if r2 > 1_048_576 {
            return None;
        }
        i += 1;
    }
    if let Some(&next) = bytes.get(i)
        && (next.is_ascii_alphanumeric()
            || matches!(next, b'_' | b'.' | b'$' | b'(' | b'!' | b':')
            || next >= 0x80)
    {
        return None;
    }
    Some((i, r1 != r2))
}

/// Canonicalize a formula into a shape-equivalent key for `formula_needs_dynamic_meta` caching.
/// Preserves exact `(multi_row, multi_col)` range shapes, function names, operators, and
/// whitespace (intersection operator) while collapsing cell coordinates, sheet qualifiers,
/// and string literal contents. Returns `false` on exotic constructs so the caller runs
/// exact parsing directly.
pub(crate) fn canonicalize_dynamic_meta_shape(body: &str, out: &mut String) -> bool {
    out.clear();
    if body.len() > 256 {
        return false;
    }
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        match b {
            b'[' | b'{' | b'#' | b'@' => return false,
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                out.push_str("\"\"");
            }
            b'\'' => {
                if out.ends_with(':') {
                    return false;
                }
                i += 1;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b':' {
                        return false; // 3D sheet range `'S1:S2'!`
                    }
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed || bytes.get(i) != Some(&b'!') {
                    return false;
                }
                i += 1;
                out.push_str("S!");
            }
            b' ' | b'\t' | b'\r' | b'\n' => {
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                out.push(' ');
            }
            _ => {
                let prev_is_boundary = i == 0
                    || !(bytes[i - 1].is_ascii_alphanumeric()
                        || matches!(bytes[i - 1], b'_' | b'.' | b'$' | b':')
                        || bytes[i - 1] >= 0x80);
                if prev_is_boundary && (b == b'$' || b.is_ascii_alphabetic()) {
                    if let Some((end1, r1, c1)) = parse_a1_ref_at(bytes, i) {
                        if bytes.get(end1) == Some(&b':') {
                            let Some((end2, r2, c2)) = parse_a1_ref_at(bytes, end1 + 1) else {
                                return false;
                            };
                            if bytes.get(end2) == Some(&b':') {
                                return false;
                            }
                            let shape = match (r1 != r2, c1 != c2) {
                                (false, false) => "A1:A1",
                                (true, false) => "A1:A2",
                                (false, true) => "A1:B1",
                                (true, true) => "A1:B2",
                            };
                            out.push_str(shape);
                            i = end2;
                            continue;
                        }
                        out.push_str("A1");
                        i = end1;
                        continue;
                    }
                    if let Some((end, c1, c2)) = match_cols_bytes(body, i) {
                        if bytes.get(end) == Some(&b':') {
                            return false;
                        }
                        if c1.eq_ignore_ascii_case(c2) {
                            out.push_str("A1:A2");
                        } else {
                            out.push_str("A1:B2");
                        }
                        i = end;
                        continue;
                    }
                }
                if prev_is_boundary && (b == b'$' || (b'1'..=b'9').contains(&b)) {
                    if let Some((end, multi_row)) = parse_whole_row_range_at(bytes, i) {
                        out.push_str(if multi_row { "A1:B2" } else { "A1:B1" });
                        i = end;
                        continue;
                    }
                }
                if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
                    let start = i;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric()
                            || bytes[i] == b'_'
                            || bytes[i] == b'.'
                            || bytes[i] >= 0x80)
                    {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'!') {
                        if out.ends_with(':') {
                            return false;
                        }
                        out.push_str("S!");
                        i += 1;
                        continue;
                    }
                    if bytes.get(i) == Some(&b':') {
                        return false;
                    }
                    let token = &body[start..i];
                    if token.is_ascii() {
                        for &tb in token.as_bytes() {
                            out.push(tb.to_ascii_uppercase() as char);
                        }
                    } else {
                        return false;
                    }
                    continue;
                }
                if b == b':' {
                    return false;
                }
                if b < 0x80 {
                    out.push(b as char);
                    i += 1;
                } else {
                    return false;
                }
            }
        }
    }
    true
}

fn formula_needs_dynamic_meta_exact(body: &str) -> bool {
    let norm = normalize_formula_cow(body);
    let encoded = lambda_optional::encode(&norm);
    let shaped = replace_structured_for_shape(&encoded);
    let Ok(node) = crate::formula::parse(&shaped) else {
        return false;
    };
    if crate::implicit_cells::has_implicit(&node)
        && crate::implicit_cells::ordinary_form(&node).is_some()
    {
        return false; // `=@ROW(A1:A5)`: stored without `@` as an ordinary formula.
    }
    fn arg_accepts_range(up: &str, idx: usize) -> bool {
        match up {
            "SUM" | "AVERAGE" | "AVERAGEA" | "COUNT" | "COUNTA" | "COUNTBLANK" | "MAX" | "MAXA"
            | "MIN" | "MINA" | "PRODUCT" | "MEDIAN" | "MODE" | "MODE.SNGL" | "MODE.MULT"
            | "STDEV" | "STDEV.S" | "STDEV.P" | "STDEVP" | "STDEVA" | "STDEVPA" | "VAR"
            | "VAR.S" | "VAR.P" | "VARP" | "VARA" | "VARPA" | "AVEDEV" | "DEVSQ" | "GEOMEAN"
            | "HARMEAN" | "SUMSQ" | "SUMPRODUCT" | "KURT" | "SKEW" | "SKEW.P" | "SUBTOTAL"
            | "AGGREGATE" | "NPV" | "IRR" | "MIRR" | "XNPV" | "XIRR" | "CONCAT" | "TEXTJOIN"
            | "CORREL" | "PEARSON" | "RSQ" | "SLOPE" | "INTERCEPT" | "STEYX" | "COVAR"
            | "COVARIANCE.P" | "COVARIANCE.S" | "COVARIANCE" | "SUMX2MY2" | "SUMX2PY2"
            | "SUMXMY2" | "CHISQ.TEST" | "CHITEST" | "F.TEST" | "FTEST" | "T.TEST" | "TTEST"
            | "Z.TEST" | "ZTEST" | "PROB" | "TRIMMEAN" | "AND" | "OR" | "XOR" | "DSUM"
            | "DAVERAGE" | "DCOUNT" | "DCOUNTA" | "DGET" | "DMAX" | "DMIN" | "DPRODUCT"
            | "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP" | "ROWS" | "COLUMNS" | "AREAS"
            | "SHEETS" | "FREQUENCY" | "LINEST" | "LOGEST" | "TREND" | "GROWTH" | "MMULT"
            | "MDETERM" | "MINVERSE" | "TRANSPOSE" | "ARRAYTOTEXT" | "PERCENTOF" | "FVSCHEDULE"
            | "FORECAST" | "FORECAST.LINEAR" | "FORECAST.ETS" | "FORECAST.ETS.CONFINT"
            | "FORECAST.ETS.SEASONALITY" | "FORECAST.ETS.STAT" | "SERIESSUM" | "MULTINOMIAL"
            | "GCD" | "LCM" | "GETPIVOTDATA" | "ISREF" | "SHEET" | "TYPE" | "TABLE" | "LET"
            | "LAMBDA" | "REDUCE" | "__CALL__" => true,
            "VLOOKUP" | "HLOOKUP" | "MATCH" | "XMATCH" | "RANK" | "RANK.EQ" | "RANK.AVG"
            | "CELL" => idx == 1,
            "XLOOKUP" | "LOOKUP" => idx == 1 || idx == 2,
            "INDEX" | "COUNTIF" | "LARGE" | "SMALL" | "PERCENTILE" | "PERCENTILE.INC"
            | "PERCENTILE.EXC" | "QUARTILE" | "QUARTILE.INC" | "QUARTILE.EXC" | "PERCENTRANK"
            | "PERCENTRANK.INC" | "PERCENTRANK.EXC" | "OFFSET" => idx == 0,
            "SUMIF" | "AVERAGEIF" => idx == 0 || idx == 2,
            "SUMIFS" | "AVERAGEIFS" | "MAXIFS" | "MINIFS" => idx == 0 || idx % 2 == 1,
            "COUNTIFS" => idx % 2 == 0,
            "NETWORKDAYS" | "WORKDAY" => idx == 2,
            "NETWORKDAYS.INTL" | "WORKDAY.INTL" => idx == 3,
            "IF" | "CHOOSE" => idx >= 1,
            _ => false,
        }
    }
    /// Returns `Some((multi_row, multi_col))` when a node's 2D extent is statically known.
    fn node_shape(n: &crate::formula::Node) -> Option<(bool, bool)> {
        use crate::formula::Node;
        match n {
            Node::Range(a, b) => Some((a.row != b.row, a.col != b.col)),
            Node::Array(r, c, _) => Some((*r > 1, *c > 1)),
            Node::Ref(_) => Some((false, false)),
            _ => None,
        }
    }
    /// Returns `(produces_array, needs_dynamic_meta)`.
    fn walk(n: &crate::formula::Node) -> (bool, bool) {
        use crate::formula::Node;
        match n {
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Ref(_)
            | Node::Name(_)
            | Node::ScopedName { .. } => (false, false),
            Node::Array(r, c, _) => (*r > 1 || *c > 1, false),
            Node::Range(a, b) => (
                a.row != b.row || a.col != b.col || a.sheet2.is_some() || b.sheet2.is_some(),
                false,
            ),
            Node::DynRange(a, b) => {
                let (_, da) = walk(a);
                let (_, db) = walk(b);
                (true, da || db)
            }
            Node::Intersect(a, b) => {
                let (_, da) = walk(a);
                let (_, db) = walk(b);
                (false, da || db)
            }
            Node::Union(items) => {
                let any_d = items.iter().any(|it| walk(it).1);
                (false, any_d)
            }
            Node::Spill(_) => (true, true),
            Node::Implicit(inner) => (false, walk(inner).1),
            Node::Unary(_, inner) | Node::Percent(inner) => {
                let (a, d) = walk(inner);
                if a { (true, true) } else { (false, d) }
            }
            Node::Binary(_, l, r) => {
                let (la, ld) = walk(l);
                let (ra, rd) = walk(r);
                if la || ra {
                    (true, true)
                } else {
                    (false, ld || rd)
                }
            }
            Node::Func(name, args) => {
                let raw_up = name.to_ascii_uppercase();
                let up = raw_up
                    .strip_prefix("_XLFN._XLWS.")
                    .or_else(|| raw_up.strip_prefix("_XLFN."))
                    .unwrap_or(&raw_up);
                if is_native_dynamic_fn_name(up) {
                    return (true, true);
                }
                if matches!(up, "ROW" | "COLUMN") {
                    let (a0, d0) = args.first().map_or((false, false), walk);
                    return (a0, a0 || d0);
                }
                let mut any_dyn = false;
                let mut lifted = false;
                for (idx, arg) in args.iter().enumerate() {
                    let (aa, ad) = walk(arg);
                    any_dyn |= ad;
                    if aa && !arg_accepts_range(up, idx) {
                        lifted = true;
                        any_dyn = true;
                    }
                }
                // Multi-column / multi-row XLOOKUP (e.g. `=XLOOKUP(E4,A4:A5,B4:D5)`) can spill a
                // full row or column once matched, so emit `cm="1"` even when currently `#N/A` or
                // aggregated inside `SUM(XLOOKUP(...))`.
                if up == "XLOOKUP" && args.len() >= 3 {
                    let multi_return = match (node_shape(&args[1]), node_shape(&args[2])) {
                        (_, Some((true, true))) => true,
                        (Some((_, false)), Some((false, true))) => true,
                        (Some((false, true)), Some((true, false))) => true,
                        _ => matches!(args[2], Node::DynRange(..)),
                    };
                    if multi_return {
                        lifted = true;
                        any_dyn = true;
                    }
                }
                let returns_array = lifted || is_array_returning_fn_name(up);
                (returns_array, any_dyn)
            }
        }
    }
    walk(&node).1
}

/// Returns `true` when a formula requires OOXML dynamic-array cell metadata (`cm="1"` +
/// `<f t="array" ref="...">` + `xl/metadata.xml`) even when its evaluated result is a 1×1 scalar,
/// so Microsoft Excel does not inject legacy `@` implicit intersection on reopen.
pub(crate) fn formula_needs_dynamic_meta(raw: &str) -> bool {
    let body = raw.strip_prefix('=').unwrap_or(raw).trim();
    if body.is_empty() {
        return false;
    }
    let mut has_range_or_special = false;
    let mut has_paren = false;
    for &b in body.as_bytes() {
        match b {
            b':' | b'{' | b'#' | b'[' => {
                has_range_or_special = true;
                break;
            }
            b'(' => has_paren = true,
            _ => {}
        }
    }
    if !has_range_or_special {
        if !has_paren {
            return false;
        }
        if fast_no_range_is_scalar(body) {
            return false;
        }
    }

    thread_local! {
        static SHAPE_CACHE: std::cell::RefCell<(String, std::collections::HashMap<Box<str>, bool>)> =
            std::cell::RefCell::new((String::with_capacity(128), std::collections::HashMap::with_capacity(256)));
    }

    SHAPE_CACHE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let (buf, map) = &mut *guard;
        if canonicalize_dynamic_meta_shape(body, buf) {
            if let Some(&cached) = map.get(buf.as_str()) {
                return cached;
            }
            let ans = formula_needs_dynamic_meta_exact(body);
            if map.len() >= 1024 {
                map.clear();
            }
            map.insert(buf.as_str().into(), ans);
            ans
        } else {
            formula_needs_dynamic_meta_exact(body)
        }
    })
}

#[cfg(test)]
mod m5p1_core;

#[cfg(test)]
mod xlfn_table_tests {
    #[test]
    fn a_table_shown_as_a_cell_name_keeps_its_alias_from_a_table_named_so_inside() {
        let table = |name: &str, display: &str| crate::table::Table {
            name: name.into(),
            display: display.into(),
            columns: vec!["x".into()],
            ..Default::default()
        };
        let (other, shown) = (table("T1", "Foo"), table("Inner", "T1"));
        let names = super::formula_names_for_tables([&other, &shown]);
        assert!(crate::table::table_xml_with_tables(&other, 1, &names).contains("displayName=\"Foo\""));
        assert!(crate::table::table_xml_with_tables(&shown, 2, &names).contains("displayName=\"T1_\""));
        assert_eq!(super::add_fn_prefixes_with_names("SUM(T1[x])", &names), "SUM(T1_[x])");
    }

    #[test]
    fn xlfn_table_is_strictly_sorted() {
        // add_fn_prefixes 对这张表做二分查找：顺序错了会漏加前缀
        for w in super::XLFN_FUNCTIONS.windows(2) {
            assert!(w[0] < w[1], "{} 应排在 {} 之前", w[0], w[1]);
        }
    }

    #[test]
    fn whole_col_and_row_expand_respect_brackets_and_xfd() {
        assert!(!super::col_letters_in_range("RevenueForecastTable"));
        assert_eq!(super::expand_whole_cols("=SUM(A:A)"), "=SUM($A$1:$A$1048576)");
        assert_eq!(super::expand_whole_cols("=SUM(XFD:XFD)"), "=SUM($XFD$1:$XFD$1048576)");
        assert_eq!(super::expand_whole_cols("=SUM(XFE:XFE)"), "=SUM(XFE:XFE)");
        assert_eq!(super::expand_whole_cols("=SUM(YTD:ZZZ)"), "=SUM(YTD:ZZZ)");
        assert_eq!(super::expand_whole_cols("=SUM(Table1[Jan:Mar])"), "=SUM(Table1[Jan:Mar])");
        assert_eq!(super::expand_whole_rows("=SUM(1:3)"), "=SUM(A1:XFD3)");
        assert_eq!(super::expand_whole_rows("=SUM(A:A)"), "=SUM($A$1:$A$1048576)");
    }

    #[test]
    fn formula_needs_dynamic_meta_fast_and_canonical_match_exact() {
        let cases = [
            "=A1+B1",
            "=SUM(A1:A10)",
            "=SUM($A$1:A1)",
            "=SUM($A$1:A2)",
            "=SUM(A1:B1)",
            "=SUM(A1:B2)",
            "=SUM(A:A)",
            "=SUM(1:1)",
            "=SUM(1:3)",
            "=IF(A1>0,B1,C1)",
            "=IF(A1:A5>0,B1:B5,C1:C5)",
            "=ROW(A1)",
            "=ROW(A1:A5)",
            "=COLUMN(A1)",
            "=COLUMN(A1:C1)",
            "=XLOOKUP(A1,B1:B10,C1:C10)",
            "=XLOOKUP(A1,B1:B10,C1:E10)",
            "=XLOOKUP(A1,B1:E1,B2:E5)",
            "=SUM(XLOOKUP(A1,B1:B10,C1:E10))",
            "=FILTER(A1:B10,A1:A10>0)",
            "=UNIQUE(A1:A10)",
            "=SEQUENCE(5)",
            "=TRANSPOSE(A1:A5)",
            "=INDEX(A1:C5,1,2)",
            "=SUM('销售 2026'!A1:A10)",
            "=SUM(Sheet1:Sheet3!A1:A5)",
            "=SUM(A1:B5 B2:C6)",
            "=SUM(Table1[@Amount])",
            "=SUM(Table1[Amount])",
            "=SUM(A1#)",
            "=1+2",
            "={1,2,3}",
            "=LET(x,A1,x*2)",
            "=ABS(A1:A5)",
            "=ABS(A1)",
            "=VLOOKUP(A1,B1:D10,2,FALSE)",
            "=LAMBDA(x,[y],IF(ISOMITTED(y),x,x+y))(1)",
            "=LAMBDA(x,[y],Table1[Amount]+x)(1)",
            "=REGEXEXTRACT(A1,\"[0-9]+\")",
        ];
        // Run twice so both cold and SHAPE_CACHE-warm paths are exercised.
        for _ in 0..2 {
            for raw in cases {
                let body = raw.strip_prefix('=').unwrap_or(raw).trim();
                let got = super::formula_needs_dynamic_meta(raw);
                let exact = super::formula_needs_dynamic_meta_exact(body);
                assert_eq!(got, exact, "mismatch for {raw}");
            }
        }
        assert!(!super::formula_needs_dynamic_meta("=LAMBDA(x,[y],IF(ISOMITTED(y),x,x+y))(1)"));
        assert!(super::formula_needs_dynamic_meta("=LAMBDA(x,[y],Table1[Amount]+x)(1)"));
        assert!(super::formula_needs_dynamic_meta("=REGEXEXTRACT(A1,\"[0-9]+\")"));
    }

    #[test]
    fn add_fn_prefixes_with_names_cow_matches_slow() {
        let tables = super::FormulaNames { tables: vec!["SalesTable".to_string(), "Dept".to_string()], ..Default::default() };
        // Ordinary formulas without prefixes or table names must borrow without allocating.
        let borrowed = super::add_fn_prefixes_with_names_cow("SUM(A1:A10)+IF(B1>0,C1,0)", &tables);
        assert!(matches!(borrowed, std::borrow::Cow::Borrowed(_)));
        assert_eq!(
            borrowed.as_ref(),
            super::qualify_formula("SUM(A1:A10)+IF(B1>0,C1,0)", &tables, true)
        );

        let cases = [
            "XLOOKUP(A1,B1:B10,C1:C10)",
            "FILTER(A1:B10,A1:A10>0)",
            "SORT(UNIQUE(A1:A10))",
            "SUM(SalesTable)+COUNT(Dept[Code])",
            "SUM(Dept!A1:A5)+SUM(Dept:Dept)",
            "\"XLOOKUP(A1)\"&IF(A1>0,TEXTJOIN(\",\",TRUE,B1:B5),\"FILTER(\")",
            "LET(x,XLOOKUP(A1,B1:B5,C1:C5),x+1)",
            "LAMBDA(a,b,a+b)(1,2)",
            "LAMBDA(a,[b],IF(ISOMITTED(b),a,a+b))(1)",
            "LAMBDA([_xlpm.SUM],SUM(1))",
            "GROUPBY(A1:A5,B1:B5,SUM)",
            "SUM(A1#)+XLOOKUP(B2#,C1:C5,D1:D5)",
            "_xlfn.XLOOKUP(A1,B1:B5,C1:C5)",
            "MAXIFS(A1:A5,B1:B5,\">0\")",
        ];
        for f in cases {
            let fast = super::add_fn_prefixes_with_names_cow(f, &tables);
            let slow = super::qualify_formula(f, &tables, true);
            assert_eq!(fast.as_ref(), slow, "mismatch for {f}");
        }
    }

    #[test]
    fn core_enum_size_of_ratchets() {
        use std::mem::size_of;

        // Core enum variant-skew ratchets (x86_64):
        // Before boxing: SheetTabIntent=2864, TxIntent=2864, TxPatch=1320,
        // undo::Entry=800, SheetMetaKind=208, Msg=240.
        let sheet_tab_intent = size_of::<crate::tx::SheetTabIntent>();
        let tx_intent = size_of::<crate::tx::TxIntent>();
        let tx_patch = size_of::<crate::tx::TxPatch>();
        let sheet_meta_kind = size_of::<crate::sync::SheetMetaKind>();
        let msg = size_of::<crate::sync::Msg>();
        let undo_entry = crate::undo::entry_size_diagnostics()
            .into_iter()
            .find_map(|(name, sz)| (name == "Entry").then_some(sz))
            .expect("Entry size diagnostic must be present");

        assert!(
            sheet_tab_intent <= 64,
            "SheetTabIntent grew to {sheet_tab_intent}B (cap 64B); box large payloads like Box<Sheet>"
        );
        assert!(
            tx_intent <= 96,
            "TxIntent grew to {tx_intent}B (cap 96B); box large intent variants"
        );
        assert!(
            tx_patch <= 136,
            "TxPatch grew to {tx_patch}B (cap 136B); box large patch variants"
        );
        assert!(
            undo_entry <= 128,
            "undo::Entry grew to {undo_entry}B (cap 128B); keep large payloads boxed"
        );
        assert!(
            sheet_meta_kind <= 104,
            "SheetMetaKind grew to {sheet_meta_kind}B (cap 104B); keep large thread/note payloads boxed"
        );
        assert!(
            msg <= 216,
            "Msg grew to {msg}B (cap 216B); box large optional receipt/revert payloads"
        );
    }

    #[test]
    fn core_boxed_enums_serde_wire_compat() {
        use crate::sync::{decode_msg_compact, encode_msg_compact, Msg, SheetMetaKind};
        use crate::tx::TxPatch;
        use serde_json::json;

        // 1. Legacy unboxed JSON for SheetMetaKind::{ThreadChange, ThreadReply, ThreadResolve}
        let thread_change_json = json!({
            "ThreadChange": {
                "row": 3,
                "col": 5,
                "before": {
                    "r": 3, "c": 5, "resolved": false,
                    "entries": [{"id": "e1", "author": "Alice", "timestamp": "2026-01-01T00:00:00Z", "text": "hello"}]
                },
                "after": {
                    "r": 3, "c": 5, "resolved": true,
                    "entries": [{"id": "e1", "author": "Alice", "timestamp": "2026-01-01T00:00:00Z", "text": "hello"}]
                },
                "before_note": {"r": 3, "c": 5, "text": "old note", "author": "Bob"},
                "legacy_note": {"r": 3, "c": 5, "text": "legacy", "author": "Carol"}
            }
        });
        let decoded_tc: SheetMetaKind = serde_json::from_value(thread_change_json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded_tc).unwrap(), thread_change_json);

        let thread_reply_json = json!({
            "ThreadReply": {
                "row": 1,
                "col": 2,
                "seed_root": {"id": "r0", "author": "Alice", "timestamp": "", "text": "root"},
                "entry": {"id": "r1", "author": "Bob", "timestamp": "", "text": "reply"}
            }
        });
        let decoded_tr: SheetMetaKind = serde_json::from_value(thread_reply_json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded_tr).unwrap(), thread_reply_json);

        let thread_resolve_json = json!({
            "ThreadResolve": {
                "row": 4,
                "col": 6,
                "seed_root": {"id": "r0", "author": "Alice", "timestamp": "", "text": "root"},
                "resolved": true
            }
        });
        let decoded_res: SheetMetaKind = serde_json::from_value(thread_resolve_json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded_res).unwrap(), thread_resolve_json);

        // 2. Legacy unboxed JSON & compact_v3 roundtrip for Msg::Saved and Msg::WriteDeny
        let saved_json = json!({
            "t": "Saved",
            "site": 1,
            "clock": 42,
            "watermark_seq": 99,
            "biff8": {
                "prev_source": vec![1u8; 32],
                "new_source": vec![2u8; 32]
            },
            "ooxml_charts": {
                "assigned_parts": [["Sheet1", 0, "xl/charts/chart1.xml", "xl/drawings/drawing1.xml"]]
            },
            "ooxml_revision": {
                "previous": vec![3u8; 32],
                "saved": vec![4u8; 32]
            }
        });
        let saved_msg: Msg = serde_json::from_value(saved_json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&saved_msg).unwrap(), saved_json);
        let saved_compact = encode_msg_compact(&saved_msg);
        let saved_back = decode_msg_compact(&saved_compact).expect("compact Saved decode");
        assert_eq!(serde_json::to_value(&saved_back).unwrap(), saved_json);

        let bold_style = serde_json::to_value(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        })
        .unwrap();
        let write_deny_json = json!({
            "t": "WriteDeny",
            "holder": 2,
            "holder_name": "Peer",
            "sheet": 0,
            "row": 1,
            "col": 2,
            "revert_ops": [],
            "revert_styles": [],
            "revert_axis_styles": {
                "rows": [[1, bold_style]],
                "cols": []
            }
        });
        let deny_msg: Msg = serde_json::from_value(write_deny_json.clone()).unwrap();
        let deny_reencoded = serde_json::to_value(&deny_msg).unwrap();
        assert_eq!(deny_reencoded["t"], "WriteDeny");
        assert_eq!(deny_reencoded["revert_axis_styles"]["rows"][0][0], 1);
        assert_eq!(deny_reencoded["revert_axis_styles"]["rows"][0][1]["bold"], true);
        let deny_compact = encode_msg_compact(&deny_msg);
        let deny_back = decode_msg_compact(&deny_compact).expect("compact WriteDeny decode");
        assert_eq!(serde_json::to_value(&deny_back).unwrap(), deny_reencoded);

        // 3. TxPatch untagged serde roundtrip for boxed variants
        let table_patch = TxPatch::from(crate::table_sync::TablePatch {
            table_op: crate::table_sync::TablePatchOp::ConvertToRange,
            table_sheet: 0,
            sheet_names: vec![(0, "Sheet1".into())],
            sheet_tables: Vec::new(),
            before_filter: None,
            after_filter: None,
            filter_changed: false,
            style_palette: std::sync::Arc::from([]),
            cells: Vec::new(),
            rich: Vec::new(),
            names: Vec::new(),
            cf: Vec::new(),
            dv: Vec::new(),
            charts: Vec::new(),
            pivot_sources: Vec::new(),
            table_name: "Table1".into(),
            affected_range: (0, 0, 2, 2),
            label: String::new(),
        });
        let encoded_patch = serde_json::to_value(&table_patch).unwrap();
        assert_eq!(encoded_patch["table_op"], "ConvertToRange");
        let decoded_patch: TxPatch = serde_json::from_value(encoded_patch.clone()).unwrap();
        assert_eq!(decoded_patch, table_patch);
    }
}

#[cfg(test)]
mod m5p2a_binary;
#[cfg(test)]
mod m5p2a_legacy;
#[cfg(test)]
mod m5p2a_r;

#[cfg(test)]
mod m5p2b_calc;
#[cfg(test)]
mod m5p2b_s_view;
#[cfg(test)]
mod m5p2b_s_work;
#[cfg(test)]
mod m5p2b_jobs_core;

#[cfg(test)]
mod m5p2d_native;

#[cfg(test)]
mod m5p2d_slicer;

#[cfg(test)]
mod m5p2d_qa_provider;

#[cfg(test)]
mod m5p2d_qa_contracts;

#[cfg(test)]
mod m5p2d_sync;

#[cfg(test)]
mod m5p2d_excel_multiselect;
