//! Restore portable BIFF character resources in the private OOXML input to Office.
//! An untouched shared-string entry is insufficient if the edited cell is now inline.
use super::biff_office_xml::{font_element, inline_string};
use crate::biff_text::BiffFont;
use crate::model::Workbook;
use anyhow::{Context, Result, anyhow, ensure};
use roxmltree::{Document, Node};
use std::{collections::HashMap, fs::File, ops::Range, path::Path};

const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const STRICT: &str = "http://purl.oclc.org/ooxml/spreadsheetml/main";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const STRICT_REL: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships";
const RELS_PART: &str = "xl/_rels/workbook.xml.rels";

fn main_ns<'a>(root: Node<'a, '_>, name: &str) -> Result<&'a str> {
    let ns = root.tag_name().namespace().unwrap_or_default();
    ensure!(
        matches!(ns, MAIN | STRICT) && root.has_tag_name((ns, name)),
        "无效的 OOXML {name} 部件"
    );
    Ok(ns)
}

fn only<'a, 'b>(node: Node<'a, 'b>, name: &str) -> Result<Node<'a, 'b>> {
    let mut items = node.children().filter(|x| {
        x.has_tag_name(name) && x.tag_name().namespace() == node.tag_name().namespace()
    });
    let item = items
        .next()
        .with_context(|| format!("缺少 OOXML {name} 元素"))?;
    ensure!(items.next().is_none(), "重复的 OOXML {name} 元素");
    Ok(item)
}

struct Parts {
    sheets: HashMap<String, String>,
    styles: Option<String>,
    sst: Option<String>,
}

impl Parts {
    fn read(wb: &str, rels: &str) -> Result<Self> {
        let rels = Document::parse(rels)?;
        let root = rels.root_element();
        ensure!(
            root.has_tag_name((
                "http://schemas.openxmlformats.org/package/2006/relationships",
                "Relationships"
            )),
            "工作簿关系部件无效"
        );
        let mut sheet_rels = HashMap::new();
        let mut styles = None;
        let mut sst = None;
        for rel in root.children().filter(|n| {
            n.has_tag_name("Relationship")
                && n.tag_name().namespace() == root.tag_name().namespace()
        }) {
            if rel.attribute("TargetMode") == Some("External") {
                continue;
            }
            let kind = rel.attribute("Type").unwrap_or_default();
            let Some((base, kind)) = kind.rsplit_once('/') else {
                continue;
            };
            if !matches!(base, REL | STRICT_REL)
                || !matches!(kind, "worksheet" | "styles" | "sharedStrings")
            {
                continue;
            }
            let part = crate::fixups::resolve_target(
                RELS_PART,
                rel.attribute("Target").context("工作簿关系缺少目标")?,
            );
            match kind {
                "styles" => ensure!(styles.replace(part).is_none(), "重复的样式关系"),
                "sharedStrings" => ensure!(sst.replace(part).is_none(), "重复的共享字符串关系"),
                _ => {
                    let id = rel.attribute("Id").context("工作表关系缺少 ID")?;
                    ensure!(
                        sheet_rels.insert(id, part).is_none(),
                        "重复的工作表关系 {id}"
                    );
                }
            }
        }
        let doc = Document::parse(wb)?;
        let root = doc.root_element();
        let ns = main_ns(root, "workbook")?;
        let mut sheets = HashMap::new();
        for sheet in only(root, "sheets")?
            .children()
            .filter(|n| n.has_tag_name((ns, "sheet")))
        {
            let name = sheet.attribute("name").context("工作表缺少名称")?;
            let id = sheet
                .attribute((REL, "id"))
                .or_else(|| sheet.attribute((STRICT_REL, "id")))
                .context("工作表缺少关系 ID")?;
            if let Some(part) = sheet_rels.remove(id) {
                ensure!(
                    sheets.insert(name.to_owned(), part).is_none(),
                    "重复的工作表 {name}"
                );
            }
        }
        Ok(Self {
            sheets,
            styles,
            sst,
        })
    }
}

