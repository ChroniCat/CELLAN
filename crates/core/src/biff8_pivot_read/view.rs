//! SXVIEW, SXVD, SXIVD, SXDI, SXLI and SXEX. A report is editable only when
//! all its fields and its on-sheet data area agree with a fresh computation.
use super::*;
use crate::model::Value;
use crate::pivot::{Agg, GroupBy};
use crate::pivot_engine::{
    AxisFieldExt, FieldSortMode, PivotGridMeta, PivotRowKind, ReportLayout, TopNFilter, TopNKind,
    ValuesAxis,
};
use crate::pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField};

struct Field {
    axis: u16,
    ext: AxisFieldExt,
}

fn field(r: &mut Records<'_>, nvalues: usize) -> Result<Field> {
    let b = r.take(0xb1)?;
    let axis = word(b, 0)?;
    let subtotal = word(b, 2)?;
    let n = word(b, 6)?;
    let mut ext = AxisFieldExt::default();
    ensure!(
        axis & !0xb == 0 && word(b, 4)? == subtotal && subtotal <= 1 && n <= 32501,
        "复杂透视表字段"
    );
    ext.show_subtotal = subtotal != 0;
    if word(b, 8)? != 0xffff {
        ext.custom_caption = Some(name(&b[8..])?)
    }
    for i in 0..n {
        let item = r.take(0xb2)?;
        let kind = word(item, 0)?;
        ensure!(
            item.len() == 8
                && word(item, 2)? == 0
                && word(item, 6)? == 0xffff
                && (kind == 0 && word(item, 4)? == i
                    || kind == 1 && subtotal == 1 && i + 1 == n && word(item, 4)? == 0xffff),
            "透视项目含筛选、手工排序或重命名"
        );
    }
    let props = r.take(0x100)?;
    ensure!(
        props.len() == 20 && word(props, 10)? == 0xffff,
        "非普通字段选项"
    );
    let flags = word(props, 0)?;
    ext.show_all_items = flags & 1 != 0;
    let order = word(props, 4)? as usize;
    let asc = flags & 0x400 != 0;
    ext.sort = if flags & 0x200 == 0 {
        FieldSortMode::Source
    } else if order == 0xffff {
        if asc {
            FieldSortMode::PinyinAsc
        } else {
            FieldSortMode::PinyinDesc
        }
    } else {
        ensure!(order < nvalues, "排序字段越界");
        if asc {
            FieldSortMode::ValueAsc(order)
        } else {
            FieldSortMode::ValueDesc(order)
        }
    };
    if flags & 0x800 != 0 {
        let column = word(props, 6)? as usize;
        let n = props[3] as usize;
        ensure!(column < nvalues && n != 0, "筛选字段越界");
        ext.top_n = Some(TopNFilter::items(
            if flags & 0x1000 != 0 {
                TopNKind::Top
            } else {
                TopNKind::Bottom
            },
            n,
            column,
        ));
    }
    Ok(Field { axis, ext })
}

fn dimension(
    r: &mut Records<'_>,
    fields: &[Field],
    count: usize,
    axis: u16,
    first: u32,
    values: bool,
) -> Result<(Vec<AxisField>, Vec<AxisFieldExt>)> {
    let mut dims = Vec::new();
    let mut exts = Vec::new();
    let mut seen = HashSet::new();
    if count > 0 {
        let ids = r.take(0xb4)?;
        ensure!(ids.len() == count * 2, "透视字段计数错误");
        for i in 0..count {
            let index = word(ids, i * 2)?;
            if values && i + 1 == count {
                ensure!(index == 0xfffe, "多值字段不在末尾");
                continue;
            }
            let field = fields.get(index as usize).context("透视字段引用越界")?;
            ensure!(
                field.axis & 3 == axis && seen.insert(index),
                "透视字段轴不一致"
            );
            dims.push(AxisField::plain(first + u32::from(index)));
            exts.push(field.ext.clone());
        }
    }
    ensure!(
        dims.len() == fields.iter().filter(|f| f.axis & axis != 0).count(),
        "透视字段遗漏"
    );
    Ok((dims, exts))
}

