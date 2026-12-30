//! Map GETPIVOTDATA fields to the cached axes, then read the current worksheet result.
use super::{ExternalCache, ExternalPivot};
use roxmltree::{Document, Node};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CacheField {
    name: String,
    caption: String,
    hierarchy: String,
    members: Vec<Member>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Member {
    value: String,
    caption: Option<String>,
    date: bool,
}

fn child<'a, 'b>(node: Node<'a, 'b>, tag: &str) -> Option<Node<'a, 'b>> {
    node.children().find(|c| c.has_tag_name(tag))
}

pub(super) fn fields(bytes: &[u8]) -> Option<Vec<CacheField>> {
    let doc = Document::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let root = doc.root_element();
    let hierarchies: Vec<_> = child(root, "cacheHierarchies")
        .into_iter()
        .flat_map(|n| n.children())
        .filter(|n| n.has_tag_name("cacheHierarchy"))
        .map(|n| n.attribute("uniqueName").unwrap_or(""))
        .collect();
    Some(
        child(root, "cacheFields")?
            .children()
            .filter(|n| n.has_tag_name("cacheField"))
            .map(|f| {
                let name = f.attribute("name").unwrap_or("");
                let hierarchy = f
                    .attribute("hierarchy")
                    .unwrap_or("0")
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| hierarchies.get(i))
                    .copied()
                    .unwrap_or("");
                let members = child(f, "sharedItems")
                    .into_iter()
                    .flat_map(|n| n.children())
                    .filter(|n| n.is_element())
                    .map(|n| {
                        let raw = n.attribute("v").unwrap_or("");
                        let value = if n.has_tag_name("b") {
                            if matches!(raw, "1" | "true") {
                                "TRUE"
                            } else {
                                "FALSE"
                            }
                        } else {
                            raw
                        };
                        Member {
                            value: value.to_owned(),
                            caption: n.attribute("c").map(str::to_owned),
                            date: n.has_tag_name("d"),
                        }
                    })
                    .collect();
                CacheField {
                    name: name.to_owned(),
                    caption: f.attribute("caption").unwrap_or(name).to_owned(),
                    hierarchy: hierarchy.to_owned(),
                    members,
                }
            })
            .collect(),
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::pivot_parse) struct Layout {
    start: (u32, u32),
    measures: Vec<(String, usize)>,
    rows: Axis,
    columns: Axis,
    pages: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Axis {
    fields: Vec<usize>,
    lines: Vec<Line>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Line {
    keys: Vec<(usize, usize)>,
    measure: Option<usize>,
    heading: bool,
    valid: bool,
}

impl Axis {
    fn parse(
        root: Node<'_, '_>,
        fields_tag: &str,
        items_tag: &str,
        indexes: &[Vec<Option<usize>>],
    ) -> Self {
        let axes: Vec<i32> = child(root, fields_tag)
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("field"))
            .filter_map(|n| n.attribute("x")?.parse().ok())
            .collect();
        let has_measures = axes.contains(&-2);
        let fields: Vec<_> = axes
            .iter()
            .filter_map(|&f| usize::try_from(f).ok())
            .collect();
        let mut positions = Vec::new();
        let mut lines = Vec::new();
        for item in child(root, items_tag)
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("i"))
        {
            let repeat = item.attribute("r").unwrap_or("0").parse().unwrap_or(0);
            positions.truncate(repeat);
            positions.extend(
                item.children()
                    .filter(|n| n.has_tag_name("x"))
                    .map(|n| n.attribute("v").unwrap_or("0").parse::<usize>().ok()),
            );
            let kind = item.attribute("t").unwrap_or("data");
            let mut keys = Vec::new();
            if kind != "grand" {
                for (&field, &index) in axes.iter().zip(&positions) {
                    if let Ok(f) = usize::try_from(field)
                        && let Some(i) = index
                        && let Some(&Some(shared)) = indexes.get(f).and_then(|v| v.get(i))
                    {
                        keys.push((f, shared));
                    }
                }
            }
            let heading = kind == "data" && keys.len() < fields.len();
            let measure =
                has_measures.then(|| item.attribute("i").unwrap_or("0").parse().unwrap_or(0));
            lines.push(Line {
                keys,
                measure,
                heading,
                valid: kind != "blank",
            });
        }
        if lines.is_empty() && axes.is_empty() {
            lines.push(Line {
                valid: true,
                ..Line::default()
            });
        }
        Self { fields, lines }
    }
}

pub(in crate::pivot_parse) fn layout(bytes: &[u8]) -> Option<Layout> {
    let doc = Document::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let root = doc.root_element();
    let location = child(root, "location")?;
    let start = (
        location.attribute("firstDataRow")?.parse().ok()?,
        location.attribute("firstDataCol")?.parse().ok()?,
    );
    let indexes: Vec<Vec<Option<usize>>> = child(root, "pivotFields")?
        .children()
        .filter(|n| n.has_tag_name("pivotField"))
        .map(|field| {
            child(field, "items")
                .into_iter()
                .flat_map(|n| n.children())
                .filter(|n| n.has_tag_name("item"))
                .map(|n| n.attribute("x").and_then(|v| v.parse().ok()))
                .collect()
        })
        .collect();
    let measures = child(root, "dataFields")?
        .children()
        .filter(|n| n.has_tag_name("dataField"))
        .filter_map(|n| {
            Some((
                n.attribute("name").unwrap_or("").to_owned(),
                n.attribute("fld")?.parse().ok()?,
            ))
        })
        .collect();
    let pages = child(root, "pageFields")
        .into_iter()
        .flat_map(|n| n.children())
        .filter(|n| n.has_tag_name("pageField"))
        .filter_map(|n| {
            let f = n.attribute("fld")?.parse::<usize>().ok()?;
            let i = n.attribute("item")?.parse::<usize>().ok()?;
            Some((f, *indexes.get(f)?.get(i)?.as_ref()?))
        })
        .collect();
    Some(Layout {
        start,
        measures,
        rows: Axis::parse(root, "rowFields", "rowItems", &indexes),
        columns: Axis::parse(root, "colFields", "colItems", &indexes),
        pages,
    })
}

impl ExternalCache {
    pub(super) fn tabular_control(
        &self,
        control: &super::ExternalControl,
        items: &[(usize, bool)],
    ) -> super::ExternalControl {
        let mut result = control.clone();
        if let Some(field) = self
            .dimensions
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(&control.field))
        {
            for &(index, selected) in items {
                if let Some(item) = field.members.get(index) {
                    let caption = item.caption.clone().unwrap_or_else(|| item.value.clone());
                    result.members.push((item.value.clone(), caption));
                    if selected {
                        result.selected.push(item.value.clone());
                    }
                }
            }
        }
        result
    }
}