type Edit = (Range<usize>, String);

fn apply(xml: &str, mut edits: Vec<Edit>) -> Result<String> {
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut result = String::with_capacity(xml.len());
    let mut previous = 0;
    for (range, text) in edits {
        result.push_str(
            xml.get(previous..range.start)
                .context("OOXML 更新位置重叠")?,
        );
        result.push_str(&text);
        previous = range.end;
    }
    result.push_str(&xml[previous..]);
    Ok(result)
}

fn bind(fragment: String, tag: &str, ns: &str) -> Result<String> {
    let rest = fragment
        .strip_prefix(&format!("<{tag}>"))
        .context("无效的字符资源 XML")?;
    Ok(format!("<{tag} xmlns=\"{ns}\">{rest}"))
}

// Existing Office font records can reorder attributes, use numeric XML entities
// or a named namespace prefix. Compare their decoded properties, not their bytes.
type FontKey = Vec<(String, Vec<(String, String)>)>;

fn font_key(font: Node<'_, '_>) -> Option<FontKey> {
    if font.attributes().len() != 0 {
        return None;
    }
    let mut properties = Vec::new();
    for node in font.children().filter(|n| n.is_element()) {
        if node.tag_name().namespace() != font.tag_name().namespace()
            || node
                .children()
                .any(|n| n.is_element() || n.text().is_some_and(|s| !s.trim().is_empty()))
        {
            return None;
        }
        let mut attrs = Vec::new();
        for a in node.attributes() {
            if a.namespace().is_some() {
                return None;
            }
            attrs.push((a.name().to_owned(), a.value().to_owned()));
        }
        attrs.sort_unstable();
        properties.push((node.tag_name().name().to_owned(), attrs));
    }
    properties.sort_unstable();
    if properties.windows(2).any(|p| p[0].0 == p[1].0) {
        return None;
    }
    Some(properties)
}

fn add_fonts<'a>(
    xml: &str,
    fonts: &[&'a BiffFont],
) -> Result<(Option<String>, HashMap<&'a BiffFont, u32>)> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let ns = main_ns(root, "styleSheet")?;
    let table = only(root, "fonts")?;
    let existing: Vec<_> = table
        .children()
        .filter(|n| n.has_tag_name((ns, "font")))
        .collect();
    let initial = u32::try_from(existing.len())?;
    if let Some(count) = table.attribute("count") {
        ensure!(count.parse::<u32>()? == initial, "样式表字体计数与内容不符");
    }
    let mut ids = HashMap::new();
    for (i, font) in existing.iter().enumerate() {
        if let Some(key) = font_key(*font) {
            ids.entry(key).or_insert(i as u32);
        }
    }
    let mut assigned = HashMap::new();
    let mut append = String::new();
    let mut count = initial;
    for &font in fonts {
        if assigned.contains_key(font) {
            continue;
        }
        let element = bind(font_element(font)?, "font", ns)?;
        let element_doc = Document::parse(&element)?;
        let key = font_key(element_doc.root_element()).context("注音字体属性无法重新绑定")?;
        let index = if let Some(&id) = ids.get(&key) {
            id
        } else {
            let id = count;
            count = count.checked_add(1).context("样式表字体过多")?;
            ids.insert(key, id);
            append.push_str(&element);
            id
        };
        assigned.insert(font, index);
    }
    if append.is_empty() {
        return Ok((None, assigned));
    }
    let bounds = table.range();
    let raw = &xml[bounds.clone()];
    let end_name = raw[1..]
        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .context("fonts 标签不完整")?
        + 1;
    let mut edits = Vec::new();
    if let Some(attr) = table.attribute_node("count") {
        edits.push((attr.range_value(), count.to_string()));
    } else {
        let at = bounds.start + end_name;
        edits.push((at..at, format!(" count=\"{count}\"")));
    }
    if raw.ends_with("/>") {
        edits.push((
            bounds.end - 2..bounds.end,
            format!(">{append}</{}>", &raw[1..end_name]),
        ));
    } else {
        let at = bounds.start + raw.rfind("</").context("fonts 缺少闭合标签")?;
        edits.push((at..at, append));
    }
    Ok((Some(apply(xml, edits)?), assigned))
}

