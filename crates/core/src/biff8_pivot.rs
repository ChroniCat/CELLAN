//! BIFF8 worksheet-backed PivotTables (MS-XLS §§2.1.7.12, 2.2.5).
//! The worksheet's existing cells are the displayed report. SxView/SXLI describe
//! its layout, and SXStreamID/DCONREF bind it to an actual refreshable cache.
use crate::model::{Sheet, Value, Workbook};
use crate::pivot::{Agg, GroupBy};
use crate::pivot_engine::{
    self, AxisFieldExt, FieldSortMode, PivotGridMeta, PivotRowKind, PivotTableModel, SubtotalMode,
    SubtotalPos, TopNKind, TopNMode, ValuesAxis,
};
use crate::pivot_multi::ShowAs;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};

pub(crate) struct EncodedPivot {
    pub(crate) sheet: usize,
    pub(crate) globals: Vec<u8>,
    pub(crate) records: Vec<u8>,
    pub(crate) stream_id: u16,
    pub(crate) cache: Vec<u8>,
}

fn word(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn words(out: &mut Vec<u8>, values: &[u16]) {
    for &v in values {
        word(out, v);
    }
}

fn rec(out: &mut Vec<u8>, tag: u16, data: &[u8]) {
    // Ordinary records here are bounded by the limits on field names and
    // worksheet columns. SXLI records are split into 8224-byte chunks.
    debug_assert!(data.len() <= 8224);
    words(out, &[tag, data.len() as u16]);
    out.extend_from_slice(data);
}

fn string_len(s: &str) -> Result<u16> {
    let n = s.encode_utf16().count();
    ensure!(
        n <= 255 && !s.contains('\0'),
        ".xls 透视表名称或项目文字超出 255 字符或含无效字符"
    );
    Ok(n as u16)
}

fn string_body(out: &mut Vec<u8>, s: &str) {
    out.push(1);
    for unit in s.encode_utf16() {
        word(out, unit);
    }
}

fn name(out: &mut Vec<u8>, s: &str) -> Result<()> {
    ensure!(!s.is_empty(), ".xls 透视表字段名不能为空");
    word(out, string_len(s)?);
    string_body(out, s);
    Ok(())
}

pub(crate) fn globals(
    id: u16,
    source: &Sheet,
    (r0, c0, r1, c1): (u32, u32, u32, u32),
) -> Result<Vec<u8>> {
    ensure!(
        r0 < r1 && r1 < 65536 && c0 <= c1 && c1 < 256,
        ".xls 透视表源区域无效"
    );
    let mut out = Vec::new();
    rec(&mut out, 0x00d5, &id.to_le_bytes()); // SXStreamID
    rec(&mut out, 0x00e3, &1u16.to_le_bytes()); // SXVS, worksheet
    let mut reference = Vec::new();
    words(&mut reference, &[r0 as u16, r1 as u16]);
    reference.extend_from_slice(&[c0 as u8, c1 as u8]);
    // DConRef stores a virtual path with a leading 0x02 for a sheet in
    // this workbook. It is a character in the string, not a separate byte.
    name(&mut reference, &format!("\u{2}{}", source.name))?;
    rec(&mut out, 0x0051, &reference);
    Ok(out)
}

#[derive(Default)]
struct Field<'a> {
    axis: u16,
    ext: Option<&'a AxisFieldExt>,
    parent: Option<u16>,
    calendar: Option<(usize, u16)>,
    subtotal: bool,
    // Only axes need a dictionary. Numeric measures and unused columns
    // are streamed directly, including when there are >32,500 distinct values.
    members: HashMap<String, u16>,
    indices: Vec<u16>,
    flags: u16,
    flags_at: usize,
}

