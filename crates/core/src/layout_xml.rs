//! Change only modeled dimension attributes. Column metadata is confined to
//! the small worksheet header. Row edits copy the original cell bodies into the output XML.
use crate::{
    Sheet,
    layout::{Axis, HiddenIndices},
    xml_scope::UnqualifiedAttrs,
};
use anyhow::{Context, Result, ensure};
use quick_xml::{NsReader, events::Event, name::ResolveResult};
use std::{collections::BTreeMap, ops::Range};

#[derive(Clone, Debug)]
pub(crate) struct Baseline {
    rows: Axis,
    auto_row_heights: HiddenIndices,
    cols: Axis,
    hidden: HiddenIndices,
    manual: HiddenIndices,
    hidden_cols: HiddenIndices,
    row_levels: Vec<u32>,
    col_levels: crate::model::CellMetadata<u32, u8>,
}

impl Baseline {
    pub(crate) fn capture(s: &Sheet) -> Self {
        Self {
            rows: s.rows.clone(),
            auto_row_heights: s.auto_row_heights.clone(),
            cols: s.cols.clone(),
            hidden: s.hidden_rows.clone(),
            manual: s.hidden_rows_user.clone(),
            hidden_cols: s.hidden_cols.clone(),
            row_levels: s.row_levels.keys().copied().collect(),
            col_levels: s.col_levels.clone(),
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Change {
    pub(crate) size: Option<Option<f32>>,
    /// For row `size = Some(Some(px))`: `Some(false)` omits `customHeight="1"` (auto wrap height).
    pub(crate) custom_height: Option<bool>,
    pub(crate) hidden: Option<bool>,
    pub(crate) level: Option<u8>,
    pub(crate) style: Option<Option<u16>>,
    /// A size reset can retain a styled column without rewriting its native XF.
    pub(crate) retain_styled_width: bool,
}
type Attrs = Vec<(&'static str, Option<String>)>;

impl Change {
    pub(crate) fn attrs(&self, row: bool) -> Attrs {
        let mut out = Vec::new();
        if let Some(size) = self.size {
            let value = size.map(|px| {
                if row {
                    format!("{:.2}", px * 72.0 / 96.0)
                } else {
                    format!("{:.2}", ((px - 5.0) / 8.0).max(0.0))
                }
            });
            out.push((if row { "ht" } else { "width" }, value));
            let custom_val = if row {
                size.filter(|_| self.custom_height.unwrap_or(true))
                    .map(|_| "1".into())
            } else {
                size.map(|_| "1".into())
            };
            out.push((
                if row { "customHeight" } else { "customWidth" },
                custom_val,
            ));
        }
        if let Some(hidden) = self.hidden {
            out.push(("hidden", hidden.then(|| "1".into())));
        }
        if let Some(lv) = self.level {
            out.push(("outlineLevel", (lv != 0).then(|| lv.to_string())));
        }
        if let Some(style) = self.style {
            out.push((
                if row { "s" } else { "style" },
                style.map(|xf| xf.to_string()),
            ));
            if row {
                out.push(("customFormat", style.map(|_| "1".into())));
            }
        }
        out
    }
    pub(crate) fn needs_record(&self) -> bool {
        self.size.flatten().is_some()
            || self.hidden == Some(true)
            || self.level.is_some_and(|l| l > 0)
            || self.style.flatten().is_some()
    }
}

/// A uniform positive height is represented once in the OOXML header.
/// Keep the model and undo spans intact, including their original default.
pub(crate) fn projected_rows(axis: &Axis) -> (f32, &[crate::layout::Span]) {
    if let [span] = axis.spans()
        && span.start == 0
        && span.end >= crate::sync::MAX_ROWS - 1
        && span.size > 0.0
        && axis.default_size() > 0.0
    {
        return (span.size, &[]);
    }
    (axis.default_size(), axis.spans())
}

#[derive(Default)]
pub(crate) struct Changes {
    pub(crate) default_height: Option<f32>,
    pub(crate) rows: BTreeMap<u32, Change>,
    pub(crate) cols: BTreeMap<u32, Change>,
}

impl Changes {
    pub(crate) fn from_sheet(s: &Sheet, base: Option<&Baseline>) -> Self {
        if let Some(old) = base {
            return Self::diff_from_sheet(s, old);
        }
        let mut out = Self::default();
        const MAX_ROW: u32 = crate::sync::MAX_ROWS - 1;
        let (height, spans) = projected_rows(&s.rows);
        if height != s.rows.default_size() {
            out.default_height = Some(height);
        }
        for sp in spans {
            if sp.start == 0 && sp.end >= MAX_ROW {
                // Whole-axis uniform default: never materialize 1M <row> entries.
                continue;
            }
            for r in sp.start..=sp.end {
                let entry = out.rows.entry(r).or_default();
                entry.size = Some(Some(sp.size));
                if s.auto_row_heights.contains(&r) {
                    entry.custom_height = Some(false);
                }
            }
        }
        for sp in s.cols.spans() {
            for c in sp.start..=sp.end {
                out.cols.entry(c).or_default().size = Some(Some(sp.size));
            }
        }
        for (lo, hi) in hidden_union(&s.hidden_rows_user, &s.hidden_rows) {
            if lo == 0 && hi >= MAX_ROW {
                continue;
            }
            for r in lo..=hi {
                out.rows.entry(r).or_default().hidden = Some(true);
            }
        }
        for &(lo, hi) in s.hidden_cols.intervals() {
            for c in lo..=hi {
                out.cols.entry(c).or_default().hidden = Some(true);
            }
        }
        for (&r, &lv) in &s.row_levels {
            out.rows.entry(r).or_default().level = Some(lv);
        }
        for (&c, &lv) in &s.col_levels {
            out.cols.entry(c).or_default().level = Some(lv);
        }
        out
    }

    /// Compute minimal layout diffs against `old` so streaming delta saves only touch
    /// rows/columns whose dimensions, visibility, or outline levels actually changed.
    pub(crate) fn diff_from_sheet(s: &Sheet, old: &Baseline) -> Self {
        const MAX_ROW: u32 = crate::sync::MAX_ROWS - 1;
        let mut out = Self::default();

        // Columns: O(spans) diff + interval symmetric difference for hidden columns.
        if !axis_custom_eq(&old.cols, &s.cols) {
            let default = s.cols.default_size();
            let cleared_col = (default != crate::layout::DEFAULT_COL_W).then_some(default);
            let old_spans: Vec<(u32, u32, f32)> =
                old.cols.spans().iter().map(|sp| (sp.start, sp.end, sp.size)).collect();
            let new_spans: Vec<(u32, u32, f32)> =
                s.cols.spans().iter().map(|sp| (sp.start, sp.end, sp.size)).collect();
            sweep_runs(&old_spans, &new_spans, |lo, hi, ow, nw| {
                let size = match (ow, nw) {
                    (Some(ow), Some(nw)) if (nw - ow).abs() > 1e-4 => Some(Some(nw)),
                    (Some(_), Some(_)) => None,
                    // A wide source span supplies the model's default width without
                    // changing sheetFormatPr. Removing a split-off column's width
                    // outright would give it Excel's unrelated implicit default.
                    (Some(_), None) => Some(cleared_col),
                    (None, Some(nw)) => Some(Some(nw)),
                    (None, None) => None,
                };
                if let Some(size) = size {
                    for c in lo..=hi {
                        let col = out.cols.entry(c).or_default();
                        col.size = Some(size);
                        col.retain_styled_width = size.is_none() && s.col_styles.contains_key(&c);
                    }
                }
            });
        }
        if old.hidden_cols.revision() != s.hidden_cols.revision() {
            for (lo, hi) in old.hidden_cols.symmetric_difference_intervals(&s.hidden_cols) {
                for c in lo..=hi {
                    out.cols.entry(c).or_default().hidden = Some(s.hidden_cols.contains(&c));
                }
            }
        }
        // A single <col> may group all 16,384 columns. Unrelated edits must not
        // fan out to every column or rewrite overlapping source definitions.
        if !old.col_levels.ptr_eq(&s.col_levels) {
            for &c in old.col_levels.keys() {
                if !s.col_levels.contains_key(&c) {
                    out.cols.entry(c).or_default().level = Some(0);
                }
            }
            for (&c, &lv) in &s.col_levels {
                if old.col_levels.get(&c) != Some(&lv) {
                    out.cols.entry(c).or_default().level = Some(lv);
                }
            }
        }

        // Unchanged row axes share a revision with the captured baseline: skip
        // the span sweep entirely. Otherwise diff the run-length spans directly
        // so a million-row uniform height span costs O(spans), and only rows
        // whose effective custom size actually changed are materialized.
        let (old_default, prior) = projected_rows(&old.rows);
        let (new_default, now) = projected_rows(&s.rows);
        if new_default > 0.0 && old_default > 0.0 && (new_default - old_default).abs() > 1e-4 {
            out.default_height = Some(new_default);
        }
        if !axis_custom_eq(&old.rows, &s.rows) {
            let old_spans: Vec<(u32, u32, f32)> =
                prior.iter().map(|sp| (sp.start, sp.end, sp.size)).collect();
            let new_spans: Vec<(u32, u32, f32)> =
                now.iter().map(|sp| (sp.start, sp.end, sp.size)).collect();
            sweep_runs(&old_spans, &new_spans, |lo, hi, oh, nh| {
                if lo == 0 && hi >= MAX_ROW {
                    // Whole-axis uniform default: never materialize 1M <row> entries.
                    return;
                }
                let size = match (oh, nh) {
                    (Some(oh), Some(nh)) if (nh - oh).abs() > 1e-4 => Some(Some(nh)),
                    (Some(_), Some(_)) => None,
                    (Some(_), None) => Some(None),
                    (None, Some(nh)) => Some(Some(nh)),
                    (None, None) => None,
                };
                if let Some(size) = size {
                    for r in lo..=hi {
                        let entry = out.rows.entry(r).or_default();
                        entry.size = Some(size);
                        if size.is_some() && s.auto_row_heights.contains(&r) {
                            entry.custom_height = Some(false);
                        }
                    }
                }
            });
        }
        if old.auto_row_heights.revision() != s.auto_row_heights.revision() {
            for (lo, hi) in old
                .auto_row_heights
                .symmetric_difference_intervals(&s.auto_row_heights)
            {
                if lo == 0 && hi >= MAX_ROW {
                    continue;
                }
                for r in lo..=hi {
                    if let Some(h) = s.rows.custom_size_at(r) {
                        let entry = out.rows.entry(r).or_default();
                        if entry.size.is_none() {
                            entry.size = Some(Some(h));
                        }
                        entry.custom_height = Some(!s.auto_row_heights.contains(&r));
                    }
                }
            }
        }
        // Hidden rows: diff the interval sets via O(intervals) sweep instead of probing every hidden
        // row (filters or manual hide can cover ~1M rows). Never use `symmetric_difference_intervals`
        // here because it coalesces adjacent opposite-polarity intervals (e.g. [10,20] vs [21,30]).
        let hidden_same = old.manual.revision() == s.hidden_rows_user.revision()
            && old.hidden.revision() == s.hidden_rows.revision();
        if !hidden_same {
            let (old_iv, new_iv): (Vec<(u32, u32, ())>, Vec<(u32, u32, ())>) =
                if old.manual.is_empty() && s.hidden_rows_user.is_empty() {
                    (
                        old.hidden.intervals().iter().map(|&(a, b)| (a, b, ())).collect(),
                        s.hidden_rows.intervals().iter().map(|&(a, b)| (a, b, ())).collect(),
                    )
                } else if old.hidden.is_empty() && s.hidden_rows.is_empty() {
                    (
                        old.manual.intervals().iter().map(|&(a, b)| (a, b, ())).collect(),
                        s.hidden_rows_user.intervals().iter().map(|&(a, b)| (a, b, ())).collect(),
                    )
                } else {
                    (
                        hidden_union(&old.manual, &old.hidden)
                            .into_iter()
                            .map(|(a, b)| (a, b, ()))
                            .collect(),
                        hidden_union(&s.hidden_rows_user, &s.hidden_rows)
                            .into_iter()
                            .map(|(a, b)| (a, b, ()))
                            .collect(),
                    )
                };
            sweep_runs(&old_iv, &new_iv, |lo, hi, was, now| {
                if was.is_some() != now.is_some() && !(lo == 0 && hi >= MAX_ROW) {
                    for r in lo..=hi {
                        out.rows.entry(r).or_default().hidden = Some(now.is_some());
                    }
                }
            });
        }
        for &r in &old.row_levels {
            if !s.row_levels.contains_key(&r) {
                out.rows.entry(r).or_default().level = Some(0);
            }
        }
        for (&r, &lv) in &s.row_levels {
            out.rows.entry(r).or_default().level = Some(lv);
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn diff_from_sheet_reference(s: &Sheet, old: &Baseline) -> Self {
        let mut out = Self {
            rows: BTreeMap::new(),
            cols: Self::diff_from_sheet(s, old).cols,
            default_height: None,
        };
        let mut old_it = old.rows.entries().peekable();
        let mut new_it = s.rows.entries().peekable();
        while old_it.peek().is_some() || new_it.peek().is_some() {
            match (old_it.peek().copied(), new_it.peek().copied()) {
                (Some((&or, &oh)), Some((&nr, &nh))) if or == nr => {
                    old_it.next();
                    new_it.next();
                    if (nh - oh).abs() > 1e-4 {
                        out.rows.entry(or).or_default().size = Some(Some(nh));
                    }
                }
                (Some((&or, _)), None) => {
                    old_it.next();
                    out.rows.entry(or).or_default().size = Some(None);
                }
                (Some((&or, _)), Some((&nr, _))) if or < nr => {
                    old_it.next();
                    out.rows.entry(or).or_default().size = Some(None);
                }
                (_, Some((&nr, &nh))) => {
                    new_it.next();
                    out.rows.entry(nr).or_default().size = Some(Some(nh));
                }
                (None, None) => break,
            }
        }
        for &r in old.manual.iter().chain(old.hidden.iter()) {
            if !s.hidden_rows_user.contains(&r) && !s.hidden_rows.contains(&r) {
                out.rows.entry(r).or_default().hidden = Some(false);
            }
        }
        for &r in s.hidden_rows_user.iter().chain(s.hidden_rows.iter()) {
            if !old.manual.contains(&r) && !old.hidden.contains(&r) {
                out.rows.entry(r).or_default().hidden = Some(true);
            }
        }
        for &r in &old.row_levels {
            if !s.row_levels.contains_key(&r) {
                out.rows.entry(r).or_default().level = Some(0);
            }
        }
        for (&r, &lv) in &s.row_levels {
            out.rows.entry(r).or_default().level = Some(lv);
        }
        out
    }

    pub(super) fn columns(updates: &[(u32, f32, bool)]) -> Self {
        let mut out = Self::default();
        for &(c, w, h) in updates {
            out.cols.insert(
                c,
                Change {
                    size: Some(Some(w)),
                    hidden: Some(h),
                    ..Default::default()
                },
            );
        }
        out
    }
    pub(super) fn rows(updates: &[(u32, Option<f32>, bool)]) -> Self {
        let mut out = Self::default();
        for &(r, h, hidden) in updates {
            out.rows.insert(
                r,
                Change {
                    size: h.map(Some),
                    hidden: Some(hidden),
                    ..Default::default()
                },
            );
        }
        out
    }
    pub(super) fn outline(rows: &[(u32, u8)], cols: &[(u32, u8)]) -> Self {
        let mut out = Self::default();
        for &(r, lv) in rows {
            out.rows.entry(r).or_default().level = Some(lv);
        }
        for &(c, lv) in cols {
            out.cols.entry(c).or_default().level = Some(lv);
        }
        out
    }
}

/// Compare only the custom (non-default) size runs of two axes in O(spans).
fn axis_custom_eq(a: &Axis, b: &Axis) -> bool {
    a.revision() == b.revision()
        || (a.len() == b.len()
            && a.spans().len() == b.spans().len()
            && a
                .spans()
                .iter()
                .zip(b.spans())
                .all(|(x, y)| x.start == y.start && x.end == y.end && x.size == y.size))
}

/// Sorted, coalesced union of two hidden-index interval sets in O(intervals).
fn hidden_union(a: &HiddenIndices, b: &HiddenIndices) -> Vec<(u32, u32)> {
    let (a, b) = (a.intervals(), b.intervals());
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        let next = if j >= b.len() || (i < a.len() && a[i].0 <= b[j].0) {
            i += 1;
            a[i - 1]
        } else {
            j += 1;
            b[j - 1]
        };
        match out.last_mut() {
            Some(last) if u64::from(next.0) <= u64::from(last.1) + 1 => last.1 = last.1.max(next.1),
            _ => out.push(next),
        }
    }
    out
}

/// Sweep two sorted, non-overlapping run lists `(start, end, value)` and call
/// `emit(lo, hi, old, new)` once per maximal segment where at least one side
/// is present and neither side changes value. Cost is O(runs), independent of
/// how many indices each run spans.
fn sweep_runs<T: Copy>(
    old: &[(u32, u32, T)],
    new: &[(u32, u32, T)],
    mut emit: impl FnMut(u32, u32, Option<T>, Option<T>),
) {
    let (mut i, mut j) = (0usize, 0usize);
    let mut pos: u64 = 0;
    loop {
        while i < old.len() && u64::from(old[i].1) < pos {
            i += 1;
        }
        while j < new.len() && u64::from(new[j].1) < pos {
            j += 1;
        }
        if i >= old.len() && j >= new.len() {
            break;
        }
        let in_old = i < old.len() && u64::from(old[i].0) <= pos;
        let in_new = j < new.len() && u64::from(new[j].0) <= pos;
        let next_old = match old.get(i) {
            Some(r) if in_old => u64::from(r.1) + 1,
            Some(r) => u64::from(r.0),
            None => u64::MAX,
        };
        let next_new = match new.get(j) {
            Some(r) if in_new => u64::from(r.1) + 1,
            Some(r) => u64::from(r.0),
            None => u64::MAX,
        };
        let end = next_old.min(next_new);
        if in_old || in_new {
            emit(
                pos as u32,
                (end - 1) as u32,
                in_old.then(|| old[i].2),
                in_new.then(|| new[j].2),
            );
        }
        pos = end;
    }
}

fn qualified(qname: &str, name: &str) -> String {
    if let Some((prefix, _)) = qname.rsplit_once(':') {
        format!("{prefix}:{name}")
    } else {
        name.into()
    }
}

// Attribute values below are always numeric. Retain the original quoting,
// entities, namespace declarations, whitespace and unknown attributes exactly.
fn update_tag(raw: &str, attrs: &Attrs) -> Result<String> {
    let mut reader = quick_xml::Reader::from_str(raw);
    let (Event::Start(tag) | Event::Empty(tag)) = reader.read_event()? else {
        anyhow::bail!("无效的工作表标记")
    };
    let bytes = raw.as_bytes();
    let mut off = 1 + tag.name().as_ref().len();
    let mut last = 0;
    let mut out = String::new();
    let mut seen = Vec::new();
    for attr in tag.attributes() {
        let attr = attr?;
        let key = attr.key.as_ref();
        let start = off;
        while bytes[off].is_ascii_whitespace() {
            off += 1;
        }
        ensure!(raw[off..].starts_with(key), "列/行属性位置无效");
        off += key.len();
        while bytes[off].is_ascii_whitespace() {
            off += 1;
        }
        ensure!(bytes[off] == b'=', "列/行属性缺少等号");
        off += 1;
        while bytes[off].is_ascii_whitespace() {
            off += 1;
        }
        let quote = bytes[off];
        off += 1;
        let end = off
            + bytes[off..]
                .iter()
                .position(|b| *b == quote)
                .context("列/行属性未闭合")?;
        if let Some((key, value)) = attrs.iter().find(|(k, _)| *k == key) {
            seen.push(*key);
            match value {
                Some(v) if v != &raw[off..end] => {
                    out.push_str(&raw[last..off]);
                    out.push_str(v);
                    last = end;
                }
                None => {
                    out.push_str(&raw[last..start]);
                    last = end + 1;
                }
                _ => {}
            }
        }
        off = end + 1;
    }
    out.push_str(&raw[last..off]);
    for (key, value) in attrs {
        if !seen.contains(key)
            && let Some(v) = value
        {
            out.push_str(&format!(" {key}=\"{v}\""));
        }
    }
    out.push_str(&raw[off..]);
    Ok(out)
}

type Edit = (Range<usize>, String);
fn render(xml: &str, mut edits: Vec<Edit>) -> Result<String> {
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = String::with_capacity(xml.len());
    let mut last = 0;
    for (r, s) in edits {
        ensure!(last <= r.start, "工作表补丁位置重叠");
        out.push_str(&xml[last..r.start]);
        out.push_str(&s);
        last = r.end;
    }
    out.push_str(&xml[last..]);
    Ok(out)
}

fn start_end(xml: &str, start: usize) -> Result<usize> {
    let mut reader = quick_xml::Reader::from_str(&xml[start..]);
    reader.read_event()?;
    Ok(start + reader.buffer_position() as usize)
}

pub(crate) fn styled_columns(header: &str, updates: &BTreeMap<u32, Option<u16>>) -> Result<String> {
    styled_columns_root(header, "worksheet", updates)
}

pub(crate) fn styled_columns_root(
    header: &str,
    root_name: &str,
    updates: &BTreeMap<u32, Option<u16>>,
) -> Result<String> {
    let mut changes = BTreeMap::new();
    merge_column_styles(&mut changes, updates);
    columns(header, root_name, &changes)
}

/// Apply styles and dimensions in one pass. Resetting a custom width after
/// writing the style separately can otherwise turn the visible column into
/// a zero-width column in Excel.
pub(crate) fn merge_column_styles(
    changes: &mut BTreeMap<u32, Change>,
    styles: &BTreeMap<u32, Option<u16>>,
) {
    for (&col, &style) in styles {
        changes.entry(col).or_default().style = Some(style);
    }
}

/// Remove non-standard child elements inside `<col ...>...</col>` (e.g. `<extLst/>`)
/// by converting them into self-closing `<col .../>` tags so column splits succeed.
pub(crate) fn strip_col_children(header: &str) -> Result<String> {
    let mut reader = quick_xml::Reader::from_str(header);
    let root_name = loop {
        match reader.read_event()? {
            Event::Start(tag) => break tag.name().as_ref().to_owned(),
            Event::Eof => return Ok(header.to_owned()),
            _ => {}
        }
    };
    let closed = format!("{header}</{root_name}>");
    let doc = roxmltree::Document::parse(&closed)?;
    let root = doc.root_element();
    let named = |n: roxmltree::Node, name| {
        n.is_element()
            && n.tag_name().name() == name
            && n.tag_name().namespace() == root.tag_name().namespace()
    };
    let mut edits = Vec::new();
    for group in root.children().filter(|n| named(*n, "cols")) {
        for col in group.children().filter(|n| named(*n, "col")) {
            let range = col.range();
            let open = start_end(header, range.start)?;
            if open < range.end {
                let open_tag = &header[range.start..open];
                if let Some(stem) = open_tag.strip_suffix('>') {
                    edits.push((range, format!("{stem}/>")));
                }
            }
        }
    }
    if edits.is_empty() {
        return Ok(header.to_owned());
    }
    render(header, edits)
}

pub(crate) fn styled_row(tag: &str, style: Option<u16>) -> Result<String> {
    update_tag(
        tag,
        &Change {
            style: Some(style),
            ..Default::default()
        }
        .attrs(true),
    )
}

/// umya requires both endpoints and eagerly allocates one dimension per column.
/// Repair only the private DOM input, keeping the valid portion of every range.
pub(crate) fn repair_column_bounds(header: &str) -> Result<String> {
    let mut reader = quick_xml::Reader::from_str(header);
    let root_name = loop {
        match reader.read_event()? {
            Event::Start(tag) => break tag.name().as_ref().to_owned(),
            Event::Eof => anyhow::bail!("缺少 worksheet 根元素"),
            _ => {}
        }
    };
    let closed = format!("{header}</{root_name}>");
    let doc = roxmltree::Document::parse(&closed)?;
    let root = doc.root_element();
    let named = |n: roxmltree::Node, name| {
        n.is_element()
            && n.tag_name().name() == name
            && n.tag_name().namespace() == root.tag_name().namespace()
    };
    let mut edits = Vec::new();
    for group in root.children().filter(|n| named(*n, "cols")) {
        let mut group_edits = Vec::new();
        let mut retained = false;
        for col in group.children().filter(|n| named(*n, "col")) {
            let index = |name| {
                col.unqualified_attr(name)
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0)
            };
            let (first, last) = (index("min"), index("max"));
            if first == 0 || first > last || first > crate::sync::MAX_COLS {
                group_edits.push((col.range(), String::new()));
                continue;
            }
            retained = true;
            if last > crate::sync::MAX_COLS {
                group_edits.push((
                    col.unqualified_attr_node("max").unwrap().range_value(),
                    crate::sync::MAX_COLS.to_string(),
                ));
            }
        }
        if !retained
            && !group_edits.is_empty()
            && group.children().all(|n| !n.is_element() || named(n, "col"))
        {
            edits.push((group.range(), String::new()));
        } else {
            edits.extend(group_edits);
        }
    }
    render(header, edits)
}

fn columns(header: &str, root_name: &str, changes: &BTreeMap<u32, Change>) -> Result<String> {
    patch_columns(header, root_name, changes, false)
}

fn set_inherited_width(attrs: &mut Attrs, default_width: &str) {
    // A width reset already supplied a deletion. Replace it instead of
    // appending a duplicate instruction for the same attribute.
    attrs.retain(|(name, _)| *name != "width" && *name != "customWidth");
    attrs.push(("width", Some(default_width.to_owned())));
    attrs.push(("customWidth", None));
}

fn patch_columns(
    header: &str,
    root_name: &str,
    changes: &BTreeMap<u32, Change>,
    unordered: bool,
) -> Result<String> {
    if changes.is_empty() {
        return Ok(header.into());
    }
    // Parse just the header, retaining offsets into the original XML. Inherited
    // namespaces of cols and col are resolved exactly as in the complete part.
    let closed = format!("{header}</{root_name}>");
    let doc = roxmltree::Document::parse(&closed)?;
    let root = doc.root_element();
    let name = |node: roxmltree::Node, local: &str| {
        node.is_element()
            && node.tag_name().namespace() == root.tag_name().namespace()
            && node.tag_name().name() == local
    };
    // Excel interprets a style-only <col> with omitted width as hidden. Use
    // the sheet's *declared* default, not a width inferred from nearby spans.
    // 8.43 is the standard width recognized by the loader (72 logical px).
    let mut default_width = root
        .children()
        .find(|n| name(*n, "sheetFormatPr"))
        .and_then(|n| n.unqualified_attr("defaultColWidth"))
        .filter(|s| s.parse::<f32>().is_ok_and(|w| w.is_finite() && w > 0.0))
        .unwrap_or("8.43");
    let groups: Vec<_> = root.children().filter(|n| name(*n, "cols")).collect();
    // A style-only overlay can overlap earlier dimensions. On this uncommon
    // path use the loader's half-open runs, without expanding whole columns.
    let mut widths = crate::merges::ColumnRuns::default();
    if unordered {
        for group in &groups {
            for col in group.children().filter(|n| name(*n, "col")) {
                let Some(width) = col.unqualified_attr("width")
                    .filter(|s| s.parse::<f32>().is_ok_and(|w| w.is_finite() && w > 0.0))
                else {
                    continue;
                };
                let first = col.unqualified_attr("min").context("列区间缺少编号")?.parse::<u32>()?;
                let last = col.unqualified_attr("max").context("列区间缺少编号")?.parse::<u32>()?;
                ensure!(first > 0 && first <= last && last <= crate::sync::MAX_COLS, "无效的列区间");
                if first == 1 && last == crate::sync::MAX_COLS {
                    default_width = width;
                } else {
                    widths.assign(first - 1, last, width);
                }
            }
        }
    }
    let width_at = |c| widths.at(c).unwrap_or(default_width);
    let new_column = |name: &str, c: u32, ch: &Change| {
        let mut attrs = ch.attrs(false);
        if ch.style.flatten().is_some() && ch.size.flatten().is_none() && ch.hidden != Some(true) {
            set_inherited_width(&mut attrs, default_width);
        }
        let number = c + 1;
        update_tag(&format!(r#"<{name} min="{number}" max="{number}"/>"#), &attrs)
    };
    let mut todo = changes.iter().peekable();
    let mut edits = Vec::new();
    let mut previous = None;
    let mut final_group = None;
    let mut covered = std::collections::BTreeSet::new();
    for group in groups {
        let gr = group.range();
        let open_end = start_end(header, gr.start)?;
        let group_tag = &header[gr.start..open_end];
        let group_name = group_tag[1..]
            .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .next()
            .unwrap();
        let col_name = qualified(group_name, "col");
        let group_start = edits.len();
        let mut kept_column = false;
        for col in group.children().filter(|n| name(*n, "col")) {
            let index = |attr: &str| -> Result<u32> {
                col.unqualified_attr(attr)
                    .context("列区间缺少编号")?
                    .parse::<u32>()?
                    .checked_sub(1)
                    .context("无效的列区间")
            };
            let first = index("min")?;
            let last = index("max")?;
            ensure!(first <= last && last < 16_384, "重叠或无效的列区间");
            if !unordered && previous.is_some_and(|p| p >= first) {
                return patch_columns(header, root_name, changes, true);
            }
            previous = Some(last);
            let range = col.range();
            let mut before = String::new();
            while let Some((&c, ch)) = todo.next_if(|(c, _)| !unordered && **c < first) {
                if ch.needs_record() {
                    before.push_str(&new_column(&col_name, c, ch)?);
                }
            }
            if !before.is_empty() {
                kept_column = true;
                edits.push((range.start..range.start, before));
            }
            let mut pieces: Vec<(u32, u32, Option<&Change>)> = Vec::new();
            let mut next = first;
            for (&c, ch) in changes.range(first..=last) {
                if unordered {
                    covered.insert(c);
                } else {
                    todo.next();
                }
                if next < c {
                    pieces.push((next, c - 1, None));
                }
                if let Some((_, end, Some(prior))) = pieces.last_mut()
                    && *end + 1 == c
                    && *prior == ch
                    && (!unordered || width_at(*end) == width_at(c))
                {
                    *end = c;
                } else {
                    pieces.push((c, c, Some(ch)));
                }
                next = c + 1;
            }
            if pieces.is_empty() {
                kept_column = true;
                continue;
            }
            if next <= last {
                pieces.push((next, last, None));
            }
            let open = start_end(header, range.start)?;
            let tag = &header[range.start..open];
            let tail = &header[open..range.end];
            ensure!(
                pieces.len() == 1
                    || !col
                        .children()
                        .any(|child| !child.is_text()
                            || !child.text().unwrap_or("").trim().is_empty()),
                "列定义含扩展子节点，无法安全拆分"
            );
            let mut text = String::new();
            for (a, b, ch) in pieces {
                let mut attrs = ch.map(|v| v.attrs(false)).unwrap_or_default();
                // Excel treats a <col> with an omitted width as zero-width on
                // binary export. A vacated column should inherit the sheet width.
                let clearing_width = ch.is_some_and(|v| v.size == Some(None));
                let unhiding_zero = ch.is_some_and(|v| v.hidden == Some(false) && v.size.is_none())
                    && col.unqualified_attr("width").and_then(|v| v.parse::<f32>().ok()) == Some(0.0);
                let clearing_style = ch.is_some_and(|v| v.style == Some(None));
                if clearing_width || unhiding_zero || clearing_style {
                    if unhiding_zero {
                        attrs.push(("width", None));
                        attrs.push(("customWidth", None));
                    }
                    if !col.has_children()
                        && attrs.iter().all(|(_, value)| value.is_none())
                        && col.attributes().all(|a| {
                            a.namespace().is_none()
                                && (matches!(a.name(), "min" | "max")
                                    || attrs.iter().any(|(key, _)| *key == a.name()))
                        })
                    {
                        continue;
                    }
                }
                let missing_width = clearing_width
                    || (col.unqualified_attr("width").is_none() && ch.is_some_and(|v| v.size.is_none()));
                if unhiding_zero
                    || (missing_width && ch.is_some_and(|v| {
                        let hidden = v.hidden.unwrap_or_else(|| {
                            matches!(col.unqualified_attr("hidden"), Some("1" | "true"))
                        });
                        !hidden && (v.retain_styled_width || v.style.is_some() || v.hidden == Some(false))
                    }))
                {
                    let inherited = if clearing_width { default_width } else { width_at(a) };
                    set_inherited_width(&mut attrs, inherited);
                }
                if a != first {
                    attrs.push(("min", Some((a + 1).to_string())));
                }
                if b != last {
                    attrs.push(("max", Some((b + 1).to_string())));
                }
                text.push_str(&update_tag(tag, &attrs)?);
                text.push_str(tail);
            }
            kept_column |= !text.is_empty();
            if text != header[range.clone()] {
                edits.push((range, text));
            }
        }
        if !kept_column && edits.len() > group_start && group.attributes().len() == 0
            && group.children().all(|n| name(n, "col") || (n.is_text() && n.text().is_none_or(|s| s.trim().is_empty())))
        {
            edits.truncate(group_start);
            edits.push((gr, String::new()));
            continue;
        }
        final_group = Some((gr, open_end, group_name, col_name));
    }
    let mut append = String::new();
    let col_name = final_group
        .as_ref()
        .map(|v| v.3.clone())
        .unwrap_or_else(|| qualified(root_name, "col"));
    for (&c, ch) in todo {
        if !covered.contains(&c) && ch.needs_record() {
            append.push_str(&new_column(&col_name, c, ch)?);
        }
    }
    if !append.is_empty() {
        if let Some((r, open, gname, _)) = final_group {
            if open == r.end {
                edits.push((open - 2..open, format!(">{append}</{gname}>")));
            } else {
                let close = r.start + header[r.clone()].rfind("</").context("列集合未闭合")?;
                edits.push((close..close, append));
            }
        } else {
            let group = qualified(root_name, "cols");
            let at = header.len();
            edits.push((at..at, format!("<{group}>{append}</{group}>")));
        }
    }
    render(header, edits)
}

/// Rewrite only the worksheet root's own format element. Keep proprietary
/// extension content, namespaced attributes and column settings intact.
pub(crate) fn set_default_height(header: &str, root_name: &str, px: f32) -> Result<String> {
    ensure!(px.is_finite() && px > 0.0, "无效的默认行高");
    let closed = format!("{header}</{root_name}>");
    let doc = roxmltree::Document::parse(&closed)?;
    let root = doc.root_element();
    let children = || {
        root.children()
            .filter(|n| n.is_element() && n.tag_name().namespace() == root.tag_name().namespace())
    };
    let attrs = vec![
        ("defaultRowHeight", Some(format!("{:.2}", px * 72.0 / 96.0))),
        ("customHeight", Some("1".into())),
    ];
    let mut header = header.to_owned();
    if let Some(format) = children().find(|n| n.tag_name().name() == "sheetFormatPr") {
        let start = format.range().start;
        let end = start_end(&header, start)?;
        let updated = update_tag(&header[start..end], &attrs)?;
        header.replace_range(start..end, &updated);
    } else {
        let pos = children()
            .find(|n| n.tag_name().name() == "cols")
            .map_or(header.len(), |n| n.range().start);
        let name = qualified(root_name, "sheetFormatPr");
        header.insert_str(pos, &update_tag(&format!("<{name}/>"), &attrs)?);
    }
    Ok(header)
}

pub(crate) fn apply_header(header: &str, changes: &BTreeMap<u32, Change>) -> Result<String> {
    columns(header, "worksheet", changes)
}

pub(crate) fn apply_header_root(
    header: &str,
    root_name: &str,
    changes: &BTreeMap<u32, Change>,
) -> Result<String> {
    columns(header, root_name, changes)
}

/// A rebuilt grid can skip earlier rows. Keep inferred row numbers stable and
/// drop the old spans hint without re-quoting unrelated attributes.
pub(crate) fn rebuilt_row_open(tag: &str, inferred: Option<u32>) -> Result<String> {
    let mut attrs = vec![("spans", None)];
    if let Some(row) = inferred {
        attrs.push(("r", Some((u64::from(row) + 1).to_string())));
    }
    let mut open = update_tag(tag, &attrs)?;
    if open.ends_with("/>") {
        open.remove(open.len() - 2);
    }
    Ok(open)
}

pub(crate) fn update_row_tag(tag: &str, change: &Change) -> Result<String> {
    update_tag(tag, &change.attrs(true))
}

pub(crate) fn new_row_record(row_name: &str, r: u32, change: &Change) -> Result<String> {
    update_tag(&format!("<{row_name} r=\"{}\"/>", r + 1), &change.attrs(true))
}

pub(super) fn apply(xml: &str, changes: &Changes) -> Result<String> {
    patch_rows(xml, changes, false)
}

fn patch_rows(xml: &str, changes: &Changes, unordered: bool) -> Result<String> {
    let mut covered = std::collections::BTreeSet::new();
    ensure!(
        changes
            .rows
            .last_key_value()
            .is_none_or(|(r, _)| *r < 1_048_576)
            && changes
                .cols
                .last_key_value()
                .is_none_or(|(c, _)| *c < 16_384),
        "工作表尺寸超出范围"
    );
    if changes.rows.is_empty() && changes.cols.is_empty() && changes.default_height.is_none() {
        return Ok(xml.into());
    }
    let mut reader = NsReader::from_str(xml);
    let mut root: Option<(String, String)> = None;
    let mut data = None;
    let mut previous = None;
    let mut rows = changes.rows.iter().peekable();
    let mut pos = 0;
    let mut out = String::new();
    loop {
        let start = reader.buffer_position() as usize;
        let (ns, event) = reader.read_resolved_event()?;
        let uri = match ns {
            ResolveResult::Bound(n) => n.0,
            ResolveResult::Unbound => "",
            ResolveResult::Unknown(_) => anyhow::bail!("工作表使用未声明的命名空间"),
        };
        let root_uri = root.is_none().then(|| uri.to_owned());
        let sheet_ns = root.as_ref().is_some_and(|(wns, _)| uri == wns);
        let end = reader.buffer_position() as usize;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(tag) if root.is_none() => {
                ensure!(
                    tag.local_name().as_ref() == "worksheet",
                    "缺少 worksheet 根元素"
                );
                root = Some((root_uri.unwrap(), tag.name().as_ref().to_owned()));
            }
            Event::Empty(tag) | Event::Start(tag) if root.is_some() => {
                let (_, root_name) = root.as_ref().unwrap();
                if data.is_none() && sheet_ns && tag.local_name().as_ref() == "sheetData" {
                    let row_name = qualified(tag.name().as_ref(), "row");
                    out = columns(&xml[..start], root_name, &changes.cols)?;
                    if let Some(height) = changes.default_height {
                        out = set_default_height(&out, root_name, height)?;
                    }
                    if empty {
                        let mut body = String::new();
                        for (&r, ch) in rows {
                            if ch.needs_record() {
                                body.push_str(&new_row_record(&row_name, r, ch)?);
                            }
                        }
                        if body.is_empty() {
                            out.push_str(&xml[start..]);
                        } else {
                            out.push_str(&xml[start..end - 2]);
                            out.push('>');
                            out.push_str(&body);
                            out.push_str(&format!("</{}>", tag.name().as_ref()));
                            out.push_str(&xml[end..]);
                        }
                        return Ok(out);
                    }
                    if changes.rows.is_empty() {
                        out.push_str(&xml[start..]);
                        return Ok(out);
                    }
                    data = Some(row_name);
                    pos = start;
                    continue;
                }
                if let Some(row_name) = &data
                    && sheet_ns
                    && tag.local_name().as_ref() == "row"
                {
                    let mut number = None;
                    for a in tag.attributes() {
                        let a = a?;
                        if a.key.as_ref() == "r" {
                            number =
                                Some(a.value.parse::<u32>()?.checked_sub(1).context("无效行号")?);
                        }
                    }
                    let r = number.unwrap_or_else(|| previous.map_or(0, |p| p + 1));
                    ensure!(r < 1_048_576, "无效的行顺序");
                    if !unordered && previous.is_some_and(|p| p >= r) {
                        drop(out);
                        return patch_rows(xml, changes, true);
                    }
                    previous = Some(r);
                    out.push_str(&xml[pos..start]);
                    pos = end;
                    while let Some((&i, ch)) = rows.next_if(|(i, _)| !unordered && **i < r) {
                        if ch.needs_record() {
                            out.push_str(&new_row_record(row_name, i, ch)?);
                        }
                    }
                    let change = if unordered {
                        let change = changes.rows.get(&r);
                        if change.is_some() {
                            covered.insert(r);
                        }
                        change
                    } else {
                        rows.next_if(|(i, _)| **i == r).map(|(_, v)| v)
                    };
                    if let Some(ch) = change {
                        out.push_str(&update_tag(&xml[start..end], &ch.attrs(true))?);
                    } else {
                        out.push_str(&xml[start..end]);
                    }
                }
                if !empty {
                    reader.read_to_end(tag.name())?;
                }
            }
            Event::End(_) if data.is_some() => {
                out.push_str(&xml[pos..start]);
                let row_name = data.as_ref().unwrap();
                for (&r, ch) in rows {
                    if !covered.contains(&r) && ch.needs_record() {
                        out.push_str(&new_row_record(row_name, r, ch)?);
                    }
                }
                out.push_str(&xml[start..]);
                return Ok(out);
            }
            Event::Eof => anyhow::bail!("工作表缺少 sheetData"),
            _ => {}
        }
    }
}

/// Locate `<worksheet ...>` / `<p:worksheet ...>` root qname and the matching `<sheetData` /
/// `<p:sheetData` opening tag offset without scanning the `<sheetData>` body.
fn find_header_sheet_data(bytes: &[u8]) -> Option<(&str, usize)> {
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if bytes[i..].starts_with(b"<?") {
            let end = bytes[i + 2..].windows(2).position(|w| w == b"?>")?;
            i += 2 + end + 2;
        } else if bytes[i..].starts_with(b"<!--") {
            let end = bytes[i + 4..].windows(3).position(|w| w == b"-->")?;
            i += 4 + end + 3;
        } else {
            break;
        }
    }
    if bytes.get(i) != Some(&b'<') {
        return None;
    }
    let name_start = i + 1;
    let mut name_end = name_start;
    while name_end < bytes.len()
        && !matches!(bytes[name_end], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
    {
        name_end += 1;
    }
    let root_name = std::str::from_utf8(&bytes[name_start..name_end]).ok()?;
    let prefix = match root_name.split_once(':') {
        Some((p, "worksheet")) if !p.is_empty() => p,
        None if root_name == "worksheet" => "",
        _ => return None,
    };
    let needle = if prefix.is_empty() {
        "<sheetData".to_owned()
    } else {
        format!("<{prefix}:sheetData")
    };
    let nb = needle.as_bytes();
    let rel = bytes[name_end..].windows(nb.len()).position(|w| w == nb)?;
    let sd_pos = name_end + rel;
    if matches!(
        bytes.get(sd_pos + nb.len()),
        Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')
    ) {
        Some((root_name, sd_pos))
    } else {
        None
    }
}

pub(super) fn apply_bytes(raw: &[u8], changes: &Changes) -> Result<Option<Vec<u8>>> {
    let little = raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(b"<\0");
    let big = raw.starts_with(&[0xfe, 0xff]) || raw.starts_with(b"\0<");
    if little || big {
        let encoding = if little {
            encoding_rs::UTF_16LE
        } else {
            encoding_rs::UTF_16BE
        };
        let (original, _, invalid) = encoding.decode(raw);
        ensure!(!invalid, "工作表 UTF-16 数据无效");
        let updated = apply(&original, changes)?;
        if updated == original {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(raw.len());
        if raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]) {
            out.extend_from_slice(&raw[..2]);
        }
        for c in updated.encode_utf16() {
            out.extend_from_slice(&if little {
                c.to_le_bytes()
            } else {
                c.to_be_bytes()
            });
        }
        return Ok(Some(out));
    }
    let (bom, bytes) = if let Some(bytes) = raw.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        (&raw[..3], bytes)
    } else {
        (&raw[..0], raw)
    };
    if changes.rows.is_empty() && changes.cols.is_empty() && changes.default_height.is_none() {
        return Ok(None);
    }
    // Fast header-only path when only columns changed: never allocate or re-scan a 200MB sheetData body!
    if changes.rows.is_empty() {
        if let Some((root_name, sd_rel)) = find_header_sheet_data(bytes) {
            if let Ok(header_str) = std::str::from_utf8(&bytes[..sd_rel]) {
                if let Ok(mut new_header) = columns(header_str, root_name, &changes.cols) {
                    if let Some(height) = changes.default_height {
                        new_header = set_default_height(&new_header, root_name, height)?;
                    }
                    if new_header == header_str {
                        return Ok(None);
                    }
                    let tail = &bytes[sd_rel..];
                    let mut out = Vec::with_capacity(bom.len() + new_header.len() + tail.len());
                    out.extend_from_slice(bom);
                    out.extend_from_slice(new_header.as_bytes());
                    out.extend_from_slice(tail);
                    return Ok(Some(out));
                }
            }
        }
    }
    let xml = std::str::from_utf8(bytes)?;
    let updated = apply(xml, changes)?;
    if updated == xml {
        return Ok(None);
    }
    if bom.is_empty() {
        Ok(Some(updated.into_bytes()))
    } else {
        let mut bytes = Vec::with_capacity(bom.len() + updated.len());
        bytes.extend_from_slice(bom);
        bytes.extend_from_slice(updated.as_bytes());
        Ok(Some(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

    #[test]
    fn column_styles_keep_visible_standard_width_and_preserve_neighbor_dimensions() {
        // Excel reads an absent width as zero on a styled col, even with hidden unset.
        let fresh =
            styled_columns("<worksheet>", &BTreeMap::from([(3, Some(1))])).unwrap() + "</worksheet>";
        let doc = roxmltree::Document::parse(&fresh).unwrap();
        let col = doc.descendants().find(|n| n.has_tag_name("col")).unwrap();
        let width = col.unqualified_attr("width").unwrap().parse().unwrap();
        assert_eq!(
            crate::layout::col_width_to_px(width),
            crate::layout::DEFAULT_COL_W
        );
        assert!(col.unqualified_attr("customWidth").is_none());

        let header = r#"<x:worksheet xmlns:x="urn:s" xmlns:e="urn:other"><e:sheetFormatPr defaultColWidth="40"/><x:sheetFormatPr e:defaultColWidth="32" defaultColWidth="11.75"/><x:cols><x:col min="2" max="4" style="3" e:width="54"/><x:col min="5" max="5" width="19.5" customWidth="1"/><x:col min="6" max="6" width="0" hidden="1"/><x:col min="7" max="7" style="2"/></x:cols>"#;
        let updates = BTreeMap::from([
            (0, Some(1)),
            (2, Some(1)),
            (4, Some(1)),
            (5, Some(1)),
            (6, None),
            (7, Some(1)),
        ]);
        let xml = styled_columns_root(header, "x:worksheet", &updates).unwrap() + "</x:worksheet>";
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let cols: BTreeMap<_, _> = doc
            .descendants()
            .filter(|n| n.has_tag_name(("urn:s", "col")))
            .map(|n| (n.unqualified_attr("min").unwrap(), n))
            .collect();
        assert_eq!(cols.len(), 7);
        for id in ["1", "3", "8"] {
            assert_eq!(cols[id].unqualified_attr("width"), Some("11.75"));
            assert!(cols[id].unqualified_attr("customWidth").is_none());
        }
        for id in ["2", "3", "4"] {
            assert_eq!(cols[id].attribute(("urn:other", "width")), Some("54"));
        }
        for id in ["2", "4"] {
            assert_eq!(cols[id].unqualified_attr("width"), None);
            assert_eq!(cols[id].unqualified_attr("style"), Some("3"));
        }
        assert_eq!(cols["5"].unqualified_attr("width"), Some("19.5"));
        assert_eq!(cols["5"].unqualified_attr("customWidth"), Some("1"));
        assert_eq!(cols["6"].unqualified_attr("width"), Some("0"));
        assert_eq!(cols["6"].unqualified_attr("hidden"), Some("1"));
        assert!(!cols.contains_key("7"));
    }

    #[test]
    fn simultaneous_style_and_default_width_survive_native_save_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("styled-width.xlsx");
        let mut wb = crate::Workbook::new_blank();
        wb.sheets[0].cols.set(4, 165.0);
        wb.sheets[0].layout_dirty = true;
        wb.sheets[0].set(
            1,
            4,
            crate::Cell {
                formula: None,
                value: crate::Value::Number(0.32),
            },
        );
        crate::xlsx::save(&path, &wb).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let mut wb = crate::xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].cols.size(4), 165.0);
        let mut bold = wb.styles.get(0).clone();
        bold.bold = true;
        let sid = wb.styles.intern(bold);
        wb.sheets[0].cols.set(4, crate::layout::DEFAULT_COL_W);
        wb.sheets[0].layout_dirty = true;
        wb.sheets[0].col_styles.insert(4, sid);
        wb.sheets[0].col_styles_dirty = true;
        for pass in 0..4 {
            if pass == 1 || pass == 2 {
                wb.sheets[0].cols.set(
                    4,
                    if pass == 1 {
                        165.0
                    } else {
                        crate::layout::DEFAULT_COL_W
                    },
                );
                wb.sheets[0].layout_dirty = true;
            }
            let expected = if pass == 1 {
                165.0
            } else {
                crate::layout::DEFAULT_COL_W
            };
            let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
            receipt.adopt_document(&mut wb, &path, true);
            let raw = String::from_utf8(crate::xlsx::read_part(&path, &part).unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&raw).unwrap();
            let col = doc
                .descendants()
                .find(|n| n.has_tag_name((NS, "col")) && n.unqualified_attr("min") == Some("5"))
                .unwrap();
            assert!(
                col.unqualified_attr("style")
                    .unwrap()
                    .parse::<u16>()
                    .unwrap()
                    > 0
            );
            let width = col
                .unqualified_attr("width")
                .unwrap()
                .parse::<f32>()
                .unwrap();
            assert_eq!(crate::layout::col_width_to_px(width), expected);
            assert_eq!(col.unqualified_attr("customWidth") == Some("1"), pass == 1);
            assert_ne!(col.unqualified_attr("hidden"), Some("1"));
            let (back, diag) = crate::xlsx::load_diag(&path).unwrap();
            assert!(diag.is_complete(), "{:?}", diag.problems);
            assert_eq!(back.sheets[0].cols.size(4), expected);
            assert!(back.styles.get(back.sheets[0].col_styles[&4]).bold);
            wb = back;
            wb.sheets[0].set(
                2,
                4,
                crate::Cell {
                    formula: None,
                    value: crate::Value::Number(f64::from(pass)),
                },
            );
        }
    }

    #[test]
    fn styled_column_overlaps_keep_native_width_and_last_style_removal_has_no_empty_group() {
        let header = r#"<worksheet xmlns:e="urn:vendor"><sheetFormatPr defaultColWidth="12" e:defaultColWidth="42"/><cols><col min="1" max="16384" width="20" customWidth="1"/><col min="6" max="6" width="16" e:width="34" e:min="2"/><col min="5" max="6" style="1"/></cols>"#;
        let styled = styled_columns(header, &BTreeMap::from([(4, Some(2)), (5, Some(2))])).unwrap()
            + "</worksheet>";
        let doc = roxmltree::Document::parse(&styled).unwrap();
        let cols: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("col"))
            .collect();
        for (key, width) in [("5", "20"), ("6", "16")] {
            let last = cols
                .iter()
                .rev()
                .find(|c| c.unqualified_attr("min") == Some(key))
                .unwrap();
            assert_eq!(last.unqualified_attr("max"), Some(key));
            assert_eq!(last.unqualified_attr("width"), Some(width));
            assert_eq!(last.unqualified_attr("style"), Some("2"));
        }
        let layout = crate::merges::parse_layout_with_dxfs(
            r#"<worksheet xmlns:e="urn:vendor"><sheetFormatPr defaultColWidth="12" e:defaultColWidth="42"/><cols><col min="6" max="6" width="16" e:width="34" e:min="2"/></cols><sheetData/></worksheet>"#,
            &[],
        );
        assert_eq!(
            layout.col_default,
            Some(crate::layout::col_width_to_px(12.0))
        );
        assert_eq!(
            layout.col_widths,
            vec![(5, crate::layout::col_width_to_px(16.0))]
        );

        let only = r#"<worksheet><cols><col min="1" max="1" style="2"/></cols>"#;
        assert_eq!(
            styled_columns(only, &BTreeMap::from([(0, None)])).unwrap(),
            "<worksheet>"
        );
        let replaced =
            styled_columns(only, &BTreeMap::from([(0, None), (1, Some(3))])).unwrap() + "</worksheet>";
        let doc = roxmltree::Document::parse(&replaced).unwrap();
        assert_eq!(
            doc.descendants().filter(|n| n.has_tag_name("cols")).count(),
            1
        );
        let cols: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("col"))
            .collect();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].unqualified_attr("min"), Some("2"));
        assert_eq!(cols[0].unqualified_attr("style"), Some("3"));
    }

    #[test]
    fn wide_outline_layout_diff_only_emits_changed_columns() {
        let mut sheet = Sheet::new("Outline");
        sheet.col_levels.extend((0..crate::sync::MAX_COLS).map(|c| (c, 1)));
        let old = Baseline::capture(&sheet);
        sheet.rows.set(1, 42.0);
        let changes = Changes::diff_from_sheet(&sheet, &old);
        assert_eq!(changes.rows.len(), 1);
        assert!(changes.cols.is_empty());
        sheet.col_levels.remove(&1024);
        sheet.col_levels.insert(1025, 2);
        let changes = Changes::diff_from_sheet(&sheet, &old);
        assert_eq!(changes.cols.len(), 2);
        assert_eq!(changes.cols[&1024].level, Some(0));
        assert_eq!(changes.cols[&1025].level, Some(2));
    }

    #[test]
    fn unhiding_zero_width_column_restores_default_without_losing_styles() {
        let header = r#"<worksheet><sheetFormatPr defaultColWidth="12"/><cols><col min="5" max="5" hidden="1" width="0" customWidth="1"/><col min="9" max="9" hidden="1" width="0.0" style="3"/></cols>"#;
        let unhide = Change {
            hidden: Some(false),
            ..Default::default()
        };
        let edits = [(4, unhide.clone()), (8, unhide)].into_iter().collect();
        let xml = apply_header(header, &edits).unwrap() + "</worksheet>";
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let cols: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("col"))
            .collect();
        assert_eq!(cols.len(), 1);
        let col = cols[0];
        assert_eq!(col.attribute("min"), Some("9"));
        assert_eq!(col.attribute("width"), Some("12"));
        assert_eq!(col.attribute("style"), Some("3"));
        assert!(col.attribute("hidden").is_none());
    }

    #[test]
    fn removed_outline_levels_are_cleared_even_after_a_structural_move() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grouped.xlsx");
        let mut wb = crate::Workbook::new_blank();
        wb.sheets[0].row_levels.extend([(1, 1), (4, 2)]);
        wb.sheets[0].col_levels.extend([(1, 1), (4, 2)]);
        wb.sheets[0].layout_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        wb.sheets[0].row_levels.remove(&1);
        wb.sheets[0].col_levels.remove(&1);
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::DeleteRows { at: 2, n: 1 },
        );
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::DeleteCols { at: 2, n: 1 },
        );
        wb.sheets[0].layout_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let wb = crate::xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].row_levels, crate::model::CellMetadata::from([(3, 2)]));
        assert_eq!(wb.sheets[0].col_levels, crate::model::CellMetadata::from([(3, 2)]));
    }

    #[test]
    fn irregular_dimension_order_updates_all_overlaps_without_duplicate_rows() {
        let xml = r#"<worksheet xmlns="urn:w"><cols><col min="2" max="3" x="1"/><col min="1" max="3" y="2"/></cols><sheetData><row r="4"><c r="A4"/></row><row r="1"><c r="A1"/></row></sheetData></worksheet>"#;
        let mut changes = Changes::outline(&[(0, 2), (1, 1), (3, 1)], &[(1, 3), (4, 2)]);
        changes.rows.entry(3).or_default().hidden = Some(true);
        let generated = apply(xml, &changes).unwrap();
        let doc = roxmltree::Document::parse(&generated).unwrap();
        let nodes = |tag| {
            doc.descendants()
                .filter(move |n| n.has_tag_name(("urn:w", tag)))
        };
        assert_eq!(nodes("row").count(), 3);
        assert_eq!(
            nodes("row")
                .find(|n| n.attribute("r") == Some("1"))
                .unwrap()
                .attribute("outlineLevel"),
            Some("2")
        );
        assert_eq!(
            nodes("row")
                .find(|n| n.attribute("r") == Some("4"))
                .unwrap()
                .attribute("hidden"),
            Some("1")
        );
        assert_eq!(
            nodes("col")
                .filter(
                    |n| n.attribute("min") == Some("2") && n.attribute("outlineLevel") == Some("3")
                )
                .count(),
            2
        );
        assert!(
            nodes("col").any(
                |n| n.attribute("min") == Some("5") && n.attribute("outlineLevel") == Some("2")
            )
        );
        assert!(generated.contains("<c r=\"A4\"/>") && generated.contains("<c r=\"A1\"/>"));
    }

    #[test]
    fn can_save_and_reopen_dimension_edits_on_out_of_order_third_party_sheets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unordered.xlsx");
        crate::xlsx::save(&path,&crate::Workbook::new_blank()).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let xml = format!(r#"<worksheet xmlns="{NS}"><cols><col min="2" max="3"/><col min="1" max="3"/></cols><sheetData><row r="4"><c r="A4"><v>4</v></c></row><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#);
        crate::fixups::write_parts(&path,&[(part,xml.into_bytes())]).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        wb.sheets[0].rows.set(0,48.0);
        wb.sheets[0].cols.set(1,101.0);
        wb.sheets[0].layout_dirty=true;
        crate::xlsx::save_atomic(&path,&wb).unwrap();
        let back=crate::xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].rows.size(0),48.);
        assert_eq!(back.sheets[0].cols.size(1),101.);
        assert_eq!(back.sheets[0].value(3,0),crate::Value::Number(4.));
        assert_eq!(back.sheets[0].value(0,0),crate::Value::Number(1.));
    }

    #[test]
    fn local_prefixes_empty_groups_and_prefixed_rows_retain_scope() {
        for group in [
            r#"<s:cols xmlns:s="urn:w" xmlns:e="urn:ext" e:keep="1"/>"#,
            r#"<s:cols xmlns:s="urn:w" xmlns:e="urn:ext" e:keep="1"></s:cols>"#,
            "",
        ] {
            let xml = format!(
                r#"<worksheet xmlns="urn:w"><sheetFormatPr defaultRowHeight="12"></sheetFormatPr>{group}<w:sheetData xmlns:w="urn:w"/><extLst><ext><row r="3" ht="777"/></ext></extLst></worksheet>"#
            );
            let mut edits = Changes::columns(&[(1, 100.0, false)]);
            edits.rows.insert(
                2,
                Change {
                    size: Some(Some(48.0)),
                    ..Default::default()
                },
            );
            let updated = apply(&xml, &edits).unwrap();
            let doc = roxmltree::Document::parse(&updated).unwrap();
            let children: Vec<_> = doc
                .root_element()
                .children()
                .filter(|n| n.is_element())
                .collect();
            assert_eq!(
                children
                    .iter()
                    .map(|n| n.tag_name().name())
                    .collect::<Vec<_>>(),
                ["sheetFormatPr", "cols", "sheetData", "extLst"]
            );
            if !group.is_empty() {
                assert_eq!(children[1].attribute(("urn:ext", "keep")), Some("1"));
            }
            let col = children[1].first_element_child().unwrap();
            assert!(col.has_tag_name(("urn:w", "col")));
            assert_eq!(col.attribute("min"), Some("2"));
            let row = children[2].first_element_child().unwrap();
            assert!(row.has_tag_name(("urn:w", "row")));
            assert_eq!(row.attribute("ht"), Some("36.00"));
            assert!(updated.contains(r#"<ext><row r="3" ht="777"/></ext>"#));
        }
    }

    #[test]
    fn utf16_layout_retains_its_declaration_and_byte_order() {
        let xml = r#"<?xml version="1.0" encoding="UTF-16"?><worksheet><sheetData><row r='1'><c r='A1'/></row></sheetData></worksheet>"#;
        let edits = Changes::rows(&[(0, Some(40.0), false)]);
        for little in [true, false] {
            let mut raw = if little {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            for c in xml.encode_utf16() {
                raw.extend_from_slice(&if little {
                    c.to_le_bytes()
                } else {
                    c.to_be_bytes()
                });
            }
            let data = apply_bytes(&raw, &edits).unwrap().unwrap();
            assert_eq!(data[..2], raw[..2]);
            let encoding = if little {
                encoding_rs::UTF_16LE
            } else {
                encoding_rs::UTF_16BE
            };
            let (s, _, invalid) = encoding.decode(&data);
            assert!(!invalid);
            assert!(s.contains(r#"encoding="UTF-16""#) && s.contains(r#"ht="30.00""#));
        }
    }

    #[test]
    fn layout_only_saves_preserve_unknown_columns_and_reset_a_split_wide_span() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("layout.xlsx");
        crate::xlsx::save(&file, &crate::Workbook::new_blank()).unwrap();
        let part = crate::patch::sheet_targets(&file).unwrap()["Sheet1"].clone();
        let xml = format!(
            r#"<worksheet xmlns="{NS}"><sheetFormatPr defaultRowHeight="13.5"></sheetFormatPr>
<cols xmlns:e="urn:test"><col min='1' max='1' width='16' customWidth='1' e:keep='a"b'/>
<col
 min="2" max="2" style="0" bestFit="1"/><col min="3" max="16384" width="14" e:wide="yes"/></cols>
<sheetData><row
 r='1' ht='36' customHeight='1' xmlns:q='urn:row' q:keep='yes'><c r='A1'><v>42</v></c></row></sheetData></worksheet>"#
        );
        crate::fixups::write_parts(&file, &[(part.clone(), xml.into_bytes())]).unwrap();
        let (mut wb, diag) = crate::xlsx::load_diag(&file).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        let default = wb.sheets[0].cols.default_size();
        for pass in 0..3 {
            let sh = &mut wb.sheets[0];
            match pass {
                0 => {
                    sh.rows.set(0, sh.rows.default_size());
                }
                1 => {
                    sh.cols.set(5, 165.0);
                }
                _ => {
                    sh.cols.set(5, default);
                }
            }
            sh.layout_dirty = true;
            let receipt = crate::xlsx::save_atomic_with_receipt(&file, &wb).unwrap();
            receipt.adopt_document(&mut wb, &file, true);
            let raw = String::from_utf8(crate::xlsx::read_part(&file, &part).unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&raw).unwrap();
            let cols: Vec<_> = doc
                .descendants()
                .filter(|n| n.has_tag_name((NS, "col")))
                .collect();
            assert_eq!(cols[0].attribute(("urn:test", "keep")), Some("a\"b"));
            assert_eq!(cols[1].attribute("bestFit"), Some("1"));
            assert_eq!(cols[1].attribute("style"), Some("0"));
            let row = doc
                .descendants()
                .find(|n| n.has_tag_name((NS, "row")))
                .unwrap();
            assert_eq!(row.attribute(("urn:row", "keep")), Some("yes"));
            assert_eq!(
                (row.attribute("ht"), row.attribute("customHeight")),
                (None, None)
            );
            for col in &cols[2..] {
                assert_eq!(col.attribute(("urn:test", "wide")), Some("yes"));
            }
            let sixth = cols
                .iter()
                .find(|n| {
                    n.attribute("min").unwrap().parse::<u32>().unwrap() <= 6
                        && n.attribute("max").unwrap().parse::<u32>().unwrap() >= 6
                })
                .unwrap();
            assert_eq!(
                sixth.attribute("width").unwrap().parse::<f32>().unwrap(),
                if pass == 1 { 20.0 } else { 14.0 }
            );
            let (back, diag) = crate::xlsx::load_diag(&file).unwrap();
            assert!(diag.is_complete());
            assert_eq!(back.sheets[0].value(0, 0), crate::Value::Number(42.0));
            assert_eq!(
                back.sheets[0].cols.size(5),
                if pass == 1 { 165.0 } else { default }
            );
        }
    }

    #[test]
    fn diff_from_sheet_matches_reference_and_short_circuits_million_row_hidden() {
        let mut sh = crate::Sheet::new("LayoutDiff");
        sh.rows.set(1, 30.0);
        sh.rows.set(5, 40.0);
        sh.cols.set(2, 120.0);
        sh.hidden_rows = vec![(10, 50)].into();
        sh.hidden_rows_user = vec![(40, 80)].into();
        sh.row_levels.insert(2, 1);

        let base = Baseline::capture(&sh);
        let default_row = sh.rows.default_size();
        sh.rows.set(1, 35.0);
        sh.rows.set(5, default_row);
        sh.rows.set(9, 25.0);
        sh.hidden_rows = vec![(20, 60)].into();
        sh.hidden_rows_user = vec![(70, 90)].into();
        sh.row_levels.remove(&2);
        sh.row_levels.insert(3, 2);

        let fast = Changes::diff_from_sheet(&sh, &base);
        let reference = Changes::diff_from_sheet_reference(&sh, &base);
        assert_eq!(fast.rows.len(), reference.rows.len());
        for (r, ch) in &reference.rows {
            let got = fast.rows.get(r).expect("missing diff row");
            assert_eq!(got.size, ch.size, "row {r} size mismatch");
            assert_eq!(got.hidden, ch.hidden, "row {r} hidden mismatch");
            assert_eq!(got.level, ch.level, "row {r} level mismatch");
        }

        // Million-row hidden interval: unchanged hidden rows must short-circuit in O(1),
        // and toggling a single row inside the 1M range must emit only that single row.
        let mut big = crate::Sheet::new("MillionLayout");
        big.hidden_rows = vec![(10, 999_999)].into();
        let big_base = Baseline::capture(&big);
        big.rows.set(2, 42.0);
        let t0 = std::time::Instant::now();
        let ch1 = Changes::diff_from_sheet(&big, &big_base);
        assert!(t0.elapsed() < std::time::Duration::from_millis(50));
        assert_eq!(ch1.rows.len(), 1);
        assert_eq!(ch1.rows.get(&2).and_then(|c| c.size), Some(Some(42.0)));

        big.hidden_rows = vec![(10, 499_999), (500_001, 999_999)].into();
        let t1 = std::time::Instant::now();
        let ch2 = Changes::diff_from_sheet(&big, &big_base);
        assert!(t1.elapsed() < std::time::Duration::from_millis(50));
        assert_eq!(ch2.rows.len(), 2);
        assert_eq!(ch2.rows.get(&500_000).and_then(|c| c.hidden), Some(false));

        // Adjacent opposite-polarity hidden intervals: old = [10,20], new = [21,30]
        // must unhide 10..=20 and hide 21..=30 (both filter-hidden and user-hidden single-source paths).
        for use_manual in [false, true] {
            let mut adj = crate::Sheet::new("AdjacentHidden");
            if use_manual {
                adj.hidden_rows_user = vec![(10, 20)].into();
            } else {
                adj.hidden_rows = vec![(10, 20)].into();
            }
            let adj_base = Baseline::capture(&adj);
            if use_manual {
                adj.hidden_rows_user = vec![(21, 30)].into();
            } else {
                adj.hidden_rows = vec![(21, 30)].into();
            }
            let fast_adj = Changes::diff_from_sheet(&adj, &adj_base);
            let ref_adj = Changes::diff_from_sheet_reference(&adj, &adj_base);
            assert_eq!(fast_adj.rows.len(), ref_adj.rows.len());
            assert_eq!(fast_adj.rows.len(), 21);
            for r in 10..=20u32 {
                assert_eq!(fast_adj.rows.get(&r).and_then(|c| c.hidden), Some(false));
                assert_eq!(ref_adj.rows.get(&r).and_then(|c| c.hidden), Some(false));
            }
            for r in 21..=30u32 {
                assert_eq!(fast_adj.rows.get(&r).and_then(|c| c.hidden), Some(true));
                assert_eq!(ref_adj.rows.get(&r).and_then(|c| c.hidden), Some(true));
            }
        }
    }
}
