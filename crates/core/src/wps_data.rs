//! Data tools produce value snapshots so independent workbooks have no dangling formula links.
use crate::model::{Cell, DateSystem, Sheet, Value};
use crate::style::StyleTable;
use anyhow::{Result, bail, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};

pub fn text_cell(s: impl Into<String>) -> Cell {
    Cell {
        value: Value::Text(s.into().into()),
        formula: None,
    }
}

pub fn unique_sheet_name(raw: &str, taken: &mut HashSet<String>) -> String {
    let base: String = raw
        .trim()
        .trim_matches('\'')
        .chars()
        .map(|c| {
            if c.is_control() || "[]:*?/\\".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let base = if base.is_empty() {
        "空白"
    } else {
        base.trim_end_matches('\'')
    };
    for n in 1u32.. {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!(" ({n})")
        };
        let prefix: String = base.chars().take(31 - suffix.len()).collect();
        let name = format!("{}{suffix}", prefix.trim_end_matches('\''));
        if taken.insert(name.to_lowercase()) {
            return name;
        }
    }
    unreachable!()
}

fn column_headers(sh: &Sheet) -> Result<(u32, Vec<(u32, String)>)> {
    let (r, c, _, last) = sh
        .used_bounds()
        .ok_or_else(|| anyhow::anyhow!("「{}」为空表", sh.name))?;
    let mut seen = HashSet::new();
    let mut columns = Vec::new();
    for col in c..=last {
        let name = sh.value(r, col).display().trim().to_string();
        ensure!(
            !name.is_empty(),
            "「{}」的 {} 缺少表头",
            sh.name,
            crate::model::cell_name(r, col)
        );
        ensure!(
            seen.insert(name.clone()),
            "「{}」的表头「{}」重复",
            sh.name,
            name
        );
        columns.push((col, name));
    }
    Ok((r, columns))
}

fn rows(sh: &Sheet, header: u32) -> Vec<u32> {
    let mut rows: Vec<_> = sh
        .iter()
        .filter(|(p, cell)| p.row > header && !matches!(cell.value, Value::Empty))
        .map(|(p, _)| p.row)
        .collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// Freeze image sources before moving records so a DISPIMG(A2) keeps the photo after A2 moves.
pub fn image_value_sheet<'a>(
    book: &'a crate::Workbook,
    si: usize,
    assets: &mut crate::cell_images::Assets,
) -> std::borrow::Cow<'a, Sheet> {
    let sheet = &book.sheets[si];
    let mut frozen = std::borrow::Cow::Borrowed(sheet);
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    for (loc, cell) in sheet.formula_cells() {
        let Some(fr) = cell.formula_ref() else {
            continue;
        };
        let f_cow = fr.as_cow();
        let Some(image) = crate::cell_images::resolve(book, si, loc.row, loc.col, f_cow.as_ref()) else {
            continue;
        };
        let expr = if image.remote {
            let height = image.height.map(|n| n.to_string()).unwrap_or_default();
            let width = image.width.map(|n| n.to_string()).unwrap_or_default();
            format!(
                "_xlfn.IMAGE({},{},{},{height},{width})",
                quote(&image.source),
                quote(&image.alt),
                image.size
            )
        } else {
            let Some(asset) = book.cell_images.get(&image.source) else {
                continue;
            };
            let mut id = image.source.clone();
            // Independent workbooks can contain the same ID for unrelated photos.
            let mut suffix = 1;
            while assets
                .get(&id)
                .is_some_and(|a| !std::sync::Arc::ptr_eq(&a.data, &asset.data) && a != asset)
            {
                id = format!("{}_{suffix}", image.source);
                suffix += 1;
            }
            assets.entry(id.clone()).or_insert_with(|| asset.clone());
            format!("_xlfn.DISPIMG({},1)", quote(&id))
        };
        frozen.to_mut().set(
            loc.row,
            loc.col,
            Cell {
                value: cell.value().into_owned(),
                formula: Some(expr.into()),
            },
        );
    }
    frozen
}

