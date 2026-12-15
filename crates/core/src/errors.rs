//! 错误检查：扫描表里的错误值（公式算出来的 #DIV/0! 之类）和「数字存为文本」。
//!
//! 单元格里的错误在模型层就是一段文本（`Value::Text("#DIV/0!")`），所以这里按文本识别。

use crate::model::{Sheet, Value};

/// 错误类型
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueKind {
    Div0,
    Value,
    Ref,
    Name,
    Num,
    Na,
    Null,
    Spill,
    NumberAsText,
    InconsistentFormula,
}

impl IssueKind {
    /// 单元格里显示的文本（NumberAsText 没有错误文本，返回空）
    pub fn error_text(&self) -> &'static str {
        match self {
            IssueKind::Div0 => "#DIV/0!",
            IssueKind::Value => "#VALUE!",
            IssueKind::Ref => "#REF!",
            IssueKind::Name => "#NAME?",
            IssueKind::Num => "#NUM!",
            IssueKind::Na => "#N/A",
            IssueKind::Null => "#NULL!",
            IssueKind::Spill => "#SPILL!",
            IssueKind::NumberAsText | IssueKind::InconsistentFormula => "",
        }
    }

    /// 中文说明（错误检查对话框里那一列）
    pub fn detail(&self) -> &'static str {
        match self {
            IssueKind::Div0 => "除以零：除数是 0 或空单元格",
            IssueKind::Value => "值错误：运算数的类型不对",
            IssueKind::Ref => "引用无效：公式引用的单元格被删除",
            IssueKind::Name => "名称错误：函数名或区域名认不出来",
            IssueKind::Num => "数字错误：数值运算的结果无效",
            IssueKind::Na => "找不到匹配值：查找函数没有命中",
            IssueKind::Null => "空交集：两个区域没有公共单元格",
            IssueKind::Spill => "溢出区域被占用",
            IssueKind::InconsistentFormula => "同列公式不一致：上下相邻公式使用相同的相对引用模式，此格公式不同",
            IssueKind::NumberAsText => "数字存为文本：这个单元格里是文本，但看起来像数字",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub row: u32,
    pub col: u32,
    pub kind: IssueKind,
    /// 单元格当前文本（对话框里显示的「单元格内容」）
    pub text: String,
}

/// 把错误文本认成 IssueKind
pub fn error_kind(s: &str) -> Option<IssueKind> {
    // 注意：模型里的错误是 calamine 的 Debug 简写（`#Div0`/`#NA`/`#Name`…），
    // 不是 Excel 的显示文本；两种都要认，否则扫不到任何错误。
    match s.trim() {
        "#DIV/0!" | "#Div0" => Some(IssueKind::Div0),
        "#VALUE!" | "#Value" => Some(IssueKind::Value),
        "#REF!" | "#Ref" => Some(IssueKind::Ref),
        "#NAME?" | "#Name" => Some(IssueKind::Name),
        "#NUM!" | "#Num" => Some(IssueKind::Num),
        "#N/A" | "#NA" | "#Na" => Some(IssueKind::Na),
        "#NULL!" | "#Null" => Some(IssueKind::Null),
        "#SPILL!" | "#Spill" => Some(IssueKind::Spill),
        _ => None,
    }
}

/// 「看起来是数字的文本」：纯数字（可带正负号、小数、科学计数、千分位、百分号）
pub fn looks_numeric(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    // O(1) zero-alloc fast reject: a numeric-looking string (with optional currency prefix or
    // leading comma) must start with a digit, sign, '.', ',', 'i'/'I'/'n'/'N' (inf/nan), or currency symbol.
    let first = t.as_bytes()[0];
    let plausible = matches!(
        first,
        b'0'..=b'9' | b'+' | b'-' | b'.' | b',' | b'$' | b'i' | b'I' | b'n' | b'N'
    ) || (!first.is_ascii()
        && t.chars()
            .next()
            .is_some_and(|ch| crate::currency::unique_unicode_currency_char(ch).is_some()))
        || (first.is_ascii_uppercase() && crate::currency::strip_currency_input_prefix(t).is_some());
    if !plausible {
        return false;
    }
    if t.parse::<f64>().is_ok() {
        return true;
    }
    #[inline]
    fn check_stripped_no_commas(raw: &str, already_tried_raw: bool) -> bool {
        let mut core = raw.strip_suffix('%').unwrap_or(raw).trim();
        let changed_pct = core.len() != raw.len();
        if (!already_tried_raw || changed_pct) && core.parse::<f64>().is_ok() {
            return true;
        }
        if let Some((_, rest)) = crate::currency::strip_currency_input_prefix(core) {
            core = rest.trim();
            return core.parse::<f64>().is_ok();
        }
        false
    }
    if !t.as_bytes().contains(&b',') {
        return check_stripped_no_commas(t, true);
    }
    if t.len() <= 64 {
        let mut buf = [0u8; 64];
        let mut len = 0usize;
        for &b in t.as_bytes() {
            if b != b',' {
                buf[len] = b;
                len += 1;
            }
        }
        // Removing ASCII ',' (0x2C) always preserves valid UTF-8.
        if let Ok(no_commas) = std::str::from_utf8(&buf[..len]) {
            return check_stripped_no_commas(no_commas, false);
        }
    }
    let core = t.replace(',', "");
    check_stripped_no_commas(&core, false)
}

