//! 真正的 Excel 查询表（QueryTable）。
//!
//! 让 Excel 自己认得"这是一张外部数据表"，在「数据 → 查询和连接」里能看到，
//! 也能点刷新。部件形状是照着 Excel 2016 实际写出来的文件对齐的：
//!
//! - `xl/connections.xml`：连接定义（type=6 表示文本文件，sourceFile 指向 CSV）
//! - `xl/queryTables/queryTableN.xml`：查询表本体，靠 connectionId 挂到连接上
//! - 工作表 rels 里加一条 queryTable 关系
//! - `[Content_Types].xml` 两条 Override
//!
//! 注意：工作表 XML 里**没有** queryTable 元素，Excel 就是靠 rels 认的。

use anyhow::{Context, Result};
use std::path::Path;

use crate::fixups;

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(ch),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

fn insert_defined_name_xml(wb_xml: &str, pfx: &str, dn: &str) -> String {
    if let Ok(doc) = roxmltree::Document::parse(wb_xml) {
        let root = doc.root_element();
        if root.tag_name().name() == "workbook" {
            if let Some(dnames) = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "definedNames")
            {
                let range = dnames.range();
                let raw = &wb_xml[range.clone()];
                if raw.ends_with("/>") {
                    let qname = raw
                        .strip_prefix('<')
                        .and_then(|s| {
                            s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                                .next()
                        })
                        .unwrap_or("definedNames");
                    let mut out = String::with_capacity(wb_xml.len() + dn.len() + qname.len() + 4);
                    out.push_str(&wb_xml[..range.end - 2]);
                    out.push('>');
                    out.push_str(dn);
                    out.push_str("</");
                    out.push_str(qname);
                    out.push('>');
                    out.push_str(&wb_xml[range.end..]);
                    return out;
                }
                if let Some(close_rel) = raw.rfind("</") {
                    let insert_at = range.start + close_rel;
                    let mut out = String::with_capacity(wb_xml.len() + dn.len());
                    out.push_str(&wb_xml[..insert_at]);
                    out.push_str(dn);
                    out.push_str(&wb_xml[insert_at..]);
                    return out;
                }
            }
            let block = format!("<{pfx}definedNames>{dn}</{pfx}definedNames>");
            const AFTER_DEFINED_NAMES: &[&str] = &[
                "calcPr",
                "oleSize",
                "customWorkbookViews",
                "pivotCaches",
                "smartTagPr",
                "smartTagTypes",
                "webPublishing",
                "fileRecoveryPr",
                "webPublishObjects",
                "extLst",
            ];
            if let Some(next) = root.children().find(|n| {
                n.is_element() && AFTER_DEFINED_NAMES.contains(&n.tag_name().name())
            }) {
                let mut out = String::with_capacity(wb_xml.len() + block.len());
                out.push_str(&wb_xml[..next.range().start]);
                out.push_str(&block);
                out.push_str(&wb_xml[next.range().start..]);
                return out;
            }
            let range = root.range();
            let raw = &wb_xml[range.clone()];
            if let Some(close_rel) = raw.rfind("</") {
                let insert_at = range.start + close_rel;
                let mut out = String::with_capacity(wb_xml.len() + block.len());
                out.push_str(&wb_xml[..insert_at]);
                out.push_str(&block);
                out.push_str(&wb_xml[insert_at..]);
                return out;
            }
        }
    }
    if wb_xml.contains("<definedNames />") {
        wb_xml.replacen("<definedNames />", &format!("<definedNames>{dn}</definedNames>"), 1)
    } else if wb_xml.contains("<definedNames/>") {
        wb_xml.replacen("<definedNames/>", &format!("<definedNames>{dn}</definedNames>"), 1)
    } else if wb_xml.contains("</definedNames>") {
        wb_xml.replacen("</definedNames>", &format!("{dn}</definedNames>"), 1)
    } else {
        match wb_xml.find("<calcPr") {
            Some(i) => format!("{}<definedNames>{dn}</definedNames>{}", &wb_xml[..i], &wb_xml[i..]),
            None => wb_xml.replacen("</workbook>", &format!("<definedNames>{dn}</definedNames></workbook>"), 1),
        }
    }
}