// A calendar group is a derived cache field. The base field keeps every
// distinct date and is the only field of the pair indexed by SXDBB. SxRng
// supplies Excel with the rule to put new dates into groups on refresh.
fn calendar_field(
    out: &mut Vec<u8>,
    field: &mut Field,
    base: &Field,
    column: usize,
    unit: u16,
    source_name: &str,
) -> Result<()> {
    let mut start = f64::INFINITY;
    let mut end = f64::NEG_INFINITY;
    for key in base.members.keys() {
        let serial = crate::pivot::member_date(key)
            .or_else(|| crate::pivot::member_number(key))
            .context(".xls 透视表日期分组需要整列有效的日期数值")?;
        start = start.min(serial.floor());
        end = end.max(serial.floor() + 1.0);
    }
    let date = |n| crate::formula::serial_to_date_pub(n).context(".xls 透视分组日期无效");
    let (first, m, d) = date(start)?;
    let (last, _, _) = date(end - 1.0)?;
    let (until, m2, d2) = date(end)?;
    let mut labels = vec![format!("<{first}-{m:02}-{d:02}")];
    let label = match unit {
        7 => {
            labels.extend((first..=last).map(|y| y.to_string()));
            "年"
        }
        6 => {
            labels.extend((1..=4).map(|q| format!("第{q}季度")));
            "季度"
        }
        5 => {
            labels.extend((1..=12).map(|m| format!("{m:02}月")));
            "月"
        }
        _ => bail!(".xls 透视表日期分组类型无效"),
    };
    labels.push(format!(">{until}-{m2:02}-{d2:02}"));
    let n = labels.len() as u16;
    let mut data = Vec::new();
    words(&mut data, &[0x11, 0xffff, column as u16, n, n, 0, 0]);
    name(&mut data, &format!("{label}({source_name})"))?;
    rec(out, 0xc7, &data); // SXFDB, grouping field
    rec(out, 0x1bb, &[0, 0]);
    for (i, text) in labels.into_iter().enumerate() {
        data.clear();
        name(&mut data, &text)?;
        rec(out, 0xcd, &data);
        field.members.insert(text, i as u16);
    }
    words(out, &[0xd8, 2, (unit << 2) | 3]); // SxRng, automatic start/end
    for bound in [start, end] {
        encode_item(out, &Value::Number(bound), true, &mut 0)?;
    }
    words(out, &[0xcc, 2, 1]); // SXInt, interval of one unit
    Ok(())
}

fn member_slot(field: &Field, key: &str) -> Result<u16> {
    // CELLAN keys for a month or quarter under a year include the year.
    // Excel stores separate slots for the two levels of the hierarchy.
    if let Some((_, unit @ (5 | 6))) = field.calendar
        && let Some((_, part)) = key.split_once('-')
        && let Ok(n) = part.trim_start_matches('Q').parse::<u16>()
        && (1..=if unit == 5 { 12 } else { 4 }).contains(&n)
    {
        return Ok(n);
    }
    field
        .members
        .get(key)
        .copied()
        .context(".xls 透视表数据源已变更，请先刷新透视表")
}

fn encode_item(out: &mut Vec<u8>, value: &Value, date: bool, flags: &mut u16) -> Result<()> {
    match value {
        Value::Empty => rec(out, 0xcf, &[]),
        Value::Text(s) => {
            *flags |= 0x0080;
            let n = string_len(s)?;
            words(out, &[0xcd, 3 + 2 * n, n]);
            string_body(out, s);
        }
        Value::Bool(v) => rec(out, 0xca, &u16::from(*v).to_le_bytes()),
        Value::Error(err) => {
            use crate::formula::ErrKind::*;
            let code: u16 = match err {
                Null => 0,
                Div0 => 7,
                Value => 15,
                Ref => 23,
                Name => 29,
                Num => 36,
                Na => 42,
                _ => bail!(".xls 透视表缓存不能保留此错误类型"),
            };
            rec(out, 0xcb, &code.to_le_bytes());
        }
        Value::Number(n) if date => {
            let (year, month, day) =
                crate::formula::serial_to_date_pub(*n).context(".xls 透视表日期无效")?;
            let seconds = (n.fract() * 86400.0).round();
            ensure!(
                (1900..=9999).contains(&year) && (0.0..86400.0).contains(&seconds),
                ".xls 透视表缓存日期超出范围"
            );
            let seconds = seconds as u32;
            *flags |= 0x0900;
            words(out, &[0xce, 8, year as u16, month as u16]);
            out.extend_from_slice(&[
                day as u8,
                (seconds / 3600) as u8,
                (seconds / 60 % 60) as u8,
                (seconds % 60) as u8,
            ]);
        }
        Value::Number(n) => {
            ensure!(n.is_finite(), ".xls 透视表缓存不能保存非有限数值");
            *flags |= 0x0120;
            rec(out, 0xc9, &n.to_le_bytes());
        }
    }
    Ok(())
}