/// 扫一张表：返回按行列排好序的问题清单
pub fn scan(sheet: &Sheet) -> Vec<Issue> {
    let mut out = Vec::new();
    for (cref, cell) in sheet.iter() {
        if sheet.ignored_errors.contains(&(cref.row, cref.col)) {
            continue;
        }
        let Value::Text(t) = &cell.value else {
            continue;
        };
        if let Some(kind) = error_kind(t) {
            out.push(Issue {
                row: cref.row,
                col: cref.col,
                kind,
                text: kind.error_text().to_string(),
            });
        } else if looks_numeric(t) {
            out.push(Issue {
                row: cref.row,
                col: cref.col,
                kind: IssueKind::NumberAsText,
                text: t.to_string(),
            });
        }
    }
    out.sort_by_key(|i| (i.row, i.col));
    out
}

/// 带工作簿的扫描：除了错误值，还能认出「单元格格式是文本(@)、值是数字」的格子
/// （我们的加载器会把看起来像数字的文本直接转成数字，所以只能靠格式判断）。
pub fn scan_wb(wb: &crate::model::Workbook, si: usize) -> Vec<Issue> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let hits = collect_issues_filtered(wb, si, true, true, &stop);
    let sheet = wb.sheet(si);
    let mut out = Vec::with_capacity(hits.len());
    for (row, col, kind) in hits {
        let text = match kind {
            IssueKind::NumberAsText | IssueKind::InconsistentFormula => sheet
                .get_view(row, col)
                .map(|v| v.value().display())
                .unwrap_or_default(),
            _ => kind.error_text().into(),
        };
        out.push(Issue { row, col, kind, text });
    }
    out.sort_unstable_by_key(|i| (i.row, i.col));
    out
}