struct Literal<'a> {
    text: &'a str,
    source: &'a crate::biff_text::BiffText,
    rich: &'a [crate::richtext::RichRun],
    normal: &'a crate::style::CellStyle,
}

fn check_text(string: Node<'_, '_>, expected: &str) -> Result<()> {
    let ns = string
        .tag_name()
        .namespace()
        .context("缺少暂存字符串命名空间")?;
    let mut display = String::new();
    for item in string.children().filter(|n| n.is_element()) {
        let text = if item.has_tag_name((ns, "t")) {
            item
        } else if item.has_tag_name((ns, "r")) {
            only(item, "t")?
        } else {
            continue;
        };
        for t in text.children().filter(|t| t.is_text()) {
            display.push_str(t.text().unwrap_or_default());
        }
    }
    ensure!(
        display == expected
            || display == crate::model::xml_unescape(&super::fresh::encode_xstring_xml(expected)),
        "暂存单元格文字与待保存的来源文字不符"
    );
    Ok(())
}

fn sheet_xml<'a>(
    xml: &str,
    mut cells: HashMap<(u32, u32), Literal<'a>>,
    fonts: &HashMap<&BiffFont, u32>,
    shared: &mut HashMap<usize, &'a str>,
) -> Result<String> {
    let doc = Document::parse(xml)?;
    let root = doc.root_element();
    let ns = main_ns(root, "worksheet")?;
    let mut edits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in only(root, "sheetData")?
        .children()
        .filter(|n| n.has_tag_name((ns, "row")))
    {
        for c in row.children().filter(|n| n.has_tag_name((ns, "c"))) {
            let Some(address) = c.attribute("r") else {
                continue;
            };
            let Some(pos) = crate::sparse::parse_ref(address) else {
                continue;
            };
            let Some(literal) = cells.remove(&pos) else {
                ensure!(!seen.contains(&pos), "暂存工作表重复包含 {address}");
                continue;
            };
            seen.insert(pos);
            ensure!(
                row.attribute("r")
                    .map(str::parse::<u32>)
                    .transpose()?
                    .is_none_or(|r| r == pos.0 + 1),
                "单元格 {address} 的行号不符"
            );
            ensure!(
                !c.children().any(|n| n.has_tag_name((ns, "f"))),
                "{address} 含公式，无法绑定原始文字"
            );
            let typ = c
                .attribute_node("t")
                .with_context(|| format!("{address} 不是文本单元格"))?;
            let values: Vec<_> = c
                .children()
                .filter(|n| n.has_tag_name((ns, "v")) || n.has_tag_name((ns, "is")))
                .collect();
            ensure!(values.len() == 1, "{address} 的文字值缺失或重复");
            let old = values[0];
            match typ.value() {
                "inlineStr" if old.has_tag_name((ns, "is")) => check_text(old, literal.text)?,
                "s" if old.has_tag_name((ns, "v")) => {
                    let index = old
                        .text()
                        .context("共享字符串索引为空")?
                        .trim()
                        .parse::<usize>()?;
                    ensure!(
                        shared
                            .insert(index, literal.text)
                            .is_none_or(|s| s == literal.text),
                        "同一共享字符串索引指向不同文字"
                    );
                }
                "str"
                    if old.has_tag_name((ns, "v"))
                        && old.text().unwrap_or_default() == literal.text => {}
                _ => return Err(anyhow!("{address} 不是可还原的文字值")),
            }
            let id = literal
                .source
                .phonetics
                .as_ref()
                .map(|p| fonts.get(p.font.as_ref()).copied().context("缺少注音字体"))
                .transpose()?;
            let is = bind(
                inline_string(
                    literal.text,
                    literal.source,
                    literal.rich,
                    id,
                    literal.normal,
                )?,
                "is",
                ns,
            )?;
            if typ.value() != "inlineStr" {
                edits.push((typ.range_value(), "inlineStr".into()));
            }
            edits.push((old.range(), is));
        }
    }
    ensure!(
        cells.is_empty(),
        "暂存工作表缺少 {} 个来源文字单元格",
        cells.len()
    );
    apply(xml, edits)
}

