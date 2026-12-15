use crate::schema::{
    CellSetup, DefinedNameSpec, HiddenRowsSpec, IncrementalDiff, ValueObj, compare_values,
    format_sheet_cell, normalize_formula, parse_a1,
};
use anyhow::{Result, anyhow, bail};
use sheetcore::formula::deps::{CellKey, Deps};
use sheetcore::formula::{Node, parse};
use sheetcore::model::{Cell, CellRef, DateSystem, Sheet, Value, Workbook};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Non-deterministic or environment-dependent volatile functions whose cached values
/// legitimately differ across runs / dates / machines.
/// NOTE: `OFFSET` and `INDIRECT` are deterministic (value-dependent only) and are NOT listed here.
pub fn is_nondet_volatile_fn(upper: &str) -> bool {
    matches!(
        upper,
        "RAND" | "RANDBETWEEN" | "RANDARRAY" | "NOW" | "TODAY" | "CELL" | "INFO"
    )
}

#[allow(dead_code)]
pub fn is_locale_sensitive_fn(upper: &str) -> bool {
    matches!(
        upper,
        "TEXT"
            | "VALUE"
            | "DATEVALUE"
            | "TIMEVALUE"
            | "DOLLAR"
            | "RMB"
            | "FIXED"
            | "DBNUM"
            | "DATESTRING"
            | "NUMBERSTRING"
            | "BAHTTEXT"
    )
}

#[derive(Clone, Debug)]
pub struct FormulaAnalysis {
    pub outer_function: String,
    pub all_functions: Vec<String>,
    pub nondet_volatile_funcs: Vec<String>,
    pub has_external_link: bool,
}

impl FormulaAnalysis {
    pub fn is_nondet_volatile(&self) -> bool {
        !self.nondet_volatile_funcs.is_empty()
    }
}

fn strip_fn_prefix(raw: &str) -> String {
    let mut upper = raw.trim().to_ascii_uppercase();
    loop {
        if let Some(rest) = upper.strip_prefix("_XLFN.") {
            upper = rest.to_string();
        } else if let Some(rest) = upper.strip_prefix("_XLWS.") {
            upper = rest.to_string();
        } else if let Some(rest) = upper.strip_prefix("_XLPM.") {
            upper = rest.to_string();
        } else {
            break;
        }
    }
    upper
}

fn outer_fn_from_node(node: &Node) -> Option<String> {
    match node {
        Node::Func(name, _) => {
            let cleaned = strip_fn_prefix(name);
            if cleaned == "__CALL__" {
                Some("LAMBDA_CALL".to_string())
            } else {
                Some(cleaned)
            }
        }
        Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
            outer_fn_from_node(inner)
        }
        _ => None,
    }
}

fn walk_node(node: &Node, funcs: &mut BTreeSet<String>, has_external_link: &mut bool) {
    match node {
        Node::Func(name, args) => {
            let cleaned = strip_fn_prefix(name);
            if cleaned != "__CALL__" && !cleaned.is_empty() {
                funcs.insert(cleaned);
            }
            for arg in args {
                walk_node(arg, funcs, has_external_link);
            }
        }
        Node::Ref(r) | Node::Spill(r) => {
            if r.book.is_some() {
                *has_external_link = true;
            }
        }
        Node::Range(a, b) => {
            if a.book.is_some() || b.book.is_some() {
                *has_external_link = true;
            }
        }
        Node::ScopedName { book, .. } => {
            if book.is_some() {
                *has_external_link = true;
            }
        }
        Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
            walk_node(inner, funcs, has_external_link);
        }
        Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
            walk_node(l, funcs, has_external_link);
            walk_node(r, funcs, has_external_link);
        }
        Node::Union(items) => {
            for item in items {
                walk_node(item, funcs, has_external_link);
            }
        }
        Node::Empty
        | Node::Name(_)
        | Node::Number(_)
        | Node::Text(_)
        | Node::Bool(_)
        | Node::Err(_)
        | Node::Array(..) => {}
    }
}