fn build_cache(
    wb: &Workbook,
    model: &PivotTableModel,
    source: &Sheet,
    fields: &mut [Field],
    meta: &PivotGridMeta,
    id: u16,
) -> Result<Vec<u8>> {
    let (r0, c0, r1, c1) = model.spec.source;
    let count = r1 - r0;
    let save = model.options.save_data;
    let mut out = Vec::new();
    let mut db = count.to_le_bytes().to_vec();
    let flags = 0x20 | u16::from(save) | (u16::from(model.options.refresh_on_load) << 2);
    let n = fields.len() as u16;
    words(
        &mut db,
        &[
            id,
            flags,
            0,
            (c1 - c0 + 1) as u16,
            n,
            if model.spec.values.is_empty() {
                0
            } else {
                meta.matched_row_count.min(count as usize) as u16
            },
            1,
            0xffff,
        ],
    );
    rec(&mut out, 0xc6, &db); // SXDB
    rec(&mut out, 0x122, &[0; 12]); // SXDBEx, no calculated fields

    let names = pivot_engine::source_field_names(source, model.spec.source);
    let mut indexed = Vec::new();
    let mut direct = Vec::new();
    let (fields, derived) = fields.split_at_mut(names.len());
    for (i, field) in fields.iter_mut().enumerate() {
        let col = c0 + i as u32;
        let mut items = Vec::new();
        ensure!(
            !matches!(source.value_ref(r0, col).as_ref(), Value::Empty),
            ".xls 透视表源数据的第 {} 列缺少字段名",
            col + 1
        );
        if field.axis & 3 != 0 || field.parent.is_some() {
            indexed.push(i);
            field.flags |= 1;
            for row in r0 + 1..=r1 {
                let key =
                    pivot_engine::source_member_key(source, &wb.styles, row, col, &GroupBy::None);
                let index = if let Some(index) = field.members.get(&key) {
                    *index
                } else {
                    let index = field.members.len();
                    ensure!(
                        index < 32500,
                        ".xls 透视表字段「{}」的项目超过 32500 个",
                        names[i]
                    );
                    let value = source.value_ref(row, col);
                    encode_item(
                        &mut items,
                        value.as_ref(),
                        field.parent.is_some() || crate::pivot::member_date(&key).is_some(),
                        &mut field.flags,
                    )?;
                    field.members.insert(key, index as u16);
                    index as u16
                };
                if save {
                    field.indices.push(index);
                }
            }
            if field.members.len() > 255 {
                field.flags |= 0x0200;
            }
        } else {
            direct.push(i);
        }
        let members = field.members.len() as u16;
        let mut data = Vec::new();
        if field.parent.is_some() {
            field.flags |= 0x08;
        }
        words(
            &mut data,
            &[
                0,
                field.parent.unwrap_or(0xffff),
                0xffff,
                members,
                0,
                0,
                members,
            ],
        );
        name(&mut data, &names[i])?;
        field.flags_at = out.len() + 4;
        rec(&mut out, 0xc7, &data); // SXFDB
        rec(&mut out, 0x1bb, &[0, 0]); // SXFDBType
        out.append(&mut items);
    }
    for field in derived {
        let (base, unit) = field.calendar.context(".xls 透视表分组字段缺失")?;
        calendar_field(&mut out, field, &fields[base], base, unit, &names[base])?;
    }

    if save {
        let mut row_ids = Vec::with_capacity(2 * indexed.len());
        for row in r0 + 1..=r1 {
            if !indexed.is_empty() {
                row_ids.clear();
                for &i in &indexed {
                    let field = &fields[i];
                    let index = field.indices[(row - r0 - 1) as usize];
                    if field.flags & 0x0200 != 0 {
                        word(&mut row_ids, index);
                    } else {
                        row_ids.push(index as u8);
                    }
                }
                rec(&mut out, 0xc8, &row_ids); // SXDBB
            }
            for &i in &direct {
                let value = source.value_ref(row, c0 + i as u32);
                encode_item(&mut out, value.as_ref(), false, &mut fields[i].flags)?;
            }
        }
    }
    for field in fields {
        if field.flags & 0x0800 == 0 {
            field.flags |= 0x0400;
        } else {
            ensure!(
                field.flags & 0x0020 == 0,
                ".xls 透视字段不能同时含日期和普通数字"
            );
        }
        out[field.flags_at..field.flags_at + 2].copy_from_slice(&field.flags.to_le_bytes());
    }
    rec(&mut out, 0x0a, &[]);
    Ok(out)
}

