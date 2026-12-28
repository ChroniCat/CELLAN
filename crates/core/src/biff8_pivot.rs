//! BIFF8 worksheet-backed PivotTables (MS-XLS §§2.1.7.12, 2.2.5).
//! The worksheet's existing cells are the displayed report. SxView/SXLI describe
//! its layout, and SXStreamID/DCONREF bind it to an actual refreshable cache.
use crate::model::{Sheet, Value, Workbook};
use crate::pivot::{Agg, GroupBy};
use crate::pivot_engine::{
    self, AxisFieldExt, FieldSortMode, PivotGridMeta, PivotRowKind, PivotTableModel,
    PivotTableOptions, ReportLayout, SubtotalMode, SubtotalPos, TopNKind, TopNMode, ValuesAxis,
};
use crate::pivot_multi::{PivotSpec2, ShowAs};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};

#[path = "biff8_pivot_calc.rs"]
mod calc;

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
    show_all: bool,
    parent: Option<u16>,
    calendar: Option<(usize, u16)>,
    numeric_group: Option<&'a GroupBy>,
    hidden_indices: HashSet<u16>,
    subtotal: u16,
    outline: bool,
    subtotal_at_top: bool,
    closed_keys: HashSet<&'a str>,
    folded: HashSet<u16>,
    // SXDBB addresses cache items. SXLI and SXDI use the view's ordering.
    view_slots: Vec<u16>,
    // Only axes need a dictionary. Numeric measures and unused columns
    // are streamed directly, including when there are >32,500 distinct values.
    members: HashMap<String, u16>,
    indices: Vec<u16>,
    flags: u16,
    flags_at: usize,
}

