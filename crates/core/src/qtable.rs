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
use crate::xml_scope::{self, UnqualifiedAttrs};

fn next_index(existing: &[String], prefix: &str, suffix: &str) -> Result<u32> {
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
    max.checked_add(1).context("查询表编号已用尽")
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

    use crate::package_rels as rels;
    const PART: &str = "xl/connections.xml";
    let wrels = rels::require(path, rels::WORKBOOK)?;
    let entries = rels::parse(&wrels)?;
    let mut bindings = entries.iter().filter(|r| r.has_type("connections"));
    if let Some(binding) = bindings.next() {
        anyhow::ensure!(
            bindings.next().is_none() && binding.part(rels::WORKBOOK).as_deref() == Some(PART),
            "无法确认工作簿的查询连接部件，已保留原文件"
        );
    }
    const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let names = fixups::parts(path);
    let raw = fixups::read_part(path, PART);
    anyhow::ensure!(raw.is_some() || !names.iter().any(|p| p == PART), "无法读取查询连接部件");
    let blank = format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<connections xmlns=\"{NS}\"/>");
    let existing = match &raw {
        Some(bytes) => {
            anyhow::ensure!(bytes.len() as u64 <= fixups::MAX_META_PART_BYTES, "查询连接部件超过读取上限");
            crate::xlsx::patch_xml_text(bytes, PART)?
        }
        None => std::borrow::Cow::Borrowed(blank.as_str()),
    };
    let doc = roxmltree::Document::parse(&existing)?;
    let root = doc.root_element();
    anyhow::ensure!(root.has_tag_name((NS, "connections")), "查询连接部件类型不受支持");
    let sources = csv.to_string_lossy().replace('/', "\\");
    let mut ids = std::collections::HashSet::new();
    let mut max_id = 0u32;
    let mut duplicate = false;
    for c in root.children().filter(|c| c.has_tag_name((NS, "connection"))) {
        let id = c.unqualified_attr("id").and_then(|v| v.parse::<u32>().ok())
            .context("查询连接缺少有效编号")?;
        anyhow::ensure!(id != 0 && ids.insert(id), "查询连接编号重复或无效");
        max_id = max_id.max(id);
        duplicate |= xml_scope::child(c, "textPr")
            .is_some_and(|p| p.unqualified_attr("sourceFile") == Some(&sources));
    }
    // Preserve the original attach-once behavior on repeated saves.
    if duplicate { return Ok(()); }
    let conn_id = max_id.checked_add(1).context("查询连接编号已用尽")?;
    let element = &existing[root.range()];
    let p = xml_scope::tag_prefix(element);
    // Excel 无论有没有表头都会写这个空字段表；省掉它文件就打不开
    let _ = header;
    let text_fields = format!("<{p}textFields><{p}textField/></{p}textFields>");
    let conn_xml = format!(
        "<{p}connection id=\"{conn_id}\" name=\"Query{conn_id}\" type=\"6\" refreshedVersion=\"8\" background=\"1\" saveData=\"1\">\
<{p}textPr prompt=\"0\" codePage=\"65001\" sourceFile=\"{file}\" {delim_attr}>{tf}</{p}textPr></{p}connection>",
        file = crate::xml_text::attr(&sources),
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
            format!("comma=\"1\" customDelimiter=\"{}\"", crate::xml_text::attr(delim_str))
        },
        tf = text_fields
    );

    let mut merged = existing.to_string();
    if element.ends_with("/>") {
        let close = xml_scope::tag_qname(element);
        merged.replace_range(root.range().end - 2..root.range().end, &format!(">{conn_xml}</{close}>"));
    } else {
        let at = root.range().start + element.rfind("</").context("查询连接部件未闭合")?;
        merged.insert_str(at, &conn_xml);
    }
    anyhow::ensure!(merged.len() as u64 <= fixups::MAX_META_PART_BYTES, "查询连接更新后超过读取上限");

    // ---- 查询表本体
    let qt_no = next_index(&names, "xl/queryTables/queryTable", ".xml")?;
    let qt_part = format!("xl/queryTables/queryTable{qt_no}.xml");
    let qt_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
<queryTable xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" name=\"ExternalData_{qt_no}\" connectionId=\"{conn_id}\" \
autoFormatId=\"0\" applyNumberFormats=\"0\" applyBorderFormats=\"0\" applyFontFormats=\"1\" applyPatternFormats=\"1\" \
applyAlignmentFormats=\"0\" applyWidthHeightFormats=\"0\"/>"
    );

    // ---- 工作表 rels：加一条 queryTable 关系（工作表 XML 里不用写东西）
    let rels_part = rels::part_for(&sheet_part);
    let rels_xml = rels::read(path, &rels_part)?.unwrap_or_else(|| rels::document(&[]));
    let target = fixups::relative_to(&rels_part, &qt_part);
    let rels_xml = rels::append(&rels_xml, &[rels::Rel::office(rels::next_id_in(&rels_xml), "queryTable", target)])?;

    // ---- 工作簿 rels：必须有一条 connections 关系，否则 Excel 打不开
    let wrels_out = rels::ensure_type(&wrels, "connections", |id| {
        rels::Rel::office(id, "connections", "connections.xml")
    })?
    .unwrap_or(wrels);

    // ---- 目标区域要有一条定义名称，Excel 靠它知道刷新写哪儿
    let wb_bytes = fixups::read_part(path, "xl/workbook.xml").context("没有 workbook.xml")?;
    let wb_xml = crate::xlsx::patch_xml_text(&wb_bytes, "xl/workbook.xml")?.into_owned();
    let wb_doc = roxmltree::Document::parse(&wb_xml)?;
    let sheets = xml_scope::sheet_list(&wb_doc)?;
    let local_idx = xml_scope::sheet_nodes(sheets)
        .position(|n| n.unqualified_attr("name") == Some(sheet_name))
        .context("无法确定查询表所属工作表")?;
    let wb_root = wb_doc.root_element();
    let scope = xml_scope::child(wb_root, "definedNames").unwrap_or(wb_root);
    let wb_pfx = xml_scope::tag_prefix(&wb_xml[scope.range()]);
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
        crate::xml_text::attr(&format!("ExternalData_{qt_no}")),
        crate::xml_text::text(&area)
    );
    let wb_out = crate::patch::insert_defined_names_xml(&wb_xml, &dn);
    anyhow::ensure!(wb_out != wb_xml, "无法定位查询区域定义名称");
    let ct = fixups::read_part(path, "[Content_Types].xml").context("没有 [Content_Types].xml")?;
    let types = crate::xlsx::patch_xml_text(&ct, "[Content_Types].xml")?;
    let qt_override = format!("/{qt_part}");
    let types = fixups::append_content_types(&types, None, [
        ("/xl/connections.xml", "application/vnd.openxmlformats-officedocument.spreadsheetml.connections+xml"),
        (qt_override.as_str(), "application/vnd.openxmlformats-officedocument.spreadsheetml.queryTable+xml"),
    ])?;

    // 所有编号和部件都核对完，再一次提交到同一包。
    let mut parts = vec![
        ("xl/workbook.xml".to_owned(), wb_out.into_bytes()),
        (PART.to_owned(), merged.into_bytes()),
        (qt_part, qt_xml.into_bytes()),
        (rels_part, rels_xml.into_bytes()),
        (rels::WORKBOOK.to_owned(), wrels_out.into_bytes()),
    ];
    if let Some(types) = types {
        parts.push(("[Content_Types].xml".to_owned(), types.into_bytes()));
    }
    fixups::write_parts(path, &parts)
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