fn data_field(out: &mut Vec<u8>, model: &PivotTableModel, source: &Sheet) -> Result<()> {
    for (v, caption) in model.spec.values.iter().zip(model.value_captions(source)) {
        let agg = match v.agg {
            Agg::Sum => 0,
            Agg::Count => 1,
            Agg::Avg => 2,
            Agg::Max => 3,
            Agg::Min => 4,
            Agg::Product => 5,
            Agg::CountNums => 6,
            Agg::StdDev => 7,
            Agg::StdDevP => 8,
            Agg::Var => 9,
            Agg::VarP => 10,
            _ => bail!(".xls 透视表不支持「{}」汇总", v.agg.label()),
        };
        let show = match v.show_as {
            ShowAs::Normal => 0,
            ShowAs::PercentOfRow => 5,
            ShowAs::PercentOfColumn => 6,
            ShowAs::PercentOfTotal => 7,
            ShowAs::Index => 8,
            _ => bail!(".xls 透视表暂不支持此值显示方式"),
        };
        let mut data = Vec::new();
        let fmt = if v.show_as.percent_format() { 10 } else { 0 };
        words(
            &mut data,
            &[(v.col - model.spec.source.1) as u16, agg, show, 0, 0, fmt],
        );
        name(&mut data, &caption)?;
        rec(out, 0xc5, &data); // SXDI
    }
    Ok(())
}

const DATA_FIELD: u16 = 0xfffe;

fn view_field(out: &mut Vec<u8>, field: &Field, n_values: usize) -> Result<()> {
    let subtotal = u16::from(field.subtotal);
    let n = field.members.len() as u16;
    let mut data = Vec::new();
    words(&mut data, &[field.axis, subtotal, subtotal, n + subtotal]);
    if let Some(caption) = field.ext.and_then(|e| e.custom_caption.as_deref()) {
        name(&mut data, caption)?;
    } else {
        word(&mut data, 0xffff);
    }
    rec(out, 0xb1, &data); // Sxvd
    let hidden: HashSet<&str> = field
        .ext
        .into_iter()
        .flat_map(|e| e.hidden_items.iter().map(String::as_str))
        .collect();
    // SXLI references slots in the view. Keep SXVI slots in cache order, even
    // for hidden items, so that a filter cannot renumber subsequent items.
    let mut keys = vec![""; n as usize];
    for (key, &index) in &field.members {
        keys[index as usize] = key;
    }
    for (i, key) in keys.into_iter().enumerate() {
        let hide = !hidden.is_empty() && crate::pivot::member_is_selected(key, &hidden);
        data.clear();
        words(&mut data, &[0, u16::from(hide), i as u16]);
        if let Some(caption) = field.ext.and_then(|e| e.item_captions.get(key)) {
            name(&mut data, caption)?;
        } else {
            word(&mut data, 0xffff);
        }
        rec(out, 0xb2, &data); // SXVI
    }
    if field.subtotal {
        words(out, &[0xb2, 8, 1, 0, 0xffff, 0xffff]);
    }
    let mut flags = 0x141e;
    let mut count = 10;
    let mut sort = 0xffff;
    let mut show = 0xffff;
    if let Some(ext) = field.ext {
        flags |= u16::from(ext.show_all_items);
        match ext.sort {
            FieldSortMode::Source => {}
            // SxRng items are already chronological. Excel would otherwise
            // compare localized captions as text (e.g. 12月 before 2月).
            FieldSortMode::PinyinAsc if field.calendar.is_some() => {}
            FieldSortMode::Manual => bail!(".xls 透视表暂不支持手工排序"),
            mode => {
                flags |= 0x0200;
                if matches!(
                    mode,
                    FieldSortMode::PinyinDesc | FieldSortMode::ValueDesc(_)
                ) {
                    flags &= !0x0400;
                }
                if let FieldSortMode::ValueDesc(i) | FieldSortMode::ValueAsc(i) = mode {
                    ensure!(i < n_values, ".xls 透视表排序值字段不存在");
                    sort = i as u16;
                }
            }
        }
        if let Some(filter) = &ext.top_n {
            ensure!(
                filter.mode == TopNMode::Items
                    && filter.threshold.fract() == 0.0
                    && (1.0..=255.0).contains(&filter.threshold)
                    && filter.value_idx < n_values,
                ".xls 透视表仅支持按值筛选前或后 1 到 255 项"
            );
            flags |= 0x0800;
            if filter.kind != TopNKind::Top {
                flags &= !0x1000;
            }
            count = filter.threshold as u16;
            show = filter.value_idx as u16;
        }
    }
    words(
        out,
        &[
            0x100,
            20,
            flags,
            (count << 8) | 0x80,
            sort,
            show,
            0,
            0xffff,
            0,
            0,
            0,
            0,
        ],
    ); // SXVDEx
    Ok(())
}