fn snapshot_cell(
    src: &Sheet,
    from: (u32, u32),
    target: &mut Sheet,
    to: (u32, u32),
    map: &mut HashMap<u16, u16>,
    styles: &StyleTable,
    dest: &mut StyleTable,
    epochs: (DateSystem, DateSystem),
) {
    let (r, c) = from;
    if let Some(cell) = src.get(r, c) {
        let mut value = cell.value.clone();
        let fmt = &styles.get(src.style_of(r, c)).format;
        if let Value::Number(n) = &mut value
            && epochs.0 != epochs.1
            && crate::style::is_calendar_format(fmt)
        {
            if let Some((y, m, d)) = crate::formula::serial_to_date_in(epochs.0, *n)
                && let Some(v) = crate::formula::date_to_serial_in(epochs.1, y, m, d)
            {
                *n = v + n.rem_euclid(1.);
            }
        }
        target.set(
            to.0,
            to.1,
            Cell {
                value,
                formula: cell.formula.clone().filter(|f| {
                    f.starts_with("_xlfn.DISPIMG(\"") || f.starts_with("_xlfn.IMAGE(\"")
                }),
            },
        );
        if let Some(runs) = src.rich.get(&from) {
            target.rich.insert(to, runs.clone());
            target.rich_dirty = true;
        }
    }
    let id = src.style_of(r, c);
    if id != 0 {
        let new = *map.entry(id).or_insert_with(|| dest.copy_from(styles, id));
        target.set_style(to.0, to.1, new);
    }
}

pub fn merge_tables(
    sources: &[(&str, &Sheet, &StyleTable, DateSystem)],
    dest: &mut StyleTable,
    destination_epoch: DateSystem,
) -> Result<Sheet> {
    ensure!(!sources.is_empty(), "请选择数据表");
    let mut out = Sheet::new("合并总表");
    out.set(0, 0, text_cell("来源工作簿"));
    out.set(0, 1, text_cell("来源表名"));
    let mut columns = HashMap::new();
    let mut row = 1u32;
    for &(book, sh, styles, epoch) in sources {
        if sh.used_bounds().is_none() {
            continue;
        }
        let (header, names) = column_headers(sh)?;
        let mut map = HashMap::new();
        let mut projected = Vec::new();
        for (c, name) in names {
            let next = columns.len() as u32 + 2;
            ensure!(
                next < 16_384 || columns.contains_key(&name),
                "合并后的字段超过工作表列数"
            );
            let dc = *columns.entry(name.clone()).or_insert_with(|| {
                out.set(0, next, text_cell(name));
                next
            });
            projected.push((c, dc));
        }
        for r in rows(sh, header) {
            ensure!(row < 1_048_576, "合并后的记录超过工作表行数");
            out.set(row, 0, text_cell(book));
            out.set(row, 1, text_cell(&sh.name));
            for &(c, dc) in &projected {
                snapshot_cell(
                    sh,
                    (r, c),
                    &mut out,
                    (row, dc),
                    &mut map,
                    styles,
                    dest,
                    (epoch, destination_epoch),
                );
            }
            row += 1;
        }
    }
    ensure!(row > 1, "所选工作表没有数据行");
    Ok(out)
}

/// Remap all style IDs on `sheet` (explicit `styles`, `row_styles`, `col_styles`) from
/// `src_styles` into `dst_styles` without overwriting `dst_styles`, preserving any styles
/// concurrently added to `dst_styles` while a background worker ran.
pub fn remap_sheet_styles_into(
    sheet: &mut Sheet,
    src_styles: &StyleTable,
    dst_styles: &mut StyleTable,
) {
    let mut cache: Vec<u16> = vec![u16::MAX; src_styles.len()];
    let mut map_sid = |sid: u16| -> u16 {
        if sid == 0 {
            return 0;
        }
        let idx = sid as usize;
        if idx < cache.len() && cache[idx] != u16::MAX {
            return cache[idx];
        }
        let mapped = dst_styles.copy_from(src_styles, sid);
        if idx < cache.len() {
            cache[idx] = mapped;
        }
        mapped
    };
    sheet.styles.remap_ids(&mut map_sid);
    if !sheet.row_styles.is_empty() {
        let spans: Vec<_> = sheet.row_styles.spans().to_vec();
        sheet.row_styles.clear();
        for sp in spans {
            let mapped = map_sid(sp.style_id);
            if mapped != 0 {
                sheet.row_styles.set_range(sp.start, sp.end, mapped);
            }
        }
    }
    if !sheet.col_styles.is_empty() {
        let spans: Vec<_> = sheet.col_styles.spans().to_vec();
        sheet.col_styles.clear();
        for sp in spans {
            let mapped = map_sid(sp.style_id);
            if mapped != 0 {
                sheet.col_styles.set_range(sp.start, sp.end, mapped);
            }
        }
    }
}

