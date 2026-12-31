//! Data tools produce value snapshots so independent workbooks have no dangling formula links.
use crate::model::{Cell, DateSystem, Sheet, Value};
use crate::style::StyleTable;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};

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
    image_sheet(book, si, assets, None)
}

/// Like [`image_value_sheet`], for a sheet whose formulas stay live: a formula such as
/// `IF(A2>0,DISPIMG("id",1),"")` that `keep` accepts is left alone and every photo it can show is
/// added to `assets`. It is still frozen when a photo cannot travel under its own ID.
pub(crate) fn image_live_sheet<'a>(
    book: &'a crate::Workbook,
    si: usize,
    assets: &mut crate::cell_images::Assets,
    keep: &dyn Fn(&str) -> bool,
) -> std::borrow::Cow<'a, Sheet> {
    image_sheet(book, si, assets, Some(keep))
}

/// Whether `id` in `assets` is another photo. Independent workbooks can reuse an ID.
fn photo_id_taken(
    assets: &crate::cell_images::Assets,
    id: &str,
    photo: &crate::cell_images::CellImage,
) -> bool {
    assets.get(id).is_some_and(|a| !std::sync::Arc::ptr_eq(&a.data, &photo.data) && a != photo)
}

/// Add the photos behind the literal IDs in `formula`, all or none.
fn carry_photos(
    book: &crate::Workbook,
    formula: &str,
    at: crate::CellRef,
    assets: &mut crate::cell_images::Assets,
) -> bool {
    let mut ids = HashSet::new();
    if !crate::cell_images::referenced_ids(formula, at.row, at.col, &mut ids) {
        return false;
    }
    let photos: Vec<_> = ids.iter().filter_map(|id| book.cell_images.get_key_value(id)).collect();
    if photos.iter().any(|(id, photo)| photo_id_taken(assets, id, photo)) {
        return false;
    }
    assets.extend(photos.into_iter().map(|(id, photo)| (id.clone(), photo.clone())));
    true
}

fn image_sheet<'a>(
    book: &'a crate::Workbook,
    si: usize,
    assets: &mut crate::cell_images::Assets,
    keep: Option<&dyn Fn(&str) -> bool>,
) -> std::borrow::Cow<'a, Sheet> {
    let sheet = &book.sheets[si];
    let mut frozen = std::borrow::Cow::Borrowed(sheet);
    let mut images = crate::cell_images::ImageResolver::new(book);
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    for (loc, cell) in sheet.formula_cells() {
        let Some(fr) = cell.formula_ref() else {
            continue;
        };
        let f_cow = fr.as_cow();
        let own_image = crate::cell_images::calls_image_function(&f_cow);
        let live = keep.is_some_and(|keep| {
            own_image && !crate::cell_images::is_direct_image_formula(&f_cow) && keep(&f_cow)
        });
        if live && carry_photos(book, &f_cow, loc, assets) {
            continue;
        }
        let Some(image) = images.resolve(si, loc.row, loc.col, f_cow.as_ref()) else {
            if live {
                // It shows no photo now, and later it would look up an ID that means another photo here.
                let value = cell.value().into_owned();
                frozen.to_mut().set(loc.row, loc.col, Cell { value, formula: None });
            }
            continue;
        };
        // `=B1` keeps showing the picture that B1 takes along.
        if !own_image && keep.is_some_and(|keep| keep(&f_cow)) {
            continue;
        }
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
            let mut suffix = 1;
            while photo_id_taken(assets, &id, asset) {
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
                    crate::cell_images::is_frozen_image_formula(f)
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
    let mut out = Sheet::new_blank("合并总表");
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
    ask: crate::other_book::AskPassword<'_>,
) -> Result<(Sheet, StyleTable, crate::cell_images::Assets)> {
    let mut extra = Vec::with_capacity(files.len());
    for path in files {
        let (mut book, diag) = crate::other_book::load_workbook(path, ask)
            .with_context(|| format!("无法读取 {}", path.display()))?;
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

pub fn directory(sheets: &[Sheet]) -> Sheet {
    let mut out = Sheet::new_blank("工作表目录");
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