/// SXLI has one fixed-size entry per displayed row (or column). When an
/// axis is empty Excel still writes a zero-dimensional entry for the value.
fn lines(
    out: &mut Vec<u8>,
    fields: &[Field],
    axis: &[u16],
    meta: &PivotGridMeta,
    rows: bool,
    start: usize,
    count: usize,
) -> Result<()> {
    let multi = axis.contains(&DATA_FIELD);
    let mut data = Vec::new();
    let mut tag = 0xb5;
    let mut previous = Vec::new();
    let mut indices = vec![0u16; axis.len()];
    for line in start..start + count {
        let (paths, subtotal, grand, value) = if rows {
            let kind = meta.row_kinds.get(line).context(".xls 透视表行索引缺失")?;
            (
                &meta.row_paths_by_grid_row,
                matches!(kind, PivotRowKind::Subtotal(_)),
                *kind == PivotRowKind::GrandTotal,
                &meta.row_value_idx,
            )
        } else {
            (
                &meta.col_paths_by_grid_col,
                meta.col_is_subtotal.get(line).copied().unwrap_or(false),
                meta.col_is_grand_total.get(line).copied().unwrap_or(false),
                &meta.col_value_idx,
            )
        };
        let val = if multi {
            value.get(line).copied().flatten().unwrap_or_default() as u16
        } else {
            0
        };
        let mut path = paths
            .get(line)
            .and_then(Option::as_ref)
            .into_iter()
            .flatten();
        let mut flags = (val << 1) | if multi { 0x1000 } else { 0 };
        let mut displayed = 0;
        indices.fill(0);
        let kind = if grand {
            flags |= 0x0a00 | u16::from(multi);
            displayed = 1;
            13
        } else {
            for (position, &id) in axis.iter().enumerate() {
                indices[position] = if id == DATA_FIELD {
                    val
                } else if let Some(key) = path.next() {
                    member_slot(&fields[id as usize], key)?
                } else if subtotal {
                    break;
                } else {
                    bail!(".xls 透视表项目不完整，请先刷新透视表");
                };
                displayed += 1;
            }
            if subtotal {
                flags |= 0x0200 | u16::from(multi);
                1
            } else {
                0
            }
        };
        let repeated = previous
            .iter()
            .zip(&indices)
            .take_while(|(a, b)| a == b)
            .count()
            .min((displayed as usize).saturating_sub(1));
        words(&mut data, &[repeated as u16, kind, displayed, flags]);
        words(&mut data, &indices);
        // Excel expects every non-final SXLI fragment to be exactly 8224
        // bytes, even when this splits a line. A shorter first fragment can
        // make Excel discard the displayed report until a manual refresh.
        if data.len() >= 8224 {
            rec(out, tag, &data[..8224]);
            tag = 0x003c; // Continue
            data.drain(..8224);
        }
        previous.clone_from(&indices);
    }
    if !data.is_empty() {
        rec(out, tag, &data);
    }
    Ok(())
}