/// Background marks only need coordinates; avoid a sortable list of display strings.
pub fn mark_positions(
    wb: &crate::Workbook,
    si: usize,
    check_text: bool,
    check_errors: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> std::collections::HashSet<(u32, u32)> {
    if !check_text && !check_errors {
        return std::collections::HashSet::new();
    }
    let hits = collect_issues_filtered(wb, si, check_text, check_errors, stop);
    let mut out = std::collections::HashSet::with_capacity(hits.len());
    for (row, col, _) in hits {
        out.insert((row, col));
    }
    out
}

fn scan_page_issues(
    sheet: &Sheet,
    pi: u32,
    page: &crate::store::Page,
    text_fmt_styles: &[bool],
    any_text_fmt: bool,
    has_ignored: bool,
    check_text: bool,
    check_errors: bool,
    stop: &std::sync::atomic::AtomicBool,
    out: &mut Vec<(u32, u32, IssueKind)>,
) {
    use crate::formula::compiled::encode_relative_formula_key as encode;
    use crate::store::{ColSlab, MixedSlabRepr, PAGE_ROWS, ValueSlabRepr};
    use std::sync::atomic::Ordering;

    let base_row = pi * PAGE_ROWS;
    let is_text_style = |r: u32, c: u32| -> bool {
        let sid = sheet.style_of(r, c) as usize;
        text_fmt_styles.get(sid).copied().unwrap_or(false)
    };
    let is_ignored = |r: u32, c: u32| -> bool {
        has_ignored && sheet.ignored_errors.contains(&(r, c))
    };

    let mut enc_prev = Vec::new();
    let mut enc_cur = Vec::new();
    let mut enc_below = Vec::new();
    let mut dict_kinds: Vec<Option<IssueKind>> = Vec::new();

    for (col, slab) in page.cols.iter_entries() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match slab.as_ref() {
            ColSlab::Numbers(ns) => {
                if !check_text || !any_text_fmt {
                    continue;
                }
                // Check whether any style on this page/col/row can possibly be "@".
                let col_sid_is_text = sheet
                    .col_styles
                    .get(&col)
                    .and_then(|&sid| text_fmt_styles.get(sid as usize).copied())
                    .unwrap_or(false);
                let has_explicit_style_col = sheet
                    .styles
                    .page(pi)
                    .and_then(|sp| sp.cols.get(col))
                    .is_some();
                if !col_sid_is_text && !has_explicit_style_col && sheet.row_styles.is_empty() {
                    continue;
                }
                for w in 0..4 {
                    let mut bits = ns.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        let row = base_row + (w as u32) * 64 + tz;
                        if is_text_style(row, col) && !is_ignored(row, col) {
                            out.push((row, col, IssueKind::NumberAsText));
                        }
                    }
                }
            }
            ColSlab::Values(vs) => match &vs.repr {
                ValueSlabRepr::Dict { codes, dict } => {
                    dict_kinds.clear();
                    let mut any_hit = false;
                    for val in dict.iter() {
                        let k = match val {
                            Value::Error(e) if check_errors => error_kind(e.text()),
                            Value::Text(t) => {
                                let ek = if check_errors { error_kind(t) } else { None };
                                ek.or_else(|| {
                                    (check_text && looks_numeric(t))
                                        .then_some(IssueKind::NumberAsText)
                                })
                            }
                            Value::Number(_) if check_text && any_text_fmt => {
                                Some(IssueKind::NumberAsText)
                            }
                            _ => None,
                        };
                        if k.is_some() {
                            any_hit = true;
                        }
                        dict_kinds.push(k);
                    }
                    if !any_hit {
                        continue;
                    }
                    for w in 0..4 {
                        let mut bits = vs.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let ro = w * 64 + tz;
                            let code = codes[ro] as usize;
                            if let Some(kind) = dict_kinds.get(code).copied().flatten() {
                                let row = base_row + ro as u32;
                                if kind == IssueKind::NumberAsText
                                    && matches!(dict.get(code), Some(Value::Number(_)))
                                    && !is_text_style(row, col)
                                {
                                    continue;
                                }
                                if !is_ignored(row, col) {
                                    out.push((row, col, kind));
                                }
                            }
                        }
                    }
                }
                ValueSlabRepr::Sparse(items) => {
                    let mut idx = 0usize;
                    for w in 0..4 {
                        let mut bits = vs.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let row = base_row + (w as u32) * 64 + tz;
                            let val = &items[idx];
                            idx += 1;
                            let kind = match val {
                                Value::Error(e) if check_errors => error_kind(e.text()),
                                Value::Text(t) => {
                                    let ek = if check_errors { error_kind(t) } else { None };
                                    ek.or_else(|| {
                                        (check_text && looks_numeric(t))
                                            .then_some(IssueKind::NumberAsText)
                                    })
                                }
                                Value::Number(_)
                                    if check_text && any_text_fmt && is_text_style(row, col) =>
                                {
                                    Some(IssueKind::NumberAsText)
                                }
                                _ => None,
                            };
                            if let Some(kind) = kind && !is_ignored(row, col) {
                                out.push((row, col, kind));
                            }
                        }
                    }
                }
                ValueSlabRepr::Dense(vals) => {
                    for w in 0..4 {
                        let mut bits = vs.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let ro = w * 64 + tz;
                            let row = base_row + ro as u32;
                            let val = &vals[ro];
                            let kind = match val {
                                Value::Error(e) if check_errors => error_kind(e.text()),
                                Value::Text(t) => {
                                    let ek = if check_errors { error_kind(t) } else { None };
                                    ek.or_else(|| {
                                        (check_text && looks_numeric(t))
                                            .then_some(IssueKind::NumberAsText)
                                    })
                                }
                                Value::Number(_)
                                    if check_text && any_text_fmt && is_text_style(row, col) =>
                                {
                                    Some(IssueKind::NumberAsText)
                                }
                                _ => None,
                            };
                            if let Some(kind) = kind && !is_ignored(row, col) {
                                out.push((row, col, kind));
                            }
                        }
                    }
                }
                ValueSlabRepr::NumericWithExceptions(ex) => {
                    if check_text && any_text_fmt {
                        for w in 0..4 {
                            let mut bits = ex.nums.present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let row = base_row + (w as u32) * 64 + tz;
                                if is_text_style(row, col) && !is_ignored(row, col) {
                                    out.push((row, col, IssueKind::NumberAsText));
                                }
                            }
                        }
                    }
                    for &(ro, ref val) in &ex.exceptions {
                        let row = base_row + u32::from(ro);
                        let kind = match val {
                            Value::Error(e) if check_errors => error_kind(e.text()),
                            Value::Text(t) => {
                                let ek = if check_errors { error_kind(t) } else { None };
                                ek.or_else(|| {
                                    (check_text && looks_numeric(t))
                                        .then_some(IssueKind::NumberAsText)
                                })
                            }
                            Value::Number(_)
                                if check_text && any_text_fmt && is_text_style(row, col) =>
                            {
                                Some(IssueKind::NumberAsText)
                            }
                            _ => None,
                        };
                        if let Some(kind) = kind && !is_ignored(row, col) {
                            out.push((row, col, kind));
                        }
                    }
                }
            },
            ColSlab::Mixed(cs) => {
                let mut prev_encoded_row: Option<u32> = None;
                let mut prev_encoded_ok = false;

                let mut process_mixed_val =
                    |ro: u32, val: &Value, formula_opt: Option<&str>| {
                        let row = base_row + ro;
                        if is_ignored(row, col) {
                            prev_encoded_row = None;
                            return;
                        }
                        let kind = match val {
                            Value::Error(e) if check_errors => error_kind(e.text()),
                            Value::Text(t) => {
                                let ek = if check_errors { error_kind(t) } else { None };
                                ek.or_else(|| {
                                    (check_text && formula_opt.is_none() && looks_numeric(t))
                                        .then_some(IssueKind::NumberAsText)
                                })
                            }
                            Value::Number(_)
                                if check_text
                                    && any_text_fmt
                                    && formula_opt.is_none()
                                    && is_text_style(row, col) =>
                            {
                                Some(IssueKind::NumberAsText)
                            }
                            _ => None,
                        };
                        if let Some(kind) = kind {
                            out.push((row, col, kind));
                            prev_encoded_row = None;
                            return;
                        }
                        if !check_errors {
                            return;
                        }
                        let Some(formula) = formula_opt else {
                            prev_encoded_row = None;
                            return;
                        };
                        let Some(above_row) = row.checked_sub(1) else {
                            prev_encoded_row = None;
                            return;
                        };
                        let above_cow = if ro > 0 {
                            slab.get_view(ro - 1).and_then(|v| v.formula_cow())
                        } else {
                            sheet.formula_ref_of(above_row, col).map(|fr| fr.as_cow())
                        };
                        let Some(above_cow) = above_cow else {
                            prev_encoded_row = None;
                            return;
                        };
                        let below_cow = if ro + 1 < PAGE_ROWS {
                            slab.get_view(ro + 1).and_then(|v| v.formula_cow())
                        } else {
                            sheet.formula_ref_of(row + 1, col).map(|fr| fr.as_cow())
                        };
                        let Some(below_cow) = below_cow else {
                            prev_encoded_row = None;
                            return;
                        };

                        // Ensure `enc_prev` holds `encode(above, row - 1, col)`, reusing from prior row when valid.
                        let above_ok = if prev_encoded_row == Some(above_row) {
                            prev_encoded_ok
                        } else {
                            enc_prev.clear();
                            encode(above_cow.as_ref(), above_row, col, &mut enc_prev).is_some()
                        };
                        if !above_ok {
                            enc_cur.clear();
                            prev_encoded_ok = encode(formula, row, col, &mut enc_cur).is_some();
                            std::mem::swap(&mut enc_prev, &mut enc_cur);
                            prev_encoded_row = Some(row);
                            return;
                        }
                        enc_cur.clear();
                        let cur_ok = encode(formula, row, col, &mut enc_cur).is_some();
                        if cur_ok && enc_cur == enc_prev {
                            // `enc_prev` already equals `enc_cur`; carry forward for `row + 1`.
                            prev_encoded_row = Some(row);
                            prev_encoded_ok = true;
                            return;
                        }
                        enc_below.clear();
                        if encode(below_cow.as_ref(), row + 1, col, &mut enc_below).is_some()
                            && enc_below == enc_prev
                        {
                            out.push((row, col, IssueKind::InconsistentFormula));
                        }
                        std::mem::swap(&mut enc_prev, &mut enc_cur);
                        prev_encoded_row = Some(row);
                        prev_encoded_ok = cur_ok;
                    };

                match &cs.repr {
                    MixedSlabRepr::Sparse(items) => {
                        let mut idx = 0usize;
                        for w in 0..4 {
                            let mut bits = cs.present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w as u32) * 64 + tz;
                                let cell = &items[idx];
                                process_mixed_val(ro, &cell.value, cell.formula.as_deref());
                                idx += 1;
                            }
                        }
                    }
                    MixedSlabRepr::Dense(cells) => {
                        for w in 0..4 {
                            let mut bits = cs.present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w as u32) * 64 + tz;
                                let cell = &cells[ro as usize];
                                process_mixed_val(ro, &cell.value, cell.formula.as_deref());
                            }
                        }
                    }
                    MixedSlabRepr::NumericWithExceptions(_) | MixedSlabRepr::Shared(_) => {
                        cs.for_each_view(|ro, view| {
                            let val = view.value();
                            let f_cow = view.formula_cow();
                            process_mixed_val(ro as u32, val.as_ref(), f_cow.as_deref());
                        });
                    }
                }
            }
        }
    }
}