pub(super) fn restore(path: &Path, book: &Workbook) -> Result<()> {
    let mut sheets: HashMap<&str, HashMap<_, _>> = HashMap::new();
    let mut fonts = Vec::new();
    for (si, pos, text, source) in super::biff_text_io::literals(book) {
        let sheet = &book.sheets[si];
        let coord = (pos.row, pos.col);
        let rich = sheet
            .rich
            .get(&coord)
            .map(Vec::as_slice)
            .unwrap_or_default();
        sheets.entry(&sheet.name).or_default().insert(
            coord,
            Literal {
                text,
                source,
                rich,
                normal: book.styles.get(0),
            },
        );
        if let Some(p) = &source.phonetics {
            fonts.push(p.font.as_ref());
        }
    }
    if sheets.is_empty() {
        return Ok(());
    }
    let mut zip = zip::ZipArchive::new(File::open(path)?)?;
    let parts = Parts::read(
        &super::read_zip_text(&mut zip, "xl/workbook.xml")?,
        &super::read_zip_text(&mut zip, RELS_PART)?,
    )?;
    let mut styles_update = None;
    let mut indices = HashMap::new();
    if !fonts.is_empty() {
        let styles = parts.styles.as_deref().context("未找到注音字体样式表")?;
        let (updated, map) = add_fonts(&super::read_zip_text(&mut zip, styles)?, &fonts)?;
        styles_update = updated.map(String::into_bytes);
        indices = map;
    }
    let mut worksheets = HashMap::new();
    let mut shared = HashMap::new();
    for (sheet, cells) in sheets {
        let part = parts
            .sheets
            .get(sheet)
            .with_context(|| format!("未找到工作表 {sheet} 的关系"))?;
        ensure!(
            zip.index_for_name(part).is_some()
                && worksheets.insert(part.as_str(), (sheet, cells)).is_none(),
            "工作表部件重复或不存在: {part}"
        );
    }
    drop(zip);
    // Retain only the cells to restore across sheets. Each worksheet is
    // decompressed, repaired and written before the next one is materialized.
    let wanted: std::collections::HashSet<_> = worksheets
        .keys()
        .copied()
        .chain(parts.styles.as_deref().filter(|_| styles_update.is_some()))
        .collect();
    crate::patch::rewrite_zip_borrowed(
        path,
        |name| wanted.contains(name),
        |name, bytes| {
            if let Some((sheet, cells)) = worksheets.remove(name) {
                let before = super::patch_xml_text(bytes, name)?;
                let after = sheet_xml(&before, cells, &indices, &mut shared)
                    .with_context(|| format!("恢复工作表 {sheet} 的字符资源"))?;
                Ok(Some(after.into_bytes()))
            } else {
                Ok(styles_update.take())
            }
        },
    )?;
    ensure!(
        worksheets.is_empty() && styles_update.is_none(),
        "暂存包缺少待更新的部件"
    );
    if !shared.is_empty() {
        let sst = parts.sst.context("暂存文档缺少共享字符串部件")?;
        let bytes = crate::fixups::read_part(path, &sst).context("未找到暂存共享字符串部件")?;
        let xml = super::patch_xml_text(&bytes, &sst)?;
        let doc = Document::parse(&xml)?;
        let root = doc.root_element();
        let ns = main_ns(root, "sst")?;
        for (i, si) in root
            .children()
            .filter(|n| n.has_tag_name((ns, "si")))
            .enumerate()
        {
            if let Some(text) = shared.remove(&i) {
                check_text(si, text)?;
            }
        }
        ensure!(shared.is_empty(), "共享字符串索引超出范围");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biff_text::{BiffText, TextFonts};

    #[test]
    fn sheet_parts_follow_relationships_and_decoded_names() {
        let wb = format!(
            r#"<x:workbook xmlns:x="{STRICT}" xmlns:r="{STRICT_REL}"><x:sheets>
            <x:sheet name="R&amp;D" r:id="s2"/><x:sheet name="Other" r:id="s1"/>
            </x:sheets></x:workbook>"#
        );
        let rels = format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="s1" Type="{STRICT_REL}/worksheet" Target="/xl/worksheets/first.xml"/>
            <Relationship Id="s2" Type="{STRICT_REL}/worksheet" Target="custom/../worksheets/other.xml"/>
            <Relationship Id="styles" Type="{STRICT_REL}/styles" Target="format/font-table.xml"/>
            </Relationships>"#
        );
        let parts = Parts::read(&wb, &rels).unwrap();
        assert_eq!(parts.sheets["R&D"], "xl/worksheets/other.xml");
        assert_eq!(parts.sheets["Other"], "xl/worksheets/first.xml");
        assert_eq!(parts.styles.as_deref(), Some("xl/format/font-table.xml"));
    }

    #[test]
    fn appending_a_phonetic_font_preserves_indices_and_reuses_the_same_record() {
        let raw = [
            220, 0, 0, 0, 0xff, 0x7f, 0x90, 1, 0, 0, 0, 2, 0x86, 0, 1, 1, b'&', 0,
        ];
        let mut fonts = TextFonts::default();
        fonts.observe(0x31, &raw);
        let source = fonts.get(0).unwrap();
        let input = format!(
            r#"<p:styleSheet xmlns:p="{MAIN}"><p:fonts count='1'><p:font><p:name val='old'/></p:font></p:fonts><p:fills count='0'/></p:styleSheet>"#
        );
        let (first, assigned) = add_fonts(&input, &[&source, &source]).unwrap();
        assert_eq!(assigned[&*source], 1);
        let first = first.unwrap();
        assert!(first.contains("<p:font><p:name val='old'/></p:font>"));
        assert!(first.contains("<p:fills count='0'/>"));
        let with_entity = first.replace("&amp;", "&#38;");
        let (second, assigned) = add_fonts(&with_entity, &[&source]).unwrap();
        assert!(second.is_none());
        assert_eq!(assigned[&*source], 1);
    }

    #[test]
    fn inline_restoration_preserves_cell_metadata_and_checks_the_original_literal() {
        let source = BiffText {
            runs: Vec::new(),
            phonetics: None,
            projection: Vec::new(),
        };
        let input = format!(
            r#"<p:worksheet xmlns:p="{MAIN}" xmlns:k="urn:foreign"><p:sheetData><p:row r="2"><p:c r="B2" s="7" k:a="keep" t="s"><p:v>3</p:v><p:extLst><k:keep/></p:extLst></p:c></p:row></p:sheetData></p:worksheet>"#
        );
        let normal = crate::style::CellStyle::default();
        let cells = || {
            HashMap::from([(
                (1, 1),
                Literal {
                    text: "a&b",
                    source: &source,
                    rich: &[],
                    normal: &normal,
                },
            )])
        };
        let mut shared = HashMap::new();
        let result = sheet_xml(&input, cells(), &HashMap::new(), &mut shared).unwrap();
        assert_eq!(shared[&3], "a&b");
        assert!(result.contains(r#"r="B2" s="7" k:a="keep" t="inlineStr""#));
        assert!(result.contains("<p:extLst><k:keep/></p:extLst>"));
        assert_eq!(
            sheet_xml(&result, cells(), &HashMap::new(), &mut HashMap::new()).unwrap(),
            result
        );
        assert!(
            sheet_xml(
                &result.replace("a&amp;b", "other"),
                cells(),
                &HashMap::new(),
                &mut HashMap::new()
            )
            .is_err()
        );
        assert!(
            sheet_xml(
                &result.replace("B2", "C2"),
                cells(),
                &HashMap::new(),
                &mut HashMap::new()
            )
            .is_err()
        );
    }
}