fn view(
    model: &PivotTableModel,
    source: &Sheet,
    fields: &[Field],
    meta: &PivotGridMeta,
    cache_index: u16,
    [mut rows, mut cols]: [Vec<u16>; 2],
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let spec = &model.spec;
    let options = &model.options;
    let n_values = spec.values.len();
    let values_on_rows = options.values_axis == ValuesAxis::Row && n_values > 1;
    if n_values > 1 {
        let axis = if values_on_rows { &mut rows } else { &mut cols };
        ensure!(
            options.values_pos.is_none_or(|pos| pos >= axis.len()),
            ".xls 透视表的多值字段必须放在轴末尾"
        );
        axis.push(DATA_FIELD);
    }
    // The wizard reserves a placeholder for an empty view. Its persisted
    // rectangle survives a reopen, while freshly computed metadata is 1x1.
    let blank = rows.is_empty() && cols.is_empty() && n_values == 0;
    let (top, left, bottom, right) = if blank { model.rect } else { meta.rect };
    let row_start = meta.header_rows as usize;
    let col_start = meta.row_label_cols as usize;
    ensure!(
        top <= bottom
            && left <= right
            && bottom < 65536
            && right < 256
            && meta.header_rows >= cols.len() as u32
            && meta.header_rows <= bottom - top + u32::from(n_values == 0)
            && meta.row_label_cols <= right - left + u32::from(n_values == 0 && cols.is_empty()),
        ".xls 透视表区域为空或超出 65536 行、256 列"
    );
    // Excel validates the origin against the report even before a field is
    // assigned. An absolute 1 for a blank view breaks any anchor below row 2.
    let data_row = if blank { top } else { top + meta.header_rows };
    let data_col = left + meta.row_label_cols;
    ensure!(
        data_row <= 65535 && data_col <= 255,
        ".xls 透视表数据区超出工作表范围"
    );
    let (n_rows, n_cols) = if n_values == 0 {
        (0, 0)
    } else {
        (bottom - data_row + 1, right - data_col + 1)
    };
    ensure!(n_rows <= 32767, ".xls 透视表数据行不能超过 32767 行");
    ensure!(
        !model.name.is_empty() && (1..=254).contains(&string_len(&options.data_caption)?),
        ".xls 透视表名称或值标题无效"
    );
    let mut data = Vec::new();
    words(
        &mut data,
        &[
            top as u16,
            bottom as u16,
            left as u16,
            right as u16,
            data_row as u16 - cols.len() as u16,
            data_row as u16,
            data_col as u16,
            cache_index,
            0,
            if values_on_rows { 1 } else { 2 },
            0xffff,
            fields.len() as u16,
            rows.len() as u16,
            cols.len() as u16,
            0,
            n_values as u16,
            n_rows as u16,
            n_cols as u16,
            0x0208
                | u16::from(options.col_grand_totals)
                | (u16::from(options.row_grand_totals) << 1),
            1,
            string_len(&model.name)?,
            string_len(&options.data_caption)?,
        ],
    );
    string_body(&mut data, &model.name);
    string_body(&mut data, &options.data_caption);
    rec(&mut out, 0xb0, &data); // SxView

    for field in fields {
        view_field(&mut out, field, n_values)?;
    }
    for axis in [&rows, &cols] {
        if !axis.is_empty() {
            words(&mut out, &[0xb4, (axis.len() * 2) as u16]); // SxIvd
            words(&mut out, axis);
        }
    }
    if n_values > 0 {
        data_field(&mut out, model, source)?;
        lines(
            &mut out,
            fields,
            &rows,
            meta,
            true,
            row_start,
            n_rows as usize,
        )?;
        lines(
            &mut out,
            fields,
            &cols,
            meta,
            false,
            col_start,
            n_cols as usize,
        )?;
    }
    // SXEx stores lengths in the fixed part, and the strings in the same
    // order after the style lengths. An empty replacement has no string data.
    data.clear();
    word(&mut data, 0); // csxformat
    let strings = [
        options.error_cell_text.as_deref().unwrap_or(""),
        &options.empty_cell_text,
    ];
    for s in strings {
        word(
            &mut data,
            if s.is_empty() { 0xffff } else { string_len(s)? },
        );
    }
    let flags = 0x0045
        | (u16::from(options.enable_drill) << 1)
        | (u16::from(options.preserve_formatting) << 3)
        | (u16::from(options.merge_labels) << 4)
        | (u16::from(options.error_cell_text.is_some()) << 5);
    words(
        &mut data,
        &[0xffff, 0, 0, 0, 0x0200, flags, 0xffff, 0xffff, 0xffff],
    );
    for s in strings {
        if !s.is_empty() {
            string_body(&mut data, s);
        }
    }
    rec(&mut out, 0xf1, &data);
    Ok(out)
}