fn collect_issues_filtered(
    wb: &crate::Workbook,
    si: usize,
    check_text: bool,
    check_errors: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Vec<(u32, u32, IssueKind)> {
    use std::sync::atomic::Ordering;
    let sheet = wb.sheet(si);
    let text_fmt_styles: Vec<bool> = if check_text {
        (0..wb.styles.len())
            .map(|id| wb.styles.get(id as u16).format.trim() == "@")
            .collect()
    } else {
        Vec::new()
    };
    let any_text_fmt = text_fmt_styles.iter().any(|&b| b);
    let has_ignored = !sheet.ignored_errors.is_empty();
    let pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> =
        sheet.cells().iter_pages().collect();
    if pages.is_empty() || stop.load(Ordering::Relaxed) {
        return Vec::new();
    }

    let n_threads = if pages.len() >= 16 && sheet.len() >= 32_768 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(pages.len() / 4)
    } else {
        1
    };

    if n_threads <= 1 {
        let mut out = Vec::new();
        for &(pi, page) in &pages {
            if stop.load(Ordering::Relaxed) {
                return Vec::new();
            }
            scan_page_issues(
                sheet,
                pi,
                page,
                &text_fmt_styles,
                any_text_fmt,
                has_ignored,
                check_text,
                check_errors,
                stop,
                &mut out,
            );
        }
        return out;
    }

    let chunk_size = pages.len().div_ceil(n_threads);
    let mut parts: Vec<Vec<(u32, u32, IssueKind)>> = vec![Vec::new(); n_threads];
    // A helper may join late or not at all. Hand out disjoint chunks dynamically
    // and keep their output slots in page order, including on a single worker.
    let work = std::sync::Mutex::new(pages.chunks(chunk_size).zip(parts.iter_mut()));
    crate::formula::pool::run_parallel(n_threads, |_| loop {
        let Some((chunk, dst)) = work.lock().unwrap().next() else {
            break;
        };
        for &(pi, page) in chunk {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            scan_page_issues(
                sheet,
                pi,
                page,
                &text_fmt_styles,
                any_text_fmt,
                has_ignored,
                check_text,
                check_errors,
                stop,
                dst,
            );
        }
    });
    if stop.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let total: usize = parts.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for p in parts {
        out.extend(p);
    }
    out
}

/// The badge and background scan use the same single-cell classification.
pub fn issue_at(wb: &crate::Workbook, si: usize, row: u32, col: u32) -> Option<IssueKind> {
    let cell = wb.sheet(si).get_view(row, col)?;
    classify(wb, si, crate::CellRef { row, col }, &cell)
}