fn fallback_scan_functions(raw: &str) -> (String, Vec<String>, bool) {
    let mut funcs = BTreeSet::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut first_func: Option<String> = None;
    let mut has_ext = false;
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
            // Check for `[1]` or `[book.xls]` followed later by `!`
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j] != b']' {
                j += 1;
            }
            if j < bytes.len() {
                let inside = &raw[start..j];
                if inside.bytes().all(|c| c.is_ascii_digit())
                    || inside.to_ascii_lowercase().contains(".xls")
                {
                    has_ext = true;
                }
                i = j + 1;
                continue;
            }
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
            {
                i += 1;
            }
            let mut k = i;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if bytes.get(k) == Some(&b'(') {
                let cleaned = strip_fn_prefix(&raw[start..i]);
                if !cleaned.is_empty() {
                    if first_func.is_none() {
                        first_func = Some(cleaned.clone());
                    }
                    funcs.insert(cleaned);
                }
            }
            continue;
        }
        i += 1;
    }
    let outer = first_func.unwrap_or_else(|| "(EXPR)".to_string());
    (outer, funcs.into_iter().collect(), has_ext)
}

/// Analyze a formula string (with or without leading `=`) using `sheetcore::formula::parse`.
pub fn analyze_formula(formula: &str) -> FormulaAnalysis {
    let trimmed = formula.trim();
    let stripped = trimmed.strip_prefix('=').unwrap_or(trimmed);
    let normalized = sheetcore::formula_from_ooxml(stripped);
    let expr = normalized.strip_prefix('=').unwrap_or(&normalized);

    match parse(expr) {
        Ok(node) => {
            let mut funcs = BTreeSet::new();
            let mut has_external_link = false;
            walk_node(&node, &mut funcs, &mut has_external_link);
            let outer = outer_fn_from_node(&node).unwrap_or_else(|| {
                if funcs.len() == 1 {
                    funcs.iter().next().cloned().unwrap()
                } else {
                    "(EXPR)".to_string()
                }
            });
            let all_functions: Vec<String> = funcs.into_iter().collect();
            let nondet_volatile_funcs: Vec<String> = all_functions
                .iter()
                .filter(|f| is_nondet_volatile_fn(f))
                .cloned()
                .collect();
            FormulaAnalysis {
                outer_function: outer,
                all_functions,
                nondet_volatile_funcs,
                has_external_link,
            }
        }
        Err(_) => {
            let (outer, all_functions, has_external_link) = fallback_scan_functions(expr);
            let nondet_volatile_funcs: Vec<String> = all_functions
                .iter()
                .filter(|f| is_nondet_volatile_fn(f))
                .cloned()
                .collect();
            FormulaAnalysis {
                outer_function: outer,
                all_functions,
                nondet_volatile_funcs,
                has_external_link,
            }
        }
    }
}

/// Identify both direct non-deterministic volatile formulas (`RAND/NOW/TODAY/CELL/INFO/...`)
/// and cells that transitively depend on them via `Deps`.
pub fn collect_volatile_map(wb: &Workbook, deps: &Deps) -> HashMap<CellKey, String> {
    let mut map: HashMap<CellKey, String> = HashMap::new();
    let mut direct_seeds: Vec<(CellKey, String)> = Vec::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (cref, view) in sh.formula_cells() {
            if let Some(fref) = view.formula_ref() {
                let f = fref.as_cow();
                let analysis = analyze_formula(f.as_ref());
                if analysis.is_nondet_volatile() {
                    let key = (si, cref.row, cref.col);
                    let reason = format!("direct:{}", analysis.nondet_volatile_funcs.join("+"));
                    map.insert(key, reason);
                    direct_seeds.push((
                        key,
                        format!(
                            "transitive:{}({})",
                            format_sheet_cell(&sh.name, cref.row, cref.col),
                            analysis.nondet_volatile_funcs.join("+")
                        ),
                    ));
                }
            }
        }
    }
    if !direct_seeds.is_empty() {
        let seed_keys: Vec<CellKey> = direct_seeds.iter().map(|(k, _)| *k).collect();
        let closure = deps.closure(&seed_keys);
        for key in closure {
            map.entry(key).or_insert_with(|| "transitive:volatile".to_string());
        }
    }
    map
}