fn measure(b: &[u8], fields: &[Field], first: u32) -> Result<ValueField> {
    let index = word(b, 0)?;
    ensure!(
        fields.get(index as usize).is_some_and(|f| f.axis & 8 != 0),
        "透视表值字段越界"
    );
    let agg = match word(b, 2)? {
        0 => Agg::Sum,
        1 => Agg::Count,
        2 => Agg::Avg,
        3 => Agg::Max,
        4 => Agg::Min,
        5 => Agg::Product,
        6 => Agg::CountNums,
        7 => Agg::StdDev,
        8 => Agg::StdDevP,
        9 => Agg::Var,
        10 => Agg::VarP,
        _ => anyhow::bail!("不支持此透视汇总方式"),
    };
    let show_as = match word(b, 4)? {
        0 => ShowAs::Normal,
        5 => ShowAs::PercentOfRow,
        6 => ShowAs::PercentOfColumn,
        7 => ShowAs::PercentOfTotal,
        8 => ShowAs::Index,
        _ => anyhow::bail!("不支持此透视值显示方式"),
    };
    ensure!(matches!(word(b, 10)?, 0 | 10), "含自定义透视值格式");
    Ok(ValueField {
        col: first + u32::from(index),
        agg,
        label: Some(name(&b[12..])?),
        show_as,
        base: None,
    })
}

fn lines(r: &mut Records<'_>, axis: usize, count: u16) -> Result<()> {
    let mut n = r.take(0xb5)?.len();
    while r.tag()? == 0x3c {
        n += r.take(0x3c)?.len()
    }
    ensure!(
        n == usize::from(count) * (8 + 2 * axis),
        "透视行或列计数错误"
    );
    Ok(())
}

fn tail(r: &mut Records<'_>, m: &mut PivotTableModel, headers: &[String]) -> Result<()> {
    let sx = r.take(0xf1)?;
    ensure!(
        sx.len() >= 24 && word(sx, 0)? == 0 && word(sx, 6)? == 0xffff && sx[18..24] == [0xff; 6],
        "透视表含自定义布局"
    );
    let flags = word(sx, 16)?;
    let opts = &mut m.options;
    opts.enable_drill = flags & 2 != 0;
    opts.preserve_formatting = flags & 8 != 0;
    opts.merge_labels = flags & 16 != 0;
    let mut tail = &sx[24..];
    let mut optional = |n| {
        if n == 0xffff {
            Ok(String::new())
        } else {
            text(&mut tail, n)
        }
    };
    let error = optional(word(sx, 2)?)?;
    opts.error_cell_text = (flags & 32 != 0).then_some(error);
    opts.empty_cell_text = optional(word(sx, 4)?)?;
    ensure!(tail.is_empty(), "未知透视表格式");
    if r.tag()? == 0x802 {
        let tag = r.take(0x802)?;
        ensure!(
            word(tag, 0)? == 0x802
                && word(tag, 4)? == 1
                && tag.len() >= 21
                && name(&tag[16..tag.len() - 2])? == m.name,
            "透视扩展名称不匹配"
        );
        let version = r.take(0x810)?;
        ensure!(
            word(version, 0)? == 0x810 && version.len() == 17 && version[16] == 0,
            "未知透视表版本"
        );
        if r.tag()? == 0x864 {
            // SXAddl SXCView, one SXCField per cache column, optional style.
            // Consume the groups only if every owner, tag and terminator fits.
            let group = r.extra(0, 0)?;
            ensure!(name(&group[12..])? == m.name, "透视表扩展不匹配");
            r.extra(0, 2)?;
            r.extra(0, 0x19)?;
            for header in headers {
                ensure!(
                    name(&r.extra(0x17, 0)?[12..])? == *header,
                    "透视字段扩展不匹配"
                );
                for kind in [0x19, 1, 1, 0xff] {
                    ensure!(r.extra(0x17, kind)?.len() == 12, "未知透视字段扩展");
                }
            }
            if r.data.get(r.at + 9) == Some(&0x1e) {
                let style = r.extra(0, 0x1e)?;
                let size = word(style, 14)? as usize;
                ensure!(
                    size <= 255 && style.len() == 16 + 2 * size,
                    "透视样式长度无效"
                );
                opts.style_name = Some(String::from_utf16(
                    &style[16..]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect::<Vec<_>>(),
                )?);
            }
            for kind in [1, 1, 0xff] {
                ensure!(r.extra(0, kind)?.len() == 12, "未知透视尾部扩展");
            }
        }
    }
    ensure!(matches!(r.tag()?, 0xb0 | 0x23e), "透视表含未知尾部");
    Ok(())
}