/// Load external `.xlsx` files, recalculate pending formulas on the cloned snapshot & loaded
/// workbooks, and merge selected sheets off the UI thread.
pub fn merge_workbooks_with_external_files(
    mut current: crate::Workbook,
    title: &str,
    selected_ids: &[u64],
    files: &[std::path::PathBuf],
    needs_recalc: bool,
) -> Result<(Sheet, StyleTable, crate::cell_images::Assets)> {
    let mut extra = Vec::with_capacity(files.len());
    for path in files {
        let (mut book, diag) = crate::xlsx::load_diag(path)?;
        ensure!(
            !diag.has_fatal(),
            "无法完整读取 {}：{}",
            path.display(),
            diag.summary()
        );
        if book.calc_pending {
            crate::formula::recalc_all(&mut book);
        }
        extra.push((path.display().to_string(), book));
    }
    if needs_recalc {
        crate::formula::recalc_all(&mut current);
    }
    let mut assets = current.cell_images.clone();
    let mut inputs = Vec::new();
    for (si, sheet) in current.sheets.iter().enumerate() {
        if selected_ids.contains(&sheet.identity) && !sheet.hidden {
            inputs.push((
                title,
                image_value_sheet(&current, si, &mut assets),
                &current.styles,
                current.date_system,
            ));
        }
    }
    for (label, book) in &extra {
        let filename = std::path::Path::new(label)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(label);
        for (si, _) in book.sheets.iter().enumerate().filter(|(_, s)| !s.hidden) {
            inputs.push((
                filename,
                image_value_sheet(book, si, &mut assets),
                &book.styles,
                book.date_system,
            ));
        }
    }
    let sources: Vec<_> = inputs
        .iter()
        .map(|(t, sh, styles, epoch)| (*t, sh.as_ref(), *styles, *epoch))
        .collect();
    let mut styles = current.styles.clone();
    let sheet = merge_tables(&sources, &mut styles, current.date_system)?;
    Ok((sheet, styles, assets))
}

/// Maximum number of sheets produced by a single `split_table` operation to prevent
/// accidental high-cardinality key columns (e.g. transaction IDs) from creating tens of
/// thousands of worksheets or files.
pub const MAX_SPLIT_SHEETS: usize = 256;

pub fn split_table(
    sh: &Sheet,
    key: u32,
    styles: &StyleTable,
    dest: &mut StyleTable,
    taken: &mut HashSet<String>,
) -> Result<Vec<Sheet>> {
    let (header, cols) = column_headers(sh)?;
    ensure!(cols.iter().any(|(c, _)| *c == key), "拆分列超出数据表");
    let mut groups: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for r in rows(sh, header) {
        let label = sh.value(r, key).display();
        if !groups.contains_key(&label) {
            ensure!(
                groups.len() < MAX_SPLIT_SHEETS,
                "拆分结果超过 {} 张工作表上限，请选择分组较少的拆分列或先筛选数据",
                MAX_SPLIT_SHEETS
            );
        }
        groups.entry(label).or_default().push(r);
    }
    ensure!(!groups.is_empty(), "没有可拆分的数据行");
    let mut result = Vec::new();
    let mut map = HashMap::new();
    for (label, rows) in groups {
        let mut part = Sheet::new(&unique_sheet_name(&label, taken));
        for (dr, r) in std::iter::once(header).chain(rows).enumerate() {
            for (dc, (c, _)) in cols.iter().enumerate() {
                snapshot_cell(
                    sh,
                    (r, *c),
                    &mut part,
                    (dr as u32, dc as u32),
                    &mut map,
                    styles,
                    dest,
                    (DateSystem::D1900, DateSystem::D1900),
                );
            }
        }
        result.push(part);
    }
    Ok(result)
}