/// Identify both direct external-link formula cells and cells transitively depending on them.
pub fn collect_external_link_cells(wb: &Workbook, deps: &Deps) -> HashSet<CellKey> {
    let mut direct: Vec<CellKey> = Vec::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (cref, view) in sh.formula_cells() {
            if let Some(fref) = view.formula_ref()
                && analyze_formula(fref.as_cow().as_ref()).has_external_link
            {
                direct.push((si, cref.row, cref.col));
            }
        }
    }
    let mut out: HashSet<CellKey> = direct.iter().copied().collect();
    if !direct.is_empty() {
        out.extend(deps.closure(&direct));
    }
    out
}

// ---------------------------------------------------------------- Workbook setup helpers

pub fn find_sheet_idx(wb: &Workbook, name: &str) -> Result<usize> {
    wb.sheets
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow!("sheet not found: {name}"))
}

pub fn ensure_sheet(wb: &mut Workbook, name: &str) -> usize {
    if let Some(idx) = wb
        .sheets
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(name))
    {
        return idx;
    }
    wb.sheets.push(Sheet::new(name));
    wb.sheets.len() - 1
}

pub fn apply_date_system(wb: &mut Workbook, date_system: Option<&str>) -> Result<()> {
    if let Some(ds) = date_system {
        match ds.trim() {
            "1900" | "D1900" | "d1900" => wb.date_system = DateSystem::D1900,
            "1904" | "D1904" | "d1904" => wb.date_system = DateSystem::D1904,
            other => bail!("unsupported date_system: {other}"),
        }
    }
    Ok(())
}

pub fn apply_defined_names(wb: &mut Workbook, names: &[DefinedNameSpec]) -> Result<()> {
    for spec in names {
        let scope = match spec.sheet.as_deref() {
            Some(sh) if !sh.is_empty() => Some(ensure_sheet(wb, sh)),
            _ => None,
        };
        let formula = normalize_formula(&spec.formula);
        if let Some(existing) = wb
            .names
            .iter_mut()
            .find(|(n, sc, _)| n.eq_ignore_ascii_case(&spec.name) && *sc == scope)
        {
            existing.2 = formula;
        } else {
            wb.names.push((spec.name.clone(), scope, formula));
        }
        wb.names_dirty = true;
    }
    Ok(())
}

pub fn apply_cell_setup(
    wb: &mut Workbook,
    default_sheet: &str,
    setup: &CellSetup,
) -> Result<CellKey> {
    let sh_name = setup.sheet.as_deref().unwrap_or(default_sheet);
    let si = ensure_sheet(wb, sh_name);
    let (row, col) = parse_a1(&setup.cell)?;
    if let Some(fmt) = setup.format.as_deref() {
        let mut st = wb.styles.get(wb.sheets[si].style_of(row, col)).clone();
        st.format = fmt.into();
        let sid = wb.styles.intern(st);
        wb.sheets[si].set_style(row, col, sid);
    }
    if let Some(formula) = setup.formula.as_deref() {
        let f = normalize_formula(formula);
        wb.sheets[si].set_with_dynamic_declaration(
            row,
            col,
            Cell {
                value: Value::Empty,
                formula: Some(f.into()),
            },
            setup.is_array,
        );
    } else if let Some(val_obj) = &setup.value {
        let val = val_obj.to_model_value()?;
        wb.sheets[si].set(
            row,
            col,
            Cell {
                value: val,
                formula: None,
            },
        );
    } else {
        wb.sheets[si].set(row, col, Cell::default());
    }
    Ok((si, row, col))
}