pub(super) fn parse(
    mut r: Records<'_>,
    wb: &Workbook,
    sheet: usize,
    cache: &Cache,
) -> Result<(PivotTableModel, Range<usize>)> {
    let start = r.at;
    let b = r.take(0xb0)?;
    let rect = (
        u32::from(word(b, 0)?),
        u32::from(word(b, 4)?),
        u32::from(word(b, 2)?),
        u32::from(word(b, 6)?),
    );
    let (top, left, bottom, right) = rect;
    let row = u32::from(word(b, 10)?);
    let col = u32::from(word(b, 12)?);
    let nrows = word(b, 32)?;
    let ncols = word(b, 34)?;
    let nf = word(b, 22)? as usize;
    let nr = word(b, 24)? as usize;
    let nc = word(b, 26)? as usize;
    let nv = word(b, 30)? as usize;
    ensure!(
        top <= row
            && row <= bottom
            && left <= col
            && col <= right
            && right < 256
            && word(b, 28)? == 0
            && nf == (cache.source.3 - cache.source.1 + 1) as usize
            && nr + nc <= 16
            && nv <= 32
            && (nv == 0
                || (u32::from(nrows) == bottom - row + 1 && u32::from(ncols) == right - col + 1)),
        "透视区域或布局不支持"
    );
    let direction = word(b, 18)?;
    ensure!(matches!(direction, 1 | 2), "值字段轴无效");
    let mut names = b.get(44..).context("透视名称截断")?;
    let title = text(&mut names, word(b, 40)?)?;
    let caption = text(&mut names, word(b, 42)?)?;
    ensure!(
        names.is_empty() && !title.is_empty() && !caption.is_empty(),
        "透视表名称无效"
    );
    let fields = (0..nf)
        .map(|_| field(&mut r, nv))
        .collect::<Result<Vec<_>>>()?;
    let (rows, row_ext) = dimension(
        &mut r,
        &fields,
        nr,
        1,
        cache.source.1,
        nv > 1 && direction == 1,
    )?;
    let (cols, col_ext) = dimension(
        &mut r,
        &fields,
        nc,
        2,
        cache.source.1,
        nv > 1 && direction == 2,
    )?;
    let values = (0..nv)
        .map(|_| measure(r.take(0xc5)?, &fields, cache.source.1))
        .collect::<Result<Vec<_>>>()?;
    if nv > 0 {
        lines(&mut r, nr, nrows)?;
        lines(&mut r, nc, ncols)?;
    }
    let src = &wb.sheets[cache.sheet];
    let spec = PivotSpec2 {
        source: cache.source,
        rows,
        cols,
        values,
        filters: vec![],
        layout: Default::default(),
    };
    let mut m = PivotTableModel::new(
        title,
        src.name.clone(),
        Some(src.identity),
        sheet,
        (top, left),
        spec,
    );
    m.rect = rect;
    m.last_source_rev = src.cell_revision();
    m.options.auto_expand_source = false;
    m.options.auto_refresh = false;
    m.options.row_ext = row_ext;
    m.options.col_ext = col_ext;
    m.options.values_axis = if nv > 1 && direction == 1 {
        ValuesAxis::Row
    } else {
        ValuesAxis::Col
    };
    m.options.hide_values_row = nv <= 1 || row - top <= 1;
    m.options.col_grand_totals = word(b, 36)? & 1 != 0;
    m.options.row_grand_totals = word(b, 36)? & 2 != 0;
    m.options.data_caption = caption;
    m.options.save_data = cache.flags & 1 != 0;
    m.options.refresh_on_load = cache.flags & 4 != 0;
    let heading = wb.sheets[sheet].value_ref(row.saturating_sub(1), left);
    let compact = matches!(heading.as_ref(),
        Value::Text(label) if matches!(&label[..], "行标签" | "Row Labels"));
    if col - left == 1 && (nr > 1 || compact) {
        m.options.report_layout = ReportLayout::Compact;
    }
    tail(
        &mut r,
        &mut m,
        &pivot_engine::source_field_names(src, cache.source),
    )?;
    m.ensure_ext_synced();
    validate(wb, &mut m, cache.sheet, row, col)?;
    Ok((m, start..r.at))
}