fn record_key(value: &Value) -> Option<String> {
    match value {
        Value::Empty => None,
        Value::Text(s) if s.trim().is_empty() => None,
        Value::Number(n) => Some(format!("N{:016x}", if *n == 0. { 0 } else { n.to_bits() })),
        Value::Text(s) => Some(format!("T{s}")),
        Value::Bool(b) => Some(format!("B{b}")),
        Value::Error(_) => None,
    }
}

pub fn reconcile(
    left: &Sheet,
    lk: u32,
    right: &Sheet,
    rk: u32,
    dest: &mut StyleTable,
) -> Result<Sheet> {
    let (lh, lc) = column_headers(left)?;
    let (rh, rc) = column_headers(right)?;
    ensure!(
        lc.iter().any(|(c, _)| *c == lk) && rc.iter().any(|(c, _)| *c == rk),
        "主键列超出表头"
    );
    let mut keys: BTreeMap<String, (Value, Option<u32>, Option<u32>)> = BTreeMap::new();
    for (sh, header, key, is_left) in [(left, lh, lk, true), (right, rh, rk, false)] {
        for r in rows(sh, header) {
            let value = sh.value(r, key);
            let k = record_key(&value)
                .ok_or_else(|| anyhow::anyhow!("「{}」第 {} 行主键为空或错误", sh.name, r + 1))?;
            let entry = keys.entry(k).or_insert((value, None, None));
            let slot = if is_left { &mut entry.1 } else { &mut entry.2 };
            ensure!(
                slot.replace(r).is_none(),
                "「{}」主键「{}」重复（第 {} 行）",
                sh.name,
                entry.0.display(),
                r + 1
            );
        }
    }
    let mut fields = BTreeMap::new();
    for (c, name) in lc {
        if c != lk {
            fields.entry(name).or_insert((None, None)).0 = Some(c);
        }
    }
    for (c, name) in rc {
        if c != rk {
            fields.entry(name).or_insert((None, None)).1 = Some(c);
        }
    }
    let mut out = Sheet::new("核对差异");
    for (c, title) in [
        "主键",
        "核对结果",
        "字段",
        "左表值",
        "右表值",
        "左表行",
        "右表行",
    ]
    .iter()
    .enumerate()
    {
        out.set(0, c as u32, text_cell(*title));
    }
    let yellow = dest.intern(crate::style::CellStyle {
        fill: Some([255, 224, 158]),
        ..Default::default()
    });
    let mut highlights = HashMap::from([(0u16, yellow)]);
    let mut next = 1;
    for (_, (key, l, r)) in keys {
        for (field, (a, b)) in &fields {
            let lv = l.and_then(|r| a.map(|c| left.value(r, c)));
            let rv = r.and_then(|r| b.map(|c| right.value(r, c)));
            if l.is_some() && r.is_some() && lv == rv {
                continue;
            }
            ensure!(next < 1_048_576, "差异记录超过工作表行数");
            let status = if l.is_none() {
                "仅右表"
            } else if r.is_none() {
                "仅左表"
            } else if a.is_none() || b.is_none() {
                "缺少字段"
            } else {
                "值不同"
            };
            out.set(
                next,
                0,
                Cell {
                    value: key.clone(),
                    formula: None,
                },
            );
            out.set(next, 1, text_cell(status));
            out.set(next, 2, text_cell(field));
            let key_style = l
                .map(|row| left.style_of(row, lk))
                .or_else(|| r.map(|row| right.style_of(row, rk)))
                .unwrap_or(0);
            out.set_style(next, 0, key_style);
            for (c, v, style) in [
                (3, lv, l.zip(*a).map(|(row, col)| left.style_of(row, col))),
                (4, rv, r.zip(*b).map(|(row, col)| right.style_of(row, col))),
            ] {
                if let Some(value) = v {
                    out.set(
                        next,
                        c,
                        Cell {
                            value,
                            formula: None,
                        },
                    );
                }
                let base = style.unwrap_or(0);
                let highlight = *highlights.entry(base).or_insert_with(|| {
                    let mut highlighted = dest.get(base).clone();
                    highlighted.fill = Some([255, 224, 158]);
                    dest.intern_derived(base, highlighted)
                });
                out.set_style(next, c, highlight);
            }
            for (c, r) in [(5, l), (6, r)] {
                if let Some(r) = r {
                    out.set(
                        next,
                        c,
                        Cell {
                            value: Value::Number(f64::from(r + 1)),
                            formula: None,
                        },
                    );
                }
            }
            next += 1;
        }
        if fields.is_empty() && (l.is_none() || r.is_none()) {
            ensure!(next < 1_048_576, "差异记录超过工作表行数");
            out.set(
                next,
                0,
                Cell {
                    value: key,
                    formula: None,
                },
            );
            out.set(
                next,
                1,
                text_cell(if l.is_none() {
                    "仅右表"
                } else {
                    "仅左表"
                }),
            );
            out.set_style(next, 1, yellow);
            next += 1;
        }
    }
    Ok(out)
}