fn classify(
    wb: &crate::Workbook,
    si: usize,
    key: crate::CellRef,
    cell: &crate::store::CellView<'_>,
) -> Option<IssueKind> {
    let sh = wb.sheet(si);
    if !sh.ignored_errors.is_empty() && sh.ignored_errors.contains(&(key.row, key.col)) {
        return None;
    }
    let kind = match cell.value().as_ref() {
        Value::Error(e) => error_kind(e.text()),
        Value::Text(t) => error_kind(t).or_else(|| {
            (cell.formula().is_none() && looks_numeric(t)).then_some(IssueKind::NumberAsText)
        }),
        Value::Number(_)
            if cell.formula().is_none()
                && wb.styles.get(sh.style_of(key.row, key.col)).format.trim() == "@" =>
        {
            Some(IssueKind::NumberAsText)
        }
        _ => None,
    };
    if kind.is_some() {
        return kind;
    }
    let formula = cell.formula()?;
    let row = key.row;
    let above = sh.formula_of(row.checked_sub(1)?, key.col)?;
    let below = sh.formula_of(row + 1, key.col)?;
    // Require agreement on both sides, so formula boundaries and subtotals at the end
    // of a column do not generate warnings. Use the shared-formula R1C1 representation.
    use crate::formula::compiled::encode_relative_formula_key as encode;
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    encode(above, row - 1, key.col, &mut expected)?;
    if encode(formula, row, key.col, &mut actual).is_some() && actual == expected {
        return None;
    }
    encode(below, row + 1, key.col, &mut actual)?;
    (actual == expected).then_some(IssueKind::InconsistentFormula)
}

/// 找循环引用：在「公式格 → 它引用的公式格」这张图上做 Tarjan SCC，遇到环就把环上的格子标出来。
/// 公式太多（> 20000）时直接返回空，避免每次编辑都全量解析。
pub fn find_cycles(wb: &crate::model::Workbook, si: usize) -> Vec<(u32, u32)> {
    find_cycles_cancellable(wb, si, &std::sync::atomic::AtomicBool::new(false))
}

/// Fast same-sheet reference extractor walking a template-cached compiled AST node.
/// Returns `false` if the expression requires full `deps::refs_of` (defined names, dynamic ranges,
/// 3D sheets, or table/indirect constructs).
fn collect_same_sheet_ast_rects(
    wb: &crate::Workbook,
    si: usize,
    node: &crate::formula::Node,
    out: &mut Vec<(u32, u32, u32, u32)>,
) -> bool {
    use crate::formula::Node;
    match node {
        Node::Number(_)
        | Node::Text(_)
        | Node::Bool(_)
        | Node::Err(_)
        | Node::Empty
        | Node::Array(..) => true,
        Node::Ref(r) => {
            if r.book.is_some() || r.sheet2.is_some() {
                return true;
            }
            if let Some(sh) = r.sheet.as_deref() {
                if !wb.sheets[si].name.eq_ignore_ascii_case(sh) {
                    return true;
                }
            }
            if r.row >= 0 && r.col >= 0 {
                let (rr, cc) = (r.row as u32, r.col as u32);
                out.push((rr, cc, rr, cc));
            }
            true
        }
        Node::Spill(r) => {
            if r.book.is_some() || r.sheet2.is_some() {
                return true;
            }
            if let Some(sh) = r.sheet.as_deref() {
                if !wb.sheets[si].name.eq_ignore_ascii_case(sh) {
                    return true;
                }
            }
            let rr = r.row.max(0) as u32;
            let cc = r.col.max(0) as u32;
            out.push((rr, cc, rr, cc));
            true
        }
        Node::Range(a, b) => {
            if a.book.is_some() || b.book.is_some() || a.sheet2.is_some() || b.sheet2.is_some() {
                return true;
            }
            if let Some(sh) = a.sheet.as_deref().or(b.sheet.as_deref()) {
                if !wb.sheets[si].name.eq_ignore_ascii_case(sh) {
                    return true;
                }
            }
            let r1 = a.row.min(b.row).max(0) as u32;
            let c1 = a.col.min(b.col).max(0) as u32;
            let r2 = a.row.max(b.row).max(0) as u32;
            let c2 = a.col.max(b.col).max(0) as u32;
            out.push((r1, c1, r2, c2));
            true
        }
        Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => {
            collect_same_sheet_ast_rects(wb, si, x, out)
        }
        Node::Binary(_, l, r) => {
            collect_same_sheet_ast_rects(wb, si, l, out)
                && collect_same_sheet_ast_rects(wb, si, r, out)
        }
        Node::Func(name, args) => {
            if name == "OFFSET"
                || name == "INDIRECT"
                || name == "INDEX"
                || name == "CHOOSE"
                || name == "LET"
                || name == "LAMBDA"
            {
                return false;
            }
            for a in args {
                if !collect_same_sheet_ast_rects(wb, si, a, out) {
                    return false;
                }
            }
            true
        }
        Node::Name(_)
        | Node::ScopedName { .. }
        | Node::DynRange(..)
        | Node::Intersect(..)
        | Node::Union(..) => false,
    }
}

/// 1D segment tree over sorted formula indices in a single column so large range references
/// connect via O(log M) edges instead of O(M) edges (eliminating O(F^2) blowup).
struct ColSegTree {
    rows: Vec<(u32, usize)>,
    /// Segment-tree node IDs in `adj` (heap-indexed 1-based for `m >= 4`, unused otherwise).
    tree_nodes: Vec<usize>,
}