// Excel 2003 layouts with a single data field may render a separate title
// above the column headings. Reflect that row in every interactive index.
fn prepend_header(meta: &mut PivotGridMeta) {
    meta.header_rows += 1;
    meta.rect.2 += 1;
    meta.row_kinds.insert(0, PivotRowKind::Header);
    meta.row_paths_by_grid_row.insert(0, None);
    meta.row_indents.insert(0, 0);
    meta.row_value_idx.insert(0, None);
    meta.row_subtotal_agg.insert(0, None);
    for button in &mut meta.filter_buttons {
        button.row += 1;
    }
    for button in &mut meta.collapse_buttons {
        button.row += 1;
    }
    for (a, _, b, _) in &mut meta.label_merges {
        *a += 1;
        *b += 1;
    }
}

/// A portable model retains the rendered footprint, but its interactive
/// metadata is recomputed on load. Reinstall only the classic extra title
/// seen in the sheet. Existing label merges and the saved bottom stay fixed.
pub(crate) fn align_imported_header(model: &mut PivotTableModel, wb: &Workbook) {
    let (top, left, bottom, _) = model.rect;
    let Some(sheet) = wb.sheets.get(model.target_sheet) else {
        return;
    };
    if model.spec.values.len() != 1
        || !model.spec.cols.is_empty()
        || !model.spec.filters.is_empty()
        || model.spec.rows.is_empty()
        || model.last_meta.header_rows != 1
        || model.last_meta.rect != model.rect
        || !model.last_meta.label_merges.is_empty()
        || bottom.checked_sub(top).map(|n| n as usize) != Some(model.last_meta.row_kinds.len())
    {
        return;
    }
    let caption = model.spec.values[0].label.as_deref();
    if matches!(sheet.value_ref(top,left).as_ref(),Value::Text(t) if Some(&t[..])==caption) {
        prepend_header(&mut model.last_meta);
        model.last_meta.rect = model.rect;
    }
}