fn encode_one(
    wb: &Workbook,
    model: &PivotTableModel,
    id: u16,
    cache_index: u16,
) -> Result<EncodedPivot> {
    let spec = &model.spec;
    let options = &model.options;
    let (r0, c0, r1, c1) = spec.source;
    ensure!(
        r0 < r1 && r1 < 65536 && c0 <= c1 && c1 < 256 && model.target_sheet < wb.sheets.len(),
        ".xls 透视表的源区域或目标工作表无效"
    );
    let source = wb
        .sheets
        .iter()
        .find(|s| model.source_sheet_id == Some(s.identity))
        .or_else(|| {
            wb.sheets
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&model.source_sheet))
        })
        .context(".xls 透视表源工作表不存在")?;
    ensure!(spec.values.len() <= 256, ".xls 透视表值字段超过 256 个");
    ensure!(
        spec.filters.is_empty()
            && options.calc_fields.is_empty()
            && options.calc_items.is_empty()
            && options.slicers.is_empty()
            && options.slicer_filters.is_empty()
            && options.collapsed_cols.is_empty()
            && options.collapsed_rows.is_empty()
            && model.source_name.is_none(),
        ".xls 透视表暂不支持页筛选、计算字段、计算项、切片器、折叠或命名数据源"
    );
    let mut fields: Vec<Field> = (c0..=c1).map(|_| Field::default()).collect();
    let index = |col: u32| -> Result<usize> {
        ensure!((c0..=c1).contains(&col), ".xls 透视表字段超出源区域");
        Ok((col - c0) as usize)
    };
    let mut axes = [Vec::new(), Vec::new()];
    let mut calendar = HashSet::new();
    for (axis, dims, exts) in [
        (1, &spec.rows, &options.row_ext),
        (2, &spec.cols, &options.col_ext),
    ] {
        for (j, dim) in dims.iter().enumerate() {
            let base = index(dim.col)?;
            let unit = match dim.group {
                GroupBy::None => 0,
                GroupBy::Year => 7,
                GroupBy::Quarter | GroupBy::QuarterOfYear => 6,
                GroupBy::Month | GroupBy::MonthOfYear => 5,
                _ => bail!(".xls 透视表暂不支持此分组方式"),
            };
            if matches!(dim.group, GroupBy::Quarter | GroupBy::Month) {
                ensure!(dims[..j].iter().any(|d| d.col == dim.col && d.group == GroupBy::Year)
                    && exts.get(j).is_none_or(|e| e.hidden_items.is_empty() && e.item_captions.is_empty()),
                    ".xls 透视表的按月或按季分组需先添加年份层级，且不能单独筛选某年中的月份或季度");
            }
            let id = if unit != 0 {
                ensure!(
                    fields.len() < 256 && calendar.insert((base, unit)),
                    ".xls 透视表分组重复或字段过多"
                );
                let id = fields.len();
                fields[base].parent.get_or_insert(id as u16);
                fields.push(Field {
                    calendar: Some((base, unit)),
                    ..Default::default()
                });
                id
            } else {
                base
            };
            axes[axis as usize - 1].push(id as u16);
            let field = &mut fields[id];
            ensure!(field.axis == 0, ".xls 透视表暂不支持重复轴");
            field.axis = axis;
            field.subtotal = options.subtotal_pos != SubtotalPos::Off;
            if let Some(ext) = exts.get(j) {
                ensure!(
                    !options.subtotal_hidden_items || !ext.is_filtered(),
                    ".xls 透视表暂不支持计算筛选后隐藏项目的分类汇总"
                );
                ensure!(
                    ext.date_filter.is_none()
                        && ext.label_filter.is_none()
                        && ext.value_filter.is_none()
                        && ext.collapsed_items.is_empty()
                        && !ext.blank_line
                        && !matches!(ext.effective_subtotal_mode(), SubtotalMode::Custom(_)),
                    ".xls 透视表暂不支持条件筛选、折叠、空行或自定义分类汇总"
                );
                field.ext = Some(ext);
                field.subtotal &= ext.effective_subtotal_mode() == SubtotalMode::Auto;
            }
        }
    }
    for v in &spec.values {
        fields[index(v.col)?].axis |= 8;
    }
    let computed = model
        .last_meta
        .row_kinds
        .is_empty()
        .then(|| pivot_engine::compute_table_with_styles(source, &wb.styles, model));
    let meta = computed
        .as_ref()
        .map_or(&model.last_meta, |grid| &grid.meta);
    let cache = build_cache(wb, model, source, &mut fields, meta, id)?;
    Ok(EncodedPivot {
        sheet: model.target_sheet,
        globals: globals(id, source, model.spec.source)?,
        records: view(model, source, &fields, meta, cache_index, axes)?,
        stream_id: id,
        cache,
    })
}