impl ColSegTree {
    fn build(rows: Vec<(u32, usize)>, adj: &mut Vec<Vec<usize>>) -> Self {
        let m = rows.len();
        if m < 4 {
            return Self {
                rows,
                tree_nodes: Vec::new(),
            };
        }
        let mut tree_nodes = vec![usize::MAX; 4 * m];
        fn init(
            node: usize,
            l: usize,
            r: usize,
            rows: &[(u32, usize)],
            tree_nodes: &mut [usize],
            adj: &mut Vec<Vec<usize>>,
        ) -> usize {
            if l == r {
                let leaf_id = rows[l].1;
                tree_nodes[node] = leaf_id;
                return leaf_id;
            }
            let mid = (l + r) / 2;
            let left_id = init(node * 2, l, mid, rows, tree_nodes, adj);
            let right_id = init(node * 2 + 1, mid + 1, r, rows, tree_nodes, adj);
            let vid = adj.len();
            adj.push(vec![left_id, right_id]);
            tree_nodes[node] = vid;
            vid
        }
        init(1, 0, m - 1, &rows, &mut tree_nodes, adj);
        Self { rows, tree_nodes }
    }

    fn connect_range(&self, src: usize, r1: u32, r2: u32, adj: &mut [Vec<usize>]) {
        let lo = self.rows.partition_point(|&(r, _)| r < r1);
        let hi = self.rows.partition_point(|&(r, _)| r <= r2);
        if lo >= hi {
            return;
        }
        if self.tree_nodes.is_empty() || hi - lo <= 3 {
            for &(_, j) in &self.rows[lo..hi] {
                adj[src].push(j);
            }
            return;
        }
        let m = self.rows.len();
        let ql = lo;
        let qr = hi - 1;
        let mut stack = [(1usize, 0usize, m - 1); 64];
        let mut sp = 1usize;
        while sp > 0 {
            sp -= 1;
            let (node, l, r) = stack[sp];
            if ql <= l && r <= qr {
                adj[src].push(self.tree_nodes[node]);
                continue;
            }
            let mid = (l + r) / 2;
            if qr > mid {
                stack[sp] = (node * 2 + 1, mid + 1, r);
                sp += 1;
            }
            if ql <= mid {
                stack[sp] = (node * 2, l, mid);
                sp += 1;
            }
        }
    }
}

