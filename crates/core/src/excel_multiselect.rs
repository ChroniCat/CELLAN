//! Standard hidden reference names let desktop Excel locate CELLAN multi-select
//! ranges even after Excel strips ignorable XML attributes during Save As.
use crate::{Workbook, dv::DvKind};
use anyhow::{Context, Result};
use std::path::Path;

const PREFIX: &str = "_CELLAN_MultiSelect_";
type Rect = (u32, u32, u32, u32);
fn marker(name: &str) -> bool {
    name.get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
        && name
            .get(PREFIX.len()..)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}
fn hidden_marker(n: roxmltree::Node<'_, '_>) -> bool {
    n.is_element()
        && n.tag_name().name() == "definedName"
        && n.attribute("localSheetId").is_some()
        && n.attribute("name").is_some_and(marker)
        && matches!(n.attribute("hidden"), Some("1" | "true"))
}

pub(crate) fn markers(xml: &str) -> std::collections::HashSet<(String, usize)> {
    if !xml
        .as_bytes()
        .windows(PREFIX.len())
        .any(|s| s.eq_ignore_ascii_case(PREFIX.as_bytes()))
    {
        return Default::default();
    }
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Default::default();
    };
    doc.descendants()
        .filter(|n| hidden_marker(*n))
        .filter_map(|n| {
            Some((
                n.attribute("name")?.to_ascii_uppercase(),
                n.attribute("localSheetId")?.parse().ok()?,
            ))
        })
        .collect()
}

pub(crate) fn sync(path: &Path, book: &Workbook) -> Result<()> {
    if !book
        .sheets
        .iter()
        .any(|s| s.dv_dirty || s.dv.iter().any(|v| v.multi_select))
        && !book.names_dirty
    {
        return Ok(());
    }
    let part = "xl/workbook.xml";
    let data = crate::fixups::read_part_file(path, part).context("无法读取工作簿名称")?;
    let xml = crate::xlsx::patch_xml_text(&data, part)?;
    let parsed = roxmltree::Document::parse(&xml)?;
    let mut xml_out = xml.to_string();
    let occupied: std::collections::HashSet<_> = parsed
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "definedName" && !hidden_marker(*n))
        .filter_map(|n| {
            Some((
                n.attribute("name")?.to_ascii_uppercase(),
                n.attribute("localSheetId")?.parse::<usize>().ok()?,
            ))
        })
        .collect();
    let ns = parsed
        .root_element()
        .tag_name()
        .namespace()
        .map(|s| format!(" xmlns=\"{}\"", crate::model::xml_escape(s)))
        .unwrap_or_default();
    let offsets: Vec<_> = parsed
        .descendants()
        .filter(|n| hidden_marker(*n))
        .map(|n| n.range())
        .collect();
    for at in offsets.into_iter().rev() {
        xml_out.replace_range(at, "");
    }
    let mut records = String::new();
    for (si, sheet) in book.sheets.iter().enumerate() {
        let mut ordinal = 0;
        for rect in sheet
            .dv
            .iter()
            .filter(|v| v.kind == DvKind::List && v.multi_select)
            .flat_map(|v| &v.ranges)
        {
            ordinal += 1;
            while occupied.contains(&(format!("{PREFIX}{ordinal}").to_ascii_uppercase(), si)) {
                ordinal += 1;
            }
            let refstr = format!(
                "'{}'!${}${}:${}${}",
                sheet.name.replace("'", "''"),
                crate::model::col_label(rect.1),
                rect.0 + 1,
                crate::model::col_label(rect.3),
                rect.2 + 1
            );
            use std::fmt::Write;
            write!(
                records,
                "<definedName{ns} name=\"{PREFIX}{ordinal}\" localSheetId=\"{si}\" hidden=\"1\">{}</definedName>",
                crate::model::xml_escape(&refstr)
            )?;
        }
    }
    if !records.is_empty() {
        let d = roxmltree::Document::parse(&xml_out)?;
        if let Some(names) = d
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "definedNames")
        {
            let span = names.range();
            let raw = &xml_out[span.clone()];
            if raw.ends_with("/>") {
                let name = raw[1..]
                    .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
                    .next()
                    .unwrap();
                let replace = format!("{}>{records}</{name}>", &raw[..raw.len() - 2]);
                xml_out.replace_range(span, &replace);
            } else {
                let pos = span.start + raw.rfind("</").context("工作簿名称容器不完整")?;
                xml_out.insert_str(pos, &records);
            }
        } else {
            let root = d.root_element();
            // definedNames follows sheets, functionGroups, and externalReferences.
            let at = root
                .children()
                .filter(|n| {
                    n.is_element()
                        && matches!(
                            n.tag_name().name(),
                            "sheets" | "functionGroups" | "externalReferences"
                        )
                })
                .last()
                .context("工作簿缺少 sheets")?
                .range()
                .end;
            xml_out.insert_str(at, &format!("<definedNames{ns}>{records}</definedNames>"));
        }
    }
    if xml_out != xml {
        crate::patch::append_entries(path, &[(part.into(), xml_out.into_bytes())])?;
    }
    Ok(())
}