pub(crate) fn encode(
    wb: &Workbook,
    first_id: u16,
    existing_count: u16,
) -> Result<Vec<EncodedPivot>> {
    crate::formula::with_date_system(wb.date_system, || {
        let mut names = HashSet::new();
        wb.pivots
            .iter()
            .enumerate()
            .map(|(i, model)| {
                ensure!(
                    names.insert(model.name.to_lowercase()),
                    ".xls 透视表名称重复"
                );
                let i = u16::try_from(i)?;
                let id = first_id.checked_add(i).context(".xls 透视缓存编号耗尽")?;
                let cache_index = existing_count
                    .checked_add(i)
                    .filter(|&v| v <= 32767)
                    .context(".xls 透视缓存数量超限")?;
                encode_one(wb, model, id, cache_index)
                    .with_context(|| format!("无法写入 .xls 透视表「{}」", model.name))
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Cell,
        pivot_multi::{AxisField, PivotSpec2, ValueField},
    };

    fn word_at(data: &[u8], pos: usize) -> u16 {
        u16::from_le_bytes([data[pos], data[pos + 1]])
    }

    fn records(mut data: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
        std::iter::from_fn(move || {
            if data.is_empty() {
                return None;
            }
            let tag = word_at(data, 0);
            let size = usize::from(word_at(data, 2));
            let (body, tail) = data[4..].split_at(size);
            data = tail;
            Some((tag, body))
        })
    }

    fn sample(n: u32) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("报表"));
        let sheet = &mut wb.sheets[0];
        for row in 0..=n {
            for (col, title) in ["日期", "金额"].iter().enumerate() {
                let value = if row == 0 {
                    Value::text(*title)
                } else {
                    Value::Number(f64::from(if col == 0 { 44000 + row } else { row }))
                };
                sheet.set(
                    row,
                    col as u32,
                    Cell {
                        value,
                        formula: None,
                    },
                );
            }
        }
        let spec = PivotSpec2 {
            source: (0, 0, n, 1),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: Default::default(),
        };
        wb.pivots.push(PivotTableModel::new(
            "统计".into(),
            sheet.name.clone(),
            Some(sheet.identity),
            1,
            (2, 0),
            spec,
        ));
        wb
    }

    #[test]
    fn empty_wizard_preserves_placeholder_and_cache_identity() {
        let mut wb = sample(3);
        let model = &mut wb.pivots[0];
        model.rect = (2, 0, 5, 2);
        model.spec.values.clear();
        model.spec.rows.clear();
        let view = encode(&wb, 42, 7).unwrap().remove(0);
        assert_eq!((view.sheet, view.stream_id), (1, 42));
        assert_eq!(word_at(&view.globals, 4), 42);
        assert_eq!(word_at(&view.cache, 8), 42);
        let (tag, sx) = records(&view.records).next().unwrap();
        assert_eq!(tag, 0xb0);
        assert_eq!(&sx[..8], &[2, 0, 5, 0, 0, 0, 2, 0]);
        assert_eq!(word_at(sx, 14), 7);
        assert!(records(&view.records).all(|(tag, _)| !matches!(tag, 0xc5 | 0xb5)));
        wb.pivots[0].spec.rows.push(AxisField::plain(0));
        let rows = encode(&wb, 42, 7).unwrap().remove(0);
        assert!(records(&rows.records).any(|(tag, _)| tag == 0xb4));
        assert!(!records(&rows.records).any(|(tag, _)| tag == 0xb5));
    }

    #[test]
    fn large_axis_switches_index_width_and_fills_continue_records() {
        for (n, width) in [(255, 1), (256, 2), (1800, 2)] {
            let wb = sample(n);
            let view = encode(&wb, 1, 0).unwrap().remove(0);
            let rows: Vec<_> = records(&view.cache)
                .filter(|(tag, _)| *tag == 0xc8)
                .collect();
            assert_eq!(rows.len(), n as usize);
            assert!(rows.iter().all(|(_, ids)| ids.len() == width));
            assert_eq!(rows.last().unwrap().1, &(n - 1).to_le_bytes()[..width]);
            if n == 1800 {
                let sizes: Vec<_> = records(&view.records)
                    .filter_map(|(tag, body)| matches!(tag, 0xb5 | 0x3c).then_some(body.len()))
                    .collect();
                assert_eq!(sizes, [8224, 8224, 1562, 8]);
            }
        }
    }

    #[test]
    fn grouped_dates_keep_source_indices_and_calendar_rules() {
        let mut wb = sample(600);
        wb.pivots[0].spec.rows[0].group = GroupBy::Month;
        assert!(encode(&wb, 1, 0).is_err());
        wb.pivots[0].spec.rows.insert(
            0,
            AxisField {
                col: 0,
                group: GroupBy::Year,
            },
        );
        let view = encode(&wb, 1, 0).unwrap().remove(0);
        let (_, db) = records(&view.cache).next().unwrap();
        assert_eq!((word_at(db, 10), word_at(db, 12)), (2, 4));
        let groups: Vec<_> = records(&view.cache)
            .filter_map(|(tag, body)| (tag == 0xd8).then(|| word_at(body, 0)))
            .collect();
        assert_eq!(groups, [0x1f, 0x17]);
        assert!(
            records(&view.cache)
                .filter(|(tag, _)| *tag == 0xc8)
                .all(|(_, row)| row.len() == 2)
        );
    }
}