pub fn directory(sheets: &[Sheet]) -> Sheet {
    let mut out = Sheet::new("工作表目录");
    out.set(0, 0, text_cell("工作表"));
    let mut r = 1;
    for sh in sheets.iter().filter(|s| !s.hidden) {
        out.set(r, 0, text_cell(&sh.name));
        out.hyperlinks.insert(
            (r, 0),
            crate::hyperlinks::Hyperlink {
                location: format!("'{}'!A1", sh.name.replace('\'', "''")),
                ..Default::default()
            },
        );
        r += 1;
    }
    out.hyperlinks_dirty = true;
    out
}

pub fn resident_id(raw: &str) -> Result<(String, &'static str)> {
    let id = raw.trim().to_ascii_uppercase();
    ensure!(id.is_ascii(), "证件号码无效");
    let (digits, birth, sequence) = match id.len() {
        18 => {
            ensure!(id[..17].bytes().all(|b| b.is_ascii_digit()), "证件号码无效");
            let weights = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
            let sum: usize = id
                .bytes()
                .take(17)
                .zip(weights)
                .map(|(b, w)| usize::from(b - b'0') * w)
                .sum();
            ensure!(b"10X98765432"[sum % 11] == id.as_bytes()[17], "校验位错误");
            (&id[..6], id[6..14].to_owned(), id.as_bytes()[16])
        }
        15 if id.bytes().all(|b| b.is_ascii_digit()) => {
            (&id[..6], format!("19{}", &id[6..12]), id.as_bytes()[14])
        }
        _ => bail!("证件号码应为 15 或 18 位"),
    };
    ensure!(!digits.starts_with('0'), "行政区划代码无效");
    let (y, m, d) = (
        birth[..4].parse::<i32>()?,
        birth[4..6].parse::<u32>()?,
        birth[6..].parse::<u32>()?,
    );
    ensure!(
        y >= 1800
            && (y, m, d) != (1900, 2, 29)
            && crate::formula::date_to_serial_in(crate::model::DateSystem::D1900, y, m, d)
                .is_some(),
        "出生日期无效"
    );
    Ok((
        format!("{y:04}-{m:02}-{d:02}"),
        if (sequence - b'0') % 2 == 1 {
            "男"
        } else {
            "女"
        },
    ))
}

pub fn mask(raw: &str, phone: bool) -> Option<String> {
    let digits: String = raw
        .trim()
        .chars()
        .filter(|&c| c != ' ' && c != '-')
        .collect();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let prefix = if phone {
        if digits.len() != 11 || !digits.starts_with('1') {
            return None;
        }
        3
    } else {
        if !(12..=19).contains(&digits.len()) {
            return None;
        }
        4
    };
    Some(format!(
        "{}{}{}",
        &digits[..prefix],
        "*".repeat(digits.len() - prefix - 4),
        &digits[digits.len() - 4..]
    ))
}