/// A cancelled automatic scan discards all partial results.
pub fn find_cycles_cancellable(
    wb: &crate::Workbook,
    si: usize,
    stop: &std::sync::atomic::AtomicBool,
) -> Vec<(u32, u32)> {
    use crate::store::{ColSlab, MixedSlabRepr, PAGE_ROWS};
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    let sheet = wb.sheet(si);
    if !sheet.has_formulas() {
        return Vec::new();
    }

    // Collect up to 20,001 formula coordinates + Arc<str> directly from Mixed slabs (no sheet.get).
    let mut formulas: Vec<(u32, u32, std::sync::Arc<str>)> = Vec::new();
    'collect: for (pi, page) in sheet.cells().iter_pages() {
        if !page.may_have_formula {
            continue;
        }
        if stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let base_row = pi * PAGE_ROWS;
        for (col, slab) in page.cols.iter_entries() {
            let ColSlab::Mixed(cs) = slab.as_ref() else {
                continue;
            };
            if !cs.has_formulas() {
                continue;
            }
            match &cs.repr {
                MixedSlabRepr::Sparse(items) => {
                    let mut idx = 0usize;
                    for w in 0..4 {
                        let mut bits = cs.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            if let Some(f) = &items[idx].formula {
                                formulas.push((base_row + (w as u32) * 64 + tz, col, f.clone()));
                                if formulas.len() > 20_000 {
                                    break 'collect;
                                }
                            }
                            idx += 1;
                        }
                    }
                }
                MixedSlabRepr::Dense(cells) => {
                    for w in 0..4 {
                        let mut bits = cs.formula_mask[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = (w as u32) * 64 + tz;
                            if let Some(f) = &cells[ro as usize].formula {
                                formulas.push((base_row + ro, col, f.clone()));
                                if formulas.len() > 20_000 {
                                    break 'collect;
                                }
                            }
                        }
                    }
                }
                MixedSlabRepr::NumericWithExceptions(ex) => {
                    for &(ro, ref cell) in &ex.exceptions {
                        if let Some(f) = &cell.formula {
                            formulas.push((base_row + u32::from(ro), col, f.clone()));
                            if formulas.len() > 20_000 {
                                break 'collect;
                            }
                        }
                    }
                }
                MixedSlabRepr::Shared(_) => {
                    let mut hit_cap = false;
                    let _ = cs.try_for_each_view_in(0, cs.len(), |ro, view| {
                        if let Some(fr) = view.formula_ref() {
                            formulas.push((base_row + ro as u32, col, fr.to_arc()));
                            if formulas.len() > 20_000 {
                                hit_cap = true;
                                return Err(());
                            }
                        }
                        Ok(())
                    });
                    if hit_cap {
                        break 'collect;
                    }
                }
            }
        }
    }
    if formulas.is_empty() || formulas.len() > 20_000 {
        return Vec::new();
    }

    formulas.sort_unstable_by_key(|&(r, c, _)| (r, c));
    let n = formulas.len();
    let mut idx: HashMap<(u32, u32), usize> = HashMap::with_capacity(n);
    let mut col_groups: HashMap<u32, Vec<(u32, usize)>> = HashMap::new();
    for (i, &(r, c, _)) in formulas.iter().enumerate() {
        idx.insert((r, c), i);
        col_groups.entry(c).or_default().push((r, i));
    }

    // Build per-column sorted segment trees for O(log M) large-range edge wiring.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut col_trees: Vec<(u32, ColSegTree)> = Vec::with_capacity(col_groups.len());
    for (c, mut rows) in col_groups {
        rows.sort_unstable_by_key(|&(r, _)| r);
        col_trees.push((c, ColSegTree::build(rows, &mut adj)));
    }
    col_trees.sort_unstable_by_key(|&(c, _)| c);

    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let mut rects_buf: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(8);

    for (i, (r, c, f_arc)) in formulas.iter().enumerate() {
        if i % 64 == 0 && stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        rects_buf.clear();
        let f = f_arc.as_ref();
        let used_fast = if !has_tables || !f.as_bytes().contains(&b'[') {
            let raw = f.strip_prefix('=').unwrap_or(f);
            crate::formula::with_compiled_node(raw, *r, *c, |node| {
                collect_same_sheet_ast_rects(wb, si, node, &mut rects_buf)
            })
            .unwrap_or(false)
        } else {
            false
        };
        if !used_fast {
            rects_buf.clear();
            for rect in crate::formula::deps::refs_of(wb, si, f) {
                if rect.sheet != si {
                    continue;
                }
                rects_buf.push((
                    rect.r1.max(0) as u32,
                    rect.c1.max(0) as u32,
                    rect.r2.max(0) as u32,
                    rect.c2.max(0) as u32,
                ));
            }
        }
        for &(r1, c1, r2, c2) in &rects_buf {
            let area = (r2.saturating_sub(r1) as u64 + 1) * (c2.saturating_sub(c1) as u64 + 1);
            if area <= 64 {
                for rr in r1..=r2 {
                    for cc in c1..=c2 {
                        if let Some(&j) = idx.get(&(rr, cc)) {
                            adj[i].push(j);
                        }
                    }
                }
            } else {
                let lo_c = col_trees.partition_point(|&(col, _)| col < c1);
                let hi_c = col_trees.partition_point(|&(col, _)| col <= c2);
                for &(_, ref tree) in &col_trees[lo_c..hi_c] {
                    tree.connect_range(i, r1, r2, &mut adj);
                }
            }
        }
    }

    // Iterative Tarjan SCC in O(V + E): every formula node in an SCC of size >= 2
    // (or with a direct self-loop) belongs to a cycle. Virtual segment-tree nodes form
    // a strict DAG toward leaves, so they only join an SCC >= 2 when bridging a real formula cycle.
    let total_v = adj.len();
    let mut disc = vec![0u32; total_v];
    let mut low = vec![0u32; total_v];
    let mut on_stack = vec![false; total_v];
    let mut scc_stack: Vec<usize> = Vec::with_capacity(n.min(256));
    let mut dfs_stack: Vec<(usize, usize)> = Vec::with_capacity(n.min(256));
    let mut cyc = vec![false; n];
    let mut timer = 0u32;

    for s0 in 0..n {
        if disc[s0] != 0 {
            continue;
        }
        if stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        timer += 1;
        disc[s0] = timer;
        low[s0] = timer;
        on_stack[s0] = true;
        scc_stack.push(s0);
        dfs_stack.push((s0, 0));

        let mut steps = 0u32;
        while let Some(&mut (u, ref mut k)) = dfs_stack.last_mut() {
            steps = steps.wrapping_add(1);
            if steps & 1023 == 0 && stop.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if *k < adj[u].len() {
                let v = adj[u][*k];
                *k += 1;
                if v == u && u < n {
                    cyc[u] = true;
                }
                if disc[v] == 0 {
                    timer += 1;
                    disc[v] = timer;
                    low[v] = timer;
                    on_stack[v] = true;
                    scc_stack.push(v);
                    dfs_stack.push((v, 0));
                } else if on_stack[v] && disc[v] < low[u] {
                    low[u] = disc[v];
                }
            } else {
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last() {
                    if low[u] < low[parent] {
                        low[parent] = low[u];
                    }
                }
                if low[u] == disc[u] {
                    let scc_start = scc_stack.iter().rposition(|&w| w == u).unwrap();
                    let scc_len = scc_stack.len() - scc_start;
                    for &w in &scc_stack[scc_start..] {
                        on_stack[w] = false;
                        if scc_len >= 2 && w < n {
                            cyc[w] = true;
                        }
                    }
                    scc_stack.truncate(scc_start);
                }
            }
        }
    }
    let mut out: Vec<(u32, u32)> = formulas
        .iter()
        .enumerate()
        .filter(|(i, _)| cyc[*i])
        .map(|(_, &(r, c, _))| (r, c))
        .collect();
    out.sort_unstable();
    out
}