fn next_index(existing: &[String], prefix: &str, suffix: &str) -> u32 {
    let mut max = 0;
    for n in existing {
        if let Some(rest) = n.strip_prefix(prefix) {
            if let Some(num) = rest.strip_suffix(suffix) {
                if let Ok(v) = num.parse::<u32>() {
                    max = max.max(v);
                }
            }
        }
    }
    max + 1
}

/// 给某个工作表挂一个指向 CSV 的查询表。
///
/// `at` 是落点左上角（0 基），`header` 表示首行是字段名。
pub fn attach_csv(
    path: &Path,
    sheet_name: &str,
    at: (u32, u32),
    rows: u32,
    cols: u32,
    csv: &Path,
    header: bool,
    delim: char,
) -> Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(sheet_part) = targets.get(sheet_name).cloned() else {
        anyhow::bail!("找不到工作表 {sheet_name}");
    };

    // 已经挂过同一条连接就不再重复挂（每次保存都会走这里）
    if let Some(old) = fixups::read_part(path, "xl/connections.xml").and_then(|b| String::from_utf8(b).ok()) {
        let needle = format!("sourceFile=\"{}\"", esc(&csv.to_string_lossy().replace('/', "\\")));
        if old.contains(&needle) {
            return Ok(());
        }
    }

    let names = fixups::parts(path);
    // ---- 连接：接在已有 connections.xml 后面
    let conn_id = {
        let existing = fixups::read_part(path, "xl/connections.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default();
        let ids: Vec<u32> = existing
            .match_indices("<connection ")
            .filter_map(|(i, _)| {
                let tail = &existing[i..];
                tail.find("id=\"").and_then(|p| {
                    let after = &tail[p + 4..];
                    after.split('"').next().and_then(|v| v.parse().ok())
                })
            })
            .collect();
        ids.into_iter().max().unwrap_or(0) + 1
    };

    // 连接里的路径要写反斜杠，Excel 的 textPr/@sourceFile 只认这种
    let sources = csv.to_string_lossy().replace('/', "\\");
    // Excel 无论有没有表头都会写这个空字段表；省掉它文件就打不开
    let _ = header;
    let text_fields = "<textFields><textField/></textFields>";
    let conn_xml = format!(
        "<connection id=\"{conn_id}\" name=\"Query{conn_id}\" type=\"6\" refreshedVersion=\"8\" background=\"1\" saveData=\"1\">\
<textPr prompt=\"0\" codePage=\"65001\" sourceFile=\"{file}\" {delim_attr}>{tf}</textPr></connection>",
        file = esc(&sources),
        // 制表符分隔要写 tab="1"，逗号写 comma="1"；别的分隔符用自定义
        delim_attr = if delim as u32 == 9 {
            "tab=\"1\"".to_string()
        } else if delim == ',' {
            "comma=\"1\"".to_string()
        } else if delim == ';' {
            "semicolon=\"1\"".to_string()
        } else if delim == ' ' {
            "space=\"1\"".to_string()
        } else {
            let mut buf = [0u8; 4];
            let delim_str = delim.encode_utf8(&mut buf);
            format!("comma=\"1\" customDelimiter=\"{}\"", esc(delim_str))
        },
        tf = text_fields
    );

    let merged = match fixups::read_part(path, "xl/connections.xml").and_then(|b| String::from_utf8(b).ok()) {
        Some(old) if old.contains("</connections>") => old.replacen("</connections>", &format!("{conn_xml}</connections>"), 1),
        _ => format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<connections xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{conn_xml}</connections>"
        ),
    };

    // ---- 查询表本体
    let qt_no = next_index(&names, "xl/queryTables/queryTable", ".xml");
    let qt_part = format!("xl/queryTables/queryTable{qt_no}.xml");
    let qt_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