pub fn apply_hidden_rows(
    wb: &mut Workbook,
    default_sheet: &str,
    spec: &HiddenRowsSpec,
) -> Result<usize> {
    let sh_name = spec.sheet.as_deref().unwrap_or(default_sheet);
    let si = ensure_sheet(wb, sh_name);
    let is_filter = spec
        .kind
        .as_deref()
        .is_some_and(|k| k.eq_ignore_ascii_case("filter"));
    for &row_1based in &spec.rows {
        if row_1based == 0 || row_1based > sheetcore::sync::MAX_ROWS {
            bail!("hidden_rows entry out of 1-based range: {row_1based}");
        }
        let r0 = row_1based - 1;
        if is_filter {
            wb.sheets[si].hidden_rows.insert(r0);
        } else {
            wb.sheets[si].hidden_rows_user.insert(r0);
        }
    }
    Ok(si)
}

/// Reset every formula cell's cached value to `Value::Empty` without marking `sheet.edited`.
/// Safe only when `!wb.calc_iterate` (iterative circular references rely on previous values).
pub fn clear_all_formula_caches(wb: &mut Workbook) {
    if wb.calc_iterate {
        return;
    }
    for sh in &mut wb.sheets {
        let coords: Vec<(u32, u32)> = sh.formula_cells().map(|(k, _)| (k.row, k.col)).collect();
        for (r, c) in coords {
            sh.set_formula_cache(r, c, Value::Empty);
        }
    }
}

/// Safe cap for materializing pathological fuzz arrays (e.g. `=SEQUENCE(100000)`).
pub const DEFAULT_MAX_SPILL_CELLS: usize = 65_536;

/// Read a formula cell (or dynamic/CSE spill matrix anchored at `(row, col)`) directly from
/// the recalculated `Sheet` grid, returning `(ValueObj, spill_shape, guard_clean, spill_truncated)`.
pub fn read_grid_result(
    sheet: &Sheet,
    row: u32,
    col: u32,
    max_rows: Option<usize>,
    max_cols: Option<usize>,
    is_circular: bool,
) -> (ValueObj, [usize; 2], bool, bool) {
    let anchor = CellRef::new(row, col);
    let raw_shape = sheet.spill_shapes.get(&anchor).copied();

    if let Some((0, 0)) = raw_shape {
        let anchor_val = sheet.value(row, col);
        let v = ValueObj::from_model_value(&anchor_val, is_circular);
        return (v, [0, 0], true, false);
    }

    if let Some((sr, sc)) = raw_shape
        && (sr > 1 || sc > 1)
    {
        let full_rows = sr as usize;
        let full_cols = sc as usize;

        // Verify 1-cell right and bottom perimeter has no unexpected spill tail cells
        let mut guard_clean = true;
        let right_col = col.saturating_add(sc);
        for dr in 0..sr {
            if sheet.spilled.contains(&CellRef::new(row + dr, right_col)) {
                guard_clean = false;
                break;
            }
        }
        if guard_clean {
            let bottom_row = row.saturating_add(sr);
            for dc in 0..sc {
                if sheet.spilled.contains(&CellRef::new(bottom_row, col + dc)) {
                    guard_clean = false;
                    break;
                }
            }
        }

        let mut read_rows = full_rows;
        let mut read_cols = full_cols;
        let mut truncated = false;
        if let Some(mr) = max_rows
            && read_rows > mr
        {
            read_rows = mr;
            truncated = true;
        }
        if let Some(mc) = max_cols
            && read_cols > mc
        {
            read_cols = mc;
            truncated = true;
        }
        if read_rows.saturating_mul(read_cols) > DEFAULT_MAX_SPILL_CELLS {
            let cap_cols = read_cols.min(256).max(1);
            let cap_rows = (DEFAULT_MAX_SPILL_CELLS / cap_cols).max(1).min(read_rows);
            read_rows = cap_rows;
            read_cols = cap_cols;
            truncated = true;
        }

        let mut matrix = Vec::with_capacity(read_rows);
        for dr in 0..read_rows {
            let mut row_vals = Vec::with_capacity(read_cols);
            for dc in 0..read_cols {
                let r = row + dr as u32;
                let c = col + dc as u32;
                let val = sheet.value(r, c);
                row_vals.push(ValueObj::from_model_value(&val, dr == 0 && dc == 0 && is_circular));
            }
            matrix.push(row_vals);
        }
        let result = ValueObj::Array {
            rows: read_rows,
            cols: read_cols,
            value: matrix,
        };
        return (result, [full_rows, full_cols], guard_clean, truncated);
    }

    // Scalar (or 1x1 array normalized to scalar)
    let anchor_val = sheet.value(row, col);
    let result = ValueObj::from_model_value(&anchor_val, is_circular);
    let guard_clean = !sheet.spilled.contains(&CellRef::new(row, col.saturating_add(1)))
        && !sheet.spilled.contains(&CellRef::new(row.saturating_add(1), col));
    (result, [1, 1], guard_clean, false)
}

