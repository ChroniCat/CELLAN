//! Join classic data bars and their Office 2010 rules by GUID.
use super::{X14_NS, append_to_range, try_upsert_root_ext, visit_x14_extension, worksheet_grid};
use anyhow::{Context, Result};
use quick_xml::{events::Event, name::ResolveResult};
use std::collections::{BTreeMap, HashMap};

const URI: &str = "{78C0D931-6437-407d-A8EE-F0AAD7539E65}";
const LINK: &str = "{B025F937-C7B1-47D3-B67F-A62EFF666E3E}";
const XM: &str = "http://schemas.microsoft.com/office/excel/2006/main";

pub(crate) fn read_colors(
    xml: &str,
    theme: &[[u8; 3]],
    indexed: &[[u8; 3]; 64],
) -> HashMap<String, Option<[u8; 3]>> {
    let mut colors = HashMap::new();
    if !xml.contains("negativeFillColor") && !xml.contains("negativeBarColorSameAsPositive") {
        return colors;
    }
    let _ = visit_x14_extension(xml, URI, "conditionalFormattings", |mut reader| {
        let mut depth = 0usize;
        let mut id = None;
        let mut same = false;
        loop {
            let (ns, event) = reader.read_resolved_event()?;
            let x14 = matches!(ns, ResolveResult::Bound(n) if n.0 == X14_NS);
            let paired = matches!(event, Event::Start(_));
            match event {
                Event::Start(e) | Event::Empty(e) => {
                    if x14 {
                        match (depth, e.local_name().as_ref()) {
                            (1, "cfRule") => {
                                id = e
                                    .try_get_attribute("id")?
                                    .map(|a| a.value.to_ascii_uppercase());
                                same = false;
                            }
                            (2, "dataBar") => {
                                same = e
                                    .try_get_attribute("negativeBarColorSameAsPositive")?
                                    .is_some_and(|a| matches!(a.value.as_ref(), "1" | "true"));
                                if same && let Some(key) = &id {
                                    colors.insert(key.clone(), None);
                                }
                            }
                            (3, "negativeFillColor") if !same => {
                                if let Some(key) = &id
                                    && let Some(color) =
                                        crate::style_theme::resolve_color_attrs(&e, theme, indexed)
                                {
                                    colors.insert(key.clone(), Some(color));
                                }
                            }
                            _ => (),
                        }
                    }
                    depth += usize::from(paired);
                }
                Event::End(_) if depth == 0 => break,
                Event::End(_) => depth -= 1,
                Event::Eof => break,
                _ => (),
            }
        }
        Ok(())
    });
    colors
}