fn parse_range(text: &str, sheet: &str) -> Option<Rect> {
    let (sheet_name, addresses) = text.trim_start_matches('=').rsplit_once('!')?;
    let unquoted = sheet_name
        .strip_prefix('\'')
        .and_then(|t| t.strip_suffix('\''))
        .unwrap_or(sheet_name)
        .replace("''", "'");
    if !unquoted.eq_ignore_ascii_case(sheet) {
        return None;
    }
    let (a, b) = addresses.split_once(':').unwrap_or((addresses, addresses));
    let start = crate::formula::parse_a1(a)?;
    let end = crate::formula::parse_a1(b)?;
    let (r, c, rr, cc) = (
        u32::try_from(start.row).ok()?,
        u32::try_from(start.col).ok()?,
        u32::try_from(end.row).ok()?,
        u32::try_from(end.col).ok()?,
    );
    (r <= rr && c <= cc && rr < 1_048_576 && cc < 16_384).then_some((r, c, rr, cc))
}
pub(crate) fn restore(wb: &mut Workbook, marked: &std::collections::HashSet<(String, usize)>) {
    if marked.is_empty() {
        return;
    }
    let mut scopes = vec![Vec::new(); wb.sheets.len()];
    wb.names.retain(|(name, scope, text)| {
        let Some(i) = *scope else { return true };
        if !marked.contains(&(name.to_ascii_uppercase(), i)) {
            return true;
        }
        if let Some(sheet) = wb.sheets.get(i)
            && let Some(r) = parse_range(text, &sheet.name)
        {
            scopes[i].push(r);
        }
        false
    });
    for (sheet, markers) in wb.sheets.iter_mut().zip(scopes) {
        if markers.is_empty() {
            continue;
        }
        let mut restored = Vec::new();
        for rule in std::mem::take(&mut sheet.dv) {
            if rule.kind != DvKind::List
                || rule.multi_select
                || !rule.ranges.iter().any(|a| {
                    markers
                        .iter()
                        .any(|b| a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1)
                })
            {
                restored.push(rule);
                continue;
            }
            for &rect in &rule.ranges {
                let mut remaining = vec![rect];
                let mut selected = Vec::new();
                for &(r, c, rr, cc) in &markers {
                    if rect.2 < r || rr < rect.0 || rect.3 < c || cc < rect.1 {
                        continue;
                    }
                    for &(ar, ac, br, bc) in &remaining {
                        let cut = (ar.max(r), ac.max(c), br.min(rr), bc.min(cc));
                        if cut.0 <= cut.2 && cut.1 <= cut.3 {
                            selected.push(cut)
                        }
                    }
                    remaining = crate::cf::subtract_rect(&remaining, (r, c, rr, cc));
                }
                for (area, multi) in selected
                    .into_iter()
                    .map(|r| (r, true))
                    .chain(remaining.into_iter().map(|r| (r, false)))
                {
                    let mut part = rule.clone();
                    part.multi_select = multi;
                    part.ranges = vec![area];
                    if area.0 != rect.0 || area.1 != rect.1 {
                        part.f1 =
                            crate::cf::shift_formula(&part.f1, area.0 - rect.0, area.1 - rect.1);
                        part.f2 =
                            crate::cf::shift_formula(&part.f2, area.0 - rect.0, area.1 - rect.1);
                    }
                    restored.push(part);
                }
            }
        }
        sheet.dv = restored;
    }
}