// Unlike calendar groups, numeric ranges share a field with their source.
// SXDBB indexes the original numbers, while SXVI indexes the range labels.
fn numeric_group(field: &mut Field, group: &GroupBy) -> Result<Vec<u8>> {
    ensure!(
        field.parent.is_none(),
        ".xls 不支持同一字段同时按日期和数字分组"
    );
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for key in field.members.keys() {
        let n = crate::pivot::member_number(key).context(".xls 数值分组要求源列均为数字")?;
        lo = lo.min(n);
        hi = hi.max(n);
    }
    let (start, end, step, auto_start, auto_end) = match *group {
        GroupBy::Bucket(step) => ((lo / step).floor() * step, hi, step, false, true),
        GroupBy::BoundedBucket {
            start,
            end,
            step,
            auto_start,
            auto_end,
        } => (
            if auto_start {
                start + ((lo - start) / step).floor() * step
            } else {
                start
            },
            if auto_end { hi } else { end },
            step,
            auto_start,
            auto_end,
        ),
        _ => bail!(".xls 透视表数值分组错误"),
    };
    ensure!(
        start.is_finite()
            && end.is_finite()
            && step.is_finite()
            && step > 0.
            && start <= end
            && (!auto_start || start == lo),
        ".xls 透视表数值区间边界无效或与首项不一致"
    );
    let intervals = (end - start) / step;
    let count = if auto_end {
        intervals.floor() + 1.
    } else {
        intervals.ceil()
    };
    ensure!(
        (1.0..=32498.0).contains(&count),
        ".xls 透视表数值区间数量超限"
    );
    let upper = if auto_end { start + count * step } else { end };
    ensure!(upper.is_finite() && upper > start, ".xls 数值分组上限无效");
    let mut out = Vec::new();
    field.flags |= 0x10;
    field.members.clear();
    let mut add = |label: String| -> Result<()> {
        let i = field.members.len() as u16;
        let mut text = Vec::new();
        name(&mut text, &label)?;
        rec(&mut out, 0xcd, &text);
        ensure!(
            field.members.insert(label, i).is_none(),
            ".xls 数值区间重叠"
        );
        Ok(())
    };
    add(format!("<{start}"))?;
    for i in 0..count as usize {
        let a = start + i as f64 * step;
        add(format!("{a}~{}", a + step))?;
    }
    add(format!(">{upper}"))?;
    let flags = u16::from(auto_start) | (u16::from(auto_end) << 1);
    words(&mut out, &[0xd8, 2, flags]); // SxRng, iByType = numeric
    for bound in [start, upper, step] {
        rec(&mut out, 0xc9, &bound.to_le_bytes());
    }
    Ok(out)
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

fn cache_slot(field: &Field, key: &str) -> Result<u16> {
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

fn member_slot(field: &Field, key: &str) -> Result<u16> {
    let i = cache_slot(field, key)?;
    Ok(field.view_slots.get(i as usize).copied().unwrap_or(i))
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
            if model.spec.values.is_empty() && model.options.calc_fields.is_empty() {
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
        if field.axis & 7 != 0 || field.parent.is_some() {
            indexed.push(i);
            field.flags |= 1;
            ensure!(field.members.is_empty(), ".xls 透视表字段重复编码");
            let mut ids =
                pivot_engine::SourceMembers::new(source, &wb.styles, col, &GroupBy::None);
            for row in r0 + 1..=r1 {
                let index = ids.id(row) as usize;
                if index == field.members.len() {
                    let key = pivot_engine::source_member_key(
                        source,
                        &wb.styles,
                        row,
                        col,
                        &GroupBy::None,
                    );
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
                }
                if save {
                    field.indices.push(index as u16);
                }
            }
            if field.members.len() > 255 {
                field.flags |= 0x0200;
            }
        } else {
            direct.push(i);
        }
        let raw_count = field.members.len() as u16;
        let grouping = field
            .numeric_group
            .map(|g| numeric_group(field, g))
            .transpose()?;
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
                if grouping.is_some() { members } else { 0 },
                0,
                raw_count,
            ],
        );
        name(&mut data, &names[i])?;
        field.flags_at = out.len() + 4;
        rec(&mut out, 0xc7, &data); // SXFDB
        rec(&mut out, 0x1bb, &[0, 0]); // SXFDBType
        if let Some(group) = grouping {
            out.extend_from_slice(&group);
        }
        out.append(&mut items);
    }
    for field in derived {
        let (base, unit) = field.calendar.context(".xls 透视表分组字段缺失")?;
        calendar_field(&mut out, field, &fields[base], base, unit, &names[base])?;
    }
    calc::append_fields(&mut out, model, source, n, count)?;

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

fn aggregate(agg: Agg) -> Result<u16> {
    Ok(match agg {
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
        _ => bail!(".xls 透视表不支持「{}」汇总", agg.label()),
    })
}

fn data_field(
    out: &mut Vec<u8>,
    model: &PivotTableModel,
    source: &Sheet,
    fields: &[Field],
) -> Result<()> {
    let spec = &model.spec;
    for (v, caption) in spec.values.iter().zip(model.value_captions(source)) {
        let agg = aggregate(v.agg)?;
        let show = match v.show_as {
            ShowAs::Normal => 0,
            ShowAs::DifferencePrev => 1,
            ShowAs::PercentOfItem => 2,
            ShowAs::PercentDifferencePrev => 3,
            ShowAs::RunningTotal => 4,
            ShowAs::PercentOfRow => 5,
            ShowAs::PercentOfColumn => 6,
            ShowAs::PercentOfTotal => 7,
            ShowAs::Index => 8,
            _ => bail!(".xls 透视表暂不支持此值显示方式"),
        };
        let (base, item) = if (1..=4).contains(&show) {
            use crate::pivot_multi::{NEXT_ITEM, PREVIOUS_ITEM};
            let default = if show == 4 {
                spec.rows.last().or_else(|| spec.cols.last())
            } else {
                spec.cols.last().or_else(|| spec.rows.last())
            };
            let col = v
                .base
                .as_ref()
                .map(|b| b.0)
                .or_else(|| default.map(|d| d.col))
                .context(".xls 透视表值显示方式需要基准行列字段")?;
            let mut matches = fields.iter().enumerate().filter(|(i, f)| {
                f.axis & 3 != 0 && f.calendar.map_or(*i, |x| x.0) as u32 + spec.source.1 == col
            });
            let (base, field) = matches
                .next()
                .context(".xls 透视表值显示基准不在行列轴上")?;
            ensure!(
                matches.next().is_none(),
                ".xls 透视表同一列分组后无法确定显示基准"
            );
            let item = if show == 4 {
                0
            } else {
                match v.base.as_ref().map_or(PREVIOUS_ITEM, |b| b.1.as_str()) {
                    PREVIOUS_ITEM => 0x7ffb,
                    NEXT_ITEM => 0x7ffc,
                    s => member_slot(field, s)?,
                }
            };
            (base as u16, item)
        } else {
            (0, 0)
        };
        let mut data = Vec::new();
        let fmt = if v.show_as.percent_format() { 10 } else { 0 };
        words(
            &mut data,
            &[
                (v.col - model.spec.source.1) as u16,
                agg,
                show,
                base,
                item,
                fmt,
            ],
        );
        name(&mut data, &caption)?;
        rec(out, 0xc5, &data); // SXDI
    }
    Ok(())
}

const DATA_FIELD: u16 = 0xfffe;

fn view_field(out: &mut Vec<u8>, field: &mut Field, n_values: usize) -> Result<()> {
    let subtotal = field.subtotal.count_ones() as u16;
    let n = field.members.len() as u16;
    let mut data = Vec::new();
    words(
        &mut data,
        &[field.axis, subtotal, field.subtotal, n + subtotal],
    );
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
    // Hidden items still own a view slot. Sort the slots independently of
    // the source dictionary so manual order survives refresh and drill-down.
    let mut keys = vec![""; n as usize];
    for (key, &index) in &field.members {
        keys[index as usize] = key;
    }
    if let Some(ext) = field.ext.filter(|e| e.sort == FieldSortMode::Manual) {
        let mut rank = HashMap::new();
        for (i, key) in ext.manual_order.iter().enumerate() {
            rank.entry(key.as_str()).or_insert(i);
        }
        keys.sort_by_key(|key| rank.get(key).copied().unwrap_or(usize::MAX));
        field.view_slots.resize(keys.len(), 0);
    }
    let mut visible = 0;
    for (i, key) in keys.into_iter().enumerate() {
        let source_index = field.members[key];
        if !field.view_slots.is_empty() {
            field.view_slots[source_index as usize] = i as u16;
        }
        let hide = field.hidden_indices.contains(&source_index)
            || crate::pivot::member_is_selected(key, &hidden);
        if !hide {
            visible += 1;
        }
        let folded = crate::pivot::member_is_selected(key, &field.closed_keys);
        if folded {
            field.folded.insert(i as u16);
        }
        data.clear();
        words(
            &mut data,
            &[0, u16::from(hide) | (u16::from(folded) << 1), source_index],
        );
        if let Some(caption) = field.ext.and_then(|e| e.item_captions.get(key)) {
            name(&mut data, caption)?;
        } else {
            word(&mut data, 0xffff);
        }
        rec(out, 0xb2, &data); // SXVI
    }
    ensure!(n == 0 || visible > 0, ".xls 透视表字段不能隐藏所有项目");
    for bit in 0..12 {
        if field.subtotal & (1 << bit) != 0 {
            words(out, &[0xb2, 8, bit + 1, 0, 0xffff, 0xffff]);
        }
    }
    let mut flags = 0x141e;
    let mut count = 10;
    let mut sort = 0xffff;
    let mut show = 0xffff;
    if let Some(ext) = field.ext {
        flags |= u16::from(field.show_all);
        match ext.sort {
            FieldSortMode::Source | FieldSortMode::Manual => {}
            // SxRng items are already chronological. Excel would otherwise
            // compare localized captions as text (e.g. 12月 before 2月).
            FieldSortMode::PinyinAsc
                if field.calendar.is_some() || field.numeric_group.is_some() => {}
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
        if let Some(filter) = ext.top_n.as_ref().filter(|f| native_top_n(f)) {
            ensure!(
                filter.value_idx < n_values,
                ".xls 透视表前后项筛选值字段不存在"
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
            (count << 8)
                | (u16::from(field.subtotal_at_top || !field.outline) << 7)
                | (u16::from(field.ext.is_some_and(|e| e.blank_line)) << 6)
                | (u16::from(field.outline) << 5),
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
            .flatten()
            .peekable();
        let row_kind = rows.then(|| meta.row_kinds[line]);
        let blank = row_kind == Some(PivotRowKind::Blank);
        let header = matches!(row_kind, Some(PivotRowKind::GroupHeader(_)));
        let custom = if rows {
            &meta.row_subtotal_agg
        } else {
            &meta.col_subtotal_agg
        };
        let custom = custom.get(line).copied().flatten();
        let mut folded = false;
        let mut outline = header;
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
                    let field = &fields[id as usize];
                    let slot = member_slot(field, key)?;
                    if field.folded.contains(&slot) {
                        ensure!(
                            path.peek().is_none(),
                            ".xls 无法单独折叠某个父项下的同名子项目"
                        );
                        folded = true;
                    }
                    if subtotal
                        && path.peek().is_none()
                        && field.subtotal_at_top
                        && custom.is_none()
                    {
                        outline = true;
                    }
                    slot
                } else if subtotal || blank || header || folded {
                    if folded || outline {
                        indices[position..].fill(0x7fff);
                    }
                    break;
                } else {
                    bail!(".xls 透视表项目不完整，请先刷新透视表");
                };
                displayed += 1;
            }
            if blank {
                flags |= 0x2000;
                14
            } else if folded {
                flags |= 0x4000;
                0
            } else if subtotal && !outline {
                flags |= 0x0200 | u16::from(multi);
                if let Some(agg) = custom {
                    aggregate(agg)? + 2
                } else {
                    1
                }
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

fn page_items(model: &PivotTableModel, fields: &mut [Field]) -> Result<Vec<u8>> {
    let mut items = Vec::new();
    for filter in &model.spec.filters {
        let id = (filter.col - model.spec.source.1) as u16;
        let field = &mut fields[id as usize];
        let keep: HashSet<_> = filter.keep.iter().map(String::as_str).collect();
        let mut item = 0x7ffd; // (All) or a selection stored in SXVI.fHidden
        if !keep.is_empty() {
            let mut visible = 0;
            let mut last = 0;
            for (key, &slot) in &field.members {
                if crate::pivot::member_is_selected(key, &keep) {
                    visible += 1;
                    last = slot;
                } else {
                    field.hidden_indices.insert(slot);
                }
            }
            ensure!(visible > 0, ".xls 页筛选项目已不存在，请先刷新透视表");
            if visible == 1 && !model.options.page_multiple.contains(&filter.col) {
                item = last;
                field.hidden_indices.clear();
            }
        }
        // A zero object id leaves this field independent of the sheet's
        // drawing ids. Excel creates its own drop-down object when saving.
        words(&mut items, &[id, item, 0]);
    }
    Ok(items)
}

fn view(
    model: &PivotTableModel,
    source: &Sheet,
    fields: &mut [Field],
    meta: &PivotGridMeta,
    cache_index: u16,
    [mut rows, mut cols]: [Vec<u16>; 2],
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let spec = &model.spec;
    let options = &model.options;
    let n_values = spec.values.len() + options.calc_fields.len();
    ensure!(
        fields.len() + options.calc_fields.len() <= 32767 && n_values <= 256,
        ".xls 透视表字段数量超限"
    );
    let pages = page_items(model, fields)?;
    let (page_rows, page_cols) = page_size(spec, options)?;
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
    let blank = rows.is_empty() && cols.is_empty() && n_values == 0 && pages.is_empty();
    let (mut top, left, bottom, mut right) = if blank { model.rect } else { meta.rect };
    if !pages.is_empty() {
        top = top
            .checked_add(page_rows + 1)
            .context(".xls 透视表页筛选位置无效")?;
        right = left
            .checked_add(meta.body_cols.saturating_sub(1))
            .context(".xls 透视表列数溢出")?;
        ensure!(
            meta.page_filter_rows == page_rows + 1
                && report_rect((top, left, bottom, right), spec, options)? == meta.rect,
            ".xls 透视表页筛选范围已变化，请刷新后重试"
        );
    }
    let row_start = (meta.page_filter_rows + meta.header_rows) as usize;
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
            (fields.len() + options.calc_fields.len()) as u16,
            rows.len() as u16,
            cols.len() as u16,
            spec.filters.len() as u16,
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

    for field in fields.iter_mut() {
        view_field(&mut out, field, n_values)?;
    }
    calc::view_fields(&mut out, model)?;
    for axis in [&rows, &cols] {
        if !axis.is_empty() {
            words(&mut out, &[0xb4, (axis.len() * 2) as u16]); // SxIvd
            words(&mut out, axis);
        }
    }
    if !pages.is_empty() {
        rec(&mut out, 0xb6, &pages); // SXPI
    }
    if n_values > 0 {
        data_field(&mut out, model, source, fields)?;
        calc::data_fields(&mut out, model, fields.len())?;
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
    let page_flags =
        0x0200 | u16::from(options.page_over_then_down) | ((options.page_wrap as u16 & 0xff) << 1);
    words(
        &mut data,
        &[
            0xffff,
            0,
            page_rows as u16,
            page_cols as u16,
            page_flags,
            flags,
            0xffff,
            0xffff,
            0xffff,
        ],
    );
    for s in strings {
        if !s.is_empty() {
            string_body(&mut data, s);
        }
    }
    rec(&mut out, 0xf1, &data);
    if let Some(caption) = options
        .grand_total_caption
        .as_deref()
        .filter(|c| !c.is_empty())
    {
        // Excel skips SXViewEx9 unless the preceding QsiSXTag identifies
        // this view. Keep the name identical to the enclosing SxView.
        data.clear();
        words(&mut data, &[0x802, 0, 1, 1, 1, 0, 8, 16]);
        name(&mut data, &model.name)?;
        word(&mut data, 0);
        rec(&mut out, 0x802, &data);
        data.clear();
        words(&mut data, &[0x810, 0, 0, 0, 0x20, 0, 1]);
        name(&mut data, caption)?;
        rec(&mut out, 0x810, &data); // SXViewEx9
    }
    if options.report_layout == ReportLayout::Compact {
        compact_layout(&mut out, model, source, fields)?;
    }
    Ok(out)
}

// SXVDEx encodes outline layout. Excel additionally needs SXAddl view and
// field properties to keep all row labels in a single column on refresh.
fn compact_layout(
    out: &mut Vec<u8>,
    model: &PivotTableModel,
    source: &Sheet,
    fields: &[Field],
) -> Result<()> {
    fn add(out: &mut Vec<u8>, header: u16, value: u16, extra: &[u8]) {
        words(
            out,
            &[
                0x864,
                12 + extra.len() as u16,
                0x864,
                0,
                header,
                value,
                0,
                0,
            ],
        );
        out.extend_from_slice(extra);
    }
    fn open(out: &mut Vec<u8>, class: u16, id: &str, flags: u16) -> Result<()> {
        let mut text = Vec::new();
        name(&mut text, id)?;
        add(out, class, string_len(id)?, &text);
        add(out, 0x1900 | class, flags, &[]);
        Ok(())
    }
    fn close(out: &mut Vec<u8>, class: u16) {
        add(out, 0x100 | class, 2, &[]);
        add(out, 0x100 | class, 255, &[]);
        add(out, 0xff00 | class, 0, &[]);
    }
    let mut names = pivot_engine::source_field_names(source, model.spec.source);
    for field in fields.iter().skip(names.len()) {
        let (base, unit) = field.calendar.context(".xls 缺少紧凑布局字段")?;
        let title = match unit {
            7 => "年",
            6 => "季度",
            _ => "月",
        };
        names.push(format!("{title}({})", names[base]));
    }
    open(out, 0, &model.name, 15)?;
    for id in names
        .iter()
        .chain(model.options.calc_fields.iter().map(|f| &f.0))
    {
        open(out, 0x17, id, 8)?;
        close(out, 0x17);
    }
    add(out, 0x1e00, 0, &0x33u32.to_le_bytes());
    close(out, 0);
    Ok(())
}

fn native_top_n(filter: &pivot_engine::TopNFilter) -> bool {
    filter.mode == TopNMode::Items
        && filter.threshold.fract() == 0.0
        && (1.0..=255.0).contains(&filter.threshold)
}

// BIFF8 cannot recompute all modern predicates. Preserve the selected items
// in the native view and the predicate itself in the CELLAN model.
fn project_filters(
    model: &PivotTableModel,
    meta: &PivotGridMeta,
    fields: &mut [Field],
    axes: &[Vec<u16>; 2],
) -> Result<()> {
    for (&col, keep) in &model.options.slicer_filters {
        if keep.is_empty() || model.spec.filters.iter().any(|f| f.col == col) {
            continue;
        }
        let i = col
            .checked_sub(model.spec.source.1)
            .filter(|_| col <= model.spec.source.3)
            .context(".xls 切片器筛选列超出源数据")? as usize;
        let field = &mut fields[i];
        ensure!(
            field.axis & 3 != 0 && field.numeric_group.is_none() && field.parent.is_none(),
            ".xls 切片筛选需要未分组的行列字段"
        );
        let keep: HashSet<_> = keep.iter().map(String::as_str).collect();
        for (key, &index) in &field.members {
            if !crate::pivot::member_is_selected(key, &keep) {
                field.hidden_indices.insert(index);
            }
        }
        ensure!(
            field.hidden_indices.len() < field.members.len(),
            ".xls 切片器筛选无可见项"
        );
    }
    for (axis, paths) in [
        (&axes[0], &meta.row_paths_by_grid_row),
        (&axes[1], &meta.col_paths_by_grid_col),
    ] {
        let mut parent_folded = false;
        for (depth, &id) in axis.iter().enumerate() {
            let field = &mut fields[id as usize];
            if field.ext.is_some_and(|e| {
                e.date_filter.is_some()
                    || e.label_filter.is_some()
                    || e.value_filter.is_some()
                    || e.top_n.as_ref().is_some_and(|f| !native_top_n(f))
            }) {
                ensure!(
                    !parent_folded && field.calendar.is_none(),
                    ".xls 暂不支持折叠或日期分组下的条件筛选"
                );
                let mut visible = HashSet::new();
                for key in paths.iter().flatten().filter_map(|p| p.get(depth)) {
                    visible.insert(cache_slot(field, key)?);
                }
                ensure!(!visible.is_empty(), ".xls 条件筛选无可见项目");
                field.hidden_indices.extend(
                    field
                        .members
                        .values()
                        .filter(|i| !visible.contains(i))
                        .copied(),
                );
            }
            parent_folded |= !field.closed_keys.is_empty();
        }
    }
    Ok(())
}

pub(crate) fn page_size(spec: &PivotSpec2, options: &PivotTableOptions) -> Result<(u32, u32)> {
    let count = u32::try_from(spec.filters.len())?;
    if count == 0 {
        return Ok((0, 0));
    }
    ensure!(
        count <= 256 && options.page_wrap <= 255,
        ".xls 页筛选字段数或换行数量超出限制"
    );
    let primary = if options.page_wrap == 0 {
        count
    } else {
        count.min(options.page_wrap)
    };
    let secondary = count.div_ceil(primary);
    Ok(if options.page_over_then_down {
        (secondary, primary)
    } else {
        (primary, secondary)
    })
}

/// SxView covers the body only. CELLAN includes the page labels and the
/// intervening blank row when reserving the report's worksheet rectangle.
pub(crate) fn report_rect(
    (top, left, bottom, right): (u32, u32, u32, u32),
    spec: &PivotSpec2,
    options: &PivotTableOptions,
) -> Result<(u32, u32, u32, u32)> {
    let (rows, cols) = page_size(spec, options)?;
    ensure!(
        top <= bottom && bottom < 65536 && left <= right && right < 256,
        ".xls 透视表主体范围无效"
    );
    if rows == 0 {
        return Ok((top, left, bottom, right));
    }
    let origin = top
        .checked_sub(rows + 1)
        .context(".xls 透视表页筛选行不足")?;
    let last = right.max(left + (cols - 1) * 3 + 1);
    ensure!(last < 256, ".xls 透视表页筛选超出第 256 列");
    Ok((origin, left, bottom, last))
}

pub(crate) fn encode_one(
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
    let source = crate::pivot_source::canonical_fields(source, model);
    let source = source.as_ref();
    ensure!(spec.values.len() <= 256, ".xls 透视表值字段超过 256 个");
    ensure!(
        options.calc_items.is_empty() && model.source_name.is_none(),
        ".xls 透视表暂不支持计算项或命名数据源"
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
                GroupBy::Bucket(_) | GroupBy::BoundedBucket { .. } => {
                    fields[base].numeric_group = Some(&dim.group);
                    0
                }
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
            let closed = if axis == 1 {
                &options.collapsed_rows
            } else {
                &options.collapsed_cols
            };
            field.closed_keys.extend(
                closed
                    .iter()
                    .filter(|p| p.len() == j + 1)
                    .map(|p| p[j].as_str()),
            );
            field.outline =
                axis == 1 && options.report_layout != ReportLayout::Tabular && j + 1 < dims.len();
            field.subtotal_at_top = field.outline && options.subtotal_pos == SubtotalPos::Top;
            field.subtotal = u16::from(options.subtotal_pos != SubtotalPos::Off);
            if let Some(ext) = exts.get(j) {
                ensure!(
                    !options.subtotal_hidden_items || !ext.is_filtered(),
                    ".xls 透视表暂不支持计算筛选后隐藏项目的分类汇总"
                );
                field.ext = Some(ext);
                field.show_all = ext.show_all_items
                    || if axis == 1 { options.show_empty_rows } else { options.show_empty_cols };
                field
                    .closed_keys
                    .extend(ext.collapsed_items.iter().map(String::as_str));
                if field.subtotal != 0 {
                    match ext.effective_subtotal_mode() {
                        SubtotalMode::Auto => (),
                        SubtotalMode::None => field.subtotal = 0,
                        SubtotalMode::Custom(funcs) => {
                            field.subtotal = 0;
                            for func in funcs {
                                field.subtotal |= 1 << (aggregate(func)? + 1);
                            }
                        }
                    }
                }
            }
        }
    }
    for filter in &spec.filters {
        let field = &mut fields[index(filter.col)?];
        ensure!(field.axis == 0, ".xls 页筛选不能重复使用行列轴上的字段");
        field.axis = 4;
        field.subtotal = 1;
    }
    for v in &spec.values {
        fields[index(v.col)?].axis |= 8;
    }
    let computed = model
        .last_meta
        .row_kinds
        .is_empty()
        .then(|| pivot_engine::compute_table_with_styles(source, &wb.styles, model));
    if let Some(grid) = &computed {
        grid.check_capacity()?;
    }
    let meta = computed
        .as_ref()
        .map_or(&model.last_meta, |grid| &grid.meta);
    let cache = build_cache(wb, model, source, &mut fields, meta, id)?;
    project_filters(model, meta, &mut fields, &axes)?;
    Ok(EncodedPivot {
        sheet: model.target_sheet,
        globals: globals(id, source, model.spec.source)?,
        records: view(model, source, &mut fields, meta, cache_index, axes)?,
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

    #[test]
    fn page_fields_keep_selection_and_report_bounds() {
        use crate::pivot_multi::FilterField;
        let mut wb = sample(3);
        let model = &mut wb.pivots[0];
        model.spec.rows.clear();
        model.spec.filters.push(FilterField {
            col: 0,
            keep: vec![],
        });
        for (keep, selection, hidden) in [
            (vec![], 0x7ffd, 0),
            (vec!["44002"], 1, 0),
            (vec!["44001", "44003"], 0x7ffd, 1),
        ] {
            wb.pivots[0].spec.filters[0].keep = keep.into_iter().map(str::to_string).collect();
            let view = encode(&wb, 1, 0).unwrap().remove(0);
            let model = &wb.pivots[0];
            let (_, body) = records(&view.records).next().unwrap();
            let body = (
                word_at(body, 0) as u32,
                word_at(body, 4) as u32,
                word_at(body, 2) as u32,
                word_at(body, 6) as u32,
            );
            assert_eq!(body.0, 4);
            let expected =
                pivot_engine::compute_table_with_styles(&wb.sheets[0], &wb.styles, model);
            assert_eq!(
                report_rect(body, &model.spec, &model.options).unwrap(),
                expected.meta.rect
            );
            let (_, pi) = records(&view.records)
                .find(|(tag, _)| *tag == 0xb6)
                .unwrap();
            assert_eq!(word_at(pi, 2), selection);
            assert_eq!(
                records(&view.records)
                    .filter(|(tag, b)| *tag == 0xb2 && word_at(b, 2) & 1 != 0)
                    .count(),
                hidden
            );
        }
        let model = &mut wb.pivots[0];
        model.spec.filters.push(FilterField {
            col: 1,
            keep: vec![],
        });
        model.options.page_over_then_down = true;
        assert_eq!(
            report_rect((4, 1, 5, 2), &model.spec, &model.options).unwrap(),
            (2, 1, 5, 5)
        );
        assert!(report_rect((1, 1, 5, 2), &model.spec, &model.options).is_err());
        assert!(report_rect((4, 252, 5, 253), &model.spec, &model.options).is_err());
    }

    #[test]
    fn manual_order_collapse_and_show_as_reference_view_slots() {
        let mut wb = sample(4);
        for (i, key) in ["A", "A", "B", "B"].into_iter().enumerate() {
            wb.sheets[0].set(
                i as u32 + 1,
                0,
                Cell {
                    value: Value::text(key),
                    formula: None,
                },
            );
        }
        let model = &mut wb.pivots[0];
        model.spec.rows.push(AxisField::plain(1));
        model.ensure_ext_synced();
        model.options.row_ext[0].sort = FieldSortMode::Manual;
        model.options.row_ext[0].manual_order = vec!["B".into(), "A".into()];
        model.options.collapsed_rows = vec![vec!["A".into()]];
        model.spec.values[0].show_as = ShowAs::PercentOfItem;
        model.spec.values[0].base = Some((0, "A".into()));
        let view = encode(&wb, 1, 0).unwrap().remove(0);
        let items: Vec<_> = records(&view.records)
            .filter(|(tag, _)| *tag == 0xb2)
            .map(|(_, body)| (word_at(body, 4), word_at(body, 2)))
            .take(2)
            .collect();
        assert_eq!(items, [(1, 0), (0, 2)]);
        let (_, data) = records(&view.records)
            .find(|(tag, _)| *tag == 0xc5)
            .unwrap();
        assert_eq!(
            (word_at(data, 4), word_at(data, 6), word_at(data, 8)),
            (2, 0, 1)
        );
        let (_, lines) = records(&view.records)
            .find(|(tag, _)| *tag == 0xb5)
            .unwrap();
        assert!(
            lines
                .chunks_exact(12)
                .any(|b| word_at(b, 6) & 0x4000 != 0 && word_at(b, 8) == 1)
        );
    }

    #[test]
    fn numeric_groups_keep_raw_items_and_reject_excessive_intervals() {
        let mut wb = sample(100);
        wb.pivots[0].spec.rows[0].group = GroupBy::Bucket(10.);
        let view = encode(&wb, 1, 0).unwrap().remove(0);
        let (_, db) = records(&view.cache).find(|(tag, _)| *tag == 0xc7).unwrap();
        assert_eq!(
            (word_at(db, 6), word_at(db, 8), word_at(db, 12)),
            (13, 13, 100)
        );
        let (_, range) = records(&view.cache).find(|(tag, _)| *tag == 0xd8).unwrap();
        assert_eq!(word_at(range, 0), 2);
        wb.pivots[0].spec.rows[0].group = GroupBy::Bucket(0.001);
        assert!(encode(&wb, 1, 0).is_err());
    }

    #[test]
    fn compact_layout_and_filters_preserve_native_member_visibility() {
        use crate::{pivot_field_filter::PivotPredicate, sort_filter::CmpOp};
        let mut wb = sample(4);
        for (i, key) in ["A", "A", "B", "B"].into_iter().enumerate() {
            wb.sheets[0].set(
                i as u32 + 1,
                0,
                Cell {
                    value: Value::text(key),
                    formula: None,
                },
            );
        }
        let model = &mut wb.pivots[0];
        model.spec.rows.push(AxisField::plain(1));
        model.ensure_ext_synced();
        model.options.report_layout = ReportLayout::Compact;
        model.options.grand_total_caption = Some("全部金额".into());
        model.options.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Begins, "B"));
        for slicer in [false, true] {
            if slicer {
                wb.pivots[0].options.row_ext[0].label_filter = None;
                wb.pivots[0]
                    .options
                    .slicer_filters
                    .insert(0, vec!["B".into()]);
            }
            let view = encode(&wb, 1, 0).unwrap().remove(0);
            let native = records(&view.records).collect::<Vec<_>>();
            let visible: Vec<_> = native
                .iter()
                .filter(|(t, _)| *t == 0xb2)
                .take(2)
                .map(|(_, b)| word_at(b, 2) & 1 == 0)
                .collect();
            assert_eq!(visible, [false, true]);
            assert!(
                native
                    .windows(2)
                    .any(|p| p[0].0 == 0x802 && p[1].0 == 0x810)
            );
            assert!(
                native
                    .iter()
                    .any(|(t, b)| *t == 0x864 && word_at(b, 4) == 0x1917 && word_at(b, 6) & 8 != 0)
            );
        }
        wb.pivots[0]
            .options
            .slicer_filters
            .insert(0, vec!["不存在".into()]);
        assert!(encode(&wb, 1, 0).is_err());
    }
}