/// The fragment is serialized before a worksheet and its existing GUIDs are
/// available. Carry the negative color until the worksheet insertion step.
pub(super) fn color_tag(color: Option<[u8; 3]>) -> String {
    let value = color.map_or_else(
        || "same".into(),
        |[r, g, b]| format!("FF{r:02X}{g:02X}{b:02X}"),
    );
    format!(r#" xmlns:cln="urn:cellan:bar" cln:negative="{value}""#)
}

pub(super) struct Bar {
    pub id: String,
    pub positive: String,
    pub range: String,
    negative: String,
    show: bool,
    thresholds: Vec<String>,
    pub previous_thresholds: Vec<String>,
    pub previous_positive: Option<String>,
}

impl Bar {
    pub fn link(&self, pfx: &str) -> String {
        format!(
            r#"<{pfx}extLst><{pfx}ext uri="{LINK}"><x14:id xmlns:x14="{X14_NS}">{}</x14:id></{pfx}ext></{pfx}extLst>"#,
            self.id
        )
    }

    fn negative_color(&self) -> String {
        if self.negative == "same" {
            return String::new();
        }
        format!(
            r#"<x14:negativeFillColor xmlns:x14="{X14_NS}" rgb="{}"/>"#,
            self.negative
        )
    }

    fn block(&self) -> String {
        let same = u8::from(self.negative == "same");
        let show = u8::from(self.show);
        format!(
            r#"<x14:conditionalFormatting xmlns:x14="{X14_NS}" xmlns:xm="{XM}"><x14:cfRule type="dataBar" id="{}"><x14:dataBar minLength="0" maxLength="100" showValue="{show}" negativeBarColorSameAsPositive="{same}">{}{}<x14:axisColor rgb="FF000000"/></x14:dataBar></x14:cfRule><xm:sqref>{}</xm:sqref></x14:conditionalFormatting>"#,
            crate::xml_text::attr(&self.id),
            self.thresholds.concat(),
            self.negative_color(),
            crate::xml_text::text(&self.range)
        )
    }
}

/// Classic thresholds appear as attributes. x14 uses a formula child and
/// allows extra types (autoMin and autoMax) which should survive unrelated edits.
pub(super) fn threshold(ty: &str, value: Option<&str>) -> String {
    let ty = crate::xml_text::attr(ty);
    if let Some(value) = value {
        format!(
            r#"<x14:cfvo xmlns:x14="{X14_NS}" xmlns:xm="{XM}" type="{ty}"><xm:f>{}</xm:f></x14:cfvo>"#,
            crate::xml_text::text(value)
        )
    } else {
        format!(r#"<x14:cfvo xmlns:x14="{X14_NS}" type="{ty}"/>"#)
    }
}

pub(super) fn collect(fragment: &str) -> Result<(std::borrow::Cow<'_, str>, BTreeMap<usize, Bar>)> {
    let mut bars = BTreeMap::new();
    if !fragment.contains("urn:cellan:bar") {
        return Ok((fragment.into(), bars));
    }
    let wrapped = format!("<root>{fragment}</root>");
    let doc = roxmltree::Document::parse(&wrapped)?;
    let mut out = String::with_capacity(fragment.len());
    let mut copied = 0;
    for (ordinal, rule) in doc
        .descendants()
        .filter(|n| n.has_tag_name("cfRule"))
        .enumerate()
    {
        let Some(bar) = rule.children().find(|n| n.has_tag_name("dataBar")) else {
            continue;
        };
        let Some(negative) = bar.attribute(("urn:cellan:bar", "negative")) else {
            continue;
        };
        if negative != "same"
            && (negative.len() != 8 || !negative.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        let mut thresholds = Vec::new();
        let mut positive = String::new();
        for el in bar.children() {
            if el.has_tag_name("cfvo") {
                thresholds.push(threshold(
                    el.attribute("type").unwrap_or("num"),
                    el.attribute("val"),
                ));
            } else if el.has_tag_name("color") {
                positive = el.attribute("rgb").unwrap_or("").to_ascii_uppercase();
            }
        }
        let start = bar.range().start - "<root>".len();
        let marker = format!(r#" xmlns:cln="urn:cellan:bar" cln:negative="{negative}""#);
        if let Some(at) = fragment[start..].find(&marker) {
            out.push_str(&fragment[copied..start + at]);
            copied = start + at + marker.len();
        }
        bars.insert(
            ordinal,
            Bar {
                id: String::new(),
                range: rule
                    .parent()
                    .and_then(|n| n.attribute("sqref"))
                    .unwrap_or("")
                    .into(),
                negative: negative.into(),
                positive,
                thresholds,
                previous_thresholds: Vec::new(),
                previous_positive: None,
                show: bar.attribute("showValue") != Some("0"),
            },
        );
    }
    out.push_str(&fragment[copied..]);
    Ok((out.into(), bars))
}

pub(super) fn merge(xml: &str, bars: BTreeMap<usize, Bar>) -> Result<String> {
    let mut by_id: HashMap<_, _> = bars
        .values()
        .map(|bar| (bar.id.to_ascii_uppercase(), bar))
        .collect();
    let mut edits = Vec::new();
    let mut container = None;
    if xml.contains("conditionalFormattings") {
        // Only metadata is needed, never build a DOM for the rows.
        let grid = worksheet_grid(xml)?.map_or(0..0, |v| v.0);
        let compact = [&xml[..grid.start], &xml[grid.end..]].concat();
        let doc = roxmltree::Document::parse(&compact)?;
        let original = |r: std::ops::Range<usize>| (r.start + grid.len())..(r.end + grid.len());
        for group in doc
            .root_element()
            .children()
            .filter(|n| n.tag_name().name() == "extLst")
            .flat_map(|n| n.children())
            .filter(|n| {
                n.attribute("uri")
                    .is_some_and(|s| s.eq_ignore_ascii_case(URI))
            })
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name((X14_NS, "conditionalFormattings")))
        {
            container = Some(original(group.range()));
            for rule in group
                .children()
                .filter(|n| n.has_tag_name((X14_NS, "conditionalFormatting")))
                .flat_map(|n| n.children())
                .filter(|n| n.has_tag_name((X14_NS, "cfRule")))
            {
                let Some(bar) = rule
                    .children()
                    .find(|n| n.has_tag_name((X14_NS, "dataBar")))
                else {
                    continue;
                };
                let key = rule.attribute("id").unwrap_or("").to_ascii_uppercase();
                let Some(spec) = by_id.remove(&key) else {
                    continue;
                };
                for (idx, threshold) in bar
                    .children()
                    .filter(|n| n.has_tag_name((X14_NS, "cfvo")))
                    .enumerate()
                {
                    if let Some(new) = spec.thresholds.get(idx)
                        && spec
                            .previous_thresholds
                            .get(idx)
                            .is_some_and(|old| old != new)
                    {
                        edits.push((original(threshold.range()), new.clone()));
                    }
                }
                if let Some(fill) = bar
                    .children()
                    .find(|n| n.has_tag_name((X14_NS, "fillColor")))
                    && spec
                        .previous_positive
                        .as_ref()
                        .is_some_and(|old| old != &spec.positive)
                {
                    let color = crate::xml_text::attr(&spec.positive);
                    edits.push((
                        original(fill.range()),
                        format!(r#"<x14:fillColor xmlns:x14="{X14_NS}" rgb="{color}"/>"#),
                    ));
                }
                let mut attrs = String::new();
                for (name, value) in [
                    ("negativeBarColorSameAsPositive", spec.negative == "same"),
                    ("showValue", spec.show),
                ] {
                    if let Some(attr) = bar.attribute_node(name) {
                        edits.push((original(attr.range_value()), u8::from(value).to_string()));
                    } else {
                        attrs.push_str(&format!(r#" {name}="{}""#, u8::from(value)));
                    }
                }
                let span = original(bar.range());
                let head = super::open_tag_end(xml, span.start).context("数据条没有开始标签")?;
                let position = if xml[..head].ends_with('/') {
                    head - 1
                } else {
                    head
                };
                edits.push((position..position, attrs));
                let next = spec.negative_color();
                if let Some(neg) = bar
                    .children()
                    .find(|n| n.has_tag_name((X14_NS, "negativeFillColor")))
                {
                    edits.push((original(neg.range()), next));
                } else if !next.is_empty() {
                    let at = bar
                        .children()
                        .find(|n| {
                            n.has_tag_name((X14_NS, "negativeBorderColor"))
                                || n.has_tag_name((X14_NS, "axisColor"))
                                || n.has_tag_name((X14_NS, "extLst"))
                        })
                        .map(|n| original(n.range()).start)
                        .or_else(|| xml[span.clone()].rfind("</").map(|i| i + span.start))
                        .context("数据条缺少阈值")?;
                    edits.push((at..at, next));
                }
            }
        }
    }
    let mut added = String::new();
    for spec in bars.values() {
        if by_id.contains_key(&spec.id.to_ascii_uppercase()) {
            added.push_str(&spec.block());
        }
    }
    let mut out = xml.to_owned();
    if !added.is_empty() {
        if let Some(range) = container {
            out = append_to_range(&out, range, &added)?;
        } else {
            let payload = format!(
                r#"<ext uri="{URI}" xmlns:x14="{X14_NS}"><x14:conditionalFormattings>{added}</x14:conditionalFormattings></ext>"#
            );
            out = try_upsert_root_ext(&out, |_| false, "conditionalFormattings", Some(&payload))?;
        }
    }
    edits.sort_by_key(|(range, _)| range.start);
    for (range, repl) in edits.into_iter().rev() {
        out.replace_range(range, &repl);
    }
    Ok(out)
}