<queryTable xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" name=\"ExternalData_{qt_no}\" connectionId=\"{conn_id}\" \
autoFormatId=\"0\" applyNumberFormats=\"0\" applyBorderFormats=\"0\" applyFontFormats=\"1\" applyPatternFormats=\"1\" \
applyAlignmentFormats=\"0\" applyWidthHeightFormats=\"0\"/>"
    );

    // ---- 工作表 rels：加一条 queryTable 关系（工作表 XML 里不用写东西）
    let rels_part = format!(
        "{}/_rels/{}.rels",
        sheet_part.rsplit_once('/').map(|(d, _)| d).unwrap_or("xl"),
        sheet_part.rsplit_once('/').map(|(_, f)| f).unwrap_or("sheet1.xml")
    );
    let (rels_xml, rel_id) = match fixups::read_part(path, &rels_part).and_then(|b| String::from_utf8(b).ok()) {
        Some(old) => {
            let max_id = old
                .match_indices("Id=\"rId")
                .filter_map(|(i, _)| {
                    let after = &old[i + 7..];
                    after.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()
                })
                .max()
                .unwrap_or(0);
            let id = format!("rId{}", max_id + 1);
            let rel = format!(
                "<Relationship Id=\"{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/queryTable\" Target=\"../queryTables/queryTable{qt_no}.xml\"/>"
            );
            let out = match old.rfind("</Relationships>") {
                Some(i) => format!("{}{}{}", &old[..i], rel, &old[i..]),
                None => old,
            };
            (out, id)
        }
        None => {
            let id = "rId1".to_string();
            (
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/queryTable\" Target=\"../queryTables/queryTable{qt_no}.xml\"/></Relationships>"
                ),
                id,
            )
        }
    };
    let _ = (at, rel_id);

    // ---- 工作簿 rels：必须有一条 connections 关系，否则 Excel 打不开
    let wrels_part = "xl/_rels/workbook.xml.rels";
    let wrels = fixups::read_part(path, wrels_part)
        .and_then(|b| String::from_utf8(b).ok())
        .context("没有 workbook.xml.rels")?;
    let wrels_out = if wrels.contains("/relationships/connections") {
        wrels
    } else {
        let max_id = wrels
            .match_indices("Id=\"rId")
            .filter_map(|(i, _)| {
                let after = &wrels[i + 7..];
                after.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()
            })
            .max()
            .unwrap_or(0);
        let rel = format!(
            "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/connections\" Target=\"connections.xml\"/>",
            max_id + 1
        );
        match wrels.rfind("</Relationships>") {
            Some(i) => format!("{}{}{}", &wrels[..i], rel, &wrels[i..]),
            None => wrels.clone(),
        }
    };

    // ---- 目标区域要有一条定义名称，Excel 靠它知道刷新写哪儿
    let wb_bytes = fixups::read_part(path, "xl/workbook.xml").context("没有 workbook.xml")?;
    let wb_xml = crate::xlsx::patch_xml_text(&wb_bytes, "xl/workbook.xml")?.into_owned();
    let (local_idx, wb_pfx) = if let Ok(doc) = roxmltree::Document::parse(&wb_xml) {
        let root = doc.root_element();
        let raw_root = &wb_xml[root.range()];
        let qname = raw_root
            .strip_prefix('<')
            .and_then(|s| {
                s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                    .next()
            })
            .unwrap_or("workbook");
        let pfx = qname.strip_suffix("workbook").unwrap_or("").to_string();
        let idx = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "sheets")
            .into_iter()
            .flat_map(|sheets| {
                sheets
                    .children()
                    .filter(|n| n.is_element() && n.tag_name().name() == "sheet")
            })
            .enumerate()
            .find_map(|(i, n)| (n.attribute("name") == Some(sheet_name)).then_some(i as u32))
            .unwrap_or(0);
        (idx, pfx)
    } else {
        (0, String::new())
    };
    let col_name = |mut c: u32| -> String {
        let mut out = String::new();
        loop {
            out.insert(0, (b'A' + (c % 26) as u8) as char);
            if c < 26 {
                break;
            }
            c = c / 26 - 1;
        }
        out
    };
    let r2 = at.0 + rows.max(1) - 1;
    let c2 = at.1 + cols.max(1) - 1;
    let quoted_sheet = if crate::charts::needs_sheet_quotes(sheet_name) {
        format!("'{}'", sheet_name.replace('\'', "''"))
    } else {
        sheet_name.to_string()
    };
    let area = format!(
        "{}!${}${}:${}${}",
        quoted_sheet,
        col_name(at.1),
        at.0 + 1,
        col_name(c2),
        r2 + 1
    );
    let dn = format!(
        "<{wb_pfx}definedName name=\"{}\" localSheetId=\"{local_idx}\">{}</{wb_pfx}definedName>",
        esc(&format!("ExternalData_{qt_no}")),
        esc(&area)
    );
    let wb_out = insert_defined_name_xml(&wb_xml, &wb_pfx, &dn);
    fixups::write_parts(path, &[("xl/workbook.xml".to_string(), wb_out.into_bytes())])?;

    // ---- 一次写完
    fixups::write_parts(
        path,
        &[
            ("xl/connections.xml".to_string(), merged.into_bytes()),
            (qt_part.clone(), qt_xml.into_bytes()),
            (rels_part, rels_xml.into_bytes()),
            (wrels_part.to_string(), wrels_out.into_bytes()),
        ],
    )?;

    // ---- 内容类型
    let ct = fixups::read_part(path, "[Content_Types].xml")
        .and_then(|b| String::from_utf8(b).ok())
        .context("没有 [Content_Types].xml")?;
    let mut out = ct.clone();
    let mut add = |part: &str, ty: &str| {
        if !out.contains(part) {
            if let Some(i) = out.rfind("</Types>") {
                out.insert_str(
                    i,
                    &format!("<Override PartName=\"{part}\" ContentType=\"{ty}\"/>"),
                );
            }
        }
    };
    add(
        "/xl/connections.xml",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.connections+xml",
    );
    add(
        &format!("/{qt_part}"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.queryTable+xml",
    );
    if out != ct {
        fixups::write_parts(path, &[("[Content_Types].xml".to_string(), out.into_bytes())])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h8_attach_csv_quotes_escapes_and_resolves_local_sheet_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qtable_h8.xlsx");
        let csv_quote = dir.path().join("data_quote.csv");
        let csv_amp = dir.path().join("data_amp\x0B.csv");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "首页".into();
        wb.sheets.push(crate::model::Sheet::new("2025 销售&利润'表"));
        wb.sheets.push(crate::model::Sheet::new("2025年报"));
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        // Rewrite workbook.xml with namespace prefix `<x:workbook>` / `<x:sheet>` to verify roxmltree parsing.
        let orig_wb = String::from_utf8(fixups::read_part_file(&path, "xl/workbook.xml").unwrap()).unwrap();
        let prefixed_wb = orig_wb
            .replace("<workbook ", "<x:workbook ")
            .replace("xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"", "xmlns:x=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"")
            .replace("</workbook>", "</x:workbook>")
            .replace("<sheets>", "<x:sheets>")
            .replace("</sheets>", "</x:sheets>")
            .replace("<sheet ", "<x:sheet ")
            .replace("<calcPr", "<x:calcPr");
        fixups::write_parts(&path, &[("xl/workbook.xml".into(), prefixed_wb.into_bytes())]).unwrap();

        // 1) Sheet index 1 with spaces, `&`, and `'` + customDelimiter `"`
        attach_csv(&path, "2025 销售&利润'表", (0, 0), 4, 3, &csv_quote, true, '"').unwrap();
        // 2) Sheet index 2 starting with digit + customDelimiter `&` + illegal control char in path
        attach_csv(&path, "2025年报", (1, 1), 2, 2, &csv_amp, true, '&').unwrap();

        let wb_xml = String::from_utf8(fixups::read_part_file(&path, "xl/workbook.xml").unwrap()).unwrap();
        let wb_doc = roxmltree::Document::parse(&wb_xml).expect("workbook.xml must be valid XML");
        let dnames: Vec<_> = wb_doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "definedName")
            .collect();
        assert_eq!(dnames.len(), 2, "wb_xml={wb_xml}");
        assert_eq!(dnames[0].attribute("localSheetId"), Some("1"));
        assert_eq!(dnames[0].text(), Some("'2025 销售&利润''表'!$A$1:$C$4"));
        assert!(!wb_xml.contains("2025_销售"), "spaces must not be mangled into underscores: {wb_xml}");
        assert_eq!(dnames[1].attribute("localSheetId"), Some("2"));
        assert_eq!(dnames[1].text(), Some("'2025年报'!$B$2:$C$3"));

        let conn_xml = String::from_utf8(fixups::read_part_file(&path, "xl/connections.xml").unwrap()).unwrap();
        let conn_doc = roxmltree::Document::parse(&conn_xml).expect("connections.xml must be valid XML");
        let text_prs: Vec<_> = conn_doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "textPr")
            .collect();
        assert_eq!(text_prs.len(), 2);
        assert_eq!(text_prs[0].attribute("customDelimiter"), Some("\""));
        assert_eq!(text_prs[1].attribute("customDelimiter"), Some("&"));
        assert!(!conn_xml.contains('\x0B'), "illegal control char must be stripped from sourceFile");
    }
}