/// 只扫错误值（不含「数字存为文本」）——画绿色小三角时用
pub fn scan_errors(sheet: &Sheet) -> Vec<Issue> {
    scan(sheet)
        .into_iter()
        .filter(|i| i.kind != IssueKind::NumberAsText)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Sheet};

    fn sheet_with(cells: &[(u32, u32, &str)]) -> Sheet {
        let mut s = Sheet::new("S");
        for (r, c, t) in cells {
            s.set(
                *r,
                *c,
                Cell {
                    value: Value::Text((*t).into()),
                    formula: None,
                },
            );
        }
        s
    }

    #[test]
    fn parallel_marks_cover_all_pages_and_respect_filters_and_cancellation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut wb = crate::Workbook::new_blank();
        let mut numbers = std::collections::HashSet::new();
        let mut errors = std::collections::HashSet::new();
        for row in 0..33_017 {
            let value = match row % 257 {
                0 => {
                    numbers.insert((row, 0));
                    Value::Text("123".into())
                }
                1 => {
                    errors.insert((row, 0));
                    Value::Text("#REF!".into())
                }
                _ => Value::Number(1.0),
            };
            wb.sheets[0].set(row, 0, Cell { value, formula: None });
        }
        assert!(wb.sheets[0].cells().iter_pages().count() >= 16);
        let stop = AtomicBool::new(false);
        assert_eq!(mark_positions(&wb, 0, true, false, &stop), numbers);
        assert_eq!(mark_positions(&wb, 0, false, true, &stop), errors);
        numbers.extend(errors);
        assert_eq!(mark_positions(&wb, 0, true, true, &stop), numbers);
        stop.store(true, Ordering::Relaxed);
        assert!(mark_positions(&wb, 0, true, true, &stop).is_empty());
    }

    #[test]
    fn finds_error_texts() {
        let s = sheet_with(&[(0, 0, "#DIV/0!"), (1, 1, "#N/A"), (2, 2, "正常")]);
        let got = scan(&s);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].kind, IssueKind::Div0);
        assert_eq!(got[1].kind, IssueKind::Na);
    }

    #[test]
    fn finds_number_as_text() {
        let s = sheet_with(&[(0, 0, "123"), (1, 0, "1,200.5"), (2, 0, "12%"), (3, 0, "abc")]);
        let got = scan(&s)
            .into_iter()
            .filter(|i| i.kind == IssueKind::NumberAsText)
            .count();
        assert_eq!(got, 3);
    }

    #[test]
    fn finds_circular_references() {
        let mut s = Sheet::new("S");
        let mut wb = crate::model::Workbook::default();
        wb.sheets.push(s.clone());
        s.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("A1+1".into()),
            },
        );
        s.set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("C1".into()),
            },
        );
        s.set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("B1".into()),
            },
        );
        wb.sheets[0] = s;
        let got = find_cycles(&wb, 0);
        assert_eq!(got, vec![(0, 0), (0, 1), (0, 2)], "{got:?}");
    }

    #[test]
    fn ignored_cells_are_skipped() {
        let mut s = sheet_with(&[(0, 0, "#DIV/0!"), (1, 0, "#N/A")]);
        s.ignored_errors.insert((0, 0));
        let got = scan(&s);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].row, 1);
    }

    #[test]
    fn numeric_check_rejects_noise() {
        assert!(!looks_numeric(""));
        assert!(!looks_numeric("N/A"));
        assert!(!looks_numeric("1-2"));
        assert!(looks_numeric("-3.5e2"));
        assert!(looks_numeric("¥ 88"));
    }

    #[test]
    fn finds_cycles_through_large_overlapping_ranges_via_segtree() {
        let mut wb = crate::model::Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Chain: A100 = SUM(A1:A200) (self-cycle through >64-cell range)
        sh.set(99, 0, Cell { value: Value::Empty, formula: Some("=SUM(A1:A200)".into()) });
        // Multi-node cycle through >64-cell range: B150 = SUM(C1:C300), C200 = B150 + 1
        sh.set(149, 1, Cell { value: Value::Empty, formula: Some("=SUM(C1:C300)".into()) });
        sh.set(199, 2, Cell { value: Value::Empty, formula: Some("=B150+1".into()) });
        // Non-cycle formula referencing a large range without closing any loop: D1 = SUM(E1:E300)
        sh.set(0, 3, Cell { value: Value::Empty, formula: Some("=SUM(E1:E300)".into()) });
        sh.set(50, 4, Cell { value: Value::Empty, formula: Some("=1+2".into()) });

        let got = find_cycles(&wb, 0);
        assert_eq!(got, vec![(99, 0), (149, 1), (199, 2)], "{got:?}");
    }

    #[test]
    fn scan_with_styles_flags_text_formatted_numbers_and_inconsistent_formulas() {
        let mut wb = crate::model::Workbook::new_blank();
        let mut text_st = crate::style::CellStyle::default();
        text_st.format = "@".into();
        let text_sid = wb.styles.intern(text_st);

        let sh = &mut wb.sheets[0];
        // Pure number stored with '@' text format -> NumberAsText
        sh.set(0, 0, Cell { value: Value::Number(123.0), formula: None });
        sh.set_style(0, 0, text_sid);
        // Normal number without '@' -> not flagged
        sh.set(1, 0, Cell { value: Value::Number(456.0), formula: None });
        // Repeated error text in Dict slab
        for r in 0u32..32 {
            sh.set(r, 1, Cell { value: Value::Text("#REF!".into()), formula: None });
        }
        // Inconsistent formula sandwiched between consistent neighbors
        sh.set(0, 2, Cell { value: Value::Empty, formula: Some("=A1+1".into()) });
        sh.set(1, 2, Cell { value: Value::Empty, formula: Some("=A2*99".into()) });
        sh.set(2, 2, Cell { value: Value::Empty, formula: Some("=A3+1".into()) });

        let issues = scan_wb(&wb, 0);
        assert!(issues.iter().any(|i| i.row == 0 && i.col == 0 && i.kind == IssueKind::NumberAsText));
        assert!(!issues.iter().any(|i| i.row == 1 && i.col == 0));
        assert_eq!(issues.iter().filter(|i| i.col == 1 && i.kind == IssueKind::Ref).count(), 32);
        assert!(issues.iter().any(|i| i.row == 1 && i.col == 2 && i.kind == IssueKind::InconsistentFormula));
    }
}