/// Compare every cell, spill shape, and spill-tail ownership between two workbooks
/// (typically incremental recalc vs cold full recalc). Requires exact value equality
/// (with `-0.0` normalized to `0.0`), skipping explicitly listed volatile/cycle cells.
pub fn diff_workbooks_exact(
    inc: &Workbook,
    full: &Workbook,
    skip_cells: &HashSet<CellKey>,
    max_diffs: usize,
) -> Vec<IncrementalDiff> {
    let mut diffs = Vec::new();
    let sheet_count = inc.sheets.len().max(full.sheets.len());
    for si in 0..sheet_count {
        if diffs.len() >= max_diffs {
            break;
        }
        let (Some(sh_i), Some(sh_f)) = (inc.sheets.get(si), full.sheets.get(si)) else {
            diffs.push(IncrementalDiff {
                sheet: inc
                    .sheets
                    .get(si)
                    .or_else(|| full.sheets.get(si))
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| format!("Sheet#{si}")),
                cell: "A1".to_string(),
                formula: None,
                incremental: ValueObj::Blank,
                full: ValueObj::Blank,
                detail: "sheet_count_mismatch".to_string(),
            });
            continue;
        };

        let mut coords: BTreeSet<CellRef> = BTreeSet::new();
        for (k, _) in sh_i.iter_views() {
            coords.insert(k);
        }
        for (k, _) in sh_f.iter_views() {
            coords.insert(k);
        }
        for &k in sh_i.spill_shapes.keys() {
            coords.insert(k);
        }
        for &k in sh_f.spill_shapes.keys() {
            coords.insert(k);
        }

        for k in coords {
            if diffs.len() >= max_diffs {
                break;
            }
            if skip_cells.contains(&(si, k.row, k.col)) {
                continue;
            }
            let vi = ValueObj::from_model_value(&sh_i.value(k.row, k.col), false);
            let vf = ValueObj::from_model_value(&sh_f.value(k.row, k.col), false);
            let outcome = compare_values(&vf, &vi, 0.0, 0.0);
            let shape_i = sh_i.spill_shapes.get(&k).copied();
            let shape_f = sh_f.spill_shapes.get(&k).copied();
            let spilled_i = sh_i.spilled.contains(&k);
            let spilled_f = sh_f.spilled.contains(&k);
            if !outcome.is_match() || shape_i != shape_f || spilled_i != spilled_f {
                let mut detail_parts = Vec::new();
                if !outcome.is_match() {
                    detail_parts.push(format!(
                        "value:{}",
                        outcome.diff_pattern().unwrap_or(outcome.status_str())
                    ));
                }
                if shape_i != shape_f {
                    detail_parts.push(format!("spill_shape:{shape_i:?}_vs_{shape_f:?}"));
                }
                if spilled_i != spilled_f {
                    detail_parts.push(format!("spilled:{spilled_i}_vs_{spilled_f}"));
                }
                let formula = sh_f
                    .formula_of(k.row, k.col)
                    .or_else(|| sh_i.formula_of(k.row, k.col))
                    .map(str::to_string);
                diffs.push(IncrementalDiff {
                    sheet: sh_f.name.clone(),
                    cell: sheetcore::model::cell_name(k.row, k.col),
                    formula,
                    incremental: vi,
                    full: vf,
                    detail: detail_parts.join(";"),
                });
            }
        }
    }
    diffs
}