fn validate(
    wb: &Workbook,
    m: &mut PivotTableModel,
    source: usize,
    row: u32,
    col: u32,
) -> Result<()> {
    let src = &wb.sheets[source];
    let dest = &wb.sheets[m.target_sheet];
    let (r0, c0, r1, c1) = m.spec.source;
    let (top, left, bottom, right) = m.rect;
    ensure!(
        dest.protection
            .as_ref()
            .is_none_or(|p| !p.sheet && !p.objects)
            && (source != m.target_sheet || r1 < top || r0 > bottom || c1 < left || c0 > right),
        "透视表受保护或覆盖数据源"
    );
    ensure!(
        dest.merges
            .iter()
            .all(|&(a, b, c, d)| c < top || a > bottom || d < left || b > right),
        "透视表含手工合并"
    );
    ensure!(
        (bottom - top + 1) * (right - left + 1) <= 2_000_000,
        "透视表超大"
    );
    for y in top..=bottom {
        for x in left..=right {
            ensure!(
                dest.get(y, x).is_none_or(|c| c.formula.is_none()),
                "透视表覆盖独立公式"
            );
        }
    }
    if m.spec.rows.is_empty() && m.spec.cols.is_empty() && m.spec.values.is_empty() {
        ensure!(bottom - top <= 3 && right - left <= 2, "空透视表范围异常");
        for y in top..=bottom {
            for x in left..=right {
                match dest.value_ref(y, x).as_ref() {
                    Value::Empty => (),
                    Value::Text(t)
                        if x == left
                            && ((y == top && &t[..] == m.name)
                                || (y == top + 1
                                    && &t[..]
                                        == "请在右侧「数据透视表字段」面板勾选或拖拽字段以生成报表")) =>
                    {
                        ()
                    }
                    _ => anyhow::bail!("空透视表包含独立数据"),
                }
            }
        }
        m.last_meta.anchor = m.anchor;
        m.last_meta.rect = m.rect;
    } else {
        // Bound actual cardinality from source cells rather than trusting the
        // declared SXLI length before allocating a two-dimensional result.
        let value_count = m.spec.values.len().max(1);
        let row_bound = (r1 - r0) as usize * m.spec.rows.len().max(1) * value_count;
        ensure!(row_bound <= 2_000_000, "透视表重算范围过大");
        if !m.spec.cols.is_empty() {
            let mut keys = HashSet::new();
            for y in r0 + 1..=r1 {
                let key = m
                    .spec
                    .cols
                    .iter()
                    .map(|f| {
                        pivot_engine::source_member_key(src, &wb.styles, y, f.col, &GroupBy::None)
                    })
                    .collect::<Vec<_>>();
                keys.insert(key);
                ensure!(
                    keys.len() <= 256 && keys.len() * row_bound * m.spec.cols.len() <= 2_000_000,
                    "透视项目过多"
                );
            }
        }
        let computed = pivot_engine::compute_table_with_styles(src, &wb.styles, m);
        let mut meta = computed.meta;
        if top + meta.header_rows + 1 == row {
            let caption = m.spec.values.first().and_then(|v| v.label.as_deref());
            ensure!(
                m.spec.values.len() == 1
                    && matches!(dest.value_ref(top,left).as_ref(),
                Value::Text(t) if Some(&t[..])==caption),
                "缺少额外的透视表标题"
            );
            prepend_header(&mut meta);
        }
        ensure!(
            meta.rect == m.rect
                && top + meta.header_rows == row
                && left + meta.row_label_cols == col,
            "透视表区域与重算不符"
        );
        for (dy, line) in computed.grid.rows.iter().enumerate() {
            for (dx, expected) in line.iter().enumerate() {
                if dx < meta.row_label_cols as usize
                    && meta.row_kinds.get(dy + meta.header_rows as usize)
                        == Some(&PivotRowKind::GrandTotal)
                {
                    continue;
                }
                let value = dest.value_ref(row + dy as u32, left + dx as u32);
                let matches = match (expected, value.as_ref()) {
                    (Value::Number(a), Value::Number(b)) => {
                        (a - b).abs() <= 1e-10 * a.abs().max(b.abs()).max(1.0)
                    }
                    (Value::Empty, Value::Text(s)) | (Value::Text(s), Value::Empty) => s.is_empty(),
                    (a, b) => a == b,
                };
                ensure!(matches, "透视表数据与重算不符");
            }
        }
        m.last_meta = meta;
    }
    m.last_meta.record_written_styles(dest);
    Ok(())
}