impl ExternalPivot {
    fn matching_members(
        &self,
        field: usize,
        requested: &str,
        date: Option<(crate::model::DateSystem, f64)>,
    ) -> std::collections::HashSet<usize> {
        let f = &self.cache.dimensions[field];
        // Resolve slicer IDs once per query. Walking every slicer member for each display row
        // would make an ordinary single-member lookup quadratic on a large report.
        let mut known = std::collections::HashMap::new();
        let mdx = !f.hierarchy.is_empty() && requested.starts_with('[');
        if mdx {
            for control in self
                .controls
                .iter()
                .filter(|c| c.field.eq_ignore_ascii_case(&f.hierarchy))
            {
                for (id, label) in &control.members {
                    let matches = known.entry(label.to_ascii_lowercase()).or_insert(false);
                    *matches |= id.eq_ignore_ascii_case(requested);
                }
            }
        }
        f.members
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let caption = item.caption.as_deref().unwrap_or(&item.value);
                if item
                    .caption
                    .as_ref()
                    .is_some_and(|v| v.eq_ignore_ascii_case(requested))
                    || ((!item.date || f.hierarchy.is_empty()) && item.value.eq_ignore_ascii_case(requested))
                {
                    return Some(i);
                }
                if item.date
                    && f.hierarchy.is_empty()
                    && let Some((system, target)) = date
                    && let Some((value, _)) = crate::clipboard_xmlss::iso_to_serial(system, &item.value)
                    && (value - target).abs() * 86_400_000.0 < 0.5
                {
                    return Some(i);
                }
                if !mdx {
                    return None;
                }
                if !known.is_empty()
                    && let Some(matches) = known.get(&caption.to_ascii_lowercase())
                {
                    return matches.then_some(i);
                }
                let escaped = item.value.replace(']', "]]");
                format!("{}.&[{}]", f.hierarchy, escaped)
                    .eq_ignore_ascii_case(requested)
                    .then_some(i)
            })
            .collect()
    }

    pub(crate) fn cached_data_cell(
        &self,
        measure: &str,
        filters: &[(String, String)],
        dates: Option<(crate::model::DateSystem, &[crate::Value])>,
    ) -> Option<(u32, u32, bool)> {
        let layout = &self.lookup;
        let cache: &ExternalCache = &self.cache;
        let metric = layout.measures.iter().position(|(name, f)| {
            name.eq_ignore_ascii_case(measure)
                || cache.dimensions.get(*f).is_some_and(|field| {
                    field.name.eq_ignore_ascii_case(measure)
                        || field.caption.eq_ignore_ascii_case(measure)
                })
        })?;
        let mut requested = std::collections::HashMap::new();
        for (idx, (field, member)) in filters.iter().enumerate() {
            let date = dates.and_then(|(sys, items)| {
                let stamp = match items.get(idx)? {
                    crate::Value::Number(serial) => *serial,
                    crate::Value::Text(iso) => crate::clipboard_xmlss::iso_to_serial(sys, iso)?.0,
                    _ => return None,
                };
                Some((sys, stamp))
            });
            let f = layout
                .rows
                .fields
                .iter()
                .chain(&layout.columns.fields)
                .chain(layout.pages.iter().map(|(i, _)| i))
                .find(|&&i| {
                    cache.dimensions.get(i).is_some_and(|f| {
                        [&f.name, &f.caption, &f.hierarchy]
                            .iter()
                            .any(|s| !s.is_empty() && s.eq_ignore_ascii_case(field))
                    })
                })?;
            if requested
                .insert(*f, self.matching_members(*f, member, date))
                .is_some()
            {
                return None;
            }
        }
        for &(f, i) in &layout.pages {
            if let Some(m) = requested.remove(&f)
                && !m.contains(&i)
            {
                return None;
            }
        }
        let find = |axis: &Axis| -> Option<(usize, bool)> {
            let count = requested.keys().filter(|f| axis.fields.contains(f)).count();
            let mut matches = axis
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| {
                    line.valid
                        && line.keys.len() == count
                        && line.measure.is_none_or(|m| m == metric)
                        && line
                            .keys
                            .iter()
                            .all(|&(f, i)| requested.get(&f).is_some_and(|m| m.contains(&i)))
                })
                .map(|(i, line)| (i, line.heading));
            let hit = matches.next()?;
            matches.next().is_none().then_some(hit)
        };
        let (row, row_heading) = find(&layout.rows)?;
        let (col, col_heading) = find(&layout.columns)?;
        let row = self
            .rect
            .0
            .checked_add(layout.start.0)?
            .checked_add(u32::try_from(row).ok()?)?;
        let col = self
            .rect
            .1
            .checked_add(layout.start.1)?
            .checked_add(u32::try_from(col).ok()?)?;
        (row <= self.rect.2 && col <= self.rect.3).then_some((row, col, row_heading || col_heading))
    }
}
