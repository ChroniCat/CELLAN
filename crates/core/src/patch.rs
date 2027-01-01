//! 保存后的 XML 补丁：把条件格式 / 数据验证这类 umya 写不干净的结构直接补进 xlsx。
//!
//! 做法是重写 zip：读出每个 entry，命中目标文件就替换内容，再整体写回。
//! 这样不会碰 umya 已经写好的其余部分，也不用担心它内部模型覆盖我们。

use crate::xml_scope::UnqualifiedAttrs;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use quick_xml::events::Event;
use quick_xml::Reader;

/// 判断包内路径是否为已压缩的二进制媒体/容器格式。
/// 这些格式再用 Deflate 重压几乎无压缩收益，反而浪费大量 CPU 并在校验时被迫全量解压。
/// 按 ECMA-376 OPC 规范（以及 Microsoft Excel 自身做法）使用 `CompressionMethod::Stored` 零压缩存储。
pub(crate) fn is_precompressed_part(name: &str) -> bool {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let Some((_, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("gif")
        || ext.eq_ignore_ascii_case("webp")
        || ext.eq_ignore_ascii_case("avif")
        || ext.eq_ignore_ascii_case("heic")
        || ext.eq_ignore_ascii_case("mp3")
        || ext.eq_ignore_ascii_case("mp4")
        || ext.eq_ignore_ascii_case("m4a")
        || ext.eq_ignore_ascii_case("zip")
        || ext.eq_ignore_ascii_case("gz")
        || ext.eq_ignore_ascii_case("7z")
        || ext.eq_ignore_ascii_case("pdf")
        || ext.eq_ignore_ascii_case("woff2")
}

/// 按部件名选择 ZIP 写入选项：已压缩媒体/二进制用 `Stored`，XML/文本等用 `Deflated(level)`。
pub(crate) fn zip_options_for_part(
    name: &str,
    deflate_level: Option<i64>,
) -> zip::write::SimpleFileOptions {
    if is_precompressed_part(name) {
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)
    } else {
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(deflate_level)
    }
}

pub(crate) fn append_to_node(xml: &str, parent: roxmltree::Node<'_, '_>, markup: &str) -> Result<String> {
    append_to_range(xml, parent.range(), markup)
}

/// The complete range of a verified element, from a DOM node or the worksheet stream.
fn append_to_range(xml: &str, bounds: std::ops::Range<usize>, markup: &str) -> Result<String> {
    let original = &xml[bounds.clone()];
    let mut result = xml.to_owned();
    if original.ends_with("/>") {
        let name = crate::xml_scope::tag_qname(original);
        anyhow::ensure!(!name.is_empty(), "无法确定 XML 元素的限定名");
        result.replace_range(bounds.end - 2..bounds.end, &format!(">{markup}</{name}>"));
    } else {
        let close = original.rfind("</").context("XML 元素缺少结束标记")?;
        result.insert_str(bounds.start + close, markup);
    }
    Ok(result)
}

const COMPAT_VERSION_NS: &str = "http://schemas.microsoft.com/office/spreadsheetml/2024/workbookCompatibilityVersion";
const COMPAT_EXTENSION: &str = "{D14903EA-33C4-47F7-8F05-3474C54BE107}";

fn compat_extension<'a>(list: roxmltree::Node<'a, 'a>) -> Option<roxmltree::Node<'a, 'a>> {
    list.children().find(|n| n.has_tag_name("ext")
        && n.tag_name().namespace() == list.tag_name().namespace()
        && n.unqualified_attr("uri").is_some_and(|uri| uri.eq_ignore_ascii_case(COMPAT_EXTENSION)))
}

fn compat_list<'a>(root: roxmltree::Node<'a, 'a>) -> Option<roxmltree::Node<'a, 'a>> {
    root.children().find(|n| n.has_tag_name("extLst") && n.tag_name().namespace() == root.tag_name().namespace())
}

pub(crate) fn compatibility_version_xml(xml: &str) -> u32 {
    if !xml.contains(COMPAT_VERSION_NS) { return 1; }
    let Ok(doc) = roxmltree::Document::parse(xml) else { return 1 };
    compat_list(doc.root_element()).and_then(compat_extension)
        .and_then(|ext| ext.children().find(|n| n.has_tag_name((COMPAT_VERSION_NS, "version"))))
        .and_then(|version| version.unqualified_attr("setVersion")).and_then(|v| v.parse().ok()).unwrap_or(1)
}

pub(crate) fn set_compatibility_version(xml: &mut String, version: u32) -> Result<()> {
    let version = version.max(1);
    if compatibility_version_xml(xml).max(1) == version { return Ok(()); }
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let list = compat_list(root);
    let extension = list.and_then(compat_extension);
    let element = extension.and_then(|ext| ext.children().find(|n| n.has_tag_name((COMPAT_VERSION_NS, "version"))));
    if let Some(node) = element && let Some(attr) = node.unqualified_attr_node("setVersion") {
        // An overlay may lower the version. In that case also lower a now-invalid warning threshold.
        let mut fields = vec![attr.range_value()];
        if let Some(warn) = node.unqualified_attr_node("warnBelowVersion")
            && warn.value().parse::<u32>().is_ok_and(|w| w > version)
        {
            fields.push(warn.range_value());
        }
        fields.sort_by_key(|range| std::cmp::Reverse(range.start));
        let value = version.to_string();
        for range in fields { xml.replace_range(range, &value); }
        return Ok(());
    }
    let markup = format!(r#"<cv:version xmlns:cv="{COMPAT_VERSION_NS}" setVersion="{version}"/>"#);
    if let Some(node) = element {
        xml.replace_range(node.range(), &markup);
    } else if let Some(ext) = extension {
        *xml = append_to_node(xml, ext, &markup)?;
    } else {
        // Bind the main namespace locally even when the workbook uses a named prefix.
        let ns = crate::model::xml_escape(root.tag_name().namespace().unwrap_or(""));
        let ext = format!(r#"<ext xmlns="{ns}" uri="{COMPAT_EXTENSION}">{markup}</ext>"#);
        if let Some(list) = list {
            *xml = append_to_node(xml, list, &ext)?;
        } else {
            *xml = append_to_node(xml, root, &format!(r#"<extLst xmlns="{ns}">{ext}</extLst>"#))?;
        }
    }
    Ok(())
}

/// workbookPr/@date1904：true/1 都算（Excel 写 "1"，有些工具写 "true"）
pub fn read_date1904(path: &Path) -> bool {
    workbook_xml(path).is_some_and(|xml| date1904_xml(&xml))
}

fn workbook_xml(path: &Path) -> Option<String> {
    let name = "xl/workbook.xml";
    let bytes = stage_read_part(path, name)?;
    crate::xlsx::patch_xml_text(&bytes, name).ok().map(|xml| xml.into_owned())
}

/// Find only immediate children in the workbook's namespace. A similarly
/// named extension can carry its own unrelated calculation and date settings.
fn workbook_child_open<'a>(xml: &'a str, name: &str) -> Option<quick_xml::events::BytesStart<'a>> {
    let mut r = Reader::from_str(xml);
    let mut root = false;
    let mut ns = crate::xlsx::sheets::PartNamespace::default();
    loop {
        let event = r.read_event().ok()?;
        let paired = matches!(&event, Event::Start(_));
        match event {
            Event::Start(e) | Event::Empty(e) if !root => {
                if !paired || e.local_name().as_ref() != "workbook" { return None; }
                ns.set_root(&e).ok()?;
                root = true;
            }
            Event::Start(e) | Event::Empty(e) => {
                if e.local_name().as_ref() == name && ns.includes(&e).ok()? {
                    return Some(e);
                }
                if paired { r.read_to_end(e.name()).ok()?; }
            }
            Event::End(_) | Event::Eof => return None,
            _ => {}
        }
    }
}

pub(crate) fn date1904_xml(xml: &str) -> bool {
    workbook_child_open(xml, "workbookPr").is_some_and(|e| {
        e.attributes().flatten().any(|a| a.key.as_ref() == "date1904" &&
            quick_xml::escape::unescape(&a.value).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")))
    })
}

pub(crate) fn set_date1904(xml: &str, is_1904: bool) -> String {
    if date1904_xml(xml) == is_1904 {
        return xml.to_string();
    }
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let root = doc.root_element();
    let mut out = xml.to_owned();
    if let Some(pr) = crate::xml_scope::child(root, "workbookPr") {
        if let Some(attr) = pr.unqualified_attr_node("date1904") {
            if is_1904 {
                out.replace_range(attr.range_value(), "1");
            } else {
                out.replace_range(attr.range(), "");
            }
        } else if is_1904 {
            let at = pr.range().start + 1 + crate::xml_scope::tag_qname(&xml[pr.range()]).len();
            out.insert_str(at, " date1904=\"1\"");
        }
    } else if is_1904 {
        let prefix = crate::xml_scope::tag_prefix(&xml[root.range()]);
        let insert_at = crate::xml_scope::child(root, "fileSharing")
            .or_else(|| crate::xml_scope::child(root, "fileVersion"))
            .map(|n| n.range().end)
            .or_else(|| open_tag_end(xml, root.range().start).map(|i| i + 1));
        if let Some(at) = insert_at.filter(|&i| i < root.range().end) {
            out.insert_str(at, &format!("<{prefix}workbookPr date1904=\"1\"/>"));
        }
    }
    out
}

/// 表名 → zip 内的 worksheet 路径
pub fn sheet_targets(path: &Path) -> Result<HashMap<String, String>> {
    let staged_here = stage_active_for(path);
    if staged_here && let Some(cached) = STAGE_TARGETS.with(|cache| cache.borrow().as_ref()
        .filter(|(owner, _)| owner == path).map(|(_, targets)| targets.clone())) {
        return Ok(cached);
    }
    let workbook = "xl/workbook.xml";
    let relations = "xl/_rels/workbook.xml.rels";
    let (wb_xml_opt, rels_xml_opt) = if staged_here {
        let read = |part| stage_read_part(path, part)
            .map(|bytes| crate::xlsx::patch_xml_text(&bytes,part).map(|xml| xml.into_owned())).transpose();
        (read(workbook)?, read(relations)?)
    } else {
        let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(path)?))?;
        let mut read = |part| zip.index_for_name(part).map(|_| crate::xlsx::read_zip_text(&mut zip,part)).transpose();
        (read(workbook)?, read(relations)?)
    };

    let targets = sheet_targets_xml(wb_xml_opt.as_deref(), rels_xml_opt.as_deref());
    if staged_here && wb_xml_opt.is_some() && rels_xml_opt.is_some() {
        STAGE_TARGETS.with(|cache| *cache.borrow_mut() = Some((path.to_owned(), targets.clone())));
    }
    Ok(targets)
}

pub(crate) fn sheet_targets_xml(wb_xml_opt: Option<&str>, rels_xml_opt: Option<&str>) -> HashMap<String, String> {
    let mut order: Vec<(String, String)> = Vec::new();
    if let Some(xml) = wb_xml_opt
        && let Ok(doc) = roxmltree::Document::parse(xml)
        && let Ok(parent) = crate::xml_scope::sheet_list(&doc)
    {
        for node in crate::xml_scope::sheet_nodes(parent) {
            if let Some(name) = node.unqualified_attr("name").filter(|n| !n.is_empty()) {
                let id = crate::xml_scope::sheet_rid(node).unwrap_or_default();
                order.push((name.to_owned(), id.to_owned()));
            }
        }
    }
    use crate::package_rels as rels;
    let targets: HashMap<String, String> = rels::list(rels_xml_opt.unwrap_or_default())
        .into_iter()
        .filter_map(|rel| rel.part(rels::WORKBOOK).map(|part| (rel.id, part)))
        .collect();
    let mut out = HashMap::new();
    for (i, (name, rid)) in order.iter().enumerate() {
        let p = targets
            .get(rid)
            .cloned()
            .unwrap_or_else(|| format!("xl/worksheets/sheet{}.xml", i + 1));
        out.insert(name.clone(), p);
    }
    out
}

/// 按谓词筛选后重写 zip：不命中的部件直接 raw_copy（零解压、零克隆）；在暂存模式下直接改内存暂存表
pub fn rewrite_zip_where<P, F>(path: &Path, mut pred: P, mut f: F) -> Result<()>
where
    P: FnMut(&str) -> bool,
    F: FnMut(&str, Vec<u8>) -> Vec<u8>,
{
    rewrite_zip_borrowed(path, &mut pred, |name, original| {
        let updated = f(name, original.to_vec());
        Ok((updated != original).then_some(updated))
    })
}

pub(crate) fn rewrite_zip_borrowed(
    path: &Path,
    mut pred: impl FnMut(&str) -> bool,
    mut update: impl FnMut(&str, &[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<()> {
    if stage_active_for(path) {
        let names = stage_entries(path);
        for name in names {
            if !pred(&name) {
                continue;
            }
            let original = match staged_shared_at(path, &name) {
                Some(Some(body)) => body,
                Some(None) => continue,
                None => {
                    let buf = stage_read_disk_part(path, &name)
                        .with_context(|| format!("无法读取待更新的 ZIP 部件 {name}"))?;
                    std::rc::Rc::new(buf)
                }
            };
            if let Some(updated) = update(&name, &original)? {
                stage_put(&name, updated);
            }
        }
        return Ok(());
    }
    let file = std::fs::File::open(path).with_context(|| format!("打开 {}", path.display()))?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
    let mut any_match = false;
    for i in 0..zip.len() {
        let name = zip.by_index_raw(i)?.name()?.into_owned();
        if pred(&name) {
            any_match = true;
            break;
        }
    }
    if !any_match {
        return Ok(());
    }
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let (out, tmp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    let mut any_changed = false;
    {
        let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, out));
        for i in 0..zip.len() {
            let name = zip
                .name_for_index(i)
                .context("缺少 ZIP 条目名")??
                .into_owned();
            if !pred(&name) {
                let e = zip.by_index_raw(i)?;
                zw.raw_copy_file(e)?;
                continue;
            }
            let buf = {
                let mut e = zip.by_index(i)?;
                crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES)?
            };
            if let Some(updated) = update(&name, &buf)? {
                any_changed = true;
                let opts = zip_options_for_part(&name, Some(4));
                let updated = crate::xml_legal::clean_part(&name, &updated);
                zw.start_file(name.as_str(), opts)?;
                zw.write_all(&updated)?;
            } else {
                zw.raw_copy_file(zip.by_index_raw(i)?)?;
            }
        }
        zw.finish()?.flush()?;
    }
    drop(zip);
    if any_changed {
        #[cfg(unix)]
        std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions())?;
        persist_staged(tmp, path)?;
    }
    Ok(())
}

// Worksheet patchers read the original entry by reference and allocate only the replacement.
fn rewrite_sheet_xml<T>(
    path: &Path, sheets: &std::collections::HashMap<String, T>,
    transform: impl Fn(&str, &T) -> String,
) -> Result<()> {
    rewrite_zip_borrowed(path, |name| sheets.contains_key(name), |name, buf| {
        let xml = crate::xlsx::patch_xml_text(buf, name)?;
        let updated = transform(&xml, &sheets[name]);
        Ok((updated.as_str() != xml.as_ref()).then(|| updated.into_bytes()))
    })
}

/// Inner row bytes and the offset just after the direct worksheet grid.
/// Only a matching XML element may delimit the header, rows and footer.
fn worksheet_grid(xml: &str) -> Result<Option<(std::ops::Range<usize>, usize)>> {
    use quick_xml::{NsReader, name::ResolveResult};

    let input = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bom = xml.len() - input.len();
    let mut reader = NsReader::from_str(input);
    let mut root = None;
    loop {
        let (ns, event) = reader.read_resolved_event()?;
        let uri = match ns {
            ResolveResult::Bound(n) => n.0,
            ResolveResult::Unbound | ResolveResult::Unknown(_) => "",
        };
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(tag) if root.is_none() => {
                root = Some((tag.name().as_ref().to_owned(), uri.to_owned()));
            }
            Event::Start(tag) | Event::Empty(tag) => {
                let Some((root_name, root_uri)) = &root else { return Ok(None) };
                let same_ns = root_uri == uri && (!uri.is_empty()
                    || prefix_of_qname(tag.name().as_ref()) == prefix_of_qname(root_name));
                if !same_ns || tag.local_name().as_ref() != "sheetData" {
                    if !empty {
                        reader.read_to_end(tag.name())?;
                    }
                    continue;
                }
                let from = bom + reader.buffer_position() as usize;
                if empty {
                    return Ok(Some((from..from, from)));
                }
                // A large ordinary grid need not be tokenized. A marker inside a
                // comment / CDATA / PI, or nested in a footer extension, cannot
                // establish a boundary. Fall back to the reader in ambiguous XML.
                if xml.len() >= 64 * 1024 {
                    let close = format!("</{}>", tag.name().as_ref());
                    if let Some(rel) = xml[from..].rfind(&close) {
                        let to = from + rel;
                        let end = to + close.len();
                        let tail = &xml[end..];
                        if !tail.contains("-->") && !tail.contains("]]>") && !tail.contains("?>")
                            && let Some(at) = find_root_child_insert_pos(xml, "", &[], end)
                            && xml[at..].starts_with(&format!("</{root_name}>"))
                        {
                            return Ok(Some((from..to, end)));
                        }
                    }
                }
                let span = reader.read_to_end(tag.name())?;
                return Ok(Some((from..bom + span.end as usize, bom + reader.buffer_position() as usize)));
            }
            Event::End(_) | Event::Eof => return Ok(None),
            _ => {}
        }
    }
}

/// Worksheet-level setters only need the metadata surrounding sheetData. Keep
/// the original row bytes out of their temporary strings and equality checks.
fn rewrite_sheet_metadata<T>(
    path: &Path,
    sheets: &std::collections::HashMap<String, T>,
    transform: impl Fn(&str, &T) -> Result<String>,
) -> Result<()> {
    rewrite_zip_borrowed(
        path,
        |name| sheets.contains_key(name),
        |name, bytes| transform_worksheet(name, bytes, true, |xml| transform(xml, &sheets[name])),
    )
}

pub(crate) fn transform_worksheet(
    name: &str,
    bytes: &[u8],
    metadata_only: bool,
    transform: impl FnOnce(&str) -> Result<String>,
) -> Result<Option<Vec<u8>>> {
    let xml = crate::xlsx::patch_xml_text(bytes, name)?;
    if metadata_only
        && xml.len() >= 64 * 1024
        && let Some((body, _)) = worksheet_grid(&xml)?
        && !body.is_empty()
    {
        let shell = [&xml[..body.start], &xml[body.end..]].concat();
        let metadata = transform(&shell)?;
        if metadata == shell {
            return Ok(None);
        }
        let (slot, _) = worksheet_grid(&metadata)?.context("metadata patch removed sheetData")?;
        anyhow::ensure!(
            slot.is_empty(),
            "metadata patch generated unexpected worksheet cells"
        );
        let mut result = Vec::with_capacity(metadata.len() + body.len());
        result.extend_from_slice(&metadata.as_bytes()[..slot.start]);
        result.extend_from_slice(&xml.as_bytes()[body]);
        result.extend_from_slice(&metadata.as_bytes()[slot.end..]);
        return Ok(Some(result));
    }
    let updated = transform(&xml)?;
    Ok((updated.as_str() != xml.as_ref()).then(|| updated.into_bytes()))
}

/// 重写 zip：对每个 entry 调用 f，返回新内容
pub fn rewrite_zip<F>(path: &Path, f: F) -> Result<()>
where
    F: FnMut(&str, Vec<u8>) -> Vec<u8>,
{
    rewrite_zip_where(path, |_| true, f)
}

// ---------------------------------------------------------------------------
// 条件格式
// ---------------------------------------------------------------------------

/// Ids below 164 name built-in formats, 0 being General. A dxf carries its own code, so the id
/// only has to be a custom one that is the same for the same code.
fn dxf_num_fmt_id(code: &str) -> u32 {
    let hash = code.bytes().fold(0x811C_9DC5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    164 + hash % 32_000
}

pub fn dxf_xml(d: &crate::cf::Dxf) -> String {
    let mut out = String::from("<dxf>");
    if d.bold || d.italic || d.color.is_some() || d.font.is_some() {
        out.push_str("<font>");
        if d.bold {
            out.push_str("<b/>");
        }
        if d.italic {
            out.push_str("<i/>");
        }
        if let Some(c) = d.color {
            out.push_str(&format!("<color rgb=\"FF{:02X}{:02X}{:02X}\"/>", c[0], c[1], c[2]));
        }
        if let Some(f) = &d.font {
            out.push_str(&format!("<name val=\"{}\"/>", crate::xml_text::attr(f)));
        }
        out.push_str("</font>");
    }
    // CT_Dxf is a sequence: font, numFmt, fill, border.
    if let Some(code) = &d.num_fmt {
        out.push_str(&format!(
            "<numFmt numFmtId=\"{}\" formatCode=\"{}\"/>",
            dxf_num_fmt_id(code),
            crate::xml_text::attr(code)
        ));
    }
    if let Some(f) = d.fill {
        out.push_str(&format!(
            "<fill><patternFill patternType=\"solid\"><bgColor rgb=\"FF{:02X}{:02X}{:02X}\"/></patternFill></fill>",
            f[0], f[1], f[2]
        ));
    }
    if let Some(b) = &d.border {
        // 四边各自写各自的 style/颜色，不再拿最后一条套满四边
        let mut border = String::from("<border>");
        for (i, tag) in ["left", "right", "top", "bottom"].iter().enumerate() {
            if let Some((style, color)) = &b.sides[i] {
                border.push_str(&format!(
                    "<{tag} style=\"{s}\"><color rgb=\"FF{:02X}{:02X}{:02X}\"/></{tag}>",
                    color[0],
                    color[1],
                    color[2],
                    s = crate::xml_text::attr(style)
                ));
            }
        }
        border.push_str("</border>");
        out.push_str(&border);
    }
    out.push_str("</dxf>");
    out
}

fn range_sqref(r: &(u32, u32, u32, u32)) -> String {
    format!(
        "{}{}:{}{}",
        crate::model::col_label(r.1),
        r.0 + 1,
        crate::model::col_label(r.3),
        r.2 + 1
    )
}

pub(crate) mod cf_bars;

fn cfvo_xml(c: &crate::cf::Cfvo, formula_names: &crate::FormulaNames) -> String {
    use crate::cf::CfvoKind;
    let mut xml = match c.kind {
        CfvoKind::Min => "<cfvo type=\"min\"/>".to_string(),
        CfvoKind::Max => "<cfvo type=\"max\"/>".to_string(),
        CfvoKind::Formula => {
            let f = crate::add_fn_prefixes_with_names(c.formula.trim_start_matches('='), formula_names);
            format!("<cfvo type=\"formula\" val=\"{}\"/>", crate::xml_text::attr(&f))
        }
        _ => format!("<cfvo type=\"{}\" val=\"{}\"/>", c.type_name(), crate::model::format_number(c.val)),
    };
    if c.exclusive {
        xml.insert_str(5, " gte=\"0\"");
    }
    xml
}

/// 按 Excel 的 priority 语义写出：priority 原样保留（0 的补号），
/// 同表内按 priority 升序排列，XML 顺序不再是求值依据。
pub fn cf_blocks_xml(blocks: &[crate::cf::CfBlock]) -> String {
    cf_blocks_xml_with_tables(blocks, &crate::FormulaNames::default())
}

pub(crate) fn cf_blocks_xml_with_tables(blocks: &[crate::cf::CfBlock], formula_names: &crate::FormulaNames) -> String {
    use crate::cf::CfKind;
    let mut out = String::new();
    // 先给所有规则一个最终 priority（未指定的按出现顺序补）
    let mut next = 1u32;
    let mut used: Vec<u32> = blocks
        .iter()
        .flat_map(|b| b.rules.iter().map(|r| r.priority).filter(|p| *p > 0))
        .collect();
    used.sort_unstable();
    let mut assign: Vec<Vec<u32>> = Vec::new();
    for b in blocks {
        let mut v = Vec::new();
        for r in b.rules.iter() {
            if r.priority > 0 {
                v.push(r.priority);
            } else {
                while used.contains(&next) {
                    next += 1;
                }
                used.push(next);
                v.push(next);
            }
        }
        assign.push(v);
    }
    // 块与块内规则都按 priority 升序（Excel 的存储顺序）
    let mut block_order: Vec<usize> = (0..blocks.len()).collect();
    block_order.sort_by_key(|i| assign[*i].iter().copied().min().unwrap_or(u32::MAX));
    for bi in block_order {
        let b = &blocks[bi];
        if b.ranges.is_empty() || b.rules.is_empty() {
            continue;
        }
        let mut rule_order: Vec<usize> = (0..b.rules.len()).collect();
        rule_order.sort_by_key(|i| assign[bi][*i]);
        let sqref: Vec<String> = b.ranges.iter().map(range_sqref).collect();
        let pivot_attr = if b.pivot { " pivot=\"1\"" } else { "" };
        out.push_str(&format!("<conditionalFormatting sqref=\"{}\"{pivot_attr}>", sqref.join(" ")));
        for ri in rule_order {
            let rule = &b.rules[ri];
            let prio = assign[bi][ri];
            let stop = if rule.stop { " stopIfTrue=\"1\"" } else { "" };
            match &rule.kind {
                CfKind::CellIs { op, a, b: b2, dxf } => {
                    let opname = match op {
                        crate::cf::CfOp::Less => "lessThan",
                        crate::cf::CfOp::LessEq => "lessThanOrEqual",
                        crate::cf::CfOp::Equal => "equal",
                        crate::cf::CfOp::NotEqual => "notEqual",
                        crate::cf::CfOp::GreaterEq => "greaterThanOrEqual",
                        crate::cf::CfOp::Greater => "greaterThan",
                        crate::cf::CfOp::Between => "between",
                        crate::cf::CfOp::NotBetween => "notBetween",
                    };
                    out.push_str(&format!(
                        "<cfRule type=\"cellIs\" operator=\"{opname}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}>"
                    ));
                    let fa = crate::add_fn_prefixes_with_names(a.trim_start_matches('='), formula_names);
                    out.push_str(&format!("<formula>{}</formula>", crate::xml_text::text(&fa)));
                    if matches!(op, crate::cf::CfOp::Between | crate::cf::CfOp::NotBetween) {
                        let fb = crate::add_fn_prefixes_with_names(b2.trim_start_matches('='), formula_names);
                        out.push_str(&format!("<formula>{}</formula>", crate::xml_text::text(&fb)));
                    }
                    out.push_str("</cfRule>");
                }
                CfKind::Text { contains, dxf } => {
                    out.push_str(&format!(
                        "<cfRule type=\"containsText\" operator=\"containsText\" text=\"{}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}>",
                        crate::xml_text::attr(contains)
                    ));
                    let anchor = b.ranges.first().map(|r| format!("{}{}", crate::model::col_label(r.1), r.0 + 1)).unwrap_or_else(|| "A1".into());
                    let fml_text = crate::xml_text::text(&contains.replace('"', "\"\""));
                    out.push_str(&format!(
                        "<formula>NOT(ISERROR(SEARCH(\"{}\",{})))</formula>",
                        fml_text,
                        anchor
                    ));
                    out.push_str("</cfRule>");
                }
                CfKind::TextMatch { op, text, dxf } => {
                    let ty = op.ooxml_type();
                    let oper = op.ooxml_operator();
                    let anchor = b.ranges.first().map(|r| format!("{}{}", crate::model::col_label(r.1), r.0 + 1)).unwrap_or_else(|| "A1".into());
                    let fml_text = crate::xml_text::text(&text.replace('"', "\"\""));
                    let clean_len = text.chars().filter(|&c| !crate::model::is_illegal_xml_char(c)).count();
                    let fml = match op {
                        crate::cf::TextOp::Contains => format!("NOT(ISERROR(SEARCH(\"{}\",{})))", fml_text, anchor),
                        crate::cf::TextOp::NotContains => format!("ISERROR(SEARCH(\"{}\",{}))", fml_text, anchor),
                        crate::cf::TextOp::BeginsWith => format!("LEFT({},{})= \"{}\"", anchor, clean_len, fml_text),
                        crate::cf::TextOp::EndsWith => format!("RIGHT({},{})=\"{}\"", anchor, clean_len, fml_text),
                    };
                    out.push_str(&format!(
                        "<cfRule type=\"{ty}\" operator=\"{oper}\" text=\"{}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}><formula>{fml}</formula></cfRule>",
                        crate::xml_text::attr(text)
                    ));
                }
                CfKind::TimePeriod { period, dxf } => {
                    let tp = period.as_ooxml();
                    let anchor = b.ranges.first().map(|r| format!("{}{}", crate::model::col_label(r.1), r.0 + 1)).unwrap_or_else(|| "A1".into());
                    let fml = match period {
                        crate::cf::TimePeriod::Today => format!("FLOOR({anchor},1)=TODAY()"),
                        crate::cf::TimePeriod::Yesterday => format!("FLOOR({anchor},1)=TODAY()-1"),
                        crate::cf::TimePeriod::Tomorrow => format!("FLOOR({anchor},1)=TODAY()+1"),
                        crate::cf::TimePeriod::Last7Days => {
                            format!("AND(TODAY()-FLOOR({anchor},1)<=6,FLOOR({anchor},1)<=TODAY())")
                        }
                        crate::cf::TimePeriod::ThisWeek => format!(
                            "AND(TODAY()-ROUNDDOWN({anchor},0)<=WEEKDAY(TODAY())-1,ROUNDDOWN({anchor},0)-TODAY()<=7-WEEKDAY(TODAY()))"
                        ),
                        crate::cf::TimePeriod::LastWeek => format!(
                            "AND(TODAY()-ROUNDDOWN({anchor},0)<=WEEKDAY(TODAY())+6,TODAY()-ROUNDDOWN({anchor},0)>=WEEKDAY(TODAY()))"
                        ),
                        crate::cf::TimePeriod::NextWeek => format!(
                            "AND(ROUNDDOWN({anchor},0)-TODAY()>(7-WEEKDAY(TODAY())),ROUNDDOWN({anchor},0)-TODAY()<(15-WEEKDAY(TODAY())))"
                        ),
                        crate::cf::TimePeriod::ThisMonth => {
                            format!("AND(MONTH({anchor})=MONTH(TODAY()),YEAR({anchor})=YEAR(TODAY()))")
                        }
                        crate::cf::TimePeriod::LastMonth => format!(
                            "AND(MONTH({anchor})=MONTH(DATE(YEAR(TODAY()),MONTH(TODAY())-1,1)),YEAR({anchor})=YEAR(DATE(YEAR(TODAY()),MONTH(TODAY())-1,1)))"
                        ),
                        crate::cf::TimePeriod::NextMonth => format!(
                            "AND(MONTH({anchor})=MONTH(DATE(YEAR(TODAY()),MONTH(TODAY())+1,1)),YEAR({anchor})=YEAR(DATE(YEAR(TODAY()),MONTH(TODAY())+1,1)))"
                        ),
                    };
                    out.push_str(&format!(
                        "<cfRule type=\"timePeriod\" timePeriod=\"{tp}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}><formula>{}</formula></cfRule>",
                        crate::xml_text::text(&fml)
                    ));
                }
                CfKind::Blanks { blank, dxf } => {
                    let ty = if *blank { "containsBlanks" } else { "notContainsBlanks" };
                    let anchor = b.ranges.first().map(|r| format!("{}{}", crate::model::col_label(r.1), r.0 + 1)).unwrap_or_else(|| "A1".into());
                    let fml = if *blank {
                        format!("LEN(TRIM({anchor}))=0")
                    } else {
                        format!("LEN(TRIM({anchor}))&gt;0")
                    };
                    out.push_str(&format!(
                        "<cfRule type=\"{ty}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}><formula>{fml}</formula></cfRule>"
                    ));
                }
                CfKind::Errors { error, dxf } => {
                    let ty = if *error { "containsErrors" } else { "notContainsErrors" };
                    let anchor = b.ranges.first().map(|r| format!("{}{}", crate::model::col_label(r.1), r.0 + 1)).unwrap_or_else(|| "A1".into());
                    let fml = if *error {
                        format!("ISERROR({anchor})")
                    } else {
                        format!("NOT(ISERROR({anchor}))")
                    };
                    out.push_str(&format!(
                        "<cfRule type=\"{ty}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}><formula>{fml}</formula></cfRule>"
                    ));
                }
                CfKind::Dup { unique, dxf } => {
                    let ty = if *unique { "uniqueValues" } else { "duplicateValues" };
                    out.push_str(&format!(
                        "<cfRule type=\"{ty}\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}/>"
                    ));
                }
                CfKind::Top { top, n, percent, dxf } => {
                    out.push_str(&format!(
                        "<cfRule type=\"top10\" dxfId=\"{dxf}\" priority=\"{prio}\" rank=\"{n}\" bottom=\"{}\" percent=\"{}\"{stop}/>",
                        if *top { 0 } else { 1 },
                        if *percent { 1 } else { 0 }
                    ));
                }
                CfKind::Avg {
                    above,
                    dxf,
                    equal,
                    std_dev,
                } => {
                    out.push_str(&format!(
                        "<cfRule type=\"aboveAverage\" dxfId=\"{dxf}\" priority=\"{prio}\" aboveAverage=\"{}\"",
                        u8::from(*above)
                    ));
                    if *equal {
                        out.push_str(" equalAverage=\"1\"");
                    }
                    if *std_dev != 0 {
                        out.push_str(&format!(" stdDev=\"{std_dev}\""));
                    }
                    out.push_str(&format!("{stop}/>"));
                }
                CfKind::Expr { formula, dxf } => {
                    let f = crate::add_fn_prefixes_with_names(formula.trim_start_matches('='), formula_names);
                    out.push_str(&format!(
                        "<cfRule type=\"expression\" dxfId=\"{dxf}\" priority=\"{prio}\"{stop}><formula>{}</formula></cfRule>",
                        crate::xml_text::text(&f)
                    ));
                }
                CfKind::Scale { points } => {
                    out.push_str(&format!("<cfRule type=\"colorScale\" priority=\"{prio}\"{stop}><colorScale>"));
                    // schema：先全部 <cfvo>，再全部 <color>，不能交错
                    for (v, _) in points.iter() {
                        out.push_str(&cfvo_xml(v, formula_names));
                    }
                    for (_, c) in points.iter() {
                        out.push_str(&format!(
                            "<color rgb=\"FF{:02X}{:02X}{:02X}\"/>",
                            c[0], c[1], c[2]
                        ));
                    }
                    out.push_str("</colorScale></cfRule>");
                }
                CfKind::IconSet { set, reverse, thresholds, show_value } => {
                    out.push_str(&format!(
                        "<cfRule type=\"iconSet\" priority=\"{prio}\"{stop}><iconSet iconSet=\"{}\"{} showValue=\"{}\">",
                        crate::xml_text::attr(set),
                        if *reverse { " reverse=\"1\"" } else { "" },
                        if *show_value { 1 } else { 0 }
                    ));
                    for t in thresholds.iter() {
                        out.push_str(&cfvo_xml(t, formula_names));
                    }
                    out.push_str("</iconSet></cfRule>");
                }
                CfKind::Bar { color, neg_color, min, max, show_value } => {
                    let negative = cf_bars::color_tag(*neg_color);
                    let sv = if *show_value { "" } else { " showValue=\"0\"" };
                    out.push_str(&format!("<cfRule type=\"dataBar\" priority=\"{prio}\"{stop}><dataBar{sv}{negative}>"));
                    out.push_str(&cfvo_xml(min, formula_names));
                    out.push_str(&cfvo_xml(max, formula_names));
                    out.push_str(&format!("<color rgb=\"FF{:02X}{:02X}{:02X}\"/>", color[0], color[1], color[2]));
                    out.push_str("</dataBar></cfRule>");
                }
            }
        }
        out.push_str("</conditionalFormatting>");
    }
    out
}

/// 去掉一段 XML 里的 <conditionalFormatting>（或 `<x:conditionalFormatting>`）块，不误删 `<x14:conditionalFormatting>`
pub fn strip_cf(xml: &str) -> String {
    let pfx = worksheet_root_prefix(xml);
    strip_tag_for_prefix(xml, "conditionalFormatting", pfx)
}

/// 把条件格式块插到 worksheet 里正确的位置（mergeCells 之后、dataValidations 之前），支持 `<x:worksheet>` 等命名空间前缀；
/// 同时保留原有 `<cfRule><extLst><ext><x14:id>` GUID 关联并同步根 `<extLst>` 内配对的 `<x14:conditionalFormatting>` `<xm:sqref>`。
pub fn insert_cf(xml: &str, blocks_xml: &str) -> String {
    try_insert_cf(xml, blocks_xml).unwrap_or_else(|_| xml.to_owned())
}

pub(crate) fn try_insert_cf(xml: &str, blocks_xml: &str) -> Result<String> {
    let pfx = worksheet_root_prefix(xml);
    let old_links = extract_main_cf_id_links(xml, pfx);
    let stripped = strip_cf(xml);
    if blocks_xml.is_empty() {
        if old_links.is_empty() {
            return Ok(stripped);
        }
        let removed: std::collections::HashSet<String> = old_links
            .into_iter()
            .map(|l| l.guid.to_ascii_uppercase())
            .collect();
        return Ok(sync_paired_x14_cf_guids(&stripped, &HashMap::new(), &removed));
    }
    let (fragment, mut bars) = cf_bars::collect(blocks_xml)?;
    let mut blocks_out = apply_xml_prefix(&fragment, pfx);
    let mut matched_sqrefs: HashMap<String, String> = HashMap::new();
    let mut removed_guids: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !old_links.is_empty() || !bars.is_empty() {
        blocks_out = reattach_cf_id_links(
            &blocks_out,
            pfx,
            &old_links,
            &mut bars,
            &mut matched_sqrefs,
            &mut removed_guids,
        );
    }
    const AFTER_CF: &[&str] = &[
        "dataValidations",
        "hyperlinks",
        "printOptions",
        "pageMargins",
        "pageSetup",
        "headerFooter",
        "rowBreaks",
        "colBreaks",
        "customProperties",
        "cellWatches",
        "ignoredErrors",
        "smartTags",
        "drawing",
        "legacyDrawing",
        "drawingHF",
        "picture",
        "oleObjects",
        "controls",
        "webPublishItems",
        "tableParts",
        "extLst",
    ];
    let at = find_worksheet_insert_pos(&stripped, pfx, AFTER_CF);
    let mut out = String::with_capacity(stripped.len() + blocks_out.len());
    out.push_str(&stripped[..at]);
    out.push_str(&blocks_out);
    out.push_str(&stripped[at..]);
    if !matched_sqrefs.is_empty() || !removed_guids.is_empty() {
        out = sync_paired_x14_cf_guids(&out, &matched_sqrefs, &removed_guids);
    }
    if !bars.is_empty() {
        return cf_bars::merge(&out, bars);
    }
    Ok(out)
}

/// Keep the old XML verbatim, including any formatting we do not model.
pub(crate) fn append_dxfs(xml: &str, saved: usize, new: &[crate::cf::Dxf]) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let list = root.children()
        .find(|n| n.has_tag_name("dxfs") && n.tag_name().namespace() == ns)
        .context("样式表缺少原有的差异格式列表")?;
    let count = list.children()
        .filter(|n| n.has_tag_name("dxf") && n.tag_name().namespace() == ns)
        .count();
    anyhow::ensure!(count == saved, "原有差异格式索引不一致，无法安全追加格式");
    let prefix = root_element_prefix(&xml[list.range()], "dxfs");
    let mut markup = String::new();
    for dxf in new {
        markup.push_str(&dxf_xml(dxf));
    }
    let mut updated = append_to_node(xml, list, &apply_xml_prefix(&markup, prefix))?;
    if let Some(attr) = list.unqualified_attr_node("count") {
        updated.replace_range(attr.range_value(), &(saved + new.len()).to_string());
    }
    Ok(updated)
}

/// 用我们的 dxf 全表替换 styles.xml 里的 <dxfs>（支持 `<x:styleSheet>` 前缀）
pub fn replace_dxfs(xml: &str, dxfs: &[crate::cf::Dxf]) -> String {
    let pfx = stylesheet_root_prefix(xml);
    let mut raw_body = String::from("<dxfs count=\"");
    raw_body.push_str(&dxfs.len().to_string());
    raw_body.push_str("\">");
    for d in dxfs {
        raw_body.push_str(&dxf_xml(d));
    }
    raw_body.push_str("</dxfs>");
    let body = apply_xml_prefix(&raw_body, pfx);

    // 1) 先摘掉旧段：umya 写出来的 styles.xml 里 dxfs 就排在 <extLst> 后面，
    //    只做「原地替换」会把它留在非法位置（CT_Stylesheet 要求 dxfs 在
    //    tableStyles / colors / extLst 之前），Excel 会直接判整个包损坏。
    let rest = strip_tag_for_prefix(xml, "dxfs", pfx);

    // A nested xf/extLst is not the styleSheet's extension list.
    let anchor = find_root_child_insert_pos(&rest, pfx, &["tableStyles", "colors", "extLst"], 0);
    match anchor {
        Some(k) => {
            let mut out = String::with_capacity(rest.len() + body.len());
            out.push_str(&rest[..k]);
            out.push_str(&body);
            out.push_str(&rest[k..]);
            out
        }
        None => xml.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_file_that_is_busy_for_a_moment_is_still_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        std::fs::write(&path, b"old").unwrap();
        let staged = || {
            let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            file.write_all(b"new").unwrap();
            file
        };
        // Reading is shared, replacing is not, like a virus scanner does it.
        let scan = || std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();

        let held = scan();
        assert!(persist_staged(staged(), &path).is_err(), "held for good");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        drop(held);

        let held = scan();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(held);
        });
        persist_staged(staged(), &path).unwrap();
        release.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn calc_iteration_count_is_clamped_to_excel_limit() {
        let count = |attr: &str| {
            calc_iteration_xml(&format!(r#"<workbook><calcPr iterate="1" {attr}/></workbook>"#))
                .map(|(_, n, _)| n)
        };
        assert_eq!(count(r#"iterateCount="4294967295""#), Some(32_767));
        assert_eq!(count(r#"maxIterations="10000000""#), Some(32_767));
        assert_eq!(count(r#"iterateCount="0""#), Some(1));
        assert_eq!(count(r#"iterateCount="250""#), Some(250));
    }
    use std::io::Read;

    #[test]
    fn filter_database_tracks_moved_range_in_the_correct_sheet_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("filter.xlsx");
        let mut wb = crate::Workbook::new_blank();
        crate::xlsx::save(&path, &wb).unwrap();
        let xml = r#"<workbook><definedNames><definedName name="_xlnm._FilterDatabase" localSheetId="0">Prior!$A$1:$A$3</definedName><definedName name="_xlnm._FilterDatabase" localSheetId="1">Other!$C$1:$C$2</definedName></definedNames></workbook>"#;
        append_entry(&path, "xl/workbook.xml", xml.as_bytes()).unwrap();
        wb.sheets[0].name = "本期'&".into();
        wb.sheets[0].filter_dirty = true;
        wb.sheets[0].filter = Some(crate::sort_filter::Filter {
            range: (1, 1, 3, 1),
            ..Default::default()
        });
        update_filter_database_ranges(&path, &wb).unwrap();
        let bytes = crate::fixups::read_part(&path, "xl/workbook.xml").unwrap();
        let doc = roxmltree::Document::parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
        let names: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("definedName"))
            .map(|n| n.text().unwrap())
            .collect();
        assert_eq!(names, ["'本期''&'!$B$2:$B$4", "Other!$C$1:$C$2"]);
    }

    #[test]
    fn staged_sheet_targets_follow_metadata_replacements_deletions_and_new_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sheets.xlsx");
        crate::xlsx::save(&path, &crate::Workbook::new_blank()).unwrap();
        let workbook = "xl/workbook.xml";
        let rels = "xl/_rels/workbook.xml.rels";
        begin_stage_for(&path);
        let original = sheet_targets(&path).unwrap();
        let w = String::from_utf8(crate::fixups::read_part(&path, workbook).unwrap()).unwrap();
        stage_put(workbook, w.replace("Sheet1", "Renamed").into_bytes());
        let renamed = sheet_targets(&path).unwrap();
        assert_eq!(renamed.get("Renamed"), original.get("Sheet1"));
        let r = String::from_utf8(crate::fixups::read_part(&path, rels).unwrap()).unwrap();
        stage_put(rels, r.replace("sheet1.xml", "changed.xml").into_bytes());
        assert!(sheet_targets(&path).unwrap()["Renamed"].ends_with("/changed.xml"));
        stage_del(workbook);
        assert!(sheet_targets(&path).unwrap().is_empty());
        clear_stage();
        assert_eq!(sheet_targets(&path).unwrap(), original);
    }

    #[test]
    fn staged_edits_and_raw_copies_preserve_compressed_bytes_and_last_write() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.zip");
        let output = dir.path().join("output.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&source).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated).compression_level(Some(1));
        zip.start_file("source", opts).unwrap();
        zip.write_all(&vec![b'a'; 64 * 1024]).unwrap();
        zip.finish().unwrap();
        std::fs::copy(&source, &output).unwrap();

        begin_stage_for(&output);
        stage_raw_copy("source", "renamed");
        stage_raw_copy("source", "patched");
        append_entry(&output, "patched", b"latest").unwrap();
        stage_raw_copy("source", "removed");
        remove_entry(&output, "removed").unwrap();
        commit_stage_with_raw_copies(&output, &source).unwrap();

        let compressed = |path: &Path, name: &str| {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            let mut bytes = Vec::new();
            zip.by_index_raw(zip.index_for_name(name).unwrap()).unwrap().read_to_end(&mut bytes).unwrap();
            bytes
        };
        assert_eq!(compressed(&output, "renamed"), compressed(&source, "source"));
        assert_eq!(crate::fixups::read_part_file(&output, "patched").unwrap(), b"latest");
        assert!(crate::fixups::read_part_file(&output, "removed").is_none());
    }

    #[test]
    fn strips_and_reinserts_cf() {
        let xml = r#"<worksheet><sheetData/><mergeCells count="1"><mergeCell ref="A1:B2"/></mergeCells><conditionalFormatting sqref="A1"><cfRule type="cellIs" priority="1"/></conditionalFormatting><pageMargins/></worksheet>"#;
        let out = insert_cf(xml, "<conditionalFormatting sqref=\"C1\"><cfRule type=\"cellIs\" priority=\"1\"/></conditionalFormatting>");
        assert_eq!(out.matches("conditionalFormatting").count(), 2, "应只剩新加的一对标签");
        assert!(out.find("<mergeCells").unwrap() < out.find("<conditionalFormatting").unwrap());
        assert!(out.find("<conditionalFormatting").unwrap() < out.find("<pageMargins").unwrap());
    }

    #[test]
    fn dxf_rendering() {
        let d = crate::cf::Dxf { bold: true, color: Some([156, 0, 6]), fill: Some([255, 199, 206]), ..Default::default() };
        let x = dxf_xml(&d);
        assert!(x.contains("<b/>"));
        assert!(x.contains("FF9C0006"));
        assert!(x.contains("FFFFC7CE"));
    }

    /// Excel repairs the file when the parts of a dxf are out of order, and reads id 0 as General.
    #[test]
    fn dxf_parts_are_in_schema_order_with_a_custom_number_format_id() {
        let d = crate::cf::Dxf {
            bold: true,
            fill: Some([255, 255, 0]),
            num_fmt: Some("0.00".into()),
            border: Some(crate::cf::DxfBorder { sides: std::array::from_fn(|_| Some(("thin".into(), [1, 2, 3]))) }),
            ..Default::default()
        };
        let x = dxf_xml(&d);
        let at = |tag: &str| x.find(tag).unwrap_or_else(|| panic!("{tag} missing in {x}"));
        assert!(at("<font>") < at("<numFmt") && at("<numFmt") < at("<fill>") && at("<fill>") < at("<border"), "{x}");
        let id: u32 = x.split("numFmtId=\"").nth(1).unwrap().split('"').next().unwrap().parse().unwrap();
        assert!(id >= 164, "{x}");
        assert_eq!(x, dxf_xml(&d.clone()));
        assert_ne!(dxf_num_fmt_id("0.00"), dxf_num_fmt_id("0.0%"));
    }

    #[test]
    fn appending_dxfs_keeps_existing_prefixed_entries_intact() {
        let original = r#"<s:dxf><s:border><s:diagonal style="thin"/></s:border></s:dxf>"#;
        let xml = format!(r#"<s:styleSheet xmlns:s="urn:sheet"><s:dxfs count="2">{original}{original}</s:dxfs></s:styleSheet>"#);
        let added = crate::cf::Dxf { bold: true, ..Default::default() };
        let out = append_dxfs(&xml, 2, &[added]).unwrap();
        assert_eq!(out.matches(original).count(), 2);
        let doc = roxmltree::Document::parse(&out).unwrap();
        let list = doc.root_element().first_element_child().unwrap();
        assert_eq!(list.attribute("count"), Some("3"));
        assert_eq!(list.children().filter(|n| n.has_tag_name(("urn:sheet", "dxf"))).count(), 3);
        assert!(list.descendants().any(|n| n.has_tag_name(("urn:sheet", "b"))));
    }

    #[test]
    fn replaces_dxfs_section() {
        let xml = r#"<styleSheet><cellStyles/><dxfs count="1"><dxf/></dxfs><tableStyles/></styleSheet>"#;
        let out = replace_dxfs(xml, &[crate::cf::Dxf { fill: Some([1, 2, 3]), ..Default::default() }]);
        assert!(out.contains("count=\"1\""));
        assert!(out.contains("FF010203"));
        assert_eq!(out.matches("<dxfs").count(), 1);
        assert!(out.find("<dxfs").unwrap() < out.find("<tableStyles").unwrap());
    }
}

// ---------------------------------------------------------------------------
// 数据验证
// ---------------------------------------------------------------------------

pub fn dv_xml(list: &[crate::dv::DataValidation]) -> String {
    dv_xml_with_tables(list, &crate::FormulaNames::default())
}

pub(crate) fn dv_xml_with_tables(list: &[crate::dv::DataValidation], formula_names: &crate::FormulaNames) -> String {
    use crate::dv::DvKind;
    let list: Vec<&crate::dv::DataValidation> = list
        .iter()
        .filter(|d| !d.is_empty_rule() && !d.ranges.is_empty())
        .collect();
    if list.is_empty() {
        return String::new();
    }
    let mut out = format!("<dataValidations count=\"{}\">", list.len());
    for d in list {
        let sqref: Vec<String> = d.ranges.iter().map(range_sqref).collect();
        out.push_str(&format!(
            "<dataValidation type=\"{}\" allowBlank=\"{}\" sqref=\"{}\"",
            d.kind.to_xml(),
            if d.allow_blank { 1 } else { 0 },
            sqref.join(" ")
        ));
        if !matches!(d.kind, DvKind::List | DvKind::Custom | DvKind::Any) {
            out.push_str(&format!(" operator=\"{}\"", d.op.to_xml()));
        }
        let literal_check = d.has_literal_duplicate_check();
        if literal_check {
            out.push_str(r#" xmlns:cln="urn:cellan:validation" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="cln""#);
            let compact = crate::xml_text::attr(d.f1.trim_start_matches('='));
            out.push_str(&format!(r#" cln:duplicateCheck="{compact}""#));
        }
        if d.kind == DvKind::List
            && (d.multi_select
                || d.pill_style
                || !d.option_colors.is_empty()
                || d.cascade_clear)
        {
            out.push_str(r#" xmlns:cln="urn:cellan:validation" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="cln""#);
            if d.multi_select {
                out.push_str(r#" cln:multiSelect="1""#);
            }
            if d.pill_style {
                out.push_str(r#" cln:pillStyle="1""#);
            }
            if !d.option_colors.is_empty() {
                let encoded = crate::dv::encode_option_colors_attr(&d.option_colors);
                out.push_str(&format!(r#" cln:optionColors="{}""#, crate::xml_text::attr(&encoded)));
            }
            if d.cascade_clear {
                out.push_str(r#" cln:cascadeClear="1""#);
            }
        }
        if d.kind == DvKind::List && !d.show_dropdown {
            // Excel 语义：showDropDown=1 表示隐藏箭头
            out.push_str(" showDropDown=\"1\"");
        }
        // 错误样式与提示开关必须显式写：OOXML 里缺省是 0，不写会让 Excel 关掉警告
        out.push_str(&format!(
            " showErrorMessage=\"{}\" showInputMessage=\"{}\"",
            u8::from(d.show_error),
            u8::from(d.show_prompt)
        ));
        if d.error_style != crate::dv::DvStyle::Stop {
            out.push_str(&format!(" errorStyle=\"{}\"", d.error_style.to_xml()));
        }
        for (name, text) in [
            ("errorTitle", &d.error_title),
            ("error", &d.error_msg),
            ("promptTitle", &d.prompt_title),
            ("prompt", &d.prompt_msg),
        ] {
            if !text.is_empty() {
                out.push_str(&format!(" {name}=\"{}\"", crate::xml_text::attr(text)));
            }
        }
        let f1 = match d.kind {
            DvKind::Custom if literal_check => d.f2.clone(),
            DvKind::List => {
                let t = d.f1.trim();
                if !t.starts_with(['"', '=']) && crate::dv::inline_list_literal(t).is_some() {
                    crate::dv::quoted_inline_list(&t.replace('，', ","))
                } else {
                    d.f1.clone()
                }
            }
            _ => d.f1.clone(),
        };
        // formula1/formula2 必须是子元素，写成属性 Excel 判损坏
        let f2 = if !literal_check && (d.op.needs_pair() || (d.kind == DvKind::Custom && !d.f2.is_empty()))
            && !d.f2.is_empty()
        {
            Some(d.f2.clone())
        } else {
            None
        };
        out.push('>');
        let f1_xml = crate::add_fn_prefixes_with_names(f1.trim_start_matches('='), formula_names);
        out.push_str(&format!("<formula1>{}</formula1>", crate::xml_text::text(&f1_xml)));
        if let Some(f2) = f2 {
            let f2_xml = crate::add_fn_prefixes_with_names(f2.trim_start_matches('='), formula_names);
            out.push_str(&format!("<formula2>{}</formula2>", crate::xml_text::text(&f2_xml)));
        }
        out.push_str("</dataValidation>");
    }
    out.push_str("</dataValidations>");
    out
}

pub fn strip_dv(xml: &str) -> String {
    let pfx = worksheet_root_prefix(xml);
    strip_tag_for_prefix(xml, "dataValidations", pfx)
}

fn is_x14_dv_ext(item: &RootExtItem<'_>) -> bool {
    item.uri
        .as_deref()
        .is_some_and(|u| u.eq_ignore_ascii_case("{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}"))
}

fn is_x14_cf_ext(item: &RootExtItem<'_>) -> bool {
    item.uri.as_deref().is_some_and(|u| {
        u.eq_ignore_ascii_case("{78C0D931-6437-407d-A8EE-F0AAD7539E65}")
            || u.eq_ignore_ascii_case("{78C0D931-6437-407d-A8EE-F3AAD75D9E67}")
    })
}

/// 判断数据验证公式是否引用了其他工作表（需要按 MS-XLSX 写入 `<x14:dataValidations>`）。
fn dv_formula_needs_x14(formula: &str, had_x14_dv: bool) -> bool {
    if formula.is_empty() {
        return false;
    }
    if had_x14_dv && formula.contains("#REF!") {
        return true;
    }
    let bytes = formula.as_bytes();
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'!' => {
                // 排除 Excel 错误字面量（#REF! / #DIV/0! / #VALUE! / #NUM! / #NULL! / #SPILL! / #CALC!）
                // 按字节比较：`!` 前可能是中文表名，按字节长度切 `str` 会落在字符中间而 panic。
                let prefix = &bytes[..=i];
                let is_err = [
                    "#REF!", "#DIV/0!", "#VALUE!", "#NUM!", "#NULL!", "#SPILL!", "#CALC!",
                ]
                .iter()
                .any(|e| {
                    prefix.len() >= e.len()
                        && prefix[prefix.len() - e.len()..].eq_ignore_ascii_case(e.as_bytes())
                });
                if !is_err {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

struct ParsedDvItem {
    raw: String,
    open_attrs: String,
    sqref: String,
    f1: Option<String>,
    f2: Option<String>,
    is_x14: bool,
}

fn parse_dv_block_items(dv: &str, had_x14_dv: bool) -> Vec<ParsedDvItem> {
    let mut items = Vec::new();
    let mut r = Reader::from_str(dv);
    let mut depth = 0usize;
    let mut cur_start: Option<usize> = None;
    let mut cur_attrs = String::new();
    let mut cur_sqref = String::new();
    let mut cur_f1: Option<String> = None;
    let mut cur_f2: Option<String> = None;
    let mut field: Option<u8> = None; // 1 = f1, 2 = f2
    let mut buf = String::new();

    let extract_attrs_without_sqref = |open_tag: &str| -> (String, String) {
        let mut attrs = String::new();
        let mut sqref = String::new();
        let mut inner = Reader::from_str(open_tag);
        if let Ok(Event::Start(e)) | Ok(Event::Empty(e)) = inner.read_event() {
            for a in e.attributes().flatten() {
                let k = a.key.as_ref();
                if k == "sqref" {
                    sqref = crate::model::xml_unescape(a.value.as_ref());
                } else {
                    attrs.push(' ');
                    attrs.push_str(k);
                    attrs.push_str("=\"");
                    attrs.push_str(a.value.as_ref());
                    attrs.push('"');
                }
            }
        }
        (attrs, sqref)
    };

    loop {
        let start = r.buffer_position() as usize;
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        let end = r.buffer_position() as usize;
        match ev {
            Event::Start(e) => {
                depth += 1;
                let local = e.local_name();
                if depth == 2 && local.as_ref() == "dataValidation" {
                    cur_start = Some(start);
                    let (attrs, sqref) = extract_attrs_without_sqref(&dv[start..end]);
                    cur_attrs = attrs;
                    cur_sqref = sqref;
                    cur_f1 = None;
                    cur_f2 = None;
                    field = None;
                    buf.clear();
                } else if cur_start.is_some() && depth == 3 {
                    match local.as_ref() {
                        "formula1" => {
                            field = Some(1);
                            buf.clear();
                        }
                        "formula2" => {
                            field = Some(2);
                            buf.clear();
                        }
                        _ => {}
                    }
                }
            }
            Event::Empty(e) => {
                let local = e.local_name();
                if depth == 1 && local.as_ref() == "dataValidation" {
                    let (attrs, sqref) = extract_attrs_without_sqref(&dv[start..end]);
                    items.push(ParsedDvItem {
                        raw: dv[start..end].to_string(),
                        open_attrs: attrs,
                        sqref,
                        f1: None,
                        f2: None,
                        is_x14: false,
                    });
                }
            }
            Event::Text(t) if field.is_some() => {
                buf.push_str(&crate::model::xml_unescape(&t));
            }
            Event::GeneralRef(e) if field.is_some() => {
                let name = e.into_inner().to_string();
                buf.push_str(&crate::model::resolve_entity(&name));
            }
            Event::End(e) => {
                let local = e.local_name();
                if cur_start.is_some() && depth == 3 {
                    if field == Some(1) && local.as_ref() == "formula1" {
                        cur_f1 = Some(buf.clone());
                        field = None;
                        buf.clear();
                    } else if field == Some(2) && local.as_ref() == "formula2" {
                        cur_f2 = Some(buf.clone());
                        field = None;
                        buf.clear();
                    }
                } else if depth == 2 && local.as_ref() == "dataValidation" {
                    if let Some(s) = cur_start.take() {
                        let is_x14 = cur_f1
                            .as_deref()
                            .is_some_and(|f| dv_formula_needs_x14(f, had_x14_dv))
                            || cur_f2
                                .as_deref()
                                .is_some_and(|f| dv_formula_needs_x14(f, had_x14_dv));
                        items.push(ParsedDvItem {
                            raw: dv[s..end].to_string(),
                            open_attrs: std::mem::take(&mut cur_attrs),
                            sqref: std::mem::take(&mut cur_sqref),
                            f1: cur_f1.take(),
                            f2: cur_f2.take(),
                            is_x14,
                        });
                    }
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    items
}

/// 兼容只处理片段的调用者。写文件时须使用可报告失败的 try_insert_dv。
pub fn insert_dv(xml: &str, dv: &str) -> String {
    let had_x14_dv = xml.contains("extLst") && worksheet_extensions(xml)
        .is_ok_and(|exts| exts.items.iter().any(|(_, item)| is_x14_dv_ext(item)));
    insert_dv_block(xml, dv, had_x14_dv).unwrap_or_else(|_| xml.to_owned())
}

pub fn try_insert_dv(xml: &str, dv: &str) -> Result<String> {
    let had_x14_dv = xml.contains("extLst") && worksheet_extensions(xml)?
        .items.iter().any(|(_, item)| is_x14_dv_ext(item));
    insert_dv_block(xml, dv, had_x14_dv)
}

fn insert_dv_block(xml: &str, dv: &str, had_x14_dv: bool) -> Result<String> {
    let mut base = strip_dv(xml);
    if had_x14_dv {
        base = try_upsert_root_ext(&base, is_x14_dv_ext, "dataValidations", None)?;
    }
    if dv.is_empty() {
        return Ok(base);
    }
    let mut items = parse_dv_block_items(dv, had_x14_dv);
    // 普通区先于 x14 读取。后面的普通规则若跨过有重叠的扩展规则，会抢走首条
    // 验证的优先权。从第一个冲突保留整个后缀的原序，也避免连续重叠的二次倒序。
    if let Some(start) = items.iter().position(|it| it.is_x14)
        && items[start..].iter().any(|it| !it.is_x14)
    {
        let extensions = items[start..].iter().filter(|it| it.is_x14)
            .map(|it| crate::dv::DataValidation {
                ranges: crate::cf::parse_sqref(&it.sqref), ..Default::default()
            }).collect::<Vec<_>>();
        let index = crate::dv::DvIndex::new(&extensions);
        let mut suffix = false;
        for item in &mut items[start..] {
            if !item.is_x14 {
                suffix = suffix || crate::cf::parse_sqref(&item.sqref).iter()
                    .any(|&(r, c, rr, cc)| index.any_overlapping_rect(r, c, rr, cc));
                item.is_x14 = suffix;
            }
        }
    }
    let (main_items, x14_items): (Vec<&ParsedDvItem>, Vec<&ParsedDvItem>) =
        items.iter().partition(|it| !it.is_x14);

    let pfx = worksheet_root_prefix(&base).to_owned();
    let mut out = if !main_items.is_empty() || items.is_empty() {
        let main_block = if items.is_empty() {
            dv.to_string()
        } else {
            let mut b = format!("<dataValidations count=\"{}\">", main_items.len());
            for it in &main_items {
                b.push_str(&it.raw);
            }
            b.push_str("</dataValidations>");
            b
        };
        let dv_out = apply_xml_prefix(&main_block, &pfx);
        const AFTER_DV: &[&str] = &[
            "hyperlinks",
            "printOptions",
            "pageMargins",
            "pageSetup",
            "headerFooter",
            "rowBreaks",
            "colBreaks",
            "customProperties",
            "cellWatches",
            "ignoredErrors",
            "smartTags",
            "drawing",
            "legacyDrawing",
            "drawingHF",
            "picture",
            "oleObjects",
            "controls",
            "webPublishItems",
            "tableParts",
            "extLst",
        ];
        let at = find_worksheet_insert_pos(&base, &pfx, AFTER_DV);
        let mut s = String::with_capacity(base.len() + dv_out.len());
        s.push_str(&base[..at]);
        s.push_str(&dv_out);
        s.push_str(&base[at..]);
        s
    } else {
        base
    };

    if !x14_items.is_empty() {
        let mut x14 = format!(
            "<ext uri=\"{{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}}\" \
             xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\">\
             <x14:dataValidations count=\"{}\" \
             xmlns:xm=\"http://schemas.microsoft.com/office/excel/2006/main\">",
            x14_items.len()
        );
        for it in &x14_items {
            x14.push_str("<x14:dataValidation");
            x14.push_str(&it.open_attrs);
            x14.push('>');
            if let Some(f1) = &it.f1 {
                x14.push_str("<x14:formula1><xm:f>");
                x14.push_str(&crate::xml_text::text(f1));
                x14.push_str("</xm:f></x14:formula1>");
            }
            if let Some(f2) = &it.f2 {
                x14.push_str("<x14:formula2><xm:f>");
                x14.push_str(&crate::xml_text::text(f2));
                x14.push_str("</xm:f></x14:formula2>");
            }
            if !it.sqref.is_empty() {
                x14.push_str("<xm:sqref>");
                x14.push_str(&crate::xml_text::text(&it.sqref));
                x14.push_str("</xm:sqref>");
            }
            x14.push_str("</x14:dataValidation>");
        }
        x14.push_str("</x14:dataValidations></ext>");
        out = try_upsert_root_ext(&out, is_x14_dv_ext, "dataValidations", Some(&x14))?;
    }
    Ok(out)
}

#[cfg(test)]
mod dv_tests {
    use super::*;
    use crate::dv::{DataValidation, DvKind, DvOp};

    #[test]
    fn writes_and_replaces() {
        let dv = DataValidation {
            ranges: vec![(1, 1, 9, 1)],
            kind: DvKind::List,
            f1: "甲,乙".into(),
            ..Default::default()
        };
        let xml = dv_xml(&[dv]);
        assert!(xml.contains("type=\"list\""));
        assert!(xml.contains("<formula1>&quot;甲,乙&quot;</formula1>"), "{xml}");
        let sheet = r#"<worksheet><sheetData/></worksheet>"#;
        let out = insert_dv(sheet, &xml);
        assert!(out.contains("<dataValidations"));
        assert!(out.find("<dataValidations").unwrap() < out.find("</worksheet>").unwrap());

        // 再插一次应替换而不是叠加
        let out2 = insert_dv(&out, &xml);
        assert_eq!(out2.matches("<dataValidations").count(), 1);
    }

    #[test]
    fn x14_validation_comments_survive_and_mixed_payload_rejects_atomic_save() {
        use crate::{fixups, model::{Sheet, Workbook}, xlsx};
        let dir = tempfile::tempdir().unwrap();
        let part = "xl/worksheets/sheet1.xml";
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Lists"));
        for (column, formula) in [(0, "red,blue"), (1, "Lists!$A$1:$A$2")] {
            wb.sheets[0].dv.push(DataValidation {
                ranges: vec![(0, column, 0, column)],
                kind: DvKind::List,
                f1: formula.into(),
                ..Default::default()
            });
        }
        wb.sheets[0].dv_dirty = true;
        for (file, marker, supported) in [
            ("comment.xlsx", "<!-- source -->", true),
            ("mixed.xlsx", "<v:custom xmlns:v='urn:extras'/>", false),
        ] {
            let path = dir.path().join(file);
            xlsx::save_atomic(&path, &wb).unwrap();
            let read = || String::from_utf8(fixups::read_part_file(&path, part).unwrap()).unwrap();
            let xml = read().replacen("<x14:dataValidations", &format!("{marker}<x14:dataValidations"), 1);
            assert!(xml.contains(marker));
            append_entry(&path, part, xml.as_bytes()).unwrap();
            let before = std::fs::read(&path).unwrap();
            let mut loaded = xlsx::load(&path).unwrap();
            let sh = &mut loaded.sheets[0];
            assert_eq!(sh.dv.len(), 2);
            sh.dv.retain(|dv| dv.ranges == [(0, 1, 0, 1)]);
            assert_eq!(sh.dv.len(), 1);
            sh.dv_dirty = true;
            let result = xlsx::save_atomic(&path, &loaded);
            if supported {
                result.unwrap();
                let saved = read();
                assert_eq!(saved.matches(marker).count(), 1);
                let again = xlsx::load(&path).unwrap();
                let list = &again.sheets[0].dv;
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].ranges, [(0, 1, 0, 1)]);
                assert_eq!(list[0].f1, "Lists!$A$1:$A$2");
            } else {
                let err = result.unwrap_err();
                assert!(format!("{err:#}").contains("dataValidations"), "{err:#}");
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(loaded.sheets[0].dv_dirty);
            }
        }
    }

    #[test]
    fn prefixed_validation_ignores_nested_and_commented_anchors() {
        let xml = r#"<s:worksheet xmlns:s="urn:sheet"><s:sheetData/><!--<s:pageMargins/>--><s:conditionalFormatting><s:cfRule><s:extLst/></s:cfRule></s:conditionalFormatting><s:extLst/></s:worksheet>"#;
        let out = insert_dv(xml, r#"<dataValidations count="1"><dataValidation sqref="A1"/></dataValidations>"#);
        let doc = roxmltree::Document::parse(&out).unwrap();
        let children: Vec<_> = doc.root_element().children().filter(|n| n.is_element())
            .map(|n| n.tag_name().name()).collect();
        assert_eq!(children, ["sheetData", "conditionalFormatting", "dataValidations", "extLst"]);
        assert!(out.contains("<!--<s:pageMargins/>-->"));
    }

    #[test]
    fn whole_with_pair() {
        let dv = DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        };
        let xml = dv_xml(&[dv]);
        assert!(xml.contains("operator=\"between\""));
        assert!(xml.contains("<formula2>100</formula2>"));
    }

    #[test]
    fn skips_any_kind() {
        let dv = DataValidation { ranges: vec![(0, 0, 0, 0)], kind: DvKind::Any, ..Default::default() };
        assert!(dv_xml(&[dv]).is_empty());
    }

    /// Sheet names in Chinese put multi-byte characters right before `!`. The error-literal check
    /// used to cut the text there by byte length and panicked, so the workbook could not be saved.
    #[test]
    fn cross_sheet_check_accepts_multibyte_sheet_names() {
        for name in ["码", "编码", "物料编码", "物料编码表", "资料2026", "A码", "é", "😀清单", "客户 名单", "It''s 表"] {
            for formula in [
                format!("{name}!$A$1:$A$9"),
                format!("'{name}'!$A$1:$A$9"),
                format!("COUNTIF('{name}'!$A:$A,B2)>0"),
            ] {
                // An unquoted apostrophe is not a valid reference and only has to be survived.
                let needs = dv_formula_needs_x14(&formula, false);
                assert!(needs || formula.starts_with("It''s"), "{formula}");
            }
        }
        for formula in ["#REF!", "编码+#REF!", "IF(甲,#ref!,#DIV/0!)", "\"编码表!A1\"", "甲,乙", "$B$2:$B$9"] {
            assert!(!dv_formula_needs_x14(formula, false), "{formula}");
        }
        assert!(dv_formula_needs_x14("编码+#REF!", true));
    }

    #[test]
    fn dropdown_sourced_from_chinese_sheet_survives_new_and_repeated_saves() {
        use crate::model::{Cell, Sheet, Value, Workbook};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chinese_source.xlsx");
        let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let rules = [("物料编码表!$A$1:$A$2", ""), ("'客户 名单'!$A$1:$A$2", ""), ("编码!$A$1", "编码!$A$2")];
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "录入".into();
        for name in ["物料编码表", "客户 名单", "编码"] {
            let mut sheet = Sheet::new(name);
            sheet.set(0, 0, text("1"));
            sheet.set(1, 0, text("9"));
            wb.sheets.push(sheet);
        }
        for (col, (f1, f2)) in rules.iter().enumerate() {
            let col = col as u32;
            wb.sheets[0].dv.push(DataValidation {
                ranges: vec![(1, col, 9, col)],
                kind: if f2.is_empty() { DvKind::List } else { DvKind::Whole },
                op: DvOp::Between,
                f1: (*f1).into(),
                f2: (*f2).into(),
                ..Default::default()
            });
        }
        wb.sheets[0].dv_dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();

        let check = |wb: &Workbook, last_row: u32, stage: &str| {
            let got: Vec<_> = wb.sheets[0].dv.iter().map(|d| (d.f1.as_str(), d.f2.as_str())).collect();
            assert_eq!(got, rules, "{stage}");
            assert!(wb.sheets[0].dv.iter().all(|d| d.ranges[0].2 == last_row), "{stage}");
            let xml = String::from_utf8(crate::fixups::read_part(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
            assert_eq!(xml.matches("<x14:dataValidation>").count() + xml.matches("<x14:dataValidation ").count(), 3, "{stage}: {xml}");
            assert!(xml.contains("<xm:f>物料编码表!$A$1:$A$2</xm:f>"), "{stage}: {xml}");
        };
        let mut wb = crate::xlsx::load(&path).unwrap();
        check(&wb, 9, "new file");
        // The rule is edited in the opened workbook, then the file is saved in place twice.
        for round in 1..=2 {
            for rule in &mut wb.sheets[0].dv {
                rule.ranges[0].2 = 9 + round;
            }
            wb.sheets[0].dv_dirty = true;
            wb.sheets[0].set(1, 0, text(&round.to_string()));
            wb.dirty = true;
            let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
            receipt.apply_to(&mut wb);
            check(&crate::xlsx::load(&path).unwrap(), 9 + round, "in-place save");
        }
    }
}

#[cfg(test)]
mod worksheet_metadata_boundary_tests {
    use super::*;
    use crate::{
        Value, Workbook,
        cf::{CfBlock, CfKind, CfRule, Cfvo},
        dv::{DataValidation, DvKind, DvOp},
        xlsx,
    };
    use std::fmt::Write as _;

    fn check_small_grid_save(tag: &str) {
        const PART: &str = "xl/worksheets/sheet1.xml";
        const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        let dir = tempfile::tempdir().unwrap();
        let color = crate::sort_filter::ColorFilter::Fill(Some([255, 0, 0]));
        let path = dir.path().join(format!("{tag}.xlsx"));
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let before = format!("<!-- example <sheetData/> <{tag}> -->");
        let after = format!("<!-- </{tag}> -->");
        let mut xml = format!(
            r#"<worksheet xmlns="{NS}"><dimension ref="A1:A300"/>{before}<sheetData>"#
        );
        for r in 1..=300 {
            write!(xml, r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#).unwrap();
        }
        write!(xml, "</sheetData>{after}</worksheet>").unwrap();
        assert!(xml.len() < 64 * 1024);
        append_entry(&path, PART, xml.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.sheet(0).len(), 300);
        assert!(!book.load_incomplete);
        let sheet = &mut book.sheets[0];
        if tag == "dataValidations" {
            sheet.dv.push(DataValidation {
                ranges: vec![(1, 1, 1, 1)],
                kind: DvKind::Whole,
                op: DvOp::Between,
                f1: "1".into(),
                f2: "10".into(),
                ..Default::default()
            });
            sheet.dv_dirty = true;
        } else if tag == "autoFilter" {
            let mut filter = crate::sort_filter::Filter::new(0, 0, 299, 0);
            filter.color_filters.insert(0, color);
            sheet.filter = Some(filter);
            sheet.filter_dirty = true;
        } else {
            sheet.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 299, 0)],
                rules: vec![CfRule {
                    kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sheet.cf_dirty = true;
        }
        let (receipt, _) = xlsx::save_snapshot_with_receipt(&path, book.clone()).unwrap();
        receipt.adopt_document(&mut book, &path, true);
        let saved = String::from_utf8(crate::fixups::read_part_file(&path, PART).unwrap()).unwrap();
        assert!(saved.contains(&before) && saved.contains(&after), "{tag}");
        let doc = roxmltree::Document::parse(&saved).unwrap();
        let root = doc.root_element();
        for child in ["sheetData", tag] {
            assert_eq!(root.children().filter(|n| n.has_tag_name((NS, child))).count(), 1);
        }
        let back = xlsx::load(&path).unwrap();
        let sh = back.sheet(0);
        assert_eq!(sh.len(), 300);
        for r in 0..300 {
            assert_eq!(sh.value(r, 0), Value::Number(f64::from(r + 1)), "{tag} row {r}");
        }
        if tag == "dataValidations" {
            assert_eq!(sh.dv.len(), 1);
            assert_eq!(sh.dv[0].ranges, [(1, 1, 1, 1)]);
        } else if tag == "autoFilter" {
            let filter = sh.filter.as_ref().unwrap();
            assert_eq!(filter.range, (0, 0, 299, 0));
            assert_eq!(filter.color_filters.get(&0), Some(&color));
        } else {
            assert_eq!(sh.cf.blocks.len(), 1);
            assert_eq!(sh.cf.blocks[0].ranges, [(0, 0, 299, 0)]);
        }
    }

    #[test]
    fn validation_and_condition_tags_in_comments_never_consume_the_small_grid() {
        check_small_grid_save("dataValidations");
        check_small_grid_save("conditionalFormatting");
    }

    #[test]
    fn color_filter_save_preserves_the_whole_grid_between_commented_tags() {
        check_small_grid_save("autoFilter");
    }

    #[test]
    fn filter_replacement_preserves_footer_fragments_and_streaming_shells() {
        // The streaming writer supplies a synthetic header and the real footer.
        let head = "<worksheet><sheetPr/><sheetData/>";
        let before = "<!-- <autoFilter> -->";
        let old = r#"<autoFilter ref="A1:A9"/>"#;
        let after = concat!(
            "<!-- </autoFilter> -->",
            r#"<mergeCells count="1"><mergeCell ref="C2:D2"/></mergeCells>"#,
            r#"<extLst><ext uri="vendor"><autoFilter ref="C1:C2"/></ext></extLst>"#,
            "</worksheet>",
        );
        let tail = format!("{before}{old}{after}");
        let shell = format!("{head}{tail}");
        let clean = format!("{before}{after}");
        assert_eq!(strip_auto_filter(&tail), clean);
        assert_eq!(strip_auto_filter(old), "");
        assert_eq!(strip_auto_filter(&shell), format!("{head}{clean}"));
        let next = r#"<autoFilter ref="B1:B5"/>"#;
        let updated = insert_auto_filter(&shell, next);
        assert_eq!(updated, format!("{head}{clean}").replace("<mergeCells", &format!("{next}<mergeCells")));
        assert_eq!(insert_auto_filter(&updated, next), updated);
    }

    #[test]
    fn only_owned_metadata_is_removed_across_namespaces_and_markup() {
        let header = concat!(
            "\u{feff}",
            r#"<s:worksheet xmlns:s="urn:sheet" xmlns:a="urn:sheet" xmlns:v="urn:other">"#,
            r#"<s:sheetPr><s:tabColor rgb="FFAABBCC"/><s:outlinePr/></s:sheetPr>"#,
            r#"<!-- </s:sheetData> <s:pageMargins/> <s:dataValidations> -->"#,
            r#"<?example <s:dataValidations> ?>"#,
            r#"<s:sheetData><s:row r="1"><s:c r="A1" t="inlineStr"><s:is><s:t>"#,
            r#"<![CDATA[<s:dataValidations/>]]></s:t></s:is></s:c></s:row></s:sheetData>"#,
        );
        let old = concat!(
            r#"<a:dataValidations count="1"><!-- </a:dataValidations> -->"#,
            r#"<a:dataValidation sqref="A1"/></a:dataValidations >"#,
        );
        let footer = concat!(
            r#"<s:pageMargins/><s:extLst><s:ext uri="other"><v:model>"#,
            r#"<s:dataValidations/><s:tabColor/><s:outlinePr/></v:model></s:ext></s:extLst>"#,
            r#"</s:worksheet>"#,
        );
        let xml = format!("{header}{old}{footer}");
        let clean = format!("{header}{footer}");
        assert_eq!(strip_dv(&xml), clean);
        let next = insert_dv(&xml, r#"<dataValidations count="0"/>"#);
        assert_eq!(next, format!(r#"{header}<s:dataValidations count="0"/>{footer}"#));
        assert_eq!(strip_dv(&next), clean);
        assert_eq!(set_tab_color(&xml, None), xml.replacen(r#"<s:tabColor rgb="FFAABBCC"/>"#, "", 1));
        assert_eq!(strip_tag_for_prefix(&xml, "outlinePr", "s:"), xml.replacen("<s:outlinePr/>", "", 1));
        let other = r#"<worksheet xmlns="urn:sheet"><sheetData/><dataValidations xmlns="urn:other"/></worksheet>"#;
        assert_eq!(strip_dv(other), other);
    }

    #[test]
    fn metadata_patch_keeps_large_grid_bytes_and_trailing_markers() {
        let rows = (1..=2000)
            .map(|r| format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#))
            .collect::<String>();
        assert!(rows.len() >= 64 * 1024);
        let prefix = r#"<worksheet xmlns="urn:sheet"><sheetData>"#;
        let dv = r#"<dataValidations count="0"/>"#;
        for footer in [
            "<pageMargins/>",
            "<!-- </sheetData> <dataValidations> --><pageMargins/>",
            "<?text </sheetData> ?><pageMargins/>",
            r#"<extLst><ext uri="x"><sheetData><dataValidations/></sheetData></ext></extLst>"#,
        ] {
            let xml = format!("{prefix}{rows}</sheetData>{footer}</worksheet>");
            let shell = format!("{prefix}</sheetData>{footer}</worksheet>");
            let result = transform_worksheet("sheet.xml", xml.as_bytes(), true, |metadata| {
                assert_eq!(metadata, shell);
                Ok(insert_dv(metadata, dv))
            }).unwrap().unwrap();
            let expected = format!("{prefix}{rows}</sheetData>{dv}{footer}</worksheet>");
            // Comments and PIs are not schema anchors, so they precede the new block.
            let expected = if let Some(at) = footer.find("<pageMargins") {
                format!("{prefix}{rows}</sheetData>{}{dv}{}</worksheet>", &footer[..at], &footer[at..])
            } else {
                expected
            };
            assert_eq!(result, expected.as_bytes());
            assert_eq!(strip_dv(&expected), xml);
        }
    }
}

// ---------------------------------------------------------------------------
// 冻结窗格
// ---------------------------------------------------------------------------

fn root_element_prefix<'a>(xml: &'a str, expected_local: &str) -> &'a str {
    let mut s = xml.trim_start_matches('\u{feff}').trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("<?") {
            if let Some(end) = rest.find("?>") {
                s = rest[end + 2..].trim_start();
                continue;
            }
            return "";
        }
        if let Some(rest) = s.strip_prefix("<!--") {
            if let Some(end) = rest.find("-->") {
                s = rest[end + 3..].trim_start();
                continue;
            }
            return "";
        }
        break;
    }
    let Some(rest) = s.strip_prefix('<') else {
        return "";
    };
    let name_end = rest
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
        .unwrap_or(rest.len());
    let qname = &rest[..name_end];
    match qname.split_once(':') {
        Some((p, local)) if !p.is_empty() && local == expected_local => &qname[..p.len() + 1],
        _ => "",
    }
}

pub(crate) fn worksheet_root_prefix(xml: &str) -> &str {
    root_element_prefix(xml, "worksheet")
}

fn stylesheet_root_prefix(xml: &str) -> &str {
    root_element_prefix(xml, "styleSheet")
}

/// Return the byte index of the `>` closing the opening tag that starts at `start`,
/// respecting single- and double-quoted attribute values.
pub(crate) fn open_tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Return the exclusive end byte offset of the element starting at `start` (the `<`),
/// handling both self-closing `<Tag .../>` and paired `<Tag ...>...</Tag>` forms
/// without ever scanning past the opening tag's `>` for `/>`.
pub(crate) fn xml_element_end(xml: &str, start: usize, close_tag: &str) -> Option<usize> {
    let gt = open_tag_end(xml, start)?;
    if xml[start..gt].trim_end().ends_with('/') {
        Some(gt + 1)
    } else {
        xml[gt + 1..]
            .find(close_tag)
            .map(|rel| gt + 1 + rel + close_tag.len())
    }
}

fn qname_at(xml: &str, start: usize) -> &str {
    let rest = xml.get(start + 1..).unwrap_or("");
    let len = rest
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
        .unwrap_or(rest.len());
    &rest[..len]
}

fn prefix_of_qname(qname: &str) -> &str {
    match qname.split_once(':') {
        Some((p, _)) if !p.is_empty() => &qname[..p.len() + 1],
        _ => "",
    }
}

/// Split a worksheet XML immediately before its top-level `<sheetData>` child (if present)
/// in O(header) time so header metadata rewriters can DOM-parse the header without touching huge cell bodies.
fn split_worksheet_header(xml: &str) -> Option<(&str, &str, String)> {
    let input = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let mut reader = Reader::from_str(input);
    let mut scope = crate::xlsx::sheets::PartNamespace::default();
    let mut depth = 0usize;
    let mut root_qname: Option<String> = None;
    loop {
        let start = xml.len() - input.len() + reader.buffer_position() as usize;
        match reader.read_event().ok()? {
            Event::Start(e) => {
                if depth == 0 {
                    scope.set_root(&e).ok()?;
                    root_qname = Some(e.name().as_ref().to_owned());
                    depth = 1;
                } else if depth == 1 && e.local_name().as_ref() == "sheetData" && scope.includes(&e).ok()? {
                    let root = root_qname?;
                    return Some((&xml[..start], &xml[start..], root));
                } else {
                    depth += 1;
                }
            }
            Event::Empty(e) => {
                if depth == 0 {
                    return Some((xml, "", e.name().as_ref().to_owned()));
                } else if depth == 1 && e.local_name().as_ref() == "sheetData" && scope.includes(&e).ok()? {
                    let root = root_qname?;
                    return Some((&xml[..start], &xml[start..], root));
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1)?;
            }
            Event::Eof => {
                let root = root_qname?;
                return Some((xml, "", root));
            }
            _ => {}
        }
    }
}

fn set_freeze_xml_dom(xml: &str, freeze: Option<(u32, u32)>, origin: Option<(u32,u32)>) -> Option<String> {
    let (header, tail, root_qname) = split_worksheet_header(xml)?;
    let closed_buf;
    let doc_src = if tail.is_empty() {
        header
    } else {
        closed_buf = format!("{header}</{root_qname}>");
        &closed_buf
    };
    let doc = roxmltree::Document::parse(doc_src).ok()?;
    let root = doc.root_element();
    let root_ns = root.tag_name().namespace();
    let root_pfx = prefix_of_qname(&root_qname);
    let is_ws = |n: roxmltree::Node<'_, '_>, local: &str| {
        n.is_element() && n.tag_name().name() == local && n.tag_name().namespace() == root_ns
    };
    let make_pane = |pfx: &str| -> Option<String> {
        let (rows, cols) = freeze?;
        if rows == 0 && cols == 0 {
            return None;
        }
        Some(format!(
            "<{pfx}pane xSplit=\"{cols}\" ySplit=\"{rows}\" topLeftCell=\"{}{}\" activePane=\"bottomRight\" state=\"frozen\"/>",
            crate::model::col_label(origin.map_or(cols, |(_, c)| c.max(cols))),
            origin.map_or(rows, |(r, _)| r.max(rows)) + 1
        ))
    };

    // CELLAN edits the first native view only. A second window has its
    // own pane and selection, even if the first view is empty.
    let first_svs = crate::xml_scope::child(root, "sheetViews");
    let first_sv = first_svs.and_then(|views| crate::xml_scope::child(views, "sheetView"));
    let mut out = String::with_capacity(xml.len() + 128);
    out.push_str(header);

    if let Some(sv) = first_sv {
        let sv_range = sv.range();
        let gt = open_tag_end(header, sv_range.start)?;
        let sv_qname = qname_at(header, sv_range.start);
        let sv_pfx = prefix_of_qname(sv_qname);
        let mut panes = sv.children().filter(|n| is_ws(*n, "pane"));
        if let Some(old) = panes.next() {
            if panes.next().is_some() { return None; }
            const KNOWN: &[&str] = &["xSplit", "ySplit", "topLeftCell", "activePane", "state"];
            if let Some(pane) = make_pane("") {
                let mut edits = Vec::new();
                for attr in old.attributes().filter(|a| a.namespace().is_none() && KNOWN.contains(&a.name())) {
                    let range = attr.range();
                    edits.push((header[..range.start].trim_end().len()..range.end, String::new()));
                }
                let at = old.range().start + 1 + crate::xml_scope::tag_qname(&header[old.range()]).len();
                edits.push((at..at, pane.strip_prefix("<pane")?.strip_suffix("/>")?.to_owned()));
                let updated = crate::xml_scope::edited_fragment(header, old.range(), edits).ok()?;
                out.replace_range(old.range(), &updated);
            } else {
                if old.children().any(|n| n.is_element()) ||
                    old.attributes().any(|a| a.namespace().is_some() || !KNOWN.contains(&a.name()))
                {
                    return None;
                }
                out.replace_range(old.range(), "");
            }
        } else if let Some(pane) = make_pane(sv_pfx) {
            if gt + 1 == sv_range.end && header[..gt].ends_with('/') {
                out.replace_range(gt - 1..gt + 1, &format!(">{pane}</{sv_qname}>"));
            } else {
                out.insert_str(gt + 1, &pane);
            }
        }
    } else if let Some(svs) = first_svs {
        let svs_range = svs.range();
        let gt = open_tag_end(header, svs_range.start)?;
        let svs_qname = qname_at(header, svs_range.start);
        let svs_pfx = prefix_of_qname(svs_qname);
        if let Some(pane) = make_pane(svs_pfx) {
            let view_block =
                format!("<{svs_pfx}sheetView workbookViewId=\"0\">{pane}</{svs_pfx}sheetView>");
            let self_closing =
                gt + 1 == svs_range.end && header[svs_range.start..gt].trim_end().ends_with('/');
            if self_closing {
                let open = header[svs_range.start..gt]
                    .trim_end()
                    .trim_end_matches('/')
                    .trim_end();
                out.replace_range(svs_range, &format!("{open}>{view_block}</{svs_qname}>"));
            } else {
                out.insert_str(gt + 1, &view_block);
            }
        }
    } else if let Some(pane) = make_pane(root_pfx) {
        let anchor = root
            .children()
            .find(|n| {
                n.is_element()
                    && n.tag_name().namespace() == root_ns
                    && !matches!(n.tag_name().name(), "sheetPr" | "dimension")
            })
            .map(|n| n.range().start)
            .or_else(|| (!tail.is_empty()).then_some(header.len()));
        if let Some(at) = anchor {
            let block = format!(
                "<{root_pfx}sheetViews><{root_pfx}sheetView workbookViewId=\"0\">{pane}</{root_pfx}sheetView></{root_pfx}sheetViews>"
            );
            out.insert_str(at, &block);
        }
    }

    out.push_str(tail);
    Some(out)
}

/// Modify only the primary pane; callers writing a workbook must propagate
/// failures rather than deleting panes without a verified view boundary.
pub(crate) fn try_set_freeze_xml(xml: &str, freeze: Option<(u32, u32)>) -> Result<String> {
    set_freeze_xml_dom(xml, freeze, None).context("无法安全修改工作表冻结窗格，请保留原文件")
}

pub(crate) fn fresh_freeze_xml(xml: &str, sheet: &crate::Sheet) -> String {
    let origin = sheet.open_top_left.filter(|&(r, c)| {
        !sheet.freeze_dirty && r < crate::sync::MAX_ROWS && c < crate::sync::MAX_COLS
    });
    set_freeze_xml_dom(xml, sheet.freeze, origin).unwrap_or_else(|| xml.to_owned())
}

pub fn set_freeze_xml(xml: &str, freeze: Option<(u32, u32)>) -> String {
    set_freeze_xml_dom(xml, freeze, None).unwrap_or_else(|| xml.to_owned())
}

#[cfg(test)]
mod freeze_tests {
    use super::*;

    #[test]
    fn adds_pane_to_self_closing_view() {
        let xml = r#"<worksheet><sheetViews><sheetView workbookViewId="0"/></sheetViews><sheetData/></worksheet>"#;
        let out = set_freeze_xml(xml, Some((1, 2)));
        assert!(out.contains("<pane xSplit=\"2\" ySplit=\"1\" topLeftCell=\"C2\""));
        assert!(out.contains("</sheetView>"));
        assert!(out.contains("<sheetData/>"));
    }

    #[test]
    fn replaces_existing_and_clears() {
        let xml = r#"<worksheet><sheetViews><sheetView workbookViewId="0"><pane ySplit="1" state="frozen"/></sheetView></sheetViews></worksheet>"#;
        let out = set_freeze_xml(xml, Some((3, 1)));
        assert_eq!(out.matches("<pane").count(), 1, "旧 pane 应被替换");
        assert!(out.contains("ySplit=\"3\""));
        let cleared = set_freeze_xml(&out, None);
        assert!(!cleared.contains("<pane"));
        assert!(cleared.contains("<sheetView"));
    }

    fn assert_well_formed_xml(xml: &str) {
        roxmltree::Document::parse(xml)
            .unwrap_or_else(|e| panic!("roxmltree rejected XML: {e}\n{xml}"));
        let mut reader = quick_xml::Reader::from_str(xml);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(e) => panic!("quick_xml rejected XML: {e}\n{xml}"),
            }
        }
    }

    #[test]
    fn replaces_and_clears_non_self_closing_pane_before_cols() {
        // 1. Non-self-closing <pane></pane>, <selection></selection>, <sheetFormatPr></sheetFormatPr>
        //    followed by self-closing <col .../> inside <cols> (openpyxl/et_xmlfile/POI/excelize style).
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetViews><sheetView tabSelected="1" workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"></pane><selection pane="bottomLeft" activeCell="D13" sqref="D13"></selection></sheetView></sheetViews><sheetFormatPr baseColWidth="8" defaultRowHeight="15"></sheetFormatPr><cols><col min="1" max="1" width="10" customWidth="1"/><col min="2" max="2" width="18" customWidth="1"/></cols><sheetData><row r="1"><c r="A1"/></row></sheetData></worksheet>"#;
        let replaced = set_freeze_xml(xml, Some((2, 1)));
        assert_well_formed_xml(&replaced);
        assert_eq!(replaced.matches("<pane").count(), 1, "{replaced}");
        assert!(replaced.contains("xSplit=\"1\" ySplit=\"2\" topLeftCell=\"B3\""), "{replaced}");
        assert!(replaced.contains(r#"<selection pane="bottomLeft" activeCell="D13" sqref="D13"></selection>"#), "{replaced}");
        assert!(replaced.contains(r#"<sheetFormatPr baseColWidth="8" defaultRowHeight="15"></sheetFormatPr>"#), "{replaced}");
        assert!(replaced.contains(r#"<col min="1" max="1" width="10" customWidth="1"/>"#), "{replaced}");
        assert!(replaced.contains(r#"<col min="2" max="2" width="18" customWidth="1"/>"#), "{replaced}");

        let cleared = set_freeze_xml(xml, None);
        assert_well_formed_xml(&cleared);
        assert!(!cleared.contains("<pane"), "{cleared}");
        assert!(cleared.contains(r#"<selection pane="bottomLeft" activeCell="D13" sqref="D13"></selection>"#), "{cleared}");
        assert!(cleared.contains(r#"<col min="1" max="1" width="10" customWidth="1"/>"#), "{cleared}");

        // 2. Minimal trigger: <pane ...></pane> directly before </sheetView></sheetViews><cols><col .../></cols>.
        let minimal = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetViews><sheetView workbookViewId="0"><pane ySplit="1" state="frozen"></pane></sheetView></sheetViews><cols><col min="1" max="1" width="10" customWidth="1"/><col min="2" max="2" width="14" customWidth="1"/></cols><sheetData/></worksheet>"#;
        let min_out = set_freeze_xml(minimal, Some((1, 0)));
        assert_well_formed_xml(&min_out);
        assert!(min_out.contains("</sheetView></sheetViews><cols><col min=\"1\""), "{min_out}");

        // 3. Non-self-closing <pane> with nested child element + multi-line attributes.
        let nested = "<worksheet><sheetViews><sheetView workbookViewId=\"0\"><pane\n  ySplit=\"1\"\n  state=\"frozen\"><extLst/></pane></sheetView></sheetViews><cols><col min=\"1\" max=\"1\" width=\"12\"/></cols><sheetData/></worksheet>";
        let nested_out = set_freeze_xml(nested, Some((4, 2)));
        assert_well_formed_xml(&nested_out);
        assert_eq!(nested_out.matches("<pane").count(), 1, "{nested_out}");
        assert!(nested_out.contains("xSplit=\"2\" ySplit=\"4\""), "{nested_out}");
        assert!(nested_out.contains("</sheetView></sheetViews><cols>"), "{nested_out}");

        // 4. Namespace-prefixed <x:worksheet> with non-self-closing <x:pane></x:pane>.
        let prefixed = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetViews><x:sheetView workbookViewId="0"><x:pane ySplit="1" state="frozen"></x:pane></x:sheetView></x:sheetViews><x:cols><x:col min="1" max="1" width="12"/></x:cols><x:sheetData/></x:worksheet>"#;
        let pfx_out = set_freeze_xml(prefixed, Some((2, 0)));
        assert_well_formed_xml(&pfx_out);
        assert!(pfx_out.contains("<x:pane xSplit=\"0\" ySplit=\"2\""), "{pfx_out}");
        assert!(pfx_out.contains("</x:sheetView></x:sheetViews><x:cols>"), "{pfx_out}");

        // 5. Self-closing empty <sheetViews/> must be expanded instead of duplicated.
        let empty_views = r#"<worksheet><sheetViews/><cols><col min="1" max="1" width="12"/></cols><sheetData/></worksheet>"#;
        let ev_out = set_freeze_xml(empty_views, Some((1, 1)));
        assert_well_formed_xml(&ev_out);
        assert_eq!(ev_out.matches("<sheetViews").count(), 1, "{ev_out}");
        assert!(ev_out.contains("<pane xSplit=\"1\" ySplit=\"1\""), "{ev_out}");

        // 6. set_sheet_view_xml handles single quotes, tab whitespace, and self-closing <sheetViews/>.
        let quoted_sv = "<worksheet><sheetViews><sheetView\tzoomScale='125'\nshowGridLines='0' workbookViewId=\"0\"/></sheetViews><sheetData/></worksheet>";
        let sv_out = set_sheet_view_xml(quoted_sv, 85, true, false);
        assert_well_formed_xml(&sv_out);
        assert_eq!(sv_out.matches("zoomScale=").count(), 1, "{sv_out}");
        assert!(sv_out.contains("zoomScale=\"85\""), "{sv_out}");
        assert!(!sv_out.contains("showGridLines="), "{sv_out}");
        assert!(sv_out.contains("showRowColHeaders=\"0\""), "{sv_out}");

        let sv_empty = set_sheet_view_xml(empty_views, 120, false, true);
        assert_well_formed_xml(&sv_empty);
        assert_eq!(sv_empty.matches("<sheetViews").count(), 1, "{sv_empty}");
        assert!(sv_empty.contains("zoomScale=\"120\""), "{sv_empty}");
    }

    #[test]
    fn large_sheet_non_self_closing_pane_survives_cf_patch_delta_and_rebuild_saves() {
        use crate::model::{Cell, Value, Workbook};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container_tracking_non_self_closing_pane.xlsx");

        // Create a >= 64 KiB worksheet so `transform_worksheet` exercises the metadata shell path
        // where `quick_xml` validates `<sheetView>...</sheetView><cols>...</cols>` during `cf-patch`.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].freeze = Some((1, 0));
        wb.sheets[0].freeze_dirty = true;
        wb.sheets[0].cols.set(0, 85.0);
        wb.sheets[0].cols.set(1, 149.0);
        wb.sheets[0].layout_dirty = true;
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("序号".into()), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("箱号".into()), formula: None });
        wb.sheets[0].set(0, 2, Cell { value: Value::Text("提单号".into()), formula: None });
        wb.sheets[0].set(0, 3, Cell { value: Value::Text("订单号".into()), formula: None });
        for r in 1..1200u32 {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            wb.sheets[0].set(r, 1, Cell { value: Value::Text(format!("MRKU{:07}", 7000000 + r).into()), formula: None });
            wb.sheets[0].set(r, 2, Cell { value: Value::Text(format!("28252{:04}", r).into()), formula: None });
            wb.sheets[0].set(r, 3, Cell { value: Value::Text(format!("CE{:04}", 3000 + r).into()), formula: None });
        }
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let rewrite_non_self_closing_header = |file: &Path| {
            let part = sheet_targets(file).unwrap()["Sheet1"].clone();
            let raw = crate::fixups::read_part_file(file, &part).unwrap();
            let xml = String::from_utf8(raw).unwrap();
            assert!(xml.len() >= 64 * 1024, "sheet XML must be >= 64 KiB (got {})", xml.len());
            let sv_start = xml.find("<sheetViews").unwrap();
            let sd_start = xml.find("<sheetData").unwrap();
            let new_header = concat!(
                r#"<sheetViews><sheetView tabSelected="1" workbookViewId="0">"#,
                r#"<pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"></pane>"#,
                r#"<selection pane="bottomLeft" activeCell="D13" sqref="D13"></selection>"#,
                r#"</sheetView></sheetViews>"#,
                r#"<sheetFormatPr baseColWidth="8" defaultRowHeight="15"></sheetFormatPr>"#,
                r#"<cols><col min="1" max="1" width="10" customWidth="1"/>"#,
                r#"<col min="2" max="2" width="18" customWidth="1"/></cols>"#,
            );
            let mut patched = String::with_capacity(xml.len() + 256);
            patched.push_str(&xml[..sv_start]);
            patched.push_str(new_header);
            patched.push_str(&xml[sd_start..]);
            assert_well_formed_xml(&patched);

            // Also verify non-self-closing <Override></Override> in [Content_Types].xml survives saves.
            let ct = String::from_utf8(crate::fixups::read_part_file(file, "[Content_Types].xml").unwrap()).unwrap();
            let mut updates = vec![(part, patched.into_bytes())];
            if let Some(ov_pos) = find_exact_open_tag(&ct, "<Override")
                && let Some(gt) = open_tag_end(&ct, ov_pos)
                && ct[ov_pos..gt].ends_with('/')
            {
                let mut ct_paired = ct.clone();
                ct_paired.replace_range(gt - 1..=gt, "></Override>");
                assert_well_formed_xml(&ct_paired);
                updates.push(("[Content_Types].xml".into(), ct_paired.into_bytes()));
            }
            crate::fixups::write_parts(file, &updates).unwrap();
        };

        // Path 1: Direct `cf-patch` (`transform_worksheet` metadata shell >= 64 KiB) with freeze update + CF edit.
        rewrite_non_self_closing_header(&path);
        let mut loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheets[0].freeze, Some((1, 0)));
        loaded.sheets[0].source_cells = None; // Bypass stream delta so `cf-patch` executes `set_freeze_xml` directly.
        loaded.sheets[0].freeze = Some((2, 1));
        loaded.sheets[0].freeze_dirty = true;
        loaded.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(1, 3, 10, 3)],
            rules: vec![crate::cf::CfRule {
                priority: 1,
                stop: false,
                kind: crate::cf::CfKind::CellIs {
                    op: crate::cf::CfOp::Greater,
                    a: "0".into(),
                    b: String::new(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
        loaded.sheets[0].cf.dxfs.push(crate::cf::Dxf {
            bold: true,
            ..Default::default()
        });
        loaded.sheets[0].cf_dirty = true;
        crate::xlsx::save_atomic(&path, &loaded).unwrap();
        let after_cf = crate::xlsx::load(&path).unwrap();
        assert_eq!(after_cf.sheets[0].freeze, Some((2, 1)));
        assert_eq!(after_cf.sheets[0].cf.blocks.len(), 1);
        assert!((after_cf.sheets[0].cols.size(0) - 85.0).abs() < 4.0);
        assert!((after_cf.sheets[0].cols.size(1) - 149.0).abs() < 4.0);

        // Path 2: Stream delta (`xlsx_stream_delta::set_freeze_xml`) + cell edit + freeze change.
        rewrite_non_self_closing_header(&path);
        let mut loaded2 = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded2.sheets[0].freeze, Some((1, 0)));
        loaded2.sheets[0].set(12, 3, Cell { value: Value::Text("F7608".into()), formula: None });
        loaded2.sheets[0].freeze = Some((3, 0));
        loaded2.sheets[0].freeze_dirty = true;
        crate::xlsx::save_atomic(&path, &loaded2).unwrap();
        let after_delta = crate::xlsx::load(&path).unwrap();
        assert_eq!(after_delta.sheets[0].freeze, Some((3, 0)));
        assert_eq!(after_delta.sheets[0].get(12, 3).unwrap().value, Value::Text("F7608".into()));

        // Path 3: Parallel clean-shell rebuild (`xlsx_fresh::rebuild_from_base`) + unfreeze (`None`).
        rewrite_non_self_closing_header(&path);
        let mut loaded3 = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded3.sheets[0].freeze, Some((1, 0)));
        loaded3.sheets[0].freeze = None;
        loaded3.sheets[0].freeze_dirty = true;
        loaded3.sheets.push(crate::model::Sheet::new("Extra"));
        crate::xlsx::save_atomic(&path, &loaded3).unwrap();
        let after_rebuild = crate::xlsx::load(&path).unwrap();
        assert_eq!(after_rebuild.sheets[0].freeze, None);
        assert_eq!(after_rebuild.sheets.len(), 2);
        let final_xml = String::from_utf8(
            crate::fixups::read_part_file(&path, &sheet_targets(&path).unwrap()["Sheet1"]).unwrap(),
        )
        .unwrap();
        assert!(final_xml.contains(r#"<selection pane="bottomLeft" activeCell="D13" sqref="D13"></selection>"#));
    }
}

// ---------------------------------------------------------------------------
// 自动筛选
// ---------------------------------------------------------------------------

pub fn auto_filter_xml(f: &crate::sort_filter::Filter) -> String {
    let mut tmp = Vec::new();
    auto_filter_xml_with_dxfs(f, &mut tmp)
}

fn intern_color_filter_dxf(dxfs: &mut Vec<crate::cf::Dxf>, want: crate::cf::Dxf) -> usize {
    if let Some(pos) = dxfs.iter().position(|d| *d == want) {
        return pos;
    }
    let idx = dxfs.len();
    dxfs.push(want);
    idx
}

pub fn auto_filter_xml_with_dxfs(
    f: &crate::sort_filter::Filter,
    dxfs: &mut Vec<crate::cf::Dxf>,
) -> String {
    let (r1, c1, r2, c2) = f.range;
    let mut out = format!(
        "<autoFilter ref=\"{}{}:{}{}\">",
        crate::model::col_label(c1),
        r1 + 1,
        crate::model::col_label(c2),
        r2 + 1
    );
    let mut cols: Vec<u32> = f.allows.keys().copied().collect();
    for c in f
        .criteria
        .keys()
        .chain(f.date_groups.keys())
        .chain(f.color_filters.keys())
        .chain(f.multi_color_filters.keys())
        .chain(f.top_filters.keys())
        .chain(f.dynamic_filters.keys())
    {
        if !cols.contains(c) {
            cols.push(*c);
        }
    }
    cols.sort();
    for col in cols {
        if col < c1 || col > c2 {
            continue;
        }
        let col_id = col - c1;
        if let Some(tf) = f.top_filters.get(&col) {
            out.push_str(&format!(
                "<filterColumn colId=\"{col_id}\"><top10 top=\"{}\" percent=\"{}\" val=\"{}\"/></filterColumn>",
                if tf.top { 1 } else { 0 },
                if tf.percent { 1 } else { 0 },
                crate::sort_filter::TopFilter::clamped_count(tf.percent, tf.count)
            ));
            continue;
        }
        if let Some(df) = f.dynamic_filters.get(&col) {
            out.push_str(&format!(
                "<filterColumn colId=\"{col_id}\"><dynamicFilter type=\"{}\"/></filterColumn>",
                df.as_ooxml()
            ));
            continue;
        }
        if let Some(cf) = f
            .color_filters
            .get(&col)
            .or_else(|| f.multi_color_filters.get(&col).and_then(|v| v.first()))
        {
            // OOXML exposes one color per column. Keep the standard first color and
            // preserve the full OR selection in an ignorable extension for CELLAN.
            let extra = f.multi_color_filters.get(&col)
                .filter(|colors| colors.len() > 1 && colors.first() == Some(cf))
                .and_then(|colors| serde_json::to_string(colors).ok())
                .map(|json| format!(
                    r#" xmlns:cln="urn:cellan:filter:1" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="cln" cln:colors="{}""#,
                    crate::xml_text::attr(&json)
                ))
                .unwrap_or_default();
            match cf {
                crate::sort_filter::ColorFilter::Fill(None) => {
                    out.push_str(&format!(
                        "<filterColumn colId=\"{col_id}\"><colorFilter{extra} cellColor=\"1\"/></filterColumn>"
                    ));
                }
                crate::sort_filter::ColorFilter::Fill(Some(rgb)) => {
                    let id = intern_color_filter_dxf(
                        dxfs,
                        crate::cf::Dxf {
                            fill: Some(*rgb),
                            ..Default::default()
                        },
                    );
                    out.push_str(&format!(
                        "<filterColumn colId=\"{col_id}\"><colorFilter{extra} dxfId=\"{id}\" cellColor=\"1\"/></filterColumn>"
                    ));
                }
                crate::sort_filter::ColorFilter::Font(rgb) => {
                    let id = intern_color_filter_dxf(
                        dxfs,
                        crate::cf::Dxf {
                            color: Some(*rgb),
                            ..Default::default()
                        },
                    );
                    out.push_str(&format!(
                        "<filterColumn colId=\"{col_id}\"><colorFilter{extra} dxfId=\"{id}\" cellColor=\"0\"/></filterColumn>"
                    ));
                }
            }
            continue;
        }
        if let Some(crit) = f.criteria.get(&col) {
            // 条件筛选：介于写成两条 and="1"；文本筛选使用 OOXML 标准 equal/notEqual + 通配符
            use crate::sort_filter::CmpOp;
            use std::borrow::Cow;
            let write_one_custom = |out: &mut String, op: CmpOp, val: &str| {
                let (op, val) = match op {
                    CmpOp::Contains | CmpOp::Begins | CmpOp::Ends => {
                        (CmpOp::Eq, Cow::Owned(op.text_pattern(val)))
                    }
                    CmpOp::NotContains => (CmpOp::Ne, Cow::Owned(op.text_pattern(val))),
                    _ => (op, Cow::Borrowed(val)),
                };
                out.push_str(&format!(
                    "<customFilter operator=\"{}\" val=\"{}\"/>",
                    op.xml_operator(),
                    crate::xml_text::attr(&val)
                ));
            };
            // Only for two conditions: WPS adds `equal ""` to a lone one marked "and",
            // and reapplying that filter hides every row.
            let is_and = crit.op == CmpOp::Between
                || crit.second.as_ref().is_some_and(|(and, _, _)| *and);
            let and_attr = if is_and { " and=\"1\"" } else { "" };
            out.push_str(&format!(
                "<filterColumn colId=\"{col_id}\"><customFilters{and_attr}>"
            ));
            if crit.op == CmpOp::Between {
                let (lo, hi) = crit.ordered_between_bounds();
                write_one_custom(&mut out, CmpOp::Ge, lo);
                write_one_custom(&mut out, CmpOp::Le, hi);
            } else {
                write_one_custom(&mut out, crit.op, &crit.val);
                if let Some((_, op2, val2)) = &crit.second {
                    write_one_custom(&mut out, *op2, val2);
                }
            }
            out.push_str("</customFilters></filterColumn>");
            continue;
        }
        let set = f.allows.get(&col);
        let dgs = f.date_groups.get(&col).filter(|v| !v.is_empty());
        if set.is_none() && dgs.is_none() {
            continue;
        }
        let has_blank = set.is_some_and(|s| s.contains(""));
        let blank_attr = if has_blank { " blank=\"1\"" } else { "" };
        out.push_str(&format!("<filterColumn colId=\"{col_id}\"><filters{blank_attr}>"));
        if let Some(set) = set {
            let mut vals: Vec<&String> = set.iter().filter(|v| !v.is_empty()).collect();
            vals.sort();
            for v in vals {
                out.push_str(&format!("<filter val=\"{}\"/>", crate::xml_text::attr(v)));
            }
        }
        if let Some(groups) = dgs {
            let mut sorted = groups.clone();
            sorted.sort();
            sorted.dedup();
            for dg in sorted {
                match (dg.month, dg.day) {
                    (Some(m), Some(d)) => {
                        use crate::sort_filter::DateClock;
                        let attrs = match dg.clock {
                            DateClock::Unspecified => "dateTimeGrouping=\"day\"".to_owned(),
                            DateClock::Hour(h) => format!("hour=\"{h}\" dateTimeGrouping=\"hour\""),
                            DateClock::Minute(h, m) => {
                                format!("hour=\"{h}\" minute=\"{m}\" dateTimeGrouping=\"minute\"")
                            }
                            DateClock::Second(h, m, s) => format!(
                                "hour=\"{h}\" minute=\"{m}\" second=\"{s}\" dateTimeGrouping=\"second\""
                            ),
                        };
                        out.push_str(&format!(
                            "<dateGroupItem year=\"{}\" month=\"{m}\" day=\"{d}\" {attrs}/>",
                            dg.year,
                        ));
                    }
                    (Some(m), None) => out.push_str(&format!(
                        "<dateGroupItem year=\"{}\" month=\"{}\" dateTimeGrouping=\"month\"/>",
                        dg.year, m
                    )),
                    _ => out.push_str(&format!(
                        "<dateGroupItem year=\"{}\" dateTimeGrouping=\"year\"/>",
                        dg.year
                    )),
                }
            }
        }
        out.push_str("</filters></filterColumn>");
    }
    out.push_str("</autoFilter>");
    out
}

pub(crate) fn find_exact_open_tag(haystack: &str, open_tag: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(open_tag) {
        let pos = from + rel;
        let end = pos + open_tag.len();
        if matches!(
            bytes.get(end).copied(),
            Some(b' ' | b'>' | b'/' | b'\t' | b'\r' | b'\n')
        ) {
            return Some(pos);
        }
        from = end;
    }
    None
}

fn find_sheet_data_end(xml: &str, _pfx: &str) -> usize {
    worksheet_grid(xml).ok().flatten().map_or(0, |(_, end)| end)
}

pub(crate) fn apply_xml_prefix(fragment: &str, pfx: &str) -> String {
    if pfx.is_empty() || fragment.is_empty() {
        return fragment.to_owned();
    }
    if let Some(gt) = fragment.find('>') {
        let root_open = &fragment[..gt];
        if root_open.contains(" xmlns=")
            || root_open.contains("\txmlns=")
            || root_open.contains("\nxmlns=")
            || root_open.contains("\rxmlns=")
        {
            return fragment.to_owned();
        }
    }
    let bytes = fragment.as_bytes();
    let mut out = String::with_capacity(fragment.len() + pfx.len() * 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if fragment[i..].starts_with("<!--") {
                if let Some(end) = fragment[i + 4..].find("-->") {
                    let next = i + 4 + end + 3;
                    out.push_str(&fragment[i..next]);
                    i = next;
                    continue;
                }
            } else if fragment[i..].starts_with("<![CDATA[") {
                if let Some(end) = fragment[i + 9..].find("]]>") {
                    let next = i + 9 + end + 3;
                    out.push_str(&fragment[i..next]);
                    i = next;
                    continue;
                }
            } else if bytes.get(i + 1).is_some_and(|&b| b == b'?' || b == b'!') {
                if let Some(end) = fragment[i..].find('>') {
                    let next = i + end + 1;
                    out.push_str(&fragment[i..next]);
                    i = next;
                    continue;
                }
            }
            let is_close = bytes.get(i + 1) == Some(&b'/');
            let name_start = i + if is_close { 2 } else { 1 };
            if name_start < bytes.len()
                && (bytes[name_start].is_ascii_alphabetic() || bytes[name_start] == b'_')
            {
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && !bytes[name_end].is_ascii_whitespace()
                    && bytes[name_end] != b'>'
                    && bytes[name_end] != b'/'
                {
                    name_end += 1;
                }
                let qname = &fragment[name_start..name_end];
                out.push_str(&fragment[i..name_start]);
                if !qname.contains(':') {
                    out.push_str(pfx);
                }
                out.push_str(qname);
                i = name_end;
                continue;
            }
        }
        let next_lt = fragment[i + 1..]
            .find('<')
            .map_or(bytes.len(), |rel| i + 1 + rel);
        out.push_str(&fragment[i..next_lt]);
        i = next_lt;
    }
    out
}

pub fn strip_auto_filter(xml: &str) -> String {
    strip_tag_for_prefix(xml, "autoFilter", worksheet_root_prefix(xml))
}

pub(crate) fn strip_tag_for_prefix(xml: &str, local: &str, pfx: &str) -> String {
    use quick_xml::{NsReader, name::ResolveResult};

    // Most callers already supply the metadata shell. A combined row + metadata
    // edit can also pass the full worksheet. Keep the large grid out of this pass
    // and translate the two metadata slices back to original byte positions.
    let grid = if local != "dxfs" && xml.len() >= 64 * 1024 {
        match worksheet_grid(xml) {
            Ok(Some((bytes, _))) => bytes,
            Ok(None) => 0..0,
            Err(_) => return xml.to_owned(),
        }
    } else {
        0..0
    };
    let compact;
    let view = if grid.is_empty() {
        xml
    } else {
        compact = [&xml[..grid.start], &xml[grid.end..]].concat();
        &compact
    };
    if !view.contains(local) {
        return xml.to_owned();
    }
    let input = view.strip_prefix('\u{feff}').unwrap_or(view);
    let original = |at: usize| {
        let at = at + (view.len() - input.len());
        if at > grid.start { at + grid.len() } else { at }
    };
    let mut reader = NsReader::from_str(input);
    // A filter suffix may be supplied without the worksheet opening tag.
    let filter = local == "autoFilter";
    reader.config_mut().allow_unmatched_ends = filter;
    let mut out = String::with_capacity(xml.len());
    let mut kept = 0;
    let mut root_ns = None;
    let property = matches!(local, "tabColor" | "outlinePr");
    let mut in_properties = false;
    loop {
        let start = original(reader.buffer_position() as usize);
        let Ok((ns, event)) = reader.read_resolved_event() else { return xml.to_owned() };
        let uri = match ns {
            ResolveResult::Bound(n) => n.0,
            ResolveResult::Unbound | ResolveResult::Unknown(_) => "",
        };
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(tag) if root_ns.is_none()
                && (!filter || tag.local_name().as_ref() == "worksheet") =>
            {
                root_ns = Some(uri.to_owned());
                reader.config_mut().allow_unmatched_ends = false;
            }
            Event::Start(tag) | Event::Empty(tag) => {
                let same_ns = match root_ns.as_deref() {
                    Some(root) => root == uri
                        && (!uri.is_empty() || prefix_of_qname(tag.name().as_ref()) == pfx),
                    None => filter && uri.is_empty(),
                };
                let name = tag.local_name();
                // All other targets are direct children of worksheet or styleSheet.
                if property && !in_properties && !empty && same_ns && name.as_ref() == "sheetPr" {
                    in_properties = true;
                    continue;
                }
                if !empty && reader.read_to_end(tag.name()).is_err() {
                    return xml.to_owned();
                }
                if same_ns && property == in_properties && name.as_ref() == local {
                    out.push_str(&xml[kept..start]);
                    kept = original(reader.buffer_position() as usize);
                }
            }
            Event::End(_) if in_properties => in_properties = false,
            Event::End(_) => break,
            Event::Eof if filter && root_ns.is_none() => break,
            Event::Eof => return xml.to_owned(),
            _ => {}
        }
    }
    out.push_str(&xml[kept..]);
    out
}

pub(crate) fn find_worksheet_insert_pos(xml: &str, pfx: &str, anchors: &[&str]) -> usize {
    // Only worksheet children are valid anchors. In particular a data-bar
    // cfRule can contain its own extLst before the worksheet's extLst.
    // Scan the metadata tail only, without tokenizing all the cells.
    let offset = find_sheet_data_end(xml, pfx);
    find_root_child_insert_pos(xml, pfx, anchors, offset)
        .or_else(|| xml.rfind(&format!("</{pfx}worksheet>")))
        .unwrap_or(xml.len())
}

/// A nonzero offset starts immediately after a child of the root element.
fn find_root_child_insert_pos(xml: &str, pfx: &str, anchors: &[&str], offset: usize) -> Option<usize> {
    let mut reader = Reader::from_str(&xml[offset..]);
    reader.config_mut().allow_unmatched_ends = offset != 0;
    let mut depth = usize::from(offset != 0);
    let mut scope = crate::xlsx::sheets::PartNamespace::default();
    let bound = if anchors.is_empty() {
        false
    } else {
        let mut head = Reader::from_str(xml.trim_start_matches('\u{feff}'));
        loop {
            match head.read_event().ok()? {
                Event::Start(root) => break scope.set_root(&root).is_ok(),
                Event::Empty(_) | Event::Eof => break false,
                _ => {}
            }
        }
    };
    loop {
        let at = offset + reader.buffer_position() as usize;
        let event = match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(event) => event,
        };
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                if depth == 1 && !anchors.is_empty() {
                    let matched = if bound {
                        anchors.contains(&tag.local_name().as_ref()) && scope.includes(tag).unwrap_or(false)
                    } else {
                        let name = tag.name();
                        anchors.contains(&name.0.strip_prefix(pfx).unwrap_or(name.0))
                    };
                    if matched {
                        return Some(at);
                    }
                }
                depth += usize::from(matches!(event, Event::Start(_)));
            }
            Event::End(_) if depth == 1 => return Some(at),
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// 只记录本表原生命名空间的直接扩展，区间相对于 extLst。
pub(crate) struct RootExtItem<'a> {
    pub uri: Option<String>,
    payload: Option<String>,
    unknown: bool,
    comments: String,
    raw: &'a str,
}

struct WorksheetExtensions<'a> {
    root: std::ops::Range<usize>,
    namespace: String,
    list: Option<std::ops::Range<usize>>,
    items: Vec<(std::ops::Range<usize>, RootExtItem<'a>)>,
}

pub(crate) const X14_NS: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";

/// 保留工作表的命名空间栈，回调从已验证的 x14 直接子元素开始读取。
/// 不将工作表转换为 DOM；大表只扫描网格两侧的元数据，并将区间还原到原文。
fn scan_worksheet_extensions<'a>(
    xml: &'a str,
    mut visit: impl FnMut(&str, &str, &quick_xml::NsReader<&[u8]>, usize) -> Result<()>,
) -> Result<WorksheetExtensions<'a>> {
    use quick_xml::{NsReader, name::ResolveResult};

    let grid = if xml.len() >= 64 * 1024 {
        worksheet_grid(xml)?.map_or(0..0, |(body, _)| body)
    } else {
        0..0
    };
    let compact;
    let view = if grid.is_empty() {
        xml
    } else {
        compact = [&xml[..grid.start], &xml[grid.end..]].concat();
        &compact
    };
    let input = view.strip_prefix('\u{feff}').unwrap_or(view);
    let original = |position: u64| {
        let at = position as usize + (view.len() - input.len());
        if at > grid.start { at + grid.len() } else { at }
    };
    let mut reader = NsReader::from_str(input);
    let mut root = None;
    let mut namespace = String::new();
    let mut list: Option<std::ops::Range<usize>> = None;
    let mut in_list = false;
    let mut items = Vec::new();
    loop {
        let at = original(reader.buffer_position());
        let (ns, event) = reader.read_resolved_event()?;
        let uri = match ns {
            ResolveResult::Bound(n) => n.0,
            ResolveResult::Unbound => "",
            ResolveResult::Unknown(_) => anyhow::bail!("工作表扩展使用未声明的前缀"),
        };
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(tag) | Event::Empty(tag) if root.is_none() => {
                anyhow::ensure!(tag.local_name().as_ref() == "worksheet"
                    && matches!(uri, "" | "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
                        | "http://purl.oclc.org/ooxml/spreadsheetml/main"),
                    "找不到原生 worksheet 根节点");
                namespace = uri.to_owned();
                let end = if empty { original(reader.buffer_position()) } else { at };
                root = Some(at..end);
            }
            Event::Start(tag) | Event::Empty(tag) => {
                anyhow::ensure!(root.as_ref().is_some_and(|r| r.is_empty()), "工作表有多个根元素");
                let native = uri == namespace;
                if !in_list && native && tag.local_name().as_ref() == "extLst" {
                    anyhow::ensure!(list.is_none(), "工作表有多个直接 extLst，无法确定写入位置");
                    list = Some(at..original(reader.buffer_position()));
                    in_list = !empty;
                } else if in_list && native && tag.local_name().as_ref() == "ext" {
                    let uri = tag.try_get_attribute("uri")?
                        .map(|attr| crate::model::xml_unescape(attr.value.as_ref()));
                    let mut payload = None;
                    let mut unknown = false;
                    let mut comments = String::new();
                    if !empty {
                        loop {
                            let start = original(reader.buffer_position());
                            let (child_ns, child) = reader.read_resolved_event()?;
                            let x14 = matches!(child_ns, ResolveResult::Bound(n) if n.0 == X14_NS);
                            let paired = matches!(child, Event::Start(_));
                            match child {
                                Event::Start(t) | Event::Empty(t) => {
                                    if x14 && payload.is_none() {
                                        let local = t.local_name().as_ref().to_owned();
                                        if paired {
                                            visit(
                                                uri.as_deref().unwrap_or(""),
                                                &local,
                                                &reader,
                                                original(reader.buffer_position()),
                                            )?;
                                        }
                                        payload = Some(local);
                                    } else {
                                        unknown = true;
                                    }
                                    if paired { reader.read_to_end(t.name())?; }
                                }
                                Event::End(_) => break,
                                Event::Eof => anyhow::bail!("工作表 ext 未闭合"),
                                Event::Comment(_) => comments.push_str(&xml[start..original(reader.buffer_position())]),
                                Event::Text(t) if t.as_ref().trim().is_empty() => {}
                                _ => unknown = true,
                            }
                        }
                    }
                    let end = original(reader.buffer_position());
                    let from = list.as_ref().context("找不到 ext 的上级 extLst")?.start;
                    items.push((at - from..end - from, RootExtItem { uri, payload, unknown, comments, raw: &xml[at..end] }));
                } else if !empty {
                    reader.read_to_end(tag.name())?;
                }
            }
            Event::End(_) if in_list => {
                list.as_mut().context("找不到 extLst")?.end = original(reader.buffer_position());
                in_list = false;
            }
            Event::End(_) => {
                root.as_mut().context("找不到 worksheet")?.end = original(reader.buffer_position());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let root = root.context("工作表缺少 worksheet")?;
    anyhow::ensure!(!root.is_empty() && !in_list, "工作表或扩展容器未闭合");
    Ok(WorksheetExtensions { root, namespace, list, items })
}

fn worksheet_extensions(xml: &str) -> Result<WorksheetExtensions<'_>> {
    scan_worksheet_extensions(xml, |_, _, _, _| Ok(()))
}

/// Slot offsets refer to the original metadata shell, including its BOM
/// and the possibly skipped worksheet grid. Never parse an unbound fragment.
pub(crate) fn visit_x14_slots(
    xml: &str,
    extension_uri: &str,
    payload: &str,
    mut read: impl FnMut(quick_xml::NsReader<&[u8]>, usize) -> Result<()>,
) -> Result<()> {
    let found = scan_worksheet_extensions(xml, |uri, name, reader, at| {
        if uri.eq_ignore_ascii_case(extension_uri) && name == payload {
            read(reader.clone(), at)?;
        }
        Ok(())
    })?;
    let mut matches = found.items.iter().filter(|(_, item)| {
        item.uri
            .as_deref()
            .is_some_and(|u| u.eq_ignore_ascii_case(extension_uri))
    });
    if let Some((_, item)) = matches.next() {
        anyhow::ensure!(
            matches.next().is_none() && !item.unknown && item.payload.as_deref() == Some(payload),
            "工作表 {payload} 扩展不能唯一定位，已保留原件"
        );
    }
    Ok(())
}

pub(crate) fn visit_x14_extension(
    xml: &str,
    extension_uri: &str,
    payload: &str,
    mut read: impl FnMut(quick_xml::NsReader<&[u8]>) -> Result<()>,
) -> Result<()> {
    scan_worksheet_extensions(xml, |uri, name, reader, _| {
        if uri.eq_ignore_ascii_case(extension_uri) && name == payload {
            // 克隆的是元数据切片的游标和命名空间绑定，不复制表数据。
            read(reader.clone())?;
        }
        Ok(())
    })?;
    Ok(())
}

/// 清理最后一条扩展时，只在确实没有未知子节点、注释等内容时删去外壳。
fn replace_ext_list(xml: &str, span: std::ops::Range<usize>, updated: &str) -> String {
    let empty = open_tag_end(updated, 0).zip(updated.rfind("</"))
        .is_some_and(|(open, close)| open < close && updated[open + 1..close].trim().is_empty());
    let mut out = xml.to_owned();
    out.replace_range(span, if empty { "" } else { updated });
    out
}

pub(crate) fn try_upsert_root_ext(
    xml: &str,
    matches_old: impl Fn(&RootExtItem<'_>) -> bool,
    payload: &str,
    new_ext_raw: Option<&str>,
) -> Result<String> {
    let WorksheetExtensions { root, namespace, list, items } = worksheet_extensions(xml)?;
    let parent = list.as_ref().unwrap_or(&root);
    let pfx = crate::xml_scope::tag_prefix(&xml[parent.clone()]);
    let next = new_ext_raw.map(|raw| {
        // 现有 extLst 可能本身叫 x14:extLst。生成的 ext 会局部声明 x14，
        // 此时用默认命名空间限定外层 ext，以免它跟随子节点切换到 x14。
        if pfx == "x14:" && raw.starts_with("<ext ") {
            raw.replacen("<ext ", &format!("<ext xmlns=\"{namespace}\" "), 1)
        } else {
            apply_xml_prefix(raw, pfx)
        }
    });
    if let Some(span) = list {
        let mut updated = xml[span.clone()].to_owned();
        let mut changed = false;
        for (range, item) in items.into_iter().rev() {
            if matches_old(&item) {
                anyhow::ensure!(!item.unknown && item.payload.as_deref().is_none_or(|name| name == payload),
                    "工作表 {payload} 扩展含有无法识别的内容，已保留原件");
                // 移除整个旧 ext 时让其直接注释留在原位置，不能误删旁边的其他扩展。
                updated.replace_range(range, &item.comments);
                changed = true;
            }
        }
        if let Some(raw) = next {
            updated = append_to_range(&updated, 0..updated.len(), &raw)?;
        } else if !changed {
            return Ok(xml.to_owned());
        }
        return Ok(replace_ext_list(xml, span, &updated));
    }
    let Some(raw) = next else { return Ok(xml.to_owned()) };
    append_to_range(xml, root, &format!("<{pfx}extLst>{raw}</{pfx}extLst>"))
}

#[derive(Clone, Debug)]
struct MainCfIdLink {
    rule_type: String,
    bar_rgb: Option<String>,
    bar_thresholds: Vec<String>,
    priority: Option<u32>,
    dxf_id: Option<u32>,
    ordinal: usize,
    sqref: String,
    guid: String,
    extlst_xml: String,
}

fn extract_main_cf_id_links(xml: &str, pfx: &str) -> Vec<MainCfIdLink> {
    if !xml.contains("B025F937") && !xml.contains(":id>") && !xml.contains("x14:id") {
        return Vec::new();
    }
    let offset = find_sheet_data_end(xml, pfx);
    let mut reader = Reader::from_str(&xml[offset..]);
    reader.config_mut().allow_unmatched_ends = offset != 0;
    let mut depth = usize::from(offset != 0);
    let mut out = Vec::new();
    let mut cur_sqref = String::new();
    let mut in_cf = false;
    let mut ordinal = 0usize;
    let mut cur_rule: Option<(String, Option<u32>, Option<u32>, usize)> = None;
    let mut extlst_start: Option<usize> = None;
    let mut in_id = false;
    let mut id_buf = String::new();
    let mut cur_guid: Option<String> = None;
    let mut bar_rgb = None;
    let mut bar_thresholds = Vec::new();

    loop {
        let at = offset + reader.buffer_position() as usize;
        let ev = match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        let after = offset + reader.buffer_position() as usize;
        if let Event::Start(e) | Event::Empty(e) = &ev
            && depth == 4 && cur_rule.as_ref().is_some_and(|(ty, ..)| ty == "dataBar")
        {
            if e.local_name().as_ref() == "color" {
                bar_rgb = e.attributes().flatten().find(|a| a.key.as_ref() == "rgb")
                    .map(|a| a.value.to_ascii_uppercase());
            } else if e.local_name().as_ref() == "cfvo" {
                let attr = |name: &str| e.attributes().flatten().find(|a| a.key.as_ref() == name)
                    .map(|a| crate::model::xml_unescape(a.value.as_ref()));
                bar_thresholds.push(cf_bars::threshold(
                    attr("type").as_deref().unwrap_or("num"), attr("val").as_deref(),
                ));
            }
        }
        match ev {
            Event::Start(e) => {
                let local = e.local_name();
                if depth == 1 && local.as_ref() == "conditionalFormatting" {
                    in_cf = true;
                    cur_sqref = e
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == "sqref")
                        .map(|a| crate::model::xml_unescape(a.value.as_ref()))
                        .unwrap_or_default();
                } else if in_cf && depth == 2 && local.as_ref() == "cfRule" {
                    let mut rtype = String::new();
                    let mut prio = None;
                    let mut dxf = None;
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "type" => rtype = a.value.to_string(),
                            "priority" => prio = a.value.parse::<u32>().ok(),
                            "dxfId" => dxf = a.value.parse::<u32>().ok(),
                            _ => {}
                        }
                    }
                    bar_rgb = None;
                    bar_thresholds.clear();
                    cur_rule = Some((rtype, prio, dxf, ordinal));
                    ordinal += 1;
                    extlst_start = None;
                    cur_guid = None;
                } else if cur_rule.is_some() && depth == 3 && local.as_ref() == "extLst" {
                    extlst_start = Some(at);
                    cur_guid = None;
                } else if extlst_start.is_some() && local.as_ref() == "id" {
                    in_id = true;
                    id_buf.clear();
                }
                depth += 1;
            }
            Event::Empty(e) => {
                if in_cf && depth == 2 && e.local_name().as_ref() == "cfRule" {
                    ordinal += 1;
                }
            }
            Event::Text(t) if in_id => {
                id_buf.push_str(&crate::model::xml_unescape(&t));
            }
            Event::GeneralRef(e) if in_id => {
                let name = e.into_inner().to_string();
                id_buf.push_str(&crate::model::resolve_entity(&name));
            }
            Event::End(e) => {
                let local = e.local_name();
                if in_id && local.as_ref() == "id" {
                    let g = id_buf.trim().to_string();
                    if !g.is_empty() {
                        cur_guid = Some(g);
                    }
                    in_id = false;
                    id_buf.clear();
                } else if depth == 4
                    && extlst_start.is_some()
                    && local.as_ref() == "extLst"
                {
                    if let (Some(es), Some(guid), Some((rtype, prio, dxf, ord))) =
                        (extlst_start.take(), cur_guid.take(), cur_rule.as_ref())
                    {
                        out.push(MainCfIdLink {
                            rule_type: rtype.clone(),
                            bar_rgb: bar_rgb.take(),
                            bar_thresholds: std::mem::take(&mut bar_thresholds),
                            priority: *prio,
                            dxf_id: *dxf,
                            ordinal: *ord,
                            sqref: cur_sqref.clone(),
                            guid,
                            extlst_xml: xml[es..after].to_string(),
                        });
                    }
                } else if depth == 3 && cur_rule.is_some() && local.as_ref() == "cfRule" {
                    cur_rule = None;
                    extlst_start = None;
                    cur_guid = None;
                } else if depth == 2 && in_cf && local.as_ref() == "conditionalFormatting" {
                    in_cf = false;
                    cur_sqref.clear();
                } else if depth == 1 {
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    out
}

fn reattach_cf_id_links(
    blocks_out: &str,
    pfx: &str,
    old_links: &[MainCfIdLink],
    bars: &mut std::collections::BTreeMap<usize, cf_bars::Bar>,
    matched_sqrefs: &mut HashMap<String, String>,
    removed_guids: &mut std::collections::HashSet<String>,
) -> String {
    struct NewRuleSlot {
        rule_type: String,
        priority: Option<u32>,
        dxf_id: Option<u32>,
        ordinal: usize,
        sqref: String,
        insert_pos: usize,
        self_closing: bool,
    }
    let mut slots = Vec::new();
    let mut r = Reader::from_str(blocks_out);
    let mut depth = 0usize;
    let mut cur_sqref = String::new();
    let mut cur_rule_meta: Option<(String, Option<u32>, Option<u32>, usize)> = None;
    let mut ordinal = 0usize;
    loop {
        let at = r.buffer_position() as usize;
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        let after = r.buffer_position() as usize;
        match ev {
            Event::Start(e) => {
                depth += 1;
                let local = e.local_name();
                if depth == 1 && local.as_ref() == "conditionalFormatting" {
                    cur_sqref = e
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == "sqref")
                        .map(|a| crate::model::xml_unescape(a.value.as_ref()))
                        .unwrap_or_default();
                } else if depth == 2 && local.as_ref() == "cfRule" {
                    let mut rtype = String::new();
                    let mut prio = None;
                    let mut dxf = None;
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "type" => rtype = a.value.to_string(),
                            "priority" => prio = a.value.parse::<u32>().ok(),
                            "dxfId" => dxf = a.value.parse::<u32>().ok(),
                            _ => {}
                        }
                    }
                    cur_rule_meta = Some((rtype, prio, dxf, ordinal));
                    ordinal += 1;
                }
            }
            Event::Empty(e) => {
                if depth == 1 && e.local_name().as_ref() == "cfRule" {
                    let mut rtype = String::new();
                    let mut prio = None;
                    let mut dxf = None;
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "type" => rtype = a.value.to_string(),
                            "priority" => prio = a.value.parse::<u32>().ok(),
                            "dxfId" => dxf = a.value.parse::<u32>().ok(),
                            _ => {}
                        }
                    }
                    slots.push(NewRuleSlot {
                        rule_type: rtype,
                        priority: prio,
                        dxf_id: dxf,
                        ordinal,
                        sqref: cur_sqref.clone(),
                        insert_pos: after - 2,
                        self_closing: true,
                    });
                    ordinal += 1;
                }
            }
            Event::End(e) => {
                if depth == 2 && e.local_name().as_ref() == "cfRule" {
                    if let Some((rtype, prio, dxf, ord)) = cur_rule_meta.take() {
                        slots.push(NewRuleSlot {
                            rule_type: rtype,
                            priority: prio,
                            dxf_id: dxf,
                            ordinal: ord,
                            sqref: cur_sqref.clone(),
                            insert_pos: at,
                            self_closing: false,
                        });
                    }
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    let mut used_slots = vec![false; slots.len()];
    let mut insertions: Vec<(usize, bool, String)> = Vec::new();
    // Reserve exact ranges before considering moves. A deleted rule must not
    // claim the first surviving slot merely because its ordinal was reused.
    let mut matched = vec![None; old_links.len()];
    for pass in 0..6 {
        for (li, link) in old_links.iter().enumerate() {
            if matched[li].is_some() { continue; }
            let pick = slots.iter().enumerate().position(|(i, slot)| {
                if used_slots[i] || slot.rule_type != link.rule_type { return false; }
                let range = slot.sqref == link.sqref;
                let priority = slot.priority == link.priority;
                let style = slot.dxf_id == link.dxf_id && link.bar_rgb.as_ref()
                    .is_none_or(|old| bars.get(&slot.ordinal).is_none_or(|new| new.positive == *old));
                match pass {
                    0 => range && style && priority,
                    1 => range && style,
                    2 => range && priority,
                    3 => style && priority,
                    4 => priority && slot.ordinal == link.ordinal,
                    _ => link.rule_type != "dataBar" && (slot.ordinal == link.ordinal || style),
                }
            });
            if let Some(i) = pick {
                used_slots[i] = true;
                matched[li] = Some(i);
            }
        }
    }
    for (link, pick) in old_links.iter().zip(matched) {
        let key = link.guid.to_ascii_uppercase();
        if let Some(si) = pick {
            let slot = &slots[si];
            if let Some(bar) = bars.get_mut(&slot.ordinal) {
                bar.id.clone_from(&link.guid);
                bar.previous_thresholds.clone_from(&link.bar_thresholds);
                bar.previous_positive.clone_from(&link.bar_rgb);
            }
            matched_sqrefs.insert(key, slot.sqref.clone());
            insertions.push((slot.insert_pos, slot.self_closing, link.extlst_xml.clone()));
        } else {
            removed_guids.insert(key);
        }
    }
    for slot in &slots {
        if let Some(bar) = bars.get_mut(&slot.ordinal) && bar.id.is_empty() {
            bar.id = crate::notes::new_ooxml_guid();
            insertions.push((slot.insert_pos, slot.self_closing, bar.link(pfx)));
        }
    }
    if insertions.is_empty() {
        return blocks_out.to_string();
    }
    insertions.sort_by_key(|(pos, _, _)| *pos);
    let mut out = blocks_out.to_string();
    for (pos, self_closing, ext_xml) in insertions.into_iter().rev() {
        if self_closing {
            out.replace_range(pos..pos + 2, &format!(">{ext_xml}</{pfx}cfRule>"));
        } else {
            out.insert_str(pos, &ext_xml);
        }
    }
    out
}

fn sync_paired_x14_cf_guids(
    xml: &str,
    matched_sqrefs: &HashMap<String, String>,
    removed_guids: &std::collections::HashSet<String>,
) -> String {
    let Ok(WorksheetExtensions { list: Some(span), items, .. }) = worksheet_extensions(xml) else {
        return xml.to_string();
    };
    let extlst = &xml[span.clone()];
    let mut updated_exts: Vec<(std::ops::Range<usize>, Option<String>)> = Vec::new();
    for (range, item) in &items {
        if !is_x14_cf_ext(item) {
            continue;
        }
        let next = patch_x14_cf_ext_block(
            item.raw,
            "",
            &[],
            &[],
            Some(matched_sqrefs),
            Some(removed_guids),
        );
        if next.as_deref() != Some(item.raw) {
            updated_exts.push((range.clone(), next));
        }
    }
    if updated_exts.is_empty() {
        return xml.to_string();
    }
    let mut extlst_mut = extlst.to_string();
    for (range, repl) in updated_exts.into_iter().rev() {
        extlst_mut.replace_range(range, repl.as_deref().unwrap_or(""));
    }
    replace_ext_list(xml, span, &extlst_mut)
}

fn rewrite_x14_formula(
    formula: &str,
    own_sheet: &str,
    sheet_renames: &[(String, Option<String>)],
    shifts: &[(String, u8, u32, u32, bool)],
) -> String {
    let mut cur = formula.to_string();
    if !sheet_renames.is_empty() {
        // 2-pass swap-safe sheet rename (and delete -> #REF!)
        let mut temps: Vec<(String, String)> = Vec::new();
        for (i, (old, new)) in sheet_renames.iter().enumerate() {
            match new {
                Some(new_name) => {
                    let placeholder = format!("__cln_x14_rn_{i}__");
                    let next = crate::refs::rewrite_sheet(&cur, old, Some(&placeholder));
                    if next != cur {
                        cur = next;
                        temps.push((placeholder, new_name.clone()));
                    }
                }
                None => {
                    cur = crate::refs::rewrite_sheet(&cur, old, None);
                }
            }
        }
        for (placeholder, new_name) in temps {
            cur = crate::refs::rewrite_sheet(&cur, &placeholder, Some(&new_name));
        }
    }
    for (sheet, axis, at, n, delete) in shifts {
        let sh = crate::refs::Shift {
            axis: if *axis == 0 {
                crate::refs::Axis::Row
            } else {
                crate::refs::Axis::Col
            },
            at: *at,
            n: *n,
            delete: *delete,
            target_sheet: sheet.clone(),
            own_sheet: own_sheet.to_string(),
            translate: None,
            row_filter: None,
            col_filter: None,
        };
        cur = crate::refs::rewrite(&cur, &sh);
    }
    cur
}

fn shift_x14_sqref(
    sqref: &str,
    own_sheet: &str,
    shifts: &[(String, u8, u32, u32, bool)],
) -> Option<String> {
    let mut ranges = crate::cf::parse_sqref(sqref);
    if ranges.is_empty() {
        return Some(sqref.to_string());
    }
    let mut changed = false;
    for (sheet, axis, at, n, delete) in shifts {
        if !sheet.eq_ignore_ascii_case(own_sheet) {
            continue;
        }
        let sh = crate::refs::Shift {
            axis: if *axis == 0 {
                crate::refs::Axis::Row
            } else {
                crate::refs::Axis::Col
            },
            at: *at,
            n: *n,
            delete: *delete,
            target_sheet: sheet.clone(),
            own_sheet: own_sheet.to_string(),
            translate: None,
            row_filter: None,
            col_filter: None,
        };
        let max_idx = if *axis == 0 {
            crate::sync::MAX_ROWS - 1
        } else {
            crate::sync::MAX_COLS - 1
        };
        let map_axis = |lo: u32, hi: u32| -> Option<(u32, u32)> {
            let (lo, hi) = (lo.min(hi), lo.max(hi));
            if lo == 0 && hi == max_idx {
                return Some((0, max_idx));
            }
            if !*delete && hi == max_idx {
                let mapped_lo = sh.map_bounded(lo)?;
                return Some((mapped_lo, max_idx));
            }
            let (x, y) = sh.map_range(lo, hi)?;
            (x <= max_idx).then_some((x, y.min(max_idx)))
        };
        let mut next = Vec::with_capacity(ranges.len());
        for (r1, c1, r2, c2) in ranges {
            let mapped = if *axis == 0 {
                map_axis(r1, r2).map(|(x, y)| (x, c1, y, c2))
            } else {
                map_axis(c1, c2).map(|(x, y)| (r1, x, r2, y))
            };
            if let Some(m) = mapped {
                if m != (r1, c1, r2, c2) {
                    changed = true;
                }
                next.push(m);
            } else {
                changed = true;
            }
        }
        ranges = next;
        if ranges.is_empty() {
            return None;
        }
    }
    if !changed {
        return Some(sqref.to_string());
    }
    let parts: Vec<String> = ranges.iter().map(range_sqref).collect();
    Some(parts.join(" "))
}

/// 改写单条 `<ext>...<x14:conditionalFormattings>...</x14:conditionalFormattings></ext>`。
/// 若所有 `<x14:conditionalFormatting>` 均被删空则返回 `None`。
fn patch_x14_cf_ext_block(
    ext_raw: &str,
    own_sheet: &str,
    sheet_renames: &[(String, Option<String>)],
    shifts: &[(String, u8, u32, u32, bool)],
    paired_guid_sqrefs: Option<&HashMap<String, String>>,
    removed_guids: Option<&std::collections::HashSet<String>>,
) -> Option<String> {
    // 找出每个 `<x14:conditionalFormatting>...</x14:conditionalFormatting>` 块并逐个处理
    let mut cf_spans: Vec<std::ops::Range<usize>> = Vec::new();
    let mut r = Reader::from_str(ext_raw);
    let mut depth = 0usize;
    let mut block_start: Option<usize> = None;
    loop {
        let at = r.buffer_position() as usize;
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        let after = r.buffer_position() as usize;
        match ev {
            Event::Start(e) => {
                depth += 1;
                if e.local_name().as_ref() == "conditionalFormatting" && block_start.is_none() {
                    block_start = Some(at);
                }
            }
            Event::End(e) => {
                if e.local_name().as_ref() == "conditionalFormatting"
                    && let Some(s) = block_start.take()
                {
                    cf_spans.push(s..after);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    if cf_spans.is_empty() {
        return Some(ext_raw.to_string());
    }
    let mut out = ext_raw.to_string();
    let mut kept_blocks = 0usize;
    for span in cf_spans.into_iter().rev() {
        let block = &ext_raw[span.clone()];
        match rewrite_single_x14_cf_block(
            block,
            own_sheet,
            sheet_renames,
            shifts,
            paired_guid_sqrefs,
            removed_guids,
        ) {
            Some(next) => {
                kept_blocks += 1;
                if next != block {
                    out.replace_range(span, &next);
                }
            }
            None => {
                out.replace_range(span, "");
            }
        }
    }
    if kept_blocks == 0 {
        None
    } else {
        Some(out)
    }
}

fn rewrite_single_x14_cf_block(
    block: &str,
    own_sheet: &str,
    sheet_renames: &[(String, Option<String>)],
    shifts: &[(String, u8, u32, u32, bool)],
    paired_guid_sqrefs: Option<&HashMap<String, String>>,
    removed_guids: Option<&std::collections::HashSet<String>>,
) -> Option<String> {
    let mut r = Reader::from_str(block);
    let mut depth = 0usize;
    let mut rule_start: Option<usize> = None;
    let mut rule_guid: Option<String> = None;
    let mut total_rules = 0usize;
    let mut remove_rule_spans: Vec<std::ops::Range<usize>> = Vec::new();
    let mut paired_sqref_override: Option<String> = None;
    let mut sqref_text_span: Option<(std::ops::Range<usize>, String)> = None;
    let mut f_edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut in_text_tag: Option<(u8, usize)> = None; // 1 = sqref, 2 = f
    let mut buf = String::new();

    loop {
        let at = r.buffer_position() as usize;
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        let after = r.buffer_position() as usize;
        match ev {
            Event::Start(e) => {
                depth += 1;
                let local = e.local_name();
                if depth == 2 && local.as_ref() == "cfRule" {
                    total_rules += 1;
                    rule_start = Some(at);
                    rule_guid = e
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == "id")
                        .map(|a| crate::model::xml_unescape(a.value.as_ref()).to_ascii_uppercase());
                    if let Some(g) = rule_guid.as_deref()
                        && let Some(map) = paired_guid_sqrefs
                        && let Some(sq) = map.get(g)
                    {
                        paired_sqref_override = Some(sq.clone());
                    }
                } else if depth == 2 && local.as_ref() == "sqref" {
                    in_text_tag = Some((1, after));
                    buf.clear();
                } else if local.as_ref() == "f" {
                    in_text_tag = Some((2, after));
                    buf.clear();
                }
            }
            Event::Empty(e) => {
                if depth == 1 && e.local_name().as_ref() == "cfRule" {
                    total_rules += 1;
                    let guid = e
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == "id")
                        .map(|a| crate::model::xml_unescape(a.value.as_ref()).to_ascii_uppercase());
                    if let Some(g) = guid.as_deref() {
                        if removed_guids.is_some_and(|set| set.contains(g)) {
                            remove_rule_spans.push(at..after);
                        } else if let Some(map) = paired_guid_sqrefs
                            && let Some(sq) = map.get(g)
                        {
                            paired_sqref_override = Some(sq.clone());
                        }
                    }
                }
            }
            Event::Text(t) if in_text_tag.is_some() => {
                buf.push_str(&crate::model::xml_unescape(&t));
            }
            Event::GeneralRef(e) if in_text_tag.is_some() => {
                let name = e.into_inner().to_string();
                buf.push_str(&crate::model::resolve_entity(&name));
            }
            Event::End(e) => {
                let local = e.local_name();
                if let Some((kind, content_start)) = in_text_tag {
                    if kind == 1 && local.as_ref() == "sqref" {
                        sqref_text_span = Some((content_start..at, buf.clone()));
                        in_text_tag = None;
                        buf.clear();
                    } else if kind == 2 && local.as_ref() == "f" {
                        if !sheet_renames.is_empty() || !shifts.is_empty() {
                            let next =
                                rewrite_x14_formula(&buf, own_sheet, sheet_renames, shifts);
                            if next != buf {
                                f_edits.push((content_start..at, crate::xml_text::text(&next)));
                            }
                        }
                        in_text_tag = None;
                        buf.clear();
                    }
                }
                if depth == 2 && local.as_ref() == "cfRule" {
                    if let Some(rs) = rule_start.take() {
                        if let Some(g) = rule_guid.take()
                            && removed_guids.is_some_and(|set| set.contains(&g))
                        {
                            remove_rule_spans.push(rs..after);
                        }
                    }
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    if total_rules > 0 && remove_rule_spans.len() >= total_rules {
        return None;
    }

    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for rs in &remove_rule_spans {
        edits.push((rs.clone(), String::new()));
    }
    for (fr, repl) in f_edits {
        // 跳过已被删除的 cfRule 内的 f 编辑，避免区间重叠
        if !remove_rule_spans
            .iter()
            .any(|rs| fr.start >= rs.start && fr.end <= rs.end)
        {
            edits.push((fr, repl));
        }
    }
    if let Some((sq_span, old_sq)) = sqref_text_span {
        if let Some(new_sq) = paired_sqref_override {
            if new_sq != old_sq {
                edits.push((sq_span, crate::xml_text::text(&new_sq)));
            }
        } else if !shifts.is_empty() && !own_sheet.is_empty() {
            match shift_x14_sqref(&old_sq, own_sheet, shifts) {
                None => return None,
                Some(new_sq) if new_sq != old_sq => {
                    edits.push((sq_span, crate::xml_text::text(&new_sq)));
                }
                _ => {}
            }
        }
    }
    if edits.is_empty() {
        return Some(block.to_string());
    }
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = block.to_string();
    for (r, repl) in edits.into_iter().rev() {
        out.replace_range(r, &repl);
    }
    Some(out)
}

fn patch_x14_dv_ext_block(
    ext_raw: &str,
    own_sheet: &str,
    sheet_renames: &[(String, Option<String>)],
    shifts: &[(String, u8, u32, u32, bool)],
) -> Option<String> {
    let mut dv_spans: Vec<std::ops::Range<usize>> = Vec::new();
    let mut r = Reader::from_str(ext_raw);
    let mut item_start: Option<usize> = None;
    let mut container_open: Option<std::ops::Range<usize>> = None;
    loop {
        let at = r.buffer_position() as usize;
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        let after = r.buffer_position() as usize;
        match ev {
            Event::Start(e) => {
                let local = e.local_name();
                if local.as_ref() == "dataValidations" && container_open.is_none() {
                    container_open = Some(at..after);
                } else if local.as_ref() == "dataValidation" && item_start.is_none() {
                    item_start = Some(at);
                }
            }
            Event::End(e) => {
                if e.local_name().as_ref() == "dataValidation"
                    && let Some(s) = item_start.take()
                {
                    dv_spans.push(s..after);
                }
            }
            _ => {}
        }
    }
    if dv_spans.is_empty() {
        return Some(ext_raw.to_string());
    }
    let mut out = ext_raw.to_string();
    let mut kept = 0usize;
    let orig_len = dv_spans.len();
    for span in dv_spans.into_iter().rev() {
        let block = &ext_raw[span.clone()];
        let mut ir = Reader::from_str(block);
        let mut in_text: Option<(u8, usize)> = None; // 1 = sqref, 2 = f
        let mut buf = String::new();
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        let mut drop_item = false;
        loop {
            let at = ir.buffer_position() as usize;
            let ev = match ir.read_event() {
                Ok(Event::Eof) | Err(_) => break,
                Ok(ev) => ev,
            };
            let after = ir.buffer_position() as usize;
            match ev {
                Event::Start(e) => match e.local_name().as_ref() {
                    "sqref" => {
                        in_text = Some((1, after));
                        buf.clear();
                    }
                    "f" => {
                        in_text = Some((2, after));
                        buf.clear();
                    }
                    _ => {}
                },
                Event::Text(t) if in_text.is_some() => {
                    buf.push_str(&crate::model::xml_unescape(&t));
                }
                Event::GeneralRef(e) if in_text.is_some() => {
                    let name = e.into_inner().to_string();
                    buf.push_str(&crate::model::resolve_entity(&name));
                }
                Event::End(e) => {
                    if let Some((kind, content_start)) = in_text {
                        if kind == 1 && e.local_name().as_ref() == "sqref" {
                            if !shifts.is_empty() && !own_sheet.is_empty() {
                                match shift_x14_sqref(&buf, own_sheet, shifts) {
                                    None => {
                                        drop_item = true;
                                        break;
                                    }
                                    Some(next) if next != buf => {
                                        edits.push((content_start..at, crate::xml_text::text(&next)));
                                    }
                                    _ => {}
                                }
                            }
                            in_text = None;
                            buf.clear();
                        } else if kind == 2 && e.local_name().as_ref() == "f" {
                            let next =
                                rewrite_x14_formula(&buf, own_sheet, sheet_renames, shifts);
                            if next != buf {
                                edits.push((content_start..at, crate::xml_text::text(&next)));
                            }
                            in_text = None;
                            buf.clear();
                        }
                    }
                }
                _ => {}
            }
        }
        if drop_item {
            out.replace_range(span, "");
        } else {
            kept += 1;
            if !edits.is_empty() {
                edits.sort_by_key(|(r, _)| r.start);
                let mut item_mut = block.to_string();
                for (r, repl) in edits.into_iter().rev() {
                    item_mut.replace_range(r, &repl);
                }
                out.replace_range(span, &item_mut);
            }
        }
    }
    if kept == 0 {
        return None;
    }
    if kept != orig_len
        && let Some(open_span) = container_open
        && let Some(tag_slice) = out.get(open_span.clone())
        && let Some(cpos) = tag_slice.find("count=\"")
    {
        let vstart = open_span.start + cpos + "count=\"".len();
        if let Some(vend) = out[vstart..open_span.end].find('"') {
            out.replace_range(vstart..vstart + vend, &kept.to_string());
        }
    }
    Some(out)
}

/// 在工作表 XML 的根 `<extLst>` 中同步位移/重命名 `<x14:conditionalFormattings>` 及可选的 `<x14:dataValidations>`。
pub(crate) fn rewrite_worksheet_x14_extensions_xml(
    xml: &str,
    own_sheet: &str,
    sheet_renames: &[(String, Option<String>)],
    shifts: &[(String, u8, u32, u32, bool)],
    cf_rewritten: bool,
    rewrite_x14_dv: bool,
) -> String {
    if sheet_renames.is_empty() && shifts.is_empty() {
        return xml.to_string();
    }
    let has_cf = xml.contains("conditionalFormattings");
    let has_dv = rewrite_x14_dv && xml.contains("dataValidations");
    if !has_cf && !has_dv {
        return xml.to_string();
    }
    let pfx = worksheet_root_prefix(xml);
    let Ok(WorksheetExtensions { list: Some(span), items, .. }) = worksheet_extensions(xml) else {
        return xml.to_string();
    };
    let paired_sqrefs: Option<HashMap<String, String>> = if has_cf && cf_rewritten {
        let map: HashMap<String, String> = extract_main_cf_id_links(xml, pfx)
            .into_iter()
            .map(|l| (l.guid.to_ascii_uppercase(), l.sqref))
            .collect();
        (!map.is_empty()).then_some(map)
    } else {
        None
    };

    let extlst = &xml[span.clone()];
    let mut updated_exts: Vec<(std::ops::Range<usize>, Option<String>)> = Vec::new();
    for (range, item) in &items {
        if has_cf && is_x14_cf_ext(item) {
            let next = patch_x14_cf_ext_block(
                item.raw,
                own_sheet,
                sheet_renames,
                shifts,
                paired_sqrefs.as_ref(),
                None,
            );
            if next.as_deref() != Some(item.raw) {
                updated_exts.push((range.clone(), next));
            }
        } else if has_dv && is_x14_dv_ext(item) {
            let next = patch_x14_dv_ext_block(item.raw, own_sheet, sheet_renames, shifts);
            if next.as_deref() != Some(item.raw) {
                updated_exts.push((range.clone(), next));
            }
        }
    }
    if updated_exts.is_empty() {
        return xml.to_string();
    }
    let mut extlst_mut = extlst.to_string();
    for (range, repl) in updated_exts.into_iter().rev() {
        extlst_mut.replace_range(range, repl.as_deref().unwrap_or(""));
    }
    replace_ext_list(xml, span, &extlst_mut)
}

/// 增量保存收尾：将工作表重命名/删除与行列结构位移同步至各工作表根 `<extLst>` 内的
/// `<x14:conditionalFormattings>` 与未由 `insert_dv` 重写的 `<x14:dataValidations>`。
pub(crate) fn sync_worksheet_x14_extensions(
    path: &Path,
    wb: &crate::model::Workbook,
    sheet_renames: &[(String, Option<String>)],
    shifts: &[(String, u8, u32, u32, bool)],
) -> Result<()> {
    if sheet_renames.is_empty() && shifts.is_empty() {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: HashMap<String, (String, bool, bool)> = HashMap::new();
    for sheet in &wb.sheets {
        if let Some(part) = targets.get(&sheet.name) {
            let cf_rewritten = sheet.cf_dirty || sheet.source_part.is_none();
            let rewrite_x14_dv = !sheet.dv_dirty && sheet.source_part.is_some();
            map.insert(part.clone(), (sheet.name.clone(), cf_rewritten, rewrite_x14_dv));
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_zip_borrowed(
        path,
        |name| map.contains_key(name),
        |name, bytes| {
            let (own_sheet, cf_rewritten, rewrite_x14_dv) = &map[name];
            let has_x14 = bytes.windows(22).any(|w| w == b"conditionalFormattings")
                || (*rewrite_x14_dv && bytes.windows(15).any(|w| w == b"dataValidations"));
            if !has_x14 {
                return Ok(None);
            }
            transform_worksheet(name, bytes, true, |shell| {
                Ok(rewrite_worksheet_x14_extensions_xml(
                    shell,
                    own_sheet,
                    sheet_renames,
                    shifts,
                    *cf_rewritten,
                    *rewrite_x14_dv,
                ))
            })
        },
    )
}

/// autoFilter 在 schema 里紧跟 sheetData（在 sortState / mergeCells 之前），支持 `<x:worksheet>` 等命名空间前缀
pub fn insert_auto_filter(xml: &str, af: &str) -> String {
    let xml = strip_auto_filter(xml);
    if af.is_empty() {
        return xml;
    }
    let pfx = worksheet_root_prefix(&xml);
    let af_out = apply_xml_prefix(af, pfx);
    const AFTER_AUTO_FILTER: &[&str] = &[
        "sortState",
        "dataConsolidate",
        "customSheetViews",
        "mergeCells",
        "phoneticPr",
        "conditionalFormatting",
        "dataValidations",
        "hyperlinks",
        "printOptions",
        "pageMargins",
        "pageSetup",
        "headerFooter",
        "rowBreaks",
        "colBreaks",
        "customProperties",
        "cellWatches",
        "ignoredErrors",
        "smartTags",
        "drawing",
        "legacyDrawing",
        "drawingHF",
        "picture",
        "oleObjects",
        "controls",
        "webPublishItems",
        "tableParts",
        "extLst",
    ];
    let at = find_worksheet_insert_pos(&xml, pfx, AFTER_AUTO_FILTER);
    let mut out = String::with_capacity(xml.len() + af_out.len());
    out.push_str(&xml[..at]);
    out.push_str(&af_out);
    out.push_str(&xml[at..]);
    out
}

/// 本应用用来保存“手动隐藏行”来源的隐藏定义名。
/// 第三方 OOXML 只有 row hidden，无法区分手动与筛选；本应用保存的文件
/// 可以恢复手动行，包括同时被筛选遮住的 overlap 行。
pub const MANUAL_HIDDEN_NAME: &str = "_sc_manual_hidden";

/// Key prefix inside the `MANUAL_HIDDEN_NAME` payload marking a sheet whose hidden rows
/// come from an in-place Advanced Filter. `[` and `]` are illegal in sheet names, so
/// readers that predate the marker never look the entry up.
const ADV_FILTER_KEY_PREFIX: &str = "[adv]";

pub(crate) fn adv_filter_marker_key(sheet: &str) -> String {
    format!("{ADV_FILTER_KEY_PREFIX}{sheet}")
}

/// Manual hidden rows per sheet plus Advanced Filter markers, as saved in the workbook.
pub(crate) fn manual_hidden_payload(
    wb: &crate::Workbook,
) -> std::collections::BTreeMap<String, Vec<(u32, u32)>> {
    let mut out = std::collections::BTreeMap::new();
    for s in &wb.sheets {
        let adv = s.has_in_place_advanced_filter(&wb.styles, wb.date_system);
        if adv || !s.hidden_rows_user.is_empty() {
            out.insert(s.name.clone(), s.hidden_rows_user.intervals().to_vec());
        }
        if adv {
            out.insert(adv_filter_marker_key(&s.name), Vec::new());
        }
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)? as u8;
        let lo = (bytes[i + 1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn coalesce_sorted_u32_intervals(rows: &[u32]) -> Vec<(u32, u32)> {
    let mut sorted: Vec<u32> = rows.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for r in sorted {
        match out.last_mut() {
            Some((_, hi)) if r == hi.saturating_add(1) => *hi = r,
            _ => out.push((r, r)),
        }
    }
    out
}

/// 读本应用写入的手动隐藏行来源；无定义名时返回 None。兼容 `SCMH2:` 区间编码与旧版 `SCMH1:`。
pub fn read_manual_hidden(
    path: &Path,
) -> Option<std::collections::HashMap<String, std::collections::HashSet<u32>>> {
    manual_hidden_from_names(&read_defined_names(path))
}

pub(crate) fn manual_hidden_intervals_from_names(
    names: &[(String, Option<usize>, String)],
) -> Option<std::collections::HashMap<String, Vec<(u32, u32)>>> {
    let (_, _, text) = names
        .iter()
        .find(|(name, _, _)| name == MANUAL_HIDDEN_NAME)?;
    let text = text.trim().trim_start_matches('=').trim();
    let text = text
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(text);
    if let Some(hex) = text.strip_prefix("SCMH2:") {
        let bytes = hex_decode(hex)?;
        let map: std::collections::BTreeMap<String, Vec<(u32, u32)>> =
            serde_json::from_slice(&bytes).ok()?;
        return Some(map.into_iter().collect());
    }
    let hex = text.strip_prefix("SCMH1:")?;
    let bytes = hex_decode(hex)?;
    let map: std::collections::BTreeMap<String, Vec<u32>> = serde_json::from_slice(&bytes).ok()?;
    Some(
        map.into_iter()
            .map(|(sheet, rows)| (sheet, coalesce_sorted_u32_intervals(&rows)))
            .collect(),
    )
}

pub(crate) fn manual_hidden_from_names(
    names: &[(String, Option<usize>, String)],
) -> Option<std::collections::HashMap<String, std::collections::HashSet<u32>>> {
    let intervals = manual_hidden_intervals_from_names(names)?;
    Some(
        intervals
            .into_iter()
            .filter(|(sheet, _)| !sheet.starts_with(ADV_FILTER_KEY_PREFIX))
            .map(|(sheet, ivs)| {
                let total: usize = ivs.iter().map(|&(a, b)| (b.saturating_sub(a) as usize) + 1).sum();
                let mut set = std::collections::HashSet::with_capacity(total);
                for (lo, hi) in ivs {
                    if lo <= hi {
                        set.extend(lo..=hi);
                    }
                }
                (sheet, set)
            })
            .collect(),
    )
}

pub(crate) fn encode_manual_hidden_intervals(
    map: &std::collections::BTreeMap<String, Vec<(u32, u32)>>,
) -> Result<String> {
    if map.is_empty() {
        return Ok(String::new());
    }
    let bytes = serde_json::to_vec(map)?;
    Ok(format!("\"SCMH2:{}\"", hex_encode(&bytes)))
}

/// 写入手动隐藏行来源（闭区间 `SCMH2:` 编码）；空表则删除来源定义名。
pub fn write_manual_hidden_intervals(
    path: &Path,
    map: &std::collections::BTreeMap<String, Vec<(u32, u32)>>,
) -> Result<()> {
    let text = encode_manual_hidden_intervals(map)?;
    write_manual_hidden_encoded(path, &text)
}

/// 写入手动隐藏行来源；空表则删除来源定义名。
/// 自动合并为 `SCMH2:` 闭区间，避免百万连续隐藏行膨胀至十余 MB。
pub fn write_manual_hidden(
    path: &Path,
    map: &std::collections::BTreeMap<String, Vec<u32>>,
) -> Result<()> {
    let iv_map: std::collections::BTreeMap<String, Vec<(u32, u32)>> = map
        .iter()
        .filter(|(_, rows)| !rows.is_empty())
        .map(|(k, rows)| (k.clone(), coalesce_sorted_u32_intervals(rows)))
        .collect();
    write_manual_hidden_intervals(path, &iv_map)
}

fn write_manual_hidden_encoded(path: &Path, text: &str) -> Result<()> {
    if text.is_empty() {
        if let Some(bytes) = stage_read_part(path, "xl/workbook.xml")
            && let Ok(xml) = crate::xlsx::patch_xml_text(&bytes, "xl/workbook.xml")
            && !xml.contains(MANUAL_HIDDEN_NAME)
        {
            return Ok(());
        }
    }
    rewrite_zip_where(
        path,
        |n| n == "xl/workbook.xml",
        |_, buf| {
            let Ok(xml) = crate::xlsx::patch_xml_text(&buf, "xl/workbook.xml") else { return buf };
            if text.is_empty() && !xml.contains(MANUAL_HIDDEN_NAME) {
                return buf;
            }
            let out = strip_defined_names_where(&xml, |name, _, _| name == MANUAL_HIDDEN_NAME);
            if text.is_empty() {
                if out == xml.as_ref() {
                    return buf;
                }
                return out.into_bytes();
            }
            let pfx = workbook_ns_prefix(&out);
            let def = format!(
                "<{pfx}definedName name=\"{MANUAL_HIDDEN_NAME}\" hidden=\"1\">{text}</{pfx}definedName>"
            );
            insert_defined_names_xml(&out, &def).into_bytes()
        },
    )
}

/// Excel uses this local built-in name when converting an AutoFilter to BIFF.
pub(crate) fn update_filter_database_ranges(path: &Path, wb: &crate::Workbook) -> Result<()> {
    if !wb
        .sheets
        .iter()
        .any(|s| s.filter_dirty && s.filter.is_some())
    {
        return Ok(());
    }
    rewrite_zip_borrowed(
        path,
        |n| n == "xl/workbook.xml",
        |_, bytes| {
            let xml = crate::xlsx::patch_xml_text(bytes, "xl/workbook.xml")?;
            if !xml.contains("_FilterDatabase") {
                return Ok(None);
            }
            let doc = roxmltree::Document::parse(&xml)?;
            let main = doc.root_element().tag_name().namespace();
            let mut edits = Vec::new();
            for node in doc.descendants().filter(|n| {
                n.is_element()
                    && n.tag_name().namespace() == main
                    && n.tag_name().name() == "definedName"
                    && n.unqualified_attr("name")
                        .is_some_and(|v| v.eq_ignore_ascii_case("_xlnm._FilterDatabase"))
            }) {
                let Some(sheet) = node
                    .unqualified_attr("localSheetId")
                    .and_then(|i| i.parse::<usize>().ok())
                    .and_then(|i| wb.sheets.get(i))
                else {
                    continue;
                };
                let Some(filter) = sheet.filter.as_ref().filter(|_| sheet.filter_dirty) else {
                    continue;
                };
                let (r, c, rr, cc) = filter.range;
                let range = format!(
                    "${}${}:${}${}",
                    crate::model::col_label(c),
                    r + 1,
                    crate::model::col_label(cc),
                    rr + 1
                );
                let formula = format!("'{}'!{range}", sheet.name.replace('\'', "''"));
                let Some(text) = node.first_child().filter(|n| n.is_text()) else {
                    continue;
                };
                if text.text() != Some(&formula)
                    && text.text() != Some(&format!("{}!{range}", sheet.name))
                {
                    edits.push((text.range(), crate::xml_text::text(&formula)));
                }
            }
            if edits.is_empty() {
                return Ok(None);
            }
            let mut out = xml.to_string();
            for (range, value) in edits.into_iter().rev() {
                out.replace_range(range, &value);
            }
            Ok(Some(out.into_bytes()))
        },
    )
}

/// 关闭筛选后删除 workbook.xml 中指向该表的 _xlnm._FilterDatabase。
/// 只删指定工作表，保留其他表的筛选名称和所有其他内置名称。
pub fn remove_filter_database(path: &Path, sheet_name: &str) -> Result<()> {
    let quoted = format!("'{}'!", sheet_name.replace('\'', "''"));
    let plain = format!("{}!", sheet_name);
    rewrite_zip_where(
        path,
        |n| n == "xl/workbook.xml",
        |_, buf| {
            let Ok(xml) = crate::xlsx::patch_xml_text(&buf, "xl/workbook.xml") else {
                return buf;
            };
            if !xml.contains("_xlnm._FilterDatabase") {
                return buf;
            }
            let out = strip_defined_names_where(&xml, |name, _, body| {
                name == "_xlnm._FilterDatabase"
                    && (body.starts_with(&quoted) || body.starts_with(&plain))
            });
            if out == xml.as_ref() {
                return buf;
            }
            out.into_bytes()
        },
    )
}

/// 给 <row r="N">（或 `<x:row r="N">`）加/去 hidden 属性
pub fn set_hidden_rows(xml: &str, hidden: &std::collections::HashSet<u32>) -> String {
    set_hidden_rows_with(xml, |r| hidden.contains(&r))
}

/// 给 <row r="N">（或 `<x:row r="N">`）加/去 hidden 属性，直接查询压缩区间集合（免 1M 行 HashSet 分配）
pub fn set_hidden_rows_indices(
    xml: &str,
    hidden: &crate::layout::HiddenIndices,
    user_hidden: &crate::layout::HiddenIndices,
) -> String {
    set_hidden_rows_with(xml, |r| hidden.contains(&r) || user_hidden.contains(&r))
}

fn set_hidden_rows_with(xml: &str, is_hidden: impl Fn(u32) -> bool) -> String {
    let pfx = worksheet_root_prefix(xml);
    let row_open = format!("<{pfx}row ");
    let mut out = String::with_capacity(xml.len() + 256);
    let mut rest = xml;
    while let Some(i) = rest.find(&row_open) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(gt) = tail.find('>') else {
            out.push_str(tail);
            return out;
        };
        let tag = &tail[..gt];
        // 取 r 属性
        let mut row_no = 0u32;
        if let Some(pos) = tag.find(" r=\"") {
            let after = &tag[pos + 4..];
            if let Some(endq) = after.find('"') {
                row_no = after[..endq].parse().unwrap_or(0);
            }
        }
        let want_hidden = row_no > 0 && is_hidden(row_no - 1);
        let mut new_tag = String::from(tag);
        // 先去掉已有的 hidden 属性
        while let Some(hp) = new_tag.find(" hidden=\"") {
            if let Some(eq) = new_tag[hp + 9..].find('"') {
                new_tag.replace_range(hp..hp + 9 + eq + 1, "");
            } else {
                break;
            }
        }
        if want_hidden {
            // 自闭合标签要把属性插在 "/" 前面
            if new_tag.ends_with('/') {
                new_tag.pop();
                new_tag.push_str(" hidden=\"1\"/");
            } else {
                new_tag.push_str(" hidden=\"1\"");
            }
        }
        out.push_str(&new_tag);
        out.push('>');
        rest = &tail[gt + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod filter_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn writes_auto_filter() {
        let mut f = crate::sort_filter::Filter::new(0, 0, 9, 2);
        let mut allow = HashSet::new();
        allow.insert("研发".to_string());
        f.allows.insert(1, allow);
        let xml = auto_filter_xml(&f);
        assert!(xml.contains("ref=\"A1:C10\""));
        assert!(xml.contains("<filterColumn colId=\"1\">"));
        assert!(xml.contains("<filter val=\"研发\"/>"));
        let sheet = r#"<worksheet><sheetData/><mergeCells count="0"/></worksheet>"#;
        let out = insert_auto_filter(sheet, &xml);
        assert!(out.find("<autoFilter").unwrap() < out.find("<mergeCells").unwrap());
        assert_eq!(insert_auto_filter(&out, &xml).matches("<autoFilter").count(), 1);
    }

    #[test]
    fn toggles_hidden_rows() {
        let xml = r#"<worksheet><sheetData><row r="1" spans="1:3"><c r="A1"/></row><row r="5" hidden="1"><c r="A5"/></row><row r="7"/></sheetData></worksheet>"#;
        let mut hidden = HashSet::new();
        hidden.insert(4u32); // 第 5 行
        hidden.insert(6u32); // 第 7 行
        let out = set_hidden_rows(xml, &hidden);
        assert_eq!(out.matches("hidden=\"1\"").count(), 2, "{out}");
        assert!(out.contains("<row r=\"7\" hidden=\"1\"/>"));
        // 清空后应全部去掉 hidden
        let cleared = set_hidden_rows(&out, &HashSet::new());
        assert_eq!(cleared.matches("hidden=\"1\"").count(), 0, "{cleared}");
        assert!(cleared.contains("<row r=\"1\" spans=\"1:3\">"));
    }

    #[test]
    fn prefixed_worksheet_inserts_replaces_and_strips_auto_filter() {
        const SS_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        let mut f = crate::sort_filter::Filter::new(0, 0, 9, 3);
        let mut allow = HashSet::new();
        allow.insert("研发".to_string());
        f.allows.insert(1, allow);
        f.color_filters
            .insert(2, crate::sort_filter::ColorFilter::Fill(Some([0xFF, 0xCC, 0x00])));
        let mut dxfs = Vec::new();
        let af_xml = auto_filter_xml_with_dxfs(&f, &mut dxfs);

        // 含前置 <x:sheetView><x:extLst/> 与后置 <x:sheetCalcPr/> + <x:mergeCells/> 的 <x:worksheet>
        let sheet = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetViews><x:sheetView workbookViewId="0"><x:extLst/></x:sheetView></x:sheetViews><x:sheetData><x:row r="1"><x:c r="A1"/></x:row><x:row r="2"><x:c r="A2"/></x:row></x:sheetData><x:sheetCalcPr fullCalcOnLoad="1"/><x:mergeCells count="1"><x:mergeCell ref="A1:B1"/></x:mergeCells><x:pageMargins left="0.7"/></x:worksheet>"#;

        let out = insert_auto_filter(sheet, &af_xml);
        let doc = roxmltree::Document::parse(&out).expect("带 x: 前缀插入 autoFilter 后必须是良构 XML");
        assert_eq!(doc.root_element().tag_name().name(), "worksheet");
        let sd_end = out.find("</x:sheetData>").unwrap();
        let af_pos = out.find("<x:autoFilter ").expect("应自动补齐 x: 前缀");
        let mc_pos = out.find("<x:mergeCells").unwrap();
        let ws_end = out.find("</x:worksheet>").unwrap();
        assert!(sd_end < af_pos && af_pos < mc_pos && mc_pos < ws_end, "{out}");

        // 确认 autoFilter 及所有 SpreadsheetML 子元素都处于正确的命名空间，cln 扩展属性保留完整
        let af_node = doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "autoFilter")
            .expect("worksheet 直接子节点必须包含 autoFilter");
        assert_eq!(af_node.tag_name().namespace(), Some(SS_NS));
        for desc in af_node.descendants().filter(|n| n.is_element()) {
            assert_eq!(
                desc.tag_name().namespace(),
                Some(SS_NS),
                "子元素 {:?} 必须绑定 SpreadsheetML 命名空间",
                desc.tag_name()
            );
        }

        // 再次插入新筛选：旧的 <x:autoFilter>...</x:autoFilter> 必须被替换而非重复叠加
        let f2 = crate::sort_filter::Filter::new(0, 0, 5, 1);
        let af_xml2 = auto_filter_xml(&f2);
        let replaced = insert_auto_filter(&out, &af_xml2);
        let doc2 = roxmltree::Document::parse(&replaced).expect("替换已有 x:autoFilter 后必须良构");
        let af_count = doc2
            .root_element()
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "autoFilter")
            .count();
        assert_eq!(af_count, 1, "{replaced}");
        assert!(replaced.contains("<x:autoFilter ref=\"A1:B6\">"));
        assert!(!replaced.contains("A1:D10"));

        // 替换自闭合 <x:autoFilter .../> 并彻底清除
        let with_self_closing = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData/><x:autoFilter ref="A1:C3"/><x:pageMargins left="0.7"/></x:worksheet>"#;
        let replaced_sc = insert_auto_filter(with_self_closing, &af_xml2);
        assert!(roxmltree::Document::parse(&replaced_sc).is_ok(), "{replaced_sc}");
        assert_eq!(replaced_sc.matches("autoFilter").count(), 2, "仅开闭一对标签: {replaced_sc}");
        let stripped = insert_auto_filter(&replaced_sc, "");
        assert!(!stripped.contains("autoFilter"), "{stripped}");
        assert!(roxmltree::Document::parse(&stripped).is_ok(), "{stripped}");

        // 仅含 </s:worksheet> 无其他尾标签时，仍插入在 </s:worksheet> 之前（支持任意前缀）
        let custom_pfx = r#"<s:worksheet xmlns:s="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><s:sheetData/></s:worksheet>"#;
        let out_s = insert_auto_filter(custom_pfx, &af_xml2);
        assert!(roxmltree::Document::parse(&out_s).is_ok(), "{out_s}");
        assert!(out_s.find("<s:autoFilter ").unwrap() < out_s.find("</s:worksheet>").unwrap());

        // <x:row> 隐藏行开关也必须兼容前缀
        let mut hidden = HashSet::new();
        hidden.insert(1u32);
        let hid_xml = set_hidden_rows(&out, &hidden);
        assert!(hid_xml.contains("<x:row r=\"2\" hidden=\"1\">"), "{hid_xml}");
        let unhid_xml = set_hidden_rows(&hid_xml, &HashSet::new());
        assert!(!unhid_xml.contains("hidden=\"1\""), "{unhid_xml}");
    }

    #[test]
    fn prefixed_xlsx_round_trip_save_with_filter() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prefixed_sheet.xlsx");

        // 构造真实含 <x:worksheet> 前缀 XML 的最小 .xlsx 包（结构与 01_formula_engine / 02_rendering_layout 一致）
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("部门".into()), formula: None });
        wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Text("研发".into()), formula: None });
        wb.sheets[0].set(2, 0, crate::model::Cell { value: crate::model::Value::Text("财务".into()), formula: None });
        crate::xlsx::save_atomic(&file, &wb).unwrap();

        // 把 sheet1.xml 改写为显式 x: 前缀格式（无默认 xmlns）
        let prefixed_sheet = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetViews><x:sheetView tabSelected="1" workbookViewId="0"/></x:sheetViews><x:sheetData><x:row r="1"><x:c r="A1" t="inlineStr"><x:is><x:t>部门</x:t></x:is></x:c></x:row><x:row r="2"><x:c r="A2" t="inlineStr"><x:is><x:t>研发</x:t></x:is></x:c></x:row><x:row r="3"><x:c r="A3" t="inlineStr"><x:is><x:t>财务</x:t></x:is></x:c></x:row></x:sheetData><x:pageMargins left="0.7" right="0.7" top="0.75" bottom="0.75" header="0.3" footer="0.3"/></x:worksheet>"#;
        rewrite_zip_where(
            &file,
            |n| n == "xl/worksheets/sheet1.xml",
            |_, _| prefixed_sheet.as_bytes().to_vec(),
        )
        .unwrap();

        // 打开 -> 开启筛选并隐藏第 3 行 -> 保存（须通过保存产物完整性校验）-> 重开验真
        let mut loaded = crate::xlsx::load(&file).unwrap();
        let mut f = crate::sort_filter::Filter::new(0, 0, 2, 0);
        let mut allow = HashSet::new();
        allow.insert("研发".to_string());
        f.allows.insert(0, allow);
        loaded.sheets[0].filter = Some(f);
        loaded.sheets[0].hidden_rows = [2u32].into_iter().collect();
        loaded.sheets[0].filter_dirty = true;
        loaded.dirty = true;
        crate::xlsx::save_atomic(&file, &loaded).expect("带 x: 前缀工作表开启筛选后保存必须成功");

        let reopened = crate::xlsx::load(&file).unwrap();
        let rf = reopened.sheets[0].filter.as_ref().expect("重开后筛选必须保留");
        assert_eq!(rf.range, (0, 0, 2, 0));
        assert!(rf.allows.get(&0).is_some_and(|s| s.contains("研发")));
        assert!(reopened.sheets[0].hidden_rows.contains(&2), "筛选隐藏行必须持久化保留");
    }

    #[test]
    fn acceptance_prefixed_workbooks_save_after_enabling_filter() {
        let dir = tempfile::tempdir().unwrap();
        for (name, sheet_idx) in [
            ("01_formula_engine.xlsx", 4usize),
            ("02_rendering_layout.xlsx", 20usize),
        ] {
            let src = std::path::Path::new(r"D:\CELLAN-acceptance").join(name);
            if !src.exists() {
                continue;
            }
            let copy = dir.path().join(name);
            std::fs::copy(&src, &copy).unwrap();
            let mut wb = crate::xlsx::load(&copy).unwrap();
            assert!(sheet_idx < wb.sheets.len());
            let f = crate::sort_filter::Filter::new(0, 0, 2, 0);
            wb.sheets[sheet_idx].filter = Some(f);
            wb.sheets[sheet_idx].hidden_rows = [2u32].into_iter().collect();
            wb.sheets[sheet_idx].filter_dirty = true;
            wb.dirty = true;
            crate::xlsx::save_atomic(&copy, &wb)
                .unwrap_or_else(|e| panic!("{name} 开启筛选后保存失败: {e:#}"));
            let reopened = crate::xlsx::load(&copy).unwrap();
            assert_eq!(
                reopened.sheets[sheet_idx].filter.as_ref().map(|x| x.range),
                Some((0, 0, 2, 0)),
                "{name} 重开后筛选范围必须保留"
            );
        }
    }

    #[test]
    fn prefixed_worksheet_and_stylesheet_patchers_stay_schema_valid() {
        const SS_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

        // 1) insert_cf / strip_cf on <x:worksheet> (must preserve <x14:conditionalFormatting> in <x:extLst>)
        let ws_cf = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x:sheetViews><x:sheetView workbookViewId="0"><x:extLst/></x:sheetView></x:sheetViews><x:sheetData><x:row r="1"><x:c r="A1"/></x:row></x:sheetData><x:mergeCells count="1"><x:mergeCell ref="A2:B2"/></x:mergeCells><x:conditionalFormatting sqref="A1:A5"><x:cfRule type="cellIs" operator="greaterThan" dxfId="0" priority="1"><x:formula>10</x:formula></x:cfRule></x:conditionalFormatting><x:pageMargins left="0.7"/><x:extLst><x:ext uri="{78C0D931-6437-407d-A8EE-F0AAD7539E65}"><x14:conditionalFormattings><x14:conditionalFormatting><x14:cfRule type="dataBar" priority="1"/><xm:sqref>K6:K10</xm:sqref></x14:conditionalFormatting></x14:conditionalFormattings></x:ext></x:extLst></x:worksheet>"#;
        let new_cf = "<conditionalFormatting sqref=\"C1:C9\"><cfRule type=\"cellIs\" operator=\"equal\" dxfId=\"0\" priority=\"1\"><formula>42</formula></cfRule></conditionalFormatting>";
        let out_cf = insert_cf(ws_cf, new_cf);
        let doc_cf = roxmltree::Document::parse(&out_cf).expect("x:worksheet insert_cf 必须良构");
        assert!(out_cf.contains("<x:conditionalFormatting sqref=\"C1:C9\">"), "{out_cf}");
        assert!(!out_cf.contains("sqref=\"A1:A5\""), "旧 x:conditionalFormatting 应被替换: {out_cf}");
        assert!(out_cf.contains("<x14:conditionalFormatting>"), "不得误删 x14 扩展条件格式: {out_cf}");
        assert!(out_cf.find("<x:mergeCells").unwrap() < out_cf.find("<x:conditionalFormatting").unwrap());
        assert!(out_cf.find("<x:conditionalFormatting").unwrap() < out_cf.find("<x:pageMargins").unwrap());
        let cf_node = doc_cf
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "conditionalFormatting")
            .unwrap();
        assert_eq!(cf_node.tag_name().namespace(), Some(SS_NS));
        for d in cf_node.descendants().filter(|n| n.is_element()) {
            assert_eq!(d.tag_name().namespace(), Some(SS_NS));
        }

        // 2) insert_dv / strip_dv on <x:worksheet>
        let ws_dv = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData/><x:dataValidations count="1"><x:dataValidation type="whole" sqref="A1"><x:formula1>1</x:formula1></x:dataValidation></x:dataValidations><x:pageMargins left="0.7"/></x:worksheet>"#;
        let dv = dv_xml(&[crate::dv::DataValidation {
            ranges: vec![(1, 1, 5, 1)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Between,
            f1: "1".into(),
            f2: "99".into(),
            ..Default::default()
        }]);
        let out_dv = insert_dv(ws_dv, &dv);
        let doc_dv = roxmltree::Document::parse(&out_dv).expect("x:worksheet insert_dv 必须良构");
        assert!(out_dv.contains("<x:dataValidations count=\"1\">"), "{out_dv}");
        assert!(!out_dv.contains("sqref=\"A1\""), "{out_dv}");
        assert!(out_dv.find("<x:dataValidations").unwrap() < out_dv.find("<x:pageMargins").unwrap());
        let dv_node = doc_dv
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "dataValidations")
            .unwrap();
        for d in dv_node.descendants().filter(|n| n.is_element()) {
            assert_eq!(d.tag_name().namespace(), Some(SS_NS));
        }

        // 3) replace_dxfs on <x:styleSheet>
        let ss_xml = r#"<x:styleSheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:cellXfs count="1"><x:xf/></x:cellXfs><x:dxfs count="0"/><x:tableStyles count="0"/><x:extLst/></x:styleSheet>"#;
        let dxfs = vec![crate::cf::Dxf {
            bold: true,
            fill: Some([0xFF, 0xEE, 0xAA]),
            ..Default::default()
        }];
        let out_ss = replace_dxfs(ss_xml, &dxfs);
        let doc_ss = roxmltree::Document::parse(&out_ss).expect("x:styleSheet replace_dxfs 必须良构");
        assert!(out_ss.contains("<x:dxfs count=\"1\">"), "{out_ss}");
        assert!(out_ss.find("<x:dxfs").unwrap() < out_ss.find("<x:tableStyles").unwrap());
        let dxfs_node = doc_ss
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "dxfs")
            .unwrap();
        for d in dxfs_node.descendants().filter(|n| n.is_element()) {
            assert_eq!(d.tag_name().namespace(), Some(SS_NS));
        }
        let ss_no_table_styles = r#"<x:styleSheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:cellXfs count="1"><x:xf/></x:cellXfs></x:styleSheet>"#;
        let out_ss2 = replace_dxfs(ss_no_table_styles, &dxfs);
        assert!(roxmltree::Document::parse(&out_ss2).is_ok(), "{out_ss2}");
        assert!(out_ss2.find("<x:dxfs").unwrap() < out_ss2.find("</x:styleSheet>").unwrap());

        // 4) set_page_setup / set_page_xml + set_ignored_errors + set_outline_pr + set_tab_color + set_sheet_view_xml on <x:worksheet>
        let mut ps = crate::page::PageSetup::default();
        ps.landscape = true;
        ps.fit_to_page = true;
        ps.fit_width = 1;
        ps.fit_height = 0;
        ps.header = "&C页眉".into();
        ps.row_breaks = vec![10];
        let ws_page = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetPr><x:tabColor rgb="FF112233"/></x:sheetPr><x:sheetViews><x:sheetView showGridLines="0" workbookViewId="0"/></x:sheetViews><x:sheetData/><x:pageMargins left="0.7"/><x:tableParts count="1"/></x:worksheet>"#;
        let out_page = set_page_setup(ws_page, &ps);
        let doc_page = roxmltree::Document::parse(&out_page).expect("x:worksheet set_page_setup 必须良构");
        assert!(out_page.contains("<x:pageSetUpPr fitToPage=\"1\"/>"), "{out_page}");
        assert!(out_page.contains("<x:pageSetup "), "{out_page}");
        assert!(out_page.contains("<x:headerFooter><x:oddHeader>&amp;C页眉</x:oddHeader></x:headerFooter>"), "{out_page}");
        assert!(out_page.find("<x:pageSetup ").unwrap() < out_page.find("<x:tableParts").unwrap());
        assert_eq!(out_page.matches("pageMargins").count(), 1, "{out_page}");
        for ch in doc_page.root_element().children().filter(|n| n.is_element()) {
            assert_eq!(ch.tag_name().namespace(), Some(SS_NS));
        }

        // Update existing <x:pageSetUpPr fitToPage="1"/> to 0 and test worksheet without <x:sheetPr>
        let mut ps2 = crate::page::PageSetup::default();
        ps2.fit_to_page = false;
        let out_page2 = set_page_setup(&out_page, &ps2);
        assert!(roxmltree::Document::parse(&out_page2).is_ok(), "{out_page2}");
        assert!(out_page2.contains("<x:pageSetUpPr fitToPage=\"0\"/>"), "{out_page2}");

        let ws_bare = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData/></x:worksheet>"#;
        let out_bare = set_page_setup(ws_bare, &ps);
        let out_bare = set_ignored_errors(&out_bare, &[(0, 0), (1, 2)]);
        let out_bare = set_outline_pr(&out_bare, false, true, false);
        let out_bare = set_tab_color(&out_bare, Some([0x22, 0x44, 0x66]));
        let out_bare = set_sheet_view_xml(&out_bare, 125, false, false);
        let doc_bare = roxmltree::Document::parse(&out_bare).expect("全套 x:worksheet patcher 组合后必须良构");
        assert!(out_bare.contains("<x:ignoredErrors><x:ignoredError sqref=\"A1 C2\""), "{out_bare}");
        assert!(out_bare.contains("<x:outlinePr summaryBelow=\"0\" summaryRight=\"1\" showOutlineSymbols=\"0\"/>"), "{out_bare}");
        assert!(out_bare.contains("<x:tabColor rgb=\"FF224466\"/>"), "{out_bare}");
        assert!(out_bare.contains("<x:sheetViews><x:sheetView zoomScale=\"125\" showGridLines=\"0\" showRowColHeaders=\"0\" workbookViewId=\"0\"/></x:sheetViews>"), "{out_bare}");
        assert!(out_bare.find("<x:pageSetup ").unwrap() < out_bare.find("<x:ignoredErrors>").unwrap());
        assert!(out_bare.find("<x:ignoredErrors>").unwrap() < out_bare.find("</x:worksheet>").unwrap());
        for d in doc_bare.root_element().descendants().filter(|n| n.is_element()) {
            assert_eq!(d.tag_name().namespace(), Some(SS_NS), "子元素 {:?} 命名空间错误", d.tag_name());
        }

        // Update existing <x:sheetView> and clear tabColor / ignoredErrors
        let out_updated = set_sheet_view_xml(&out_bare, 80, true, true);
        let out_updated = set_tab_color(&out_updated, None);
        let out_updated = set_ignored_errors(&out_updated, &[]);
        assert!(roxmltree::Document::parse(&out_updated).is_ok(), "{out_updated}");
        assert!(out_updated.contains("<x:sheetView workbookViewId=\"0\" zoomScale=\"80\"/>"), "{out_updated}");
        assert!(!out_updated.contains("showGridLines="), "{out_updated}");
        assert!(!out_updated.contains("showRowColHeaders="), "{out_updated}");
        assert!(!out_updated.contains("tabColor"), "{out_updated}");
        assert!(!out_updated.contains("ignoredErrors"), "{out_updated}");
    }

    #[test]
    fn acceptance_01_formula_engine_save_with_cf_dv_page_and_filter_dirty() {
        let src = std::path::Path::new(r"D:\CELLAN-acceptance\01_formula_engine.xlsx");
        if !src.exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("01_formula_engine.xlsx");
        std::fs::copy(src, &copy).unwrap();
        let mut wb = crate::xlsx::load(&copy).unwrap();
        // sheet[1] 含 dataValidations, sheet[4] 含 conditionalFormatting + tableParts + pageMargins
        wb.sheets[1].dv_dirty = true;
        wb.sheets[4].cf_dirty = true;
        wb.sheets[4].page_dirty = true;
        wb.sheets[4].view_dirty = true;
        wb.sheets[4].tab_color_dirty = true;
        wb.sheets[4].outline_pr_dirty = true;
        wb.sheets[4].ignored_errors.insert((0, 0));
        wb.sheets[4].ignored_errors_dirty = true;
        let mut f = crate::sort_filter::Filter::new(0, 0, 2, 0);
        f.color_filters
            .insert(0, crate::sort_filter::ColorFilter::Fill(Some([0xFF, 0xEE, 0xAA])));
        wb.sheets[4].filter = Some(f);
        wb.sheets[4].filter_dirty = true;
        wb.dirty = true;
        crate::xlsx::save_atomic(&copy, &wb)
            .expect("01_formula_engine.xlsx 同时写回 CF/DV/DXFs/Page/View/TabColor/OutlinePr/IgnoredErrors/Filter 后保存必须成功");
        let reopened = crate::xlsx::load(&copy).unwrap();
        assert_eq!(reopened.sheets[4].filter.as_ref().map(|x| x.range), Some((0, 0, 2, 0)));
    }
}

// ---------------------------------------------------------------------------
// 页面设置
// ---------------------------------------------------------------------------

/// 序列化 `<headerFooter>` 元素（含首页不同 / 奇偶页不同）
fn header_footer_xml(ps: &crate::page::PageSetup) -> String {
    let any = !ps.header.is_empty()
        || !ps.footer.is_empty()
        || (ps.different_first_page && (!ps.first_header.is_empty() || !ps.first_footer.is_empty()))
        || (ps.different_odd_even && (!ps.even_header.is_empty() || !ps.even_footer.is_empty()));
    if !any {
        return String::new();
    }
    let mut out = String::from("<headerFooter");
    if ps.different_first_page {
        out.push_str(" differentFirst=\"1\"");
    }
    if ps.different_odd_even {
        out.push_str(" differentOddEven=\"1\"");
    }
    out.push('>');
    if !ps.header.is_empty() {
        out.push_str(&format!("<oddHeader>{}</oddHeader>", crate::xml_text::text(&ps.header)));
    }
    if !ps.footer.is_empty() {
        out.push_str(&format!("<oddFooter>{}</oddFooter>", crate::xml_text::text(&ps.footer)));
    }
    if ps.different_odd_even {
        if !ps.even_header.is_empty() {
            out.push_str(&format!("<evenHeader>{}</evenHeader>", crate::xml_text::text(&ps.even_header)));
        }
        if !ps.even_footer.is_empty() {
            out.push_str(&format!("<evenFooter>{}</evenFooter>", crate::xml_text::text(&ps.even_footer)));
        }
    }
    if ps.different_first_page {
        if !ps.first_header.is_empty() {
            out.push_str(&format!("<firstHeader>{}</firstHeader>", crate::xml_text::text(&ps.first_header)));
        }
        if !ps.first_footer.is_empty() {
            out.push_str(&format!("<firstFooter>{}</firstFooter>", crate::xml_text::text(&ps.first_footer)));
        }
    }
    out.push_str("</headerFooter>");
    out
}

/// 序列化 `<pageSetup .../>` 完整属性（含分页顺序、黑白/草稿、起始页码、批注与错误打印策略）
fn page_setup_attrs_xml(p: &crate::page::PageSetup) -> String {
    let landscape = if p.landscape { "landscape" } else { "portrait" };
    let fit = if p.fit_to_page {
        format!(
            " fitToWidth=\"{}\" fitToHeight=\"{}\"",
            p.fit_width, p.fit_height
        )
    } else {
        String::new()
    };
    let scale = if p.fit_to_page {
        String::new()
    } else {
        format!(" scale=\"{}\"", p.scale.clamp(10, 400))
    };
    let mut extra = String::new();
    if p.page_order_over_then_down {
        extra.push_str(" pageOrder=\"overThenDown\"");
    }
    if p.black_and_white {
        extra.push_str(" blackAndWhite=\"1\"");
    }
    if p.draft {
        extra.push_str(" draft=\"1\"");
    }
    if let Some(fpn) = p.first_page_number {
        extra.push_str(&format!(
            " useFirstPageNumber=\"1\" firstPageNumber=\"{fpn}\""
        ));
    }
    match p.print_comments {
        1 => extra.push_str(" cellComments=\"atEnd\""),
        2 => extra.push_str(" cellComments=\"asDisplayed\""),
        _ => {}
    }
    match p.print_errors {
        1 => extra.push_str(" errors=\"blank\""),
        2 => extra.push_str(" errors=\"dash\""),
        3 => extra.push_str(" errors=\"NA\""),
        _ => {}
    }
    format!(
        "<pageSetup paperSize=\"{}\" orientation=\"{landscape}\"{scale}{fit}{extra}/>",
        p.paper
    )
}

/// 改工作表里的页面设置：严格按 ISO/IEC 29500 Schema 顺序插在 `<drawing>/<tableParts>/<extLst>/</worksheet>` 之前
pub fn set_page_xml(xml: &str, ps: &crate::page::PageSetup) -> String {
    set_page_setup(xml, ps)
}

/// 更新 workbook.xml 里某张表的 Print_Area / Print_Titles
pub fn set_print_names(xml: &str, sheet_index: u32, sheet_name: &str, ps: &crate::page::PageSetup) -> String {
    let retained = std::cell::Cell::new(false);
    let x = strip_defined_names_where(xml, |name, local, raw| {
        if local != Some(sheet_index as usize) {
            return false;
        }
        let name = crate::lambda_optional::unprefix(name, "_xlnm.").unwrap_or(name);
        if name.eq_ignore_ascii_case("Print_Area") {
            // Do not flatten an unchanged union or convert an unknown expression to
            // a guessed rectangle just because margins or orientation changed.
            let source = crate::page::print_area_list(raw, Some(sheet_name));
            if source.as_deref() == Some(ps.print_areas())
                || (source.is_none() && ps.print_area.is_none())
            {
                retained.set(true);
                return false;
            }
            return true;
        }
        name.eq_ignore_ascii_case("Print_Titles")
    });
    let quoted = format!("'{}'", sheet_name.replace('\'', "''"));
    let pfx = workbook_ns_prefix(&x);
    let mut defs = String::new();
    if !retained.get() && ps.print_area.is_some() {
        let mut parts = String::new();
        for &(r1, c1, r2, c2) in ps.print_areas() {
            if !parts.is_empty() {
                parts.push(',');
            }
            parts.push_str(&format!(
                "{}!${}${}:${}${}",
                quoted,
                crate::model::col_label(c1),
                r1 + 1,
                crate::model::col_label(c2),
                r2 + 1
            ));
        }
        defs.push_str(&format!(
            "<{pfx}definedName name=\"_xlnm.Print_Area\" localSheetId=\"{sheet_index}\">{}</{pfx}definedName>",
            crate::xml_text::text(&parts)
        ));
    }
    let mut titles = Vec::new();
    if let Some((r1, r2)) = ps.title_rows {
        titles.push(format!("{}!${}:${}", quoted, r1 + 1, r2 + 1));
    }
    if let Some((c1, c2)) = ps.title_cols {
        titles.push(format!(
            "{}!${}:${}",
            quoted,
            crate::model::col_label(c1),
            crate::model::col_label(c2)
        ));
    }
    if !titles.is_empty() {
        defs.push_str(&format!(
            "<{pfx}definedName name=\"_xlnm.Print_Titles\" localSheetId=\"{sheet_index}\">{}</{pfx}definedName>",
            crate::xml_text::text(&titles.join(","))
        ));
    }
    if defs.is_empty() {
        return x;
    }
    insert_defined_names_xml(&x, &defs)
}

#[cfg(test)]
mod page_tests {
    use super::*;
    use crate::page::PageSetup;

    #[test]
    fn rewrites_sheet_page_elements() {
        let xml = "<worksheet><sheetData/><pageMargins left=\"0.7\"/><pageSetup orientation=\"portrait\" paperSize=\"9\" scale=\"100\"/></worksheet>";
        let mut ps = PageSetup::default();
        ps.landscape = true;
        ps.paper = 8;
        ps.scale = 85;
        ps.gridlines = true;
        ps.header = "&C报表".into();
        let out = set_page_xml(xml, &ps);
        assert_eq!(out.matches("<pageSetup").count(), 1);
        assert_eq!(out.matches("<pageMargins").count(), 1);
        assert!(out.contains("orientation=\"landscape\""));
        assert!(out.contains("paperSize=\"8\""));
        assert!(out.contains("scale=\"85\""));
        assert!(out.contains("gridLines=\"1\""));
        assert!(out.contains("<oddHeader>&amp;C报表</oddHeader>"));
        assert!(out.find("<pageSetup").unwrap() < out.find("</worksheet>").unwrap());
    }

    #[test]
    fn writes_print_area_names() {
        let xml = "<workbook><sheets><sheet name=\"数据\" sheetId=\"1\"/></sheets><definedNames><definedName name=\"_xlnm.Print_Area\" localSheetId=\"0\">old</definedName></definedNames></workbook>";
        let mut ps = PageSetup::default();
        ps.print_area = Some((0, 0, 19, 5));
        ps.title_rows = Some((0, 1));
        let out = set_print_names(xml, 0, "数据", &ps);
        assert_eq!(out.matches("Print_Area").count(), 1);
        assert!(out.contains("'数据'!$A$1:$F$20"));
        assert!(out.contains("Print_Titles"));
        assert!(out.contains("$1:$2"));
    }

    #[test]
    fn reads_and_rewrites_namespace_prefixed_defined_names() {
        let xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<x:sheets><x:sheet name="A&amp;B" sheetId="1"/></x:sheets>"#,
            r#"<x:definedNames>"#,
            r#"<x:definedName name="DiscountRate">'控制参数'!$B$6</x:definedName>"#,
            r#"<x:definedName name="LocalRange" localSheetId="0">'A&amp;B'!$A$1:$B$5</x:definedName>"#,
            r#"<x:definedName name="_xlnm.Print_Area" localSheetId="0">old</x:definedName>"#,
            r#"</x:definedNames>"#,
            r#"</x:workbook>"#
        );

        let names = defined_names_xml(xml);
        assert_eq!(
            names,
            vec![
                ("DiscountRate".to_string(), None, "'控制参数'!$B$6".to_string()),
                ("LocalRange".to_string(), Some(0), "'A&B'!$A$1:$B$5".to_string()),
            ]
        );

        let mut ps = PageSetup::default();
        ps.print_area = Some((0, 0, 9, 3));
        let updated = set_print_names(xml, 0, "A&B", &ps);
        assert!(roxmltree::Document::parse(&updated).is_ok(), "重写后 XML 必须良构: {updated}");
        assert_eq!(updated.matches("_xlnm.Print_Area").count(), 1);
        assert!(updated.contains("<x:definedName name=\"_xlnm.Print_Area\""));
        assert!(updated.contains("'A&amp;B'!$A$1:$D$10"));
        // 原有自定义命名范围不受影响
        assert_eq!(defined_names_xml(&updated), names);

        // 无 definedNames 容器时应在 </x:sheets> 后创建 <x:definedNames>
        let bare = concat!(
            r#"<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<x:sheets><x:sheet name="Sheet1" sheetId="1"/></x:sheets>"#,
            r#"</x:workbook>"#
        );
        let with_dn = insert_defined_names_xml(
            bare,
            r#"<x:definedName name="TaxRate">0.13</x:definedName>"#,
        );
        assert!(roxmltree::Document::parse(&with_dn).is_ok(), "{with_dn}");
        assert_eq!(
            defined_names_xml(&with_dn),
            vec![("TaxRate".to_string(), None, "0.13".to_string())]
        );
    }
}

/// 往 zip 里追加一个条目（同名已存在则替换）

// ---------------------------------------------------------------------------
// 暂存模式：把一批部件改动攒在内存里，最后一次重写打包。
// 100 MB 的包每重写一次要解压+压缩几十万行 XML，八次就是上百秒。
// ---------------------------------------------------------------------------
#[derive(Clone)]
pub(crate) enum StagedBody {
    Bytes(std::rc::Rc<Vec<u8>>),
    Records(std::rc::Rc<crate::pivot_parts2::RecordStream>),
}

impl StagedBody {
    fn bytes(self) -> std::rc::Rc<Vec<u8>> {
        match self {
            Self::Bytes(body) => body,
            Self::Records(records) => std::rc::Rc::new(records.xml().into_bytes()),
        }
    }
}

struct StageState {
    target: Option<std::path::PathBuf>,
    read_base: Option<std::path::PathBuf>,
    parts: std::collections::HashMap<String, Option<StagedBody>>,
}

pub(crate) struct TakenStage {
    pub(crate) read_base: Option<std::path::PathBuf>,
    pub(crate) writes: std::collections::HashMap<String, StagedBody>,
    pub(crate) deletes: std::collections::HashSet<String>,
    pub(crate) raw_copies: Vec<(String, String)>,
}

thread_local! {
    static STAGE: std::cell::RefCell<Option<StageState>> =
        std::cell::RefCell::new(None);
    static STAGE_TARGETS: std::cell::RefCell<Option<(std::path::PathBuf, HashMap<String, String>)>> =
        const { std::cell::RefCell::new(None) };
    static STAGE_ZIP: std::cell::RefCell<Option<(std::path::PathBuf, zip::ZipArchive<BufReader<std::fs::File>>)>> =
        const { std::cell::RefCell::new(None) };
    static STAGE_ENTRIES: std::cell::RefCell<Option<(std::path::PathBuf, Vec<String>)>> =
        const { std::cell::RefCell::new(None) };
}

fn drop_stage_io() {
    STAGE_ZIP.with(|z| {
        let _ = z.borrow_mut().take();
    });
    STAGE_ENTRIES.with(|e| {
        let _ = e.borrow_mut().take();
    });
}

pub(crate) fn stage_read_path(path: &Path) -> std::path::PathBuf {
    STAGE.with(|s| match s.borrow().as_ref() {
        Some(st) if st.target.as_deref().is_none_or(|t| t == path) => {
            st.read_base.clone().unwrap_or_else(|| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    })
}

fn with_stage_zip<T>(
    path: &Path,
    f: impl FnOnce(&mut zip::ZipArchive<BufReader<std::fs::File>>) -> T,
) -> Option<T> {
    let open_path = stage_read_path(path);
    STAGE_ZIP.with(|cell| {
        let mut guard = cell.borrow_mut();
        let needs_open = guard.as_ref().is_none_or(|(p, _)| p != &open_path);
        if needs_open {
            *guard = None;
            let file = std::fs::File::open(&open_path).ok()?;
            let zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file)).ok()?;
            *guard = Some((open_path, zip));
        }
        let (_, zip) = guard.as_mut()?;
        Some(f(zip))
    })
}

fn stage_read_disk_part(path: &Path, name: &str) -> Option<Vec<u8>> {
    if stage_active_for(path) {
        return with_stage_zip(path, |zip| {
            let mut e = zip.by_name(name).ok()?;
            crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES).ok()
        })
        .flatten();
    }
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file)).ok()?;
    let mut e = zip.by_name(name).ok()?;
    crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES).ok()
}

pub(crate) fn stage_read_part(path: &Path, name: &str) -> Option<Vec<u8>> {
    if let Some(v) = staged_at(path, name) {
        return v;
    }
    stage_read_disk_part(path, name)
}

/// The first `limit` bytes of a part, without unpacking the rest.
pub(crate) fn stage_read_head(path: &Path, name: &str, limit: usize) -> Option<Vec<u8>> {
    if let Some(v) = staged_body_at(path, name) {
        return v.map(|body| match body {
            StagedBody::Bytes(b) => b[..b.len().min(limit)].to_vec(),
            StagedBody::Records(records) => records.head(limit),
        });
    }
    if stage_active_for(path) {
        return with_stage_zip(path, |zip| crate::fixups::read_zip_head(zip, name, limit)).flatten();
    }
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file)).ok()?;
    crate::fixups::read_zip_head(&mut zip, name, limit)
}

pub(crate) fn stage_has_part(path: &Path, name: &str) -> bool {
    if stage_active_for(path) {
        if let Some(entry) = staged_body_at(path, name) {
            return entry.is_some();
        }
        return with_stage_zip(path, |zip| zip.index_for_name(name).is_some()).unwrap_or(false);
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(zip) = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file)) else {
        return false;
    };
    zip.index_for_name(name).is_some()
}

pub(crate) fn stage_entries_checked(path: &Path) -> Result<Vec<String>> {
    if stage_active_for(path) {
        let open_path = stage_read_path(path);
        anyhow::ensure!(open_path.exists(), "打开 {} 失败", open_path.display());
        return Ok(stage_entries(path));
    }
    let file = std::fs::File::open(path).with_context(|| format!("打开 {}", path.display()))?;
    let zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
    Ok((0..zip.len())
        .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.into_owned()))
        .collect())
}

pub(crate) fn stage_entries(path: &Path) -> Vec<String> {
    let deleted = staged_deleted_at(path);
    let base: Vec<String> = if stage_active_for(path) {
        STAGE_ENTRIES.with(|cell| {
            let cached = cell
                .borrow()
                .as_ref()
                .filter(|(p, _)| p == path)
                .map(|(_, v)| v.clone());
            if let Some(v) = cached {
                return v;
            }
            let list = with_stage_zip(path, |zip| {
                (0..zip.len())
                    .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.into_owned()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
            *cell.borrow_mut() = Some((path.to_path_buf(), list.clone()));
            list
        })
    } else {
        std::fs::File::open(path)
            .ok()
            .and_then(|f| zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, f)).ok())
            .map(|zip| {
                (0..zip.len())
                    .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.into_owned()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut list: Vec<String> = base
        .into_iter()
        .filter(|n| !deleted.contains(n))
        .collect();
    for n in staged_names_at(path) {
        if !list.contains(&n) {
            list.push(n);
        }
    }
    list
}

/// 开始攒改动（嵌套调用只认最外层）
pub fn begin_stage() {
    STAGE.with(|s| {
        let mut b = s.borrow_mut();
        if b.is_none() {
            drop_stage_io();
            *b = Some(StageState {
                target: None,
                read_base: None,
                parts: std::collections::HashMap::new(),
            });
        }
    });
}

/// 针对指定目标包开始攒改动：读取其他包（如基准包）时绝不会误命中暂存表
pub fn begin_stage_for(path: &Path) {
    STAGE.with(|s| {
        let mut b = s.borrow_mut();
        if b.is_none() {
            drop_stage_io();
            *b = Some(StageState {
                target: Some(path.to_path_buf()),
                read_base: None,
                parts: std::collections::HashMap::new(),
            });
        }
    });
}

/// 针对尚未落盘的目标包开始攒改动：读取未修改部件时直接透明读取只读 `read_base`，
/// 避免在 bypass 场景先整份拷贝 350+ MiB 基准包再重写一次。
pub(crate) fn begin_stage_with_base(path: &Path, read_base: &Path) {
    STAGE.with(|s| {
        let mut b = s.borrow_mut();
        if b.is_none() {
            drop_stage_io();
            *b = Some(StageState {
                target: Some(path.to_path_buf()),
                read_base: Some(read_base.to_path_buf()),
                parts: std::collections::HashMap::new(),
            });
        }
    });
}

pub fn stage_active() -> bool {
    STAGE.with(|s| s.borrow().is_some())
}

pub fn stage_active_for(path: &Path) -> bool {
    STAGE.with(|s| match s.borrow().as_ref() {
        Some(st) => st.target.as_deref().is_none_or(|p| p == path),
        None => false,
    })
}

fn stage_put(name: &str, body: Vec<u8>) {
    invalidate_target_cache(name);
    STAGE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.parts.insert(name.to_string(), Some(StagedBody::Bytes(std::rc::Rc::new(body))));
        }
    });
}

fn stage_del(name: &str) {
    invalidate_target_cache(name);
    STAGE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.parts.insert(name.to_string(), None);
        }
    });
}

fn invalidate_target_cache(name: &str) {
    if matches!(name, "xl/workbook.xml" | "xl/_rels/workbook.xml.rels") {
        STAGE_TARGETS.with(|cache| cache.borrow_mut().take());
    }
}

/// 暂存里有没有这个部件（读的时候要先看这里，否则读到旧内容）
pub fn staged(name: &str) -> Option<Option<Vec<u8>>> {
    STAGE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.parts.get(name).cloned().map(|b| b.map(|part| std::rc::Rc::unwrap_or_clone(part.bytes()))))
    })
}

pub fn staged_at(path: &Path, name: &str) -> Option<Option<Vec<u8>>> {
    staged_shared_at(path, name).map(|entry| entry.map(std::rc::Rc::unwrap_or_clone))
}

// Release the RefCell borrow before invoking a patch: callbacks may themselves
// consult the package. Cloning the handle keeps the staged XML bytes shared.
fn staged_shared_at(path: &Path, name: &str) -> Option<Option<std::rc::Rc<Vec<u8>>>> {
    staged_body_at(path, name).map(|entry| entry.map(StagedBody::bytes))
}

fn staged_body_at(path: &Path, name: &str) -> Option<Option<StagedBody>> {
    STAGE.with(|s| {
        s.borrow().as_ref().and_then(|st| match &st.target {
            Some(target) if target != path => None,
            _ => st.parts.get(name).cloned(),
        })
    })
}

pub fn staged_names() -> Vec<String> {
    STAGE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|st| {
                st.parts
                    .iter()
                    .filter(|(_, v)| v.is_some())
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default()
    })
}

pub fn staged_names_at(path: &Path) -> Vec<String> {
    STAGE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| match &st.target {
                Some(target) if target != path => None,
                _ => Some(
                    st.parts
                        .iter()
                        .filter(|(_, v)| v.is_some())
                        .map(|(k, _)| k.clone())
                        .collect(),
                ),
            })
            .unwrap_or_default()
    })
}

pub fn staged_deleted_at(path: &Path) -> std::collections::HashSet<String> {
    STAGE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| match &st.target {
                Some(target) if target != path => None,
                _ => Some(
                    st.parts
                        .iter()
                        .filter(|(_, v)| v.is_none())
                        .map(|(k, _)| k.clone())
                        .collect(),
                ),
            })
            .unwrap_or_default()
    })
}

/// 取出当前暂存改动（并关闭缓存 ZIP 句柄），供 `commit_stage_fast` 单遍落盘使用。
pub(crate) fn take_stage_for_commit(path: &Path, take_raw_copies: bool) -> TakenStage {
    drop_stage_io();
    STAGE_TARGETS.with(|cache| cache.borrow_mut().take());
    let mut read_base = None;
    let mut writes = std::collections::HashMap::new();
    let mut deletes = std::collections::HashSet::new();
    STAGE.with(|s| {
        let mut guard = s.borrow_mut();
        let matches = guard
            .as_ref()
            .is_some_and(|st| st.target.as_deref().is_none_or(|t| t == path));
        if matches && let Some(st) = guard.take() {
            read_base = st.read_base;
            for (name, body) in st.parts {
                match body {
                    Some(bytes) => {
                        writes.insert(name, bytes);
                    }
                    None => {
                        deletes.insert(name);
                    }
                }
            }
        }
    });
    let raw_copies = if take_raw_copies {
        RAW_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()))
    } else {
        Vec::new()
    };
    TakenStage {
        read_base,
        writes,
        deletes,
        raw_copies,
    }
}

/// 与清除批注共用暂存清单，避免不同保存分支对成对标签作不同处理。
pub(crate) fn prune_content_types_staged(path: &Path) -> Result<usize> {
    crate::fixups::prune_content_types(path)
}

/// 阶段感知版 `normalise_workbook_ct`：复用已打开的 `STAGE_ZIP`（支持虚拟 `read_base`），
/// 主部件类型已匹配时零写入、零额外打开磁盘包。
pub(crate) fn normalise_workbook_ct_staged(path: &Path, macro_enabled: bool) -> Result<()> {
    let Some(bytes) = stage_read_part(path, "[Content_Types].xml") else {
        return Ok(());
    };
    let Ok(xml) = crate::xlsx::patch_xml_text(&bytes, "[Content_Types].xml") else {
        return Ok(());
    };
    let want = if macro_enabled {
        "application/vnd.ms-excel.sheet.macroEnabled.main+xml"
    } else {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"
    };
    let mut out = xml.to_string();
    for old in [
        "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        "application/vnd.ms-excel.template.macroEnabled.main+xml",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml",
    ] {
        out = out.replace(old, want);
    }
    if out == xml.as_ref() {
        return Ok(());
    }
    append_entry(path, "[Content_Types].xml", out.as_bytes())?;
    Ok(())
}

/// 异常中断或错误退出时清空线程局部暂存与原样搬运队列，防止污染同线程后续保存
pub fn clear_stage() {
    drop_stage_io();
    STAGE_TARGETS.with(|cache| cache.borrow_mut().take());
    STAGE.with(|s| {
        let _ = s.borrow_mut().take();
    });
    RAW_QUEUE.with(|q| {
        q.borrow_mut().clear();
    });
}

/// Puts a finished temporary file in place of `path`. A virus scanner or the search indexer may
/// hold a file that was just written for a moment, so a refused replacement is tried again.
pub(crate) fn persist_staged(staged: impl Into<Staged>, path: &Path) -> std::io::Result<()> {
    let Staged(mut staged) = staged.into();
    let mut waits = [15u64, 25, 40, 60, 90, 120, 150].into_iter();
    loop {
        match staged.persist(path) {
            Ok(()) => return Ok(()),
            Err(refused) => {
                let busy = cfg!(windows) && matches!(refused.error.raw_os_error(), Some(5 | 32 | 33));
                match waits.next().filter(|_| busy) {
                    Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
                    None => return Err(refused.error),
                }
                staged = refused.path;
            }
        }
    }
}

pub(crate) struct Staged(tempfile::TempPath);

impl From<tempfile::TempPath> for Staged {
    fn from(path: tempfile::TempPath) -> Self {
        Self(path)
    }
}

impl From<tempfile::NamedTempFile> for Staged {
    fn from(file: tempfile::NamedTempFile) -> Self {
        Self(file.into_temp_path())
    }
}

/// 一次性落盘：写入/替换/删除都在这一遍里完成
pub fn commit_stage(path: &Path) -> Result<usize> {
    commit_package(path, None, true)
}

pub(crate) fn commit_stage_with_raw_copies(path: &Path, src: &Path) -> Result<usize> {
    commit_package(path, Some(src), true)
}

/// Combine replacements, removals and baseline compressed entries in one ZIP pass.
/// A replacement staged after a raw copy takes precedence over that copy.
fn commit_package(path: &Path, raw_source: Option<&Path>, take_stage: bool) -> Result<usize> {
    use std::collections::{hash_map::Entry, HashMap};

    // Release cached reader handles before opening or persisting `path` (mandatory on Windows).
    drop_stage_io();

    enum Part {
        Write(StagedBody),
        Remove,
        Copy(usize),
    }

    let mut read_base: Option<std::path::PathBuf> = None;
    let mut pending = HashMap::new();
    if take_stage {
        STAGE_TARGETS.with(|cache| cache.borrow_mut().take());
        if let Some(st) = STAGE.with(|s| s.borrow_mut().take()) {
            read_base = st.read_base;
            pending.extend(st.parts.into_iter().map(|(name, body)| {
                (name, body.map_or(Part::Remove, Part::Write))
            }));
        }
    }
    let mut source = None;
    if let Some(src) = raw_source {
        let copies = RAW_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()));
        if !copies.is_empty() {
            let zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(src)?))?;
            for (from, to) in copies.into_iter().rev() {
                if let Entry::Vacant(dest) = pending.entry(to) {
                    let index = zip.index_for_name(&from)
                        .with_context(|| format!("源包里没有 {from}"))?;
                    dest.insert(Part::Copy(index));
                }
            }
            source = Some(zip);
        }
    }
    let count = pending.len();
    if count == 0 {
        if let Some(base) = read_base
            && !path.exists()
        {
            std::fs::copy(&base, path).with_context(|| format!("写入失败 {}", path.display()))?;
        }
        return Ok(0);
    }

    let input_path = read_base.as_deref().unwrap_or(path);
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(input_path)?))?;
    let temp = tempfile::NamedTempFile::new_in(path.parent()
        .filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
    let (file, temp) = temp.into_parts();
    let mut out = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    let mut write = |out: &mut zip::ZipWriter<BufWriter<std::fs::File>>, name: String, part: Part| -> Result<()> {
        match part {
            Part::Write(StagedBody::Records(records)) => {
                out.start_file(name.as_str(), zip_options_for_part(&name, Some(4)))?;
                records.write(out)?;
            }
            Part::Write(StagedBody::Bytes(body)) => {
                let opts = zip_options_for_part(&name, Some(4));
                let body = crate::xml_legal::clean_part(&name, &body);
                out.start_file(name.as_str(), opts)?;
                out.write_all(&body)?;
            }
            Part::Remove => {}
            Part::Copy(index) => {
                let src = source.as_mut().context("缺少原样搬运的基准包")?;
                out.raw_copy_file_rename(src.by_index_raw(index)?, name)?;
            }
        }
        Ok(())
    };
    for i in 0..zip.len() {
        let name = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
        if let Some(part) = pending.remove(&name) {
            write(&mut out, name, part)?;
        } else {
            out.raw_copy_file(zip.by_index_raw(i)?)?;
        }
    }
    for (name, part) in pending {
        write(&mut out, name, part)?;
    }
    out.finish()?.flush()?;
    drop(zip);
    drop(source);
    #[cfg(unix)]
    if path.exists() {
        std::fs::set_permissions(&temp, std::fs::metadata(path)?.permissions())?;
    }
    persist_staged(temp, path)?;
    Ok(count)
}


// ---------------------------------------------------------------------------
// 原样搬运：从另一个包里直接拷压缩后的字节，不解压也不重压。
// 大文件里 215 MB 的工作表 XML 省掉「解压 → 再压缩」能省十几秒。
// ---------------------------------------------------------------------------
thread_local! {
    static RAW_QUEUE: std::cell::RefCell<Vec<(String, String)>> =
        std::cell::RefCell::new(Vec::new());
}

/// 记一条「从 src 的 A 部件搬到 dst 的 B 部件」
pub fn stage_raw_copy(src_name: &str, dst_name: &str) {
    STAGE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.parts.remove(dst_name);
        }
    });
    RAW_QUEUE.with(|q| q.borrow_mut().push((src_name.to_string(), dst_name.to_string())));
}

pub fn raw_pending() -> bool {
    RAW_QUEUE.with(|q| !q.borrow().is_empty())
}

/// 一次性把排队的部件从 `src` 搬到 `dst`（只重写一次 dst）
pub fn apply_raw_copies(dst: &Path, src: &Path) -> Result<usize> {
    commit_package(dst, Some(src), false)
}

pub fn append_entry(path: &Path, name: &str, body: &[u8]) -> Result<()> {
    if stage_active_for(path) {
        stage_put(name, body.to_vec());
        return Ok(());
    }
    use std::io::Write;
    let body = &*crate::xml_legal::clean_part(name, body);
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (out, tmp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    {
        let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, out));
        let mut replaced = false;
        for i in 0..zip.len() {
            let same = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
            if same == name {
                // 目标条目：用新内容覆盖，其余条目原样搬运（不重新压缩）
                let opts = zip_options_for_part(&same, Some(4));
                zw.start_file(same, opts)?;
                zw.write_all(body)?;
                replaced = true;
                continue;
            }
            let e = zip.by_index_raw(i)?;
            zw.raw_copy_file(e)?;
        }
        if !replaced {
            let opts = zip_options_for_part(name, Some(4));
            zw.start_file(name.to_string(), opts)?;
            zw.write_all(body)?;
        }
        zw.finish()?.flush()?;
    }
    drop(zip);
    #[cfg(unix)]
    if path.exists() {
        std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions())?;
    }
    persist_staged(tmp, path)?;
    Ok(())
}


/// 一次重写搞定「写入/替换多个部件」——逐条 append_entry 会把整个包重写 N 遍
pub fn append_entries(path: &Path, items: &[(String, Vec<u8>)]) -> Result<()> {
    append_entries_with_records(path, items, None)
}

pub(crate) fn append_entries_with_records(
    path: &Path,
    items: &[(String, Vec<u8>)],
    records: Option<(String, crate::pivot_parts2::RecordStream)>,
) -> Result<()> {
    if items.is_empty() && records.is_none() {
        return Ok(());
    }
    if stage_active_for(path) {
        for (n, b) in items {
            stage_put(n, b.clone());
        }
        if let Some((name, records)) = records {
            STAGE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.parts.insert(name, Some(StagedBody::Records(std::rc::Rc::new(records))));
                }
            });
        }
        return Ok(());
    }
    use std::io::Write;
    let mut left: std::collections::HashMap<&str, &[u8]> =
        items.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (out, tmp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    {
        let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, out));
        for i in 0..zip.len() {
            let name = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
            if records.as_ref().is_some_and(|(part, _)| *part == name) {
                continue;
            }
            if let Some(body) = left.remove(name.as_str()) {
                let opts = zip_options_for_part(&name, Some(4));
                let body = crate::xml_legal::clean_part(&name, body);
                zw.start_file(name.as_str(), opts)?;
                zw.write_all(&body)?;
            } else {
                let e = zip.by_index_raw(i)?;
                zw.raw_copy_file(e)?;
            }
        }
        for (name, _) in items.iter() {
            if let Some(body) = left.remove(name.as_str()) {
                let opts = zip_options_for_part(name, Some(4));
                zw.start_file(name.clone(), opts)?;
                zw.write_all(&crate::xml_legal::clean_part(name, body))?;
            }
        }
        if let Some((name, records)) = records {
            zw.start_file(name.as_str(), zip_options_for_part(&name, Some(4)))?;
            records.write(&mut zw)?;
        }
        zw.finish()?.flush()?;
    }
    drop(zip);
    #[cfg(unix)]
    if path.exists() {
        std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions())?;
    }
    persist_staged(tmp, path)?;
    Ok(())
}

/// 一次重写删掉多个条目
pub fn remove_entries(path: &Path, names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    if stage_active_for(path) {
        for n in names {
            stage_del(n);
        }
        return Ok(());
    }
    let to_drop: std::collections::HashSet<&str> = names.iter().map(|s| s.as_str()).collect();
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
    let mut any_found = false;
    for i in 0..zip.len() {
        let n = zip.name_for_index(i).context("缺少 ZIP 条目名")??;
        if to_drop.contains(n.as_ref()) {
            any_found = true;
            break;
        }
    }
    if !any_found {
        return Ok(());
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (out, tmp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    {
        let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, out));
        for i in 0..zip.len() {
            let n = zip.name_for_index(i).context("缺少 ZIP 条目名")??;
            if to_drop.contains(n.as_ref()) {
                continue;
            }
            let e = zip.by_index_raw(i)?;
            zw.raw_copy_file(e)?;
        }
        zw.finish()?.flush()?;
    }
    drop(zip);
    #[cfg(unix)]
    if path.exists() {
        std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions())?;
    }
    persist_staged(tmp, path)?;
    Ok(())
}

/// 从 zip 里删掉一个条目
/// 部件解压后的大小（读不到就当 0）
pub fn entry_size(path: &Path, name: &str) -> u64 {
    let Ok(file) = std::fs::File::open(path) else { return 0 };
    let Ok(mut z) = zip::ZipArchive::new(file) else { return 0 };
    z.by_name(name).map(|e| e.size()).unwrap_or(0)
}

/// 包里有没有这个部件
pub fn has_entry(path: &Path, name: &str) -> bool {
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    match zip::ZipArchive::new(f) {
        Ok(mut z) => z.by_name(name).is_ok(),
        Err(_) => false,
    }
}

pub fn remove_entry(path: &Path, name: &str) -> Result<()> {
    remove_entries(path, &[name.to_string()])
}

/// 读 workbook.xml 里的自定义名称（不含 _xlnm.* 这些内置名）
pub fn read_defined_names(path: &Path) -> Vec<(String, Option<usize>, String)> {
    workbook_xml(path).map(|xml| defined_names_xml(&xml)).unwrap_or_default()
}

/// Names are added in the existing container's scope when present. It may
/// rebind the root prefix, or have its own default namespace.
fn workbook_ns_prefix(xml: &str) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else { return String::new() };
    let root = doc.root_element();
    let scope = crate::xml_scope::child(root, "definedNames").unwrap_or(root);
    crate::xml_scope::tag_prefix(&xml[scope.range()]).to_owned()
}

fn name_entries<'a, 'i>(root: roxmltree::Node<'a, 'i>) -> impl Iterator<Item = roxmltree::Node<'a, 'i>> {
    let ns = root.tag_name().namespace();
    crate::xml_scope::child(root, "definedNames").into_iter().flat_map(|n| n.children())
        .filter(move |n| n.has_tag_name("definedName") && n.tag_name().namespace() == ns)
}

/// CT_Workbook orders functionGroups and externalReferences before definedNames,
/// then calcPr, then the remaining settings. Never splice inside an extension.
fn workbook_insert_at(xml: &str, root: roxmltree::Node<'_, '_>, names: bool) -> Option<usize> {
    root.children().find(|n| {
        n.is_element() && n.tag_name().namespace() == root.tag_name().namespace()
            && ((names && n.has_tag_name("calcPr"))
                || matches!(n.tag_name().name(), "oleSize" | "customWorkbookViews" |
                    "pivotCaches" | "smartTagPr" | "smartTagTypes" | "webPublishing" |
                    "fileRecoveryPr" | "webPublishObjects" | "extLst"))
    }).map(|n| n.range().start).or_else(|| {
        let r = root.range();
        xml[r.clone()].rfind("</").map(|at| r.start + at)
    })
}

/// 按命名空间感知方式移除满足条件的 `<definedName>` / `<x:definedName>` 元素。
pub(crate) fn strip_defined_names_where(
    xml: &str,
    pred: impl Fn(&str, Option<usize>, &str) -> bool,
) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let mut ranges = Vec::new();
    for node in name_entries(doc.root_element()) {
        let name = node.unqualified_attr("name").unwrap_or("");
        let local = node
            .unqualified_attr("localSheetId")
            .and_then(|s| s.parse::<usize>().ok());
        let body: String = node.children().filter_map(|c| c.text()).collect();
        if pred(name, local, &body) {
            ranges.push(node.range());
        }
    }
    if ranges.is_empty() {
        return xml.to_string();
    }
    let mut out = xml.to_string();
    for range in ranges.into_iter().rev() {
        out.replace_range(range, "");
    }
    out
}

/// 将已构造的 `<...definedName>` 片段插入 `workbook.xml`（兼容带命名空间前缀的 `<x:definedNames>` / `<x:sheets>`）。
pub(crate) fn insert_defined_names_xml(xml: &str, defs: &str) -> String {
    if defs.is_empty() {
        return xml.to_string();
    }
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let root = doc.root_element();
    let mut out = xml.to_owned();
    if let Some(dn) = crate::xml_scope::child(root, "definedNames") {
        let range = dn.range();
        let slice = &xml[range.clone()];
        if slice.ends_with("/>") {
            let qname = crate::xml_scope::tag_qname(slice);
            out.replace_range(range.end - 2..range.end, &format!(">{defs}</{qname}>"));
        } else if let Some(close) = slice.rfind("</") {
            out.insert_str(range.start + close, defs);
        }
    } else if crate::xml_scope::child(root, "sheets").is_some()
        && let Some(at) = workbook_insert_at(xml, root, true)
    {
        let pfx = crate::xml_scope::tag_prefix(&xml[root.range()]);
        out.insert_str(at, &format!("<{pfx}definedNames>{defs}</{pfx}definedNames>"));
    }
    out
}

pub(crate) fn defined_names_xml(xml: &str) -> Vec<(String, Option<usize>, String)> {
    defined_names_with_hidden_xml(xml).0
}

pub(crate) fn defined_names_with_hidden_xml(
    xml: &str,
) -> (
    Vec<(String, Option<usize>, String)>,
    std::collections::BTreeSet<(String, Option<usize>)>,
) {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return (Vec::new(), std::collections::BTreeSet::new());
    };
    defined_names_from_document(&doc)
}

pub(crate) fn defined_names_from_document(
    doc: &roxmltree::Document<'_>,
) -> (
    Vec<(String, Option<usize>, String)>,
    std::collections::BTreeSet<(String, Option<usize>)>,
) {
    let mut out = Vec::new();
    let mut hidden_set = std::collections::BTreeSet::new();
    for node in name_entries(doc.root_element()) {
        let Some(name) = node.unqualified_attr("name") else {
            continue;
        };
        if name.is_empty() || name.starts_with("_xlnm.") {
            continue;
        }
        let local = node
            .unqualified_attr("localSheetId")
            .and_then(|s| s.parse::<usize>().ok());
        if matches!(node.unqualified_attr("hidden"), Some("1" | "true")) {
            hidden_set.insert((name.to_ascii_lowercase(), local));
        }
        let text: String = node.children().filter(|c| c.is_text()).filter_map(|c| c.text()).collect();
        let added = name_anchor_positions(node, name, &text).unwrap_or_default();
        let text = crate::refs::defined_name_refs(&text, crate::refs::NameAnchors::Load(&added))
            .unwrap_or(text);
        out.push((name.to_string(), local, text));
    }
    (out, hidden_set)
}

/// `_xlnm.*` 内置名称（打印区域、标题行等）的公式。它们不进入 `Workbook::names`。
pub(crate) fn builtin_name_formulas_xml(xml: &str) -> Vec<String> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    let main_ns = doc.root_element().tag_name().namespace();
    doc.descendants()
        .filter(|n| {
            n.is_element()
                && n.tag_name().namespace() == main_ns
                && n.tag_name().name() == "definedName"
                && n.unqualified_attr("name").is_some_and(|name| name.starts_with("_xlnm."))
        })
        .map(|n| n.children().filter_map(|c| c.text()).collect())
        .collect()
}

/// 覆盖写全部自定义名称，保留 _xlnm.* 内置打印/筛选名称。
pub fn write_user_names(path: &Path, names: &[(String, Option<usize>, String)]) -> Result<()> {
    write_user_names_with_tables(path, names, &crate::FormulaNames::default())
}

pub(crate) fn write_user_names_with_tables(
    path: &Path,
    names: &[(String, Option<usize>, String)],
    formula_names: &crate::FormulaNames,
) -> Result<()> {
    write_user_names_with_tables_and_hidden(
        path,
        names,
        &std::collections::BTreeSet::new(),
        formula_names,
    )
}

// A workbook name such as A1 always uses row/column 1 in CELLAN cell formulas,
// whereas list validation translates its unlocked axes from each rule's anchor.
// Store the positions of generated caller references ('!') and inserted '$'
// characters, never a second copy of the expression. Ignore the hint whenever a
// different writer changed the name, scope, body or positions.
const NAME_ANCHORS_NS: &str = "urn:cellan:defined-name:1";

fn name_anchor_stamp(name: &str, body: &str, positions: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(name);
    hash.update([0]);
    hash.update(body);
    hash.update([0]);
    hash.update(positions);
    hex_encode(&hash.finalize())
}

fn name_anchor_positions(node: roxmltree::Node<'_, '_>, name: &str, body: &str) -> Option<Vec<usize>> {
    if node.unqualified_attr("localSheetId").is_some() {
        return None;
    }
    let raw = node.attribute((NAME_ANCHORS_NS, "relative"))?;
    let (stamp, list) = raw.split_once(':')?;
    if list.len() > body.len().saturating_mul(10) || stamp != name_anchor_stamp(name, body, list) {
        return None;
    }
    let mut positions = Vec::new();
    for s in list.split(',') {
        let pos = s.parse::<usize>().ok()?;
        if !matches!(body.as_bytes().get(pos), Some(b'$' | b'!'))
            || positions.last().is_some_and(|p| *p >= pos)
        {
            return None;
        }
        positions.push(pos);
    }
    Some(positions)
}

/// Both fresh and incremental saves must serialize exactly the same name body.
pub(crate) fn append_user_name_xml(
    defs: &mut String, pfx: &str, name: &str, local: Option<usize>, text: &str,
    hidden: bool, names: &crate::FormulaNames,
) -> Result<()> {
    use std::fmt::Write as _;
    let _ = write!(defs, "<{pfx}definedName name=\"{}\"", crate::xml_text::attr(name));
    if let Some(si) = local {
        let _ = write!(defs, " localSheetId=\"{si}\"");
    }
    if hidden {
        defs.push_str(" hidden=\"1\"");
    }
    let mut body = crate::add_fn_prefixes_with_names_cow(text.trim_start_matches('='), names);
    let mut added = Vec::new();
    // A sheet-scoped declaration already has its owner. Keep its expression
    // unchanged, including its native relative coordinates.
    if local.is_none() && let Some(stored) = crate::refs::defined_name_refs(
        &body, crate::refs::NameAnchors::Save(&mut added),
    ) {
        body = std::borrow::Cow::Owned(stored);
        // Excel 16 opens 8,191 UTF-16 units of name text and refuses 8,192.
        // Check the exported expression, including the caller references.
        anyhow::ensure!(
            body.len() < 8192 || body.encode_utf16().take(8192).count() < 8192,
            "工作簿名称“{name}”转换后的公式超过 8191 个字符，无法兼容 Excel。请缩短公式后再保存"
        );
    }
    if !added.is_empty() {
        let mut list = String::new();
        for pos in added {
            if !list.is_empty() { list.push(','); }
            let _ = write!(list, "{pos}");
        }
        let stamp = name_anchor_stamp(name, &body, &list);
        // Both bindings are local to the new leaf. Never mask its own QName.
        let cln = if pfx == "cln:" { "cln1" } else { "cln" };
        let mc = if pfx == "mc:" { "mc1" } else { "mc" };
        let _ = write!(
            defs, r#" xmlns:{cln}="{NAME_ANCHORS_NS}" xmlns:{mc}="{}" {mc}:Ignorable="{cln}" {cln}:relative="{stamp}:{list}""#,
            crate::xml_scope::MC,
        );
    }
    let _ = write!(defs, ">{}</{pfx}definedName>", crate::xml_text::text(&body));
    Ok(())
}

pub(crate) fn write_user_names_with_tables_and_hidden(
    path: &Path,
    names: &[(String, Option<usize>, String)],
    hidden_names: &std::collections::BTreeSet<(String, Option<usize>)>,
    formula_names: &crate::FormulaNames,
) -> Result<()> {
    let previous = read_defined_names(path);
    let prev_names: std::collections::HashSet<&str> =
        previous.iter().map(|(name, _, _)| name.as_str()).collect();
    rewrite_zip_borrowed(path, |n| n == "xl/workbook.xml", |n, buf| {
        let xml = crate::xlsx::patch_xml_text(buf, n)?;
        let x = strip_defined_names_where(&xml, |name, _, _| prev_names.contains(name));
        let pfx = workbook_ns_prefix(&x);
        let mut defs = String::new();
        for (name, local, text) in names {
            let hidden = crate::model::Workbook::is_solver_hidden_name(name, *local)
                || hidden_names.contains(&(name.to_ascii_lowercase(), *local));
            append_user_name_xml(&mut defs, &pfx, name, *local, text, hidden, formula_names)?;
        }
        let updated = insert_defined_names_xml(&x, &defs).into_bytes();
        Ok((updated != buf).then_some(updated))
    })
}

/// Current worksheet source of an imported pivot cache, taken from its live models.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PivotCacheSource {
    pub rect: (u32, u32, u32, u32),
    pub whole_columns: bool,
}

/// Write `<worksheetSource ref>` from the live pivot models.
///
/// Replaying `Workbook::pivot_shifts` is exact only while the cache bytes and the
/// journal start from the same revision. A shared guest can hold the room's journal
/// over a file which already contains part of it. The models follow every structural
/// edit, so their range is authoritative; caches without a model keep the replay.
/// Caches written by `session` already carry live coordinates. Idempotent.
pub(crate) fn sync_pivot_cache_sources(
    path: &Path,
    sources: &std::collections::HashMap<String, PivotCacheSource>,
    session: &str,
) -> Result<()> {
    rewrite_zip_borrowed(
        path,
        |name| sources.contains_key(name.trim_start_matches('/')),
        |name, bytes| {
            if crate::xlsx::is_session_pivot_cache_xml(bytes, session) {
                return Ok(None);
            }
            let xml = crate::xlsx::patch_xml_text(bytes, name)?;
            let source = sources[name.trim_start_matches('/')];
            Ok(pivot_source_ref_edit(&xml, source).map(|(range, next)| {
                let mut updated = xml.into_owned();
                updated.replace_range(range, &next);
                updated.into_bytes()
            }))
        },
    )
}

/// The replacement for `<worksheetSource ref>`, or `None` when it is absent or current.
fn pivot_source_ref_edit(
    xml: &str,
    source: PivotCacheSource,
) -> Option<(std::ops::Range<usize>, String)> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let ws = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "worksheetSource")?;
    let ref_attr = ws.unqualified_attr_node("ref")?;
    let text = ref_attr.value();
    let cell_range = crate::pivot_parse::parse_a1_range(text);
    let current = cell_range.or_else(|| crate::pivot_parse::parse_whole_columns(text))?;
    let (r1, c1, r2, c2) = source.rect;
    let target = if source.whole_columns {
        // The model ends at the last used row, and a source starting at row 1 stays there.
        (if current.0 == 0 { 0 } else { r1 }, c1, crate::sync::MAX_ROWS - 1, c2)
    } else {
        (r1, c1, r2, c2)
    };
    if current == target {
        return None;
    }
    let next = if cell_range.is_none() && source.whole_columns {
        format!("{}:{}", crate::model::col_label(c1), crate::model::col_label(c2))
    } else {
        format!(
            "{}:{}",
            crate::model::cell_name(target.0, target.1),
            crate::model::cell_name(target.2, target.3)
        )
    };
    Some((ref_attr.range_value(), next))
}

/// 按结构位移改写单个 `pivotCacheDefinition*.xml` 中的 `<worksheetSource ref="..."/>`；
/// 支持任意命名空间前缀、单/双引号、XML 实体解码（如 `P&amp;L`）及整列范围（如 `A:D`）。
pub(crate) fn shift_pivot_cache_xml(
    xml: &str,
    shifts: &[(String, u8, u32, u32, bool)],
) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let Some(ws) = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "worksheetSource")
    else {
        return xml.to_string();
    };
    let Some(ws_sheet) = ws.unqualified_attr("sheet") else {
        return xml.to_string();
    };
    let Some(ref_attr) = ws.unqualified_attr_node("ref") else {
        return xml.to_string();
    };
    let rtext = ref_attr.value();
    let cell_range = crate::pivot_parse::parse_a1_range(rtext);
    let Some((mut r1, mut c1, mut r2, mut c2)) =
        cell_range.or_else(|| crate::pivot_parse::parse_whole_columns(rtext))
    else {
        return xml.to_string();
    };
    let is_whole_cols = cell_range.is_none();
    let initial = (r1, c1, r2, c2);
    for (sheet, axis, at, n, delete) in shifts {
        if !ws_sheet.eq_ignore_ascii_case(sheet) {
            continue;
        }
        let sh = crate::refs::Shift {
            axis: if *axis == 0 {
                crate::refs::Axis::Row
            } else {
                crate::refs::Axis::Col
            },
            at: *at,
            n: *n,
            delete: *delete,
            target_sheet: sheet.clone(),
            own_sheet: sheet.clone(),
            translate: None,
            row_filter: None,
            col_filter: None,
        };
        let max_idx = if *axis == 0 {
            crate::sync::MAX_ROWS - 1
        } else {
            crate::sync::MAX_COLS - 1
        };
        let map_axis = |lo: u32, hi: u32| -> Option<(u32, u32)> {
            let (lo, hi) = (lo.min(hi), lo.max(hi));
            if lo == 0 && hi == max_idx {
                return Some((0, max_idx));
            }
            if !*delete && hi == max_idx {
                let mapped_lo = sh.map_bounded(lo)?;
                return Some((mapped_lo, max_idx));
            }
            let (x, y) = sh.map_range(lo, hi)?;
            (x <= max_idx).then_some((x, y.min(max_idx)))
        };
        if *axis == 0 {
            if let Some((x, y)) = map_axis(r1, r2) {
                r1 = x;
                r2 = y;
            }
        } else if let Some((x, y)) = map_axis(c1, c2) {
            c1 = x;
            c2 = y;
        }
    }
    if (r1, c1, r2, c2) == initial {
        return xml.to_string();
    }
    let newr = if is_whole_cols && r1 == 0 && r2 == crate::sync::MAX_ROWS - 1 {
        format!(
            "{}:{}",
            crate::model::col_label(c1),
            crate::model::col_label(c2)
        )
    } else if !rtext.contains(':') && r1 == r2 && c1 == c2 {
        crate::model::cell_name(r1, c1)
    } else {
        format!(
            "{}:{}",
            crate::model::cell_name(r1, c1),
            crate::model::cell_name(r2, c2)
        )
    };
    let mut updated = xml.to_string();
    updated.replace_range(ref_attr.range_value(), &newr);
    updated
}

/// 把透视表缓存里的 worksheetSource ref 按结构改动搬一下
pub fn shift_pivot_caches(
    path: &Path,
    shifts: &[(String, u8, u32, u32, bool)],
) -> Result<()> {
    shift_pivot_caches_skip_session(path, shifts, "")
}

/// 同 [`shift_pivot_caches`]，但跳过当前会话已按最新内存坐标生成的缓存（避免二次保存对会话缓存重复位移）。
pub fn shift_pivot_caches_skip_session(
    path: &Path,
    shifts: &[(String, u8, u32, u32, bool)],
    session: &str,
) -> Result<()> {
    let targets: Vec<String> = stage_entries(path)
        .into_iter()
        .filter(|n| n.starts_with("xl/pivotCache/pivotCacheDefinition") && n.ends_with(".xml"))
        .collect();
    if targets.is_empty() {
        return Ok(());
    }
    let mut bodies: Vec<(String, Vec<u8>)> = Vec::new();
    for t in &targets {
        let Some(raw) = stage_read_part(path, t) else {
            continue;
        };
        if (raw.len() as u64) > crate::fixups::MAX_META_PART_BYTES {
            continue;
        }
        if !session.is_empty() && crate::xlsx::is_session_pivot_cache_xml(&raw, session) {
            continue;
        }
        let Ok(s) = crate::xlsx::patch_xml_text(&raw, t) else {
            continue;
        };
        if s.is_empty() {
            continue;
        }
        let xml = shift_pivot_cache_xml(&s, shifts);
        if xml != s.as_ref() {
            bodies.push((t.clone(), xml.into_bytes()));
        }
    }
    if !bodies.is_empty() {
        append_entries(path, &bodies)?;
    }
    Ok(())
}

/// umya 只写它理解的部件：图表、drawing 关系、透视表缓存这些会被整份丢掉，
/// 存回去就变成「drawing 指着一个不存在的 chart」——Excel 打开直接报修复。
/// 这里把基准文件里有、新文件里没有的部件原样搬回来，并把内容类型补齐。
pub fn restore_missing_parts(path: &Path, base: &Path) -> Result<Vec<String>> {
    if !base.exists() {
        return Ok(Vec::new());
    }
    // umya 自己会重写的部件，缺了也不能从旧文件搬（会覆盖新数据）
    let managed = |n: &str| -> bool {
        n == "[Content_Types].xml"
            || n == "xl/workbook.xml"
            || n == "xl/styles.xml"
            || n == "xl/sharedStrings.xml"
            // 工作表可能放在非标准目录（例如 xl/stress/worksheets/sheet1.xml），
            // 这类部件由 umya 重写，不能从旧文件搬回来，否则会留下重复的一整份
            || n.contains("/worksheets/")
            || n.starts_with("xl/worksheets/")
            || n.starts_with("docProps/")
            || n == "_rels/.rels"
            || n == "xl/_rels/workbook.xml.rels"
    };

    let mut base_entries: Vec<(String, Vec<u8>)> = Vec::new();
    {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(base)?)?;
        for i in 0..zip.len() {
            let mut e = zip.by_index(i)?;
            let n = e.name()?.into_owned();
            if managed(&n) {
                continue;
            }
            let buf = crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES)?;
            base_entries.push((n, buf));
        }
    }
    if std::env::var("SC_SAVE_PROF").is_ok() {
        eprintln!("[restore] 基准 {} 个非托管部件", base_entries.len());
    }
    let existing: Vec<String> = {
        let zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
        (0..zip.len())
            .map(|i| zip.name_for_index(i).and_then(|r| r.ok()).map(|n| n.into_owned()).unwrap_or_default())
            .collect()
    };
    // 情况特殊：umya 会写出一个「空的」drawing（只有 wsDr 壳，没有锚点），
    // 图表部件虽然找回了，但没有锚点照样显示不出来——空壳就用基准的覆盖
    {
        let mut replacements: Vec<(String, Vec<u8>)> = Vec::new();
        for (name, body) in base_entries.iter() {
            if !name.starts_with("xl/drawings/") || name.ends_with(".rels") {
                continue;
            }
            // 注意：windows(n) 必须和字面量长度一致，否则永远不相等
            let base_has_anchor = body.windows(10).any(|w| w == b"CellAnchor");
            if !base_has_anchor {
                continue;
            }
            // 图表挂在 graphicFrame 里：umya 会保留锚点却把 graphicFrame 删掉，
            // 结果就是「锚点在、图没了」——这种情况也要用基准覆盖
            let base_has_frame = body.windows(12).any(|w| w == b"graphicFrame");
            let cur = std::fs::File::open(path)
                .ok()
                .and_then(|f| zip::ZipArchive::new(f).ok())
                .and_then(|mut zip| {
                    zip.by_name(name).ok().and_then(|mut f| {
                        crate::fixups::read_zip_entry_string_limited(&mut f, crate::fixups::MAX_META_PART_BYTES).ok()
                    })
                })
                .unwrap_or_default();
            let cur_has_frame = cur.contains("graphicFrame");
            if std::env::var("SC_SAVE_PROF").is_ok() {
                eprintln!(
                    "[restore] {name}: 基准{}字节 现有{}字节 base_frame={base_has_frame} cur_frame={cur_has_frame}",
                    body.len(),
                    cur.len()
                );
            }
            if cur.is_empty() || !cur.contains("CellAnch") || (base_has_frame && !cur_has_frame) {
                replacements.push((name.clone(), body.clone()));
            }
        }
        append_entries(path, &replacements)?;
    }

    let mut restored = Vec::new();
    let mut ct_additions = Vec::new();
    let mut pending: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, body) in base_entries {
        if existing.iter().any(|n| n == &name) {
            continue;
        }
        restored.push(name.clone());
        // 记录内容类型（从基准文件的 [Content_Types].xml 里抄）
        if let Some(ct) = content_type_of(base, &name) {
            ct_additions.push((name.clone(), ct));
        }
        pending.push((name, body));
    }
    append_entries(path, &pending)?;
    if !ct_additions.is_empty() {
        rewrite_zip_borrowed(
            path,
            |n| n == "[Content_Types].xml",
            |_, buf| {
                let Ok(xml) = crate::xlsx::patch_xml_text(buf, "[Content_Types].xml") else { return Ok(None) };
                let mut x = xml.to_string();
                let mut changed = false;
                for (part, ct) in ct_additions.iter() {
                    let marker = format!("/{part}");
                    if x.contains(&marker) {
                        continue;
                    }
                    let line = format!("<Override PartName=\"{marker}\" ContentType=\"{ct}\"/>");
                    if let Some(i) = x.rfind("</Types>") {
                        x.insert_str(i, &line);
                        changed = true;
                    }
                }
                Ok(changed.then(|| x.into_bytes()))
            },
        )?;
    }
    Ok(restored)
}

fn content_type_of(path: &Path, part: &str) -> Option<String> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
    let mut entry = zip.by_name("[Content_Types].xml").ok()?;
    let xml = crate::fixups::read_zip_entry_string_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES).ok()?;
    let marker = format!("PartName=\"/{part}\"");
    let i = xml.find(&marker)?;
    let head_start = xml[..i].rfind('<')?;
    let head_end = xml[i..].find('>')? + i;
    let head = &xml[head_start..head_end];
    head.split("ContentType=\"").nth(1).map(|s| s.split('"').next().unwrap_or("").to_string())
}

#[path = "layout_xml.rs"]
pub(crate) mod layout_xml;

/// 把列宽/隐藏列写回 `<cols>`：保留原有的 col 属性（样式等），只改涉及到的列。
/// 目标列如果落在多列的 `<col min..max>` 里，会拆成左/中/右三段。
pub fn set_cols_xml(xml: &str, wanted: &[(u32, f32, bool)]) -> String {
    layout_xml::apply(xml, &layout_xml::Changes::columns(wanted)).unwrap_or_else(|_| xml.into())
}

pub fn set_row_sizes(xml: &str, wanted: &[(u32, Option<f32>, bool)]) -> String {
    layout_xml::apply(xml, &layout_xml::Changes::rows(wanted)).unwrap_or_else(|_| xml.into())
}

#[cfg(test)]
mod moved_dimensions {
    use super::*;

    #[test]
    fn clearing_dimensions_preserves_column_style_row_data_and_unmodeled_defaults() {
        let xml = r#"<worksheet><cols><col min="1" max="2" width="16" customWidth="1" style="3"/><col min="3" max="16384" width="14"/></cols><sheetData><row r="1" ht="36" customHeight="1" s="3"><c r="A1"><v>42</v></c></row></sheetData></worksheet>"#;
        let mut prior = crate::Sheet::default();
        prior.cols.set_many([(0, 133.0), (1, 133.0)]);
        prior.rows.set(0, 48.0);
        let base = layout_xml::Baseline::capture(&prior);
        let edits = layout_xml::Changes::from_sheet(&crate::Sheet::default(), Some(&base));
        let updated = layout_xml::apply(xml, &edits).unwrap();
        let doc = roxmltree::Document::parse(&updated).unwrap();
        let cols: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("col")).collect();
        assert_eq!(cols[0].attribute("style"), Some("3"));
        assert_eq!(cols[0].attribute("width"), None);
        assert_eq!(cols[1].attribute("width"), Some("14"));
        let row = doc.descendants().find(|n| n.has_tag_name("row")).unwrap();
        assert_eq!((row.attribute("ht"), row.attribute("customHeight")), (None, None));
        assert_eq!(row.attribute("s"), Some("3"));
        assert_eq!(row.descendants().find(|n| n.has_tag_name("v")).unwrap().text(), Some("42"));

        let empty = set_row_sizes("<worksheet><sheetData/><pageMargins/></worksheet>", &[(2, Some(48.0), false)]);
        let doc = roxmltree::Document::parse(&empty).unwrap();
        let row = doc.descendants().find(|n| n.has_tag_name("row")).unwrap();
        assert_eq!(row.parent_element().unwrap().tag_name().name(), "sheetData");
        assert_eq!((row.attribute("r"), row.attribute("ht")), (Some("3"), Some("36.00")));
    }
}

/// 给 <row>/<col> 补 outlineLevel（分级显示）。单遍流式扫描，避免几千行分级时二次方 memmove。
pub fn apply_outline(xml: &str, rows: &[(u32, u8)], cols: &[(u32, u8)]) -> String {
    layout_xml::apply(xml, &layout_xml::Changes::outline(rows, cols)).unwrap_or_else(|_| xml.into())
}

/// 写 <ignoredErrors>：被用户忽略错误的单元格（Excel 的「忽略错误」），支持 `<x:worksheet>` 前缀。
/// 空列表表示清空。元素必须排在 smartTags / drawing / tableParts / extLst 之前。
pub fn set_ignored_errors(xml: &str, cells: &[(u32, u32)]) -> String {
    let pfx = worksheet_root_prefix(xml);
    let mut x = strip_tag_for_prefix(xml, "ignoredErrors", pfx);
    if cells.is_empty() {
        return x;
    }
    let mut list = cells.to_vec();
    list.sort();
    list.dedup();
    let sqref = list
        .iter()
        .map(|(r, c)| crate::model::cell_name(*r, *c))
        .collect::<Vec<_>>()
        .join(" ");
    let block = format!(
        "<{pfx}ignoredErrors><{pfx}ignoredError sqref=\"{sqref}\" evalError=\"1\" numberStoredAsText=\"1\"/></{pfx}ignoredErrors>"
    );
    const AFTER_IGNORED_ERRORS: &[&str] = &[
        "smartTags",
        "drawing",
        "legacyDrawing",
        "drawingHF",
        "picture",
        "oleObjects",
        "controls",
        "webPublishItems",
        "tableParts",
        "extLst",
    ];
    let at = find_worksheet_insert_pos(&x, pfx, AFTER_IGNORED_ERRORS);
    x.insert_str(at, &block);
    x
}

/// 写 `<sheetPr><outlinePr …/></sheetPr>`：分级显示的明细位置与符号开关，支持 `<x:worksheet>` 前缀。
/// schema 顺序是 tabColor → outlinePr → pageSetUpPr，插错位置 Excel 会判损坏。
pub fn set_outline_pr(xml: &str, below: bool, right: bool, symbols: bool) -> String {
    let pfx = worksheet_root_prefix(xml);
    let tag = format!(
        "<{pfx}outlinePr summaryBelow=\"{}\" summaryRight=\"{}\" showOutlineSymbols=\"{}\"/>",
        if below { 1 } else { 0 },
        if right { 1 } else { 0 },
        if symbols { 1 } else { 0 }
    );
    let mut x = strip_tag_for_prefix(xml, "outlinePr", pfx);
    let sp_open = format!("<{pfx}sheetPr");
    let sp_close = format!("</{pfx}sheetPr>");
    let psp_open = format!("<{pfx}pageSetUpPr");
    if let Some(sp) = find_exact_open_tag(&x, &sp_open) {
        let Some(gt) = x[sp..].find('>') else {
            return x;
        };
        let end = sp + gt + 1;
        if x[sp..end].ends_with("/>") {
            let open = format!("{}>", x[sp..end - 1].trim_end().trim_end_matches('/'));
            x.replace_range(sp..end, &format!("{open}{tag}{sp_close}"));
        } else {
            let sp_end = x[end..].find(&sp_close).map(|e| end + e).unwrap_or(x.len());
            let at = find_exact_open_tag(&x[end..sp_end], &psp_open)
                .map(|i| end + i)
                .unwrap_or(sp_end);
            x.insert_str(at, &tag);
        }
    } else if let Some(ws) = find_exact_open_tag(&x, &format!("<{pfx}worksheet"))
        && let Some(gt) = x[ws..].find('>')
    {
        let at = ws + gt + 1;
        x.insert_str(at, &format!("<{pfx}sheetPr>{tag}</{pfx}sheetPr>"));
    } else if let Some(i) = find_exact_open_tag(&x, &format!("<{pfx}dimension")) {
        let at = x[..i].rfind('>').map(|p| p + 1).unwrap_or(i);
        x.insert_str(at, &format!("<{pfx}sheetPr>{tag}</{pfx}sheetPr>"));
    }
    x
}

/// 保存收尾：把分级设置写回各表
pub fn apply_outline_pr(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.outline_pr_dirty) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<String, (bool, bool, bool)> =
        std::collections::HashMap::new();
    for s in &wb.sheets {
        if !s.outline_pr_dirty {
            continue;
        }
        if let Some(part) = targets.get(&s.name) {
            map.insert(
                part.clone(),
                (
                    s.outline_summary_below,
                    s.outline_summary_right,
                    s.outline_symbols,
                ),
            );
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_metadata(path, &map, |xml, (b, r, sym)| Ok(set_outline_pr(xml, *b, *r, *sym)))
}

/// 保存收尾：把方案列表写回各表（`<scenarios>`）
pub fn apply_scenarios(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    restore_scenarios(path, wb, false)
}

pub(crate) fn restore_scenarios(path: &std::path::Path, wb: &crate::model::Workbook, rebuilt: bool) -> anyhow::Result<()> {
    let needed = |s: &crate::model::Sheet| s.scenarios_dirty
        || rebuilt && (!s.scenarios.is_empty() || s.scenario_settings.has_source());
    if !wb.sheets.iter().any(needed) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map = std::collections::HashMap::new();
    for s in wb.sheets.iter().filter(|s| needed(s)) {
        let part = targets.get(&s.name).context("找不到方案所属的工作表")?;
        map.insert(part.clone(), s);
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_metadata(path, &map, |xml,sheet|
        crate::scenarios::edit_scenarios(xml, &sheet.scenarios, &sheet.scenario_settings))
}

// Called through transform_worksheet(metadata_only): no DOM of the large grid.
// Existing records keep their own flags, unknown attributes and text spelling.
// Only new coordinates get the application's ordinary pair of ignore flags.
pub(crate) fn edit_ignored_errors(xml: &str, cells: &[(u32, u32)]) -> Result<String> {
    use crate::xml_scope::UnqualifiedAttrs;
    if !xml.contains("ignoredErrors") {
        return Ok(set_ignored_errors(xml, cells));
    }
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let native = |n: roxmltree::Node, k: &str| {
        n.is_element()
            && n.tag_name().namespace() == root.tag_name().namespace()
            && n.tag_name().name() == k
    };
    let mut groups = root.children().filter(|n| native(*n, "ignoredErrors"));
    let Some(group) = groups.next() else {
        return Ok(set_ignored_errors(xml, cells));
    };
    anyhow::ensure!(groups.next().is_none(), "原表含多组忽略标记，无法确认归属");
    let live: std::collections::HashSet<_> = cells.iter().copied().collect();
    let mut additions = live.clone();
    let mut edits = Vec::new();
    let mut slot = open_tag_end(xml, group.range().start).context("原表忽略标记未闭合")? + 1;
    let mut retained = false;
    let mut points = Vec::new();
    for record in group.children().filter(|n| native(*n, "ignoredError")) {
        slot = record.range().end;
        let Some(list) = record.unqualified_attr_node("sqref") else {
            retained = true;
            continue;
        };
        let mut keep = Vec::new();
        let mut changed = false;
        for token in list.value().split_whitespace() {
            points.clear();
            let small = crate::merges::ignored_token(token, &mut points);
            let mut complete = true;
            for k in &points {
                additions.remove(k);
                complete &= live.contains(k);
            }
            if complete {
                keep.push(token.to_owned());
            } else if small {
                changed = true;
                keep.extend(
                    points
                        .iter()
                        .filter(|k| live.contains(*k))
                        .map(|&(r, c)| crate::model::cell_name(r, c)),
                );
            } else {
                anyhow::bail!("原表有大范围忽略标记，无法只凭首格推断移除范围，请保留该范围后重试");
            }
        }
        if changed && keep.is_empty() {
            edits.push((record.range(), String::new()));
        } else {
            retained = true;
            if changed {
                edits.push((list.range_value(), crate::xml_text::text(&keep.join(" "))));
            }
        }
    }
    if !additions.is_empty() {
        let mut new: Vec<_> = additions.into_iter().collect();
        new.sort_unstable();
        let refs = new
            .into_iter()
            .map(|(r, c)| crate::model::cell_name(r, c))
            .collect::<Vec<_>>()
            .join(" ");
        let pfx = crate::xml_scope::tag_prefix(&xml[group.range()]);
        let entry =
            format!(r#"<{pfx}ignoredError sqref="{refs}" evalError="1" numberStoredAsText="1"/>"#);
        if xml[group.range()].ends_with("/>") {
            let end = group.range().end;
            edits.push((end - 2..end, format!(">{entry}</{pfx}ignoredErrors>")));
        } else {
            edits.push((slot..slot, entry));
        }
    } else if !retained
        && !group
            .children()
            .any(|n| n.is_element() && !native(n, "ignoredError"))
    {
        edits.clear();
        edits.push((group.range(), String::new()));
    }
    crate::xml_scope::edited_fragment(xml, 0..xml.len(), edits)
}

/// 保存收尾：把忽略错误列表写回各表
pub fn apply_ignored_errors(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.ignored_errors_dirty) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<String, Vec<(u32, u32)>> = std::collections::HashMap::new();
    for s in &wb.sheets {
        if !s.ignored_errors_dirty {
            continue;
        }
        if let Some(part) = targets.get(&s.name) {
            let mut v: Vec<(u32, u32)> = s.ignored_errors.iter().copied().collect();
            v.sort();
            map.insert(part.clone(), v);
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_metadata(path, &map, |xml, cells| edit_ignored_errors(xml, cells))
}

/// 保存收尾：把列宽/行高/隐藏状态补进 sheet XML
pub fn apply_layout(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    apply_layout_except(path, wb, &std::collections::HashSet::new())
}

/// 保存收尾：把列宽/行高/隐藏状态补进 sheet XML，跳过已在流式重建中写入布局的工作表
pub(crate) fn apply_layout_except(
    path: &std::path::Path,
    wb: &crate::model::Workbook,
    handled: &std::collections::HashSet<u64>,
) -> anyhow::Result<()> {
    apply_layout_except_cols_only_for(path, wb, handled, &std::collections::HashSet::new(), false)
}

/// 同 `apply_layout_except`，对 `cols_only` 集合中的工作表只补列宽/隐藏列，
/// 跳过 `<row>` 壳写入（适用于流式 Fresh 写盘前，`RowMetaCursor` 会在写盘时写出全部行属性）。
/// 当 `fresh_base == true` 时目标 XML 为全新骨架，不以 `source_cells.layout` 做差量跳过。
pub(crate) fn apply_layout_except_cols_only_for(
    path: &std::path::Path,
    wb: &crate::model::Workbook,
    handled: &std::collections::HashSet<u64>,
    cols_only: &std::collections::HashSet<u64>,
    fresh_base: bool,
) -> anyhow::Result<()> {
    if !wb
        .sheets
        .iter()
        .any(|s| s.layout_dirty && !handled.contains(&s.identity))
    {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut changes = std::collections::HashMap::new();
    for sheet in wb
        .sheets
        .iter()
        .filter(|s| s.layout_dirty && !handled.contains(&s.identity))
    {
        let base = (!fresh_base && sheet.source_part.is_some())
            .then(|| sheet.source_cells.as_ref().map(|s| &s.layout))
            .flatten();
        let mut ch = layout_xml::Changes::from_sheet(sheet, base);
        if cols_only.contains(&sheet.identity) {
            ch.rows.clear();
        }
        if ch.rows.is_empty() && ch.cols.is_empty() && ch.default_height.is_none() {
            continue;
        }
        let part = targets.get(&sheet.name).with_context(|| format!("缺少工作表 {}", sheet.name))?;
        changes.insert(part.clone(), ch);
    }
    if changes.is_empty() {
        return Ok(());
    }
    rewrite_zip_borrowed(path, |name| changes.contains_key(name), |name, buf| {
        layout_xml::apply_bytes(buf, &changes[name]).with_context(|| format!("{name}: 写入工作表布局失败"))
    })
}

/// 写工作表标签颜色；None 表示删除颜色，支持 `<x:worksheet>` 前缀
pub fn set_tab_color(xml: &str, rgb: Option<[u8; 3]>) -> String {
    let pfx = worksheet_root_prefix(xml);
    let mut x = strip_tag_for_prefix(xml, "tabColor", pfx);
    let Some(c) = rgb else { return x };
    let tag = format!(
        "<{pfx}tabColor rgb=\"FF{:02X}{:02X}{:02X}\"/>",
        c[0], c[1], c[2]
    );
    let sp_open = format!("<{pfx}sheetPr");
    let sp_close = format!("</{pfx}sheetPr>");
    if let Some(i) = find_exact_open_tag(&x, &sp_open) {
        let Some(gt) = x[i..].find('>') else {
            return x;
        };
        let end = i + gt;
        if x[i..end].trim_end().ends_with('/') {
            let open = format!("{}>", x[i..end].trim_end().trim_end_matches('/'));
            x.replace_range(i..=end, &format!("{open}{tag}{sp_close}"));
        } else {
            x.insert_str(end + 1, &tag);
        }
        x
    } else if let Some(ws) = find_exact_open_tag(&x, &format!("<{pfx}worksheet")) {
        // schema 要求 sheetPr 是 worksheet 的第一个子元素
        let Some(gt) = x[ws..].find('>') else {
            return x;
        };
        let at = ws + gt + 1;
        x.insert_str(at, &format!("<{pfx}sheetPr>{tag}</{pfx}sheetPr>"));
        x
    } else {
        x
    }
}

/// 保存收尾：只给改过颜色的表写 <sheetPr><tabColor>
pub fn apply_tab_colors(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.tab_color_dirty) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<String, Option<[u8; 3]>> = std::collections::HashMap::new();
    for s in &wb.sheets {
        if s.tab_color_dirty {
            if let Some(part) = targets.get(&s.name) {
                map.insert(part.clone(), s.tab_color);
            }
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_metadata(path, &map, |xml, c| Ok(set_tab_color(xml, *c)))
}

/// 和 rewrite_zip 一样，但可以丢弃指定的部件（删除表格/图片等用）
pub fn rewrite_zip_skip<F>(
    path: &Path,
    skip: &std::collections::HashSet<String>,
    f: F,
) -> Result<()>
where
    F: FnMut(&str, Vec<u8>) -> Vec<u8>,
{
    rewrite_zip_skip_where(path, skip, |_| true, f)
}

pub(crate) fn rewrite_zip_skip_where(
    path: &Path,
    skip: &std::collections::HashSet<String>,
    pred: impl Fn(&str) -> bool,
    mut f: impl FnMut(&str, Vec<u8>) -> Vec<u8>,
) -> Result<()> {
    if stage_active_for(path) {
        let names = stage_entries(path);
        for name in names {
            if skip.contains(&name) {
                stage_del(&name);
                continue;
            }
            if !pred(&name) {
                continue;
            }
            let original = match staged_shared_at(path, &name) {
                Some(Some(body)) => body,
                Some(None) => continue,
                None => {
                    let buf = stage_read_disk_part(path, &name)
                        .with_context(|| format!("无法读取待更新的 ZIP 部件 {name}"))?;
                    std::rc::Rc::new(buf)
                }
            };
            let updated = f(&name, original.as_ref().clone());
            if updated != original.as_slice() {
                stage_put(&name, updated);
            }
        }
        return Ok(());
    }
    let file = std::fs::File::open(path).with_context(|| format!("打开 {}", path.display()))?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (out, tmp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    let mut any_changed = false;
    {
        let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, out));
        for i in 0..zip.len() {
            let name = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
            if skip.contains(&name) {
                any_changed = true;
                continue;
            }
            if !pred(&name) {
                zw.raw_copy_file(zip.by_index_raw(i)?)?;
                continue;
            }
            let buf = {
                let mut e = zip.by_index(i)?;
                crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_SHEET_PART_BYTES)?
            };
            let updated = f(&name, buf.clone());
            if updated == buf {
                zw.raw_copy_file(zip.by_index_raw(i)?)?;
                continue;
            }
            any_changed = true;
            let opts = zip_options_for_part(&name, Some(4));
            zw.start_file(name, opts)?;
            zw.write_all(&updated)?;
        }
        zw.finish()?.flush()?;
    }
    drop(zip);
    if any_changed {
        #[cfg(unix)]
        if path.exists() {
            std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions())?;
        }
        persist_staged(tmp, path)?;
    }
    Ok(())
}

/// 写/删工作表保护标签及允许编辑区域（schema 位置：紧跟 </sheetData> 之后）
pub fn set_sheet_protection(
    xml: &str,
    prot: Option<&crate::protection::SheetProtection>,
) -> String {
    set_sheet_protection_and_ranges(xml, prot, None)
}

/// 同时写回 `<sheetProtection>` 与 `<protectedRanges>`（`ranges = Some(...)` 时重写 `<protectedRanges>`）
pub fn set_sheet_protection_and_ranges(
    xml: &str,
    prot: Option<&crate::protection::SheetProtection>,
    ranges: Option<&[crate::protection::ProtectedRange]>,
) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else { return xml.to_owned() };
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let elements = || root.children().filter(|n| n.is_element() && n.tag_name().namespace() == ns);
    let decorate = |name: &str, mut tag: String| {
        if !tag.is_empty() && let Some(ns) = ns && root.default_namespace() != Some(ns) {
            tag.insert_str(1 + name.len(), &format!(r#" xmlns="{}""#, crate::model::xml_escape(ns)));
        }
        tag
    };
    let prot_tag = decorate("sheetProtection", prot.map(|p|p.to_xml()).unwrap_or_default());
    let ranges_tag = ranges.map(|rs|decorate("protectedRanges", crate::protection::protected_ranges_to_xml(rs)));
    // sheetCalcPr, when present, precedes sheetProtection and protectedRanges.
    let after_data = elements().filter(|n| matches!(n.tag_name().name(), "sheetData" | "sheetCalcPr"))
        .map(|n|n.range().end).max();
    let Some(at) = after_data else { return xml.to_owned() };
    let mut edits=Vec::new();
    for n in elements() {
        match n.tag_name().name() {
            "sheetProtection" => edits.push((n.range(), String::new())),
            "protectedRanges" if ranges_tag.is_some() => edits.push((n.range(), String::new())),
            _ => {}
        }
    }
    edits.sort_by_key(|(r,_)| std::cmp::Reverse(r.start));
    let mut out=xml.to_owned();
    let at=at-edits.iter().filter(|(r,_)|r.end<=at).map(|(r,_)|r.len()).sum::<usize>();
    for (range,replacement) in edits { out.replace_range(range,&replacement); }
    out.insert_str(at, &(prot_tag + ranges_tag.as_deref().unwrap_or("")));
    out
}

/// 保存收尾：只给改过保护状态或允许编辑区域的表写 `<sheetProtection>` / `<protectedRanges>`
pub fn apply_protection(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.protect_dirty || s.protected_ranges_dirty) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<
        String,
        (
            Option<crate::protection::SheetProtection>,
            Option<Vec<crate::protection::ProtectedRange>>,
        ),
    > = std::collections::HashMap::new();
    for s in &wb.sheets {
        if s.protect_dirty || s.protected_ranges_dirty {
            if let Some(part) = targets.get(&s.name) {
                let ranges = (s.protected_ranges_dirty || !s.protected_ranges.is_empty())
                    .then(|| s.protected_ranges.clone());
                map.insert(part.clone(), (s.protection.clone(), ranges));
            }
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_metadata(path, &map, |xml, (p, rs)| {
        Ok(set_sheet_protection_and_ranges(xml, p.as_ref(), rs.as_deref()))
    })
}

fn set_sheet_view_xml_dom(xml: &str, extra: &str) -> Option<String> {
    let (header, tail, root_qname) = split_worksheet_header(xml)?;
    let closed_buf;
    let doc_src = if tail.is_empty() {
        header
    } else {
        closed_buf = format!("{header}</{root_qname}>");
        &closed_buf
    };
    let doc = roxmltree::Document::parse(doc_src).ok()?;
    let root = doc.root_element();
    let root_ns = root.tag_name().namespace();
    let root_pfx = prefix_of_qname(&root_qname);
    let is_ws = |n: roxmltree::Node<'_, '_>, local: &str| {
        n.is_element() && n.tag_name().name() == local && n.tag_name().namespace() == root_ns
    };
    let first_svs = root.children().find(|n| is_ws(*n, "sheetViews"));
    let first_sv = root
        .children()
        .filter(|n| is_ws(*n, "sheetViews"))
        .flat_map(|svs| svs.children())
        .find(|n| is_ws(*n, "sheetView"));

    let mut out = String::with_capacity(xml.len() + extra.len() + 64);
    out.push_str(header);

    if let Some(sv) = first_sv {
        let sv_start = sv.range().start;
        let gt = open_tag_end(header, sv_start)?;
        let qname_end = 1 + qname_at(header, sv_start).len();
        let mut clean = header[sv_start..=gt].to_owned();
        let mut removals: Vec<(usize, usize)> = Vec::new();
        for attr_name in ["zoomScale", "showGridLines", "showRowColHeaders"] {
            if let Some(attr) = sv.unqualified_attr_node(attr_name) {
                let r = attr.range();
                if r.start >= sv_start && r.end <= gt {
                    let mut rel_start = r.start - sv_start;
                    let rel_end = r.end - sv_start;
                    let bytes = clean.as_bytes();
                    while rel_start > qname_end && bytes[rel_start - 1].is_ascii_whitespace() {
                        rel_start -= 1;
                    }
                    removals.push((rel_start, rel_end));
                }
            }
        }
        removals.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
        for (s, e) in removals {
            clean.replace_range(s..e, "");
        }
        if !extra.is_empty() {
            if let Some(slash) = clean.rfind("/>") {
                clean.insert_str(slash, extra);
            } else if let Some(end_gt) = clean.rfind('>') {
                clean.insert_str(end_gt, extra);
            }
        }
        out.replace_range(sv_start..=gt, &clean);
    } else if extra.is_empty() {
        return Some(xml.to_owned());
    } else if let Some(svs) = first_svs {
        let svs_range = svs.range();
        let gt = open_tag_end(header, svs_range.start)?;
        let svs_qname = qname_at(header, svs_range.start);
        let svs_pfx = prefix_of_qname(svs_qname);
        let view_tag = format!("<{svs_pfx}sheetView{extra} workbookViewId=\"0\"/>");
        let self_closing =
            gt + 1 == svs_range.end && header[svs_range.start..gt].trim_end().ends_with('/');
        if self_closing {
            let open = header[svs_range.start..gt]
                .trim_end()
                .trim_end_matches('/')
                .trim_end();
            out.replace_range(svs_range, &format!("{open}>{view_tag}</{svs_qname}>"));
        } else {
            out.insert_str(gt + 1, &view_tag);
        }
    } else {
        let anchor = root
            .children()
            .find(|n| {
                n.is_element()
                    && n.tag_name().namespace() == root_ns
                    && !matches!(n.tag_name().name(), "sheetPr" | "dimension")
            })
            .map(|n| n.range().start)
            .or_else(|| (!tail.is_empty()).then_some(header.len()));
        if let Some(at) = anchor {
            let block = format!(
                "<{root_pfx}sheetViews><{root_pfx}sheetView{extra} workbookViewId=\"0\"/></{root_pfx}sheetViews>"
            );
            out.insert_str(at, &block);
        }
    }

    out.push_str(tail);
    Some(out)
}

/// 写回 `<sheetView zoomScale showGridLines showRowColHeaders>` 属性（保留已有 `<pane>` 等子元素，支持 `<x:worksheet>` 前缀）
pub fn set_sheet_view_xml(
    xml: &str,
    zoom_scale: u16,
    show_gridlines: bool,
    show_headings: bool,
) -> String {
    let z = zoom_scale.clamp(10, 400);
    let mut extra = String::new();
    if z != 100 {
        extra.push_str(&format!(" zoomScale=\"{z}\""));
    }
    if !show_gridlines {
        extra.push_str(" showGridLines=\"0\"");
    }
    if !show_headings {
        extra.push_str(" showRowColHeaders=\"0\"");
    }
    if let Some(updated) = set_sheet_view_xml_dom(xml, &extra) {
        return updated;
    }
    let pfx = worksheet_root_prefix(xml);
    let sv_open = format!("<{pfx}sheetView");
    let found = find_exact_open_tag(xml, &sv_open);
    let Some(i) = found else {
        if extra.is_empty() {
            return xml.to_string();
        }
        let anchor = find_exact_open_tag(xml, &format!("<{pfx}sheetFormatPr"))
            .or_else(|| find_exact_open_tag(xml, &format!("<{pfx}cols")))
            .or_else(|| find_exact_open_tag(xml, &format!("<{pfx}sheetData")));
        let Some(at) = anchor else {
            return xml.to_string();
        };
        let block = format!(
            "<{pfx}sheetViews><{pfx}sheetView{extra} workbookViewId=\"0\"/></{pfx}sheetViews>"
        );
        let mut out = String::with_capacity(xml.len() + block.len());
        out.push_str(&xml[..at]);
        out.push_str(&block);
        out.push_str(&xml[at..]);
        return out;
    };
    let Some(gt) = open_tag_end(xml, i) else {
        return xml.to_string();
    };
    let tag = &xml[i..=gt];
    let strip_attr = |src: &str, attr: &str| -> String {
        let mut cur = src;
        let mut out = String::with_capacity(src.len());
        for quote in ['"', '\''] {
            let pat = format!("{attr}={quote}");
            let mut next = String::with_capacity(cur.len());
            let mut rest = cur;
            while let Some(p) = rest.find(&pat) {
                if p == 0 || !rest.as_bytes()[p - 1].is_ascii_whitespace() {
                    next.push_str(&rest[..p + pat.len()]);
                    rest = &rest[p + pat.len()..];
                    continue;
                }
                let mut ws_start = p;
                while ws_start > 0 && rest.as_bytes()[ws_start - 1].is_ascii_whitespace() {
                    ws_start -= 1;
                }
                next.push_str(&rest[..ws_start]);
                let after = &rest[p + pat.len()..];
                if let Some(q) = after.find(quote) {
                    rest = &after[q + 1..];
                } else {
                    rest = "";
                    break;
                }
            }
            next.push_str(rest);
            out = next;
            cur = &out;
        }
        out
    };
    let mut clean = strip_attr(tag, "zoomScale");
    clean = strip_attr(&clean, "showGridLines");
    clean = strip_attr(&clean, "showRowColHeaders");
    if !extra.is_empty() {
        if let Some(slash) = clean.rfind("/>") {
            clean.insert_str(slash, &extra);
        } else if let Some(end_gt) = clean.rfind('>') {
            clean.insert_str(end_gt, &extra);
        }
    }
    let mut out = String::with_capacity(xml.len() + extra.len());
    out.push_str(&xml[..i]);
    out.push_str(&clean);
    out.push_str(&xml[gt + 1..]);
    out
}

/// 保存收尾：只给改过视图状态的表写回 `<sheetView>`
pub fn apply_sheet_views(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.view_dirty) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<String, (u16, bool, bool)> = std::collections::HashMap::new();
    for s in &wb.sheets {
        if s.view_dirty {
            if let Some(part) = targets.get(&s.name) {
                map.insert(part.clone(), (s.zoom_scale, s.show_gridlines, s.show_headings));
            }
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_metadata(path, &map, |xml, &(z, g, h)| {
        Ok(set_sheet_view_xml(xml, z, g, h))
    })
}

/// 写/删工作簿保护标签 `<workbookProtection .../>`（OOXML 顺序：`<workbookPr>` 后、`<bookViews>`/`<sheets>` 前）
pub fn set_workbook_protection(
    xml: &str,
    prot: Option<&crate::protection::WorkbookProtection>,
) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else { return xml.to_owned() };
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let elements = || root.children().filter(|n| n.is_element() && n.tag_name().namespace() == ns);
    let existing = elements().find(|n| n.tag_name().name()=="workbookProtection");
    let mut tag = prot
        .filter(|p| p.is_active())
        .map(|p| p.to_xml())
        .unwrap_or_default();
    if let Some(ns) = ns && root.default_namespace() != Some(ns) && !tag.is_empty() {
        tag.insert_str("<workbookProtection".len(), &format!(r#" xmlns="{}""#,crate::model::xml_escape(ns)));
    }
    let mut out = xml.to_owned();
    if let Some(node) = existing {
        out.replace_range(node.range(), &tag);
    } else if !tag.is_empty() {
        let at = elements().find(|n| !matches!(n.tag_name().name(), "fileVersion"|"fileSharing"|"workbookPr"))
            .map(|n| n.range().start).or_else(|| xml.rfind("</")).unwrap_or(root.range().end);
        out.insert_str(at, &tag);
    }
    out
}

/// 写/删工作簿修改密码与只读建议标签 `<fileSharing .../>`（OOXML 顺序：`<fileVersion>` 后、`<workbookPr>` 前）
pub fn set_file_sharing(
    xml: &str,
    sharing: Option<&crate::file_sharing::FileSharing>,
) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else { return xml.to_owned() };
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let elements = || root.children().filter(|n| n.is_element() && n.tag_name().namespace() == ns);
    let existing = elements().find(|n| n.tag_name().name() == "fileSharing");
    let mut tag = sharing.map(|s| s.to_xml()).unwrap_or_default();
    if let Some(ns) = ns
        && root.default_namespace() != Some(ns)
        && !tag.is_empty()
    {
        tag.insert_str(
            "<fileSharing".len(),
            &format!(r#" xmlns="{}""#, crate::model::xml_escape(ns)),
        );
    }
    let mut out = xml.to_owned();
    if let Some(node) = existing {
        out.replace_range(node.range(), &tag);
    } else if !tag.is_empty() {
        let at = elements()
            .find(|n| n.tag_name().name() != "fileVersion")
            .map(|n| n.range().start)
            .or_else(|| xml.rfind("</"))
            .unwrap_or(root.range().end);
        out.insert_str(at, &tag);
    }
    out
}

/// 保存收尾：把工作簿结构/窗口保护及修改密码（`fileSharing`）写回 `xl/workbook.xml`
pub fn apply_workbook_protection(
    path: &std::path::Path,
    wb: &crate::model::Workbook,
) -> anyhow::Result<()> {
    if !wb.protection_dirty && !wb.file_sharing_dirty {
        return Ok(());
    }
    let part = "xl/workbook.xml";
    let bytes = stage_read_part(path, part).context("缺少工作簿部件")?;
    let xml = crate::xlsx::patch_xml_text(&bytes, part)?;
    let next = if wb.protection_dirty {
        set_workbook_protection(&xml, wb.protection.as_ref())
    } else {
        xml.to_string()
    };
    let next = if wb.file_sharing_dirty || wb.protection_dirty {
        set_file_sharing(&next, wb.file_sharing.as_ref())
    } else {
        next
    };
    if next != xml {
        crate::patch::append_entry(path, part, next.as_bytes())?;
    }
    Ok(())
}

/// Scope the small break group with its worksheet opener so inherited and shadowed
/// namespace bindings survive. Never parse the cell grid as a DOM.
fn visit_break_groups(
    xml: &str,
    mut inspect: impl FnMut(usize, &str, roxmltree::Node<'_, '_>) -> Result<()>,
) -> Result<()> {
    if !xml.contains("rowBreaks") && !xml.contains("colBreaks") {
        return Ok(());
    }
    let grid = if xml.len() >= 64 * 1024 {
        worksheet_grid(xml)?.map_or(0..0, |(body, _)| body)
    } else {
        0..0
    };
    let compact;
    let view = if grid.is_empty() {
        xml
    } else {
        compact = [&xml[..grid.start], &xml[grid.end..]].concat();
        &compact
    };
    let input = view.trim_start_matches('\u{feff}');
    let mut reader = Reader::from_str(input);
    let mut root = "";
    let mut seen = [false; 2];
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(e) if root.is_empty() => {
                anyhow::ensure!(e.local_name().as_ref() == "worksheet", "缺少分页所属工作表");
                root = &input[start..reader.buffer_position() as usize];
            }
            Event::Start(e) | Event::Empty(e) if !root.is_empty() => {
                let group = match e.local_name().as_ref() {
                    "rowBreaks" => Some(0),
                    "colBreaks" => Some(1),
                    _ => None,
                };
                if !empty {
                    reader.read_to_end(e.name())?;
                }
                if let Some(i) = group {
                    let raw = &input[start..reader.buffer_position() as usize];
                    let wrapped = format!("{root}{raw}</{}>", crate::xml_scope::tag_qname(root));
                    let doc = roxmltree::Document::parse(&wrapped)?;
                    let wrapper = doc.root_element();
                    let node = wrapper.first_element_child().context("缺少分页列表")?;
                    if node.tag_name().namespace() == wrapper.tag_name().namespace() {
                        anyhow::ensure!(!seen[i], "同一方向存在多个分页列表，不能覆盖");
                        seen[i] = true;
                        inspect(i, &wrapped, node)?;
                    }
                }
            }
            Event::End(_) | Event::Eof => break,
            _ => {}
        }
    }
    Ok(())
}

fn break_records<'a, 'i: 'a>(
    group: roxmltree::Node<'a, 'i>,
) -> impl Iterator<Item = roxmltree::Node<'a, 'i>> {
    group.children().filter(move |n| {
        n.is_element()
            && n.tag_name().name() == "brk"
            && n.tag_name().namespace() == group.tag_name().namespace()
    })
}

fn manual_breaks(group: roxmltree::Node<'_, '_>) -> Vec<u32> {
    let mut ids: Vec<_> = break_records(group)
        .filter(|n| matches!(n.unqualified_attr("man").map(str::trim), Some("1" | "true")))
        .filter_map(|n| n.unqualified_attr("id")?.trim().parse().ok())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub(crate) fn read_manual_breaks(xml: &str) -> [Vec<u32>; 2] {
    let mut lists: [Vec<u32>; 2] = Default::default();
    let _ = visit_break_groups(xml, |i, _, group| {
        lists[i] = manual_breaks(group);
        Ok(())
    });
    lists
}

fn page_break_xml(xml: &str, p: &crate::page::PageSetup, pfx: &str) -> Result<String> {
    let mut lists: [Option<String>; 2] = Default::default();
    let desired = [&p.row_breaks, &p.col_breaks];
    let record = |i, prefix: &str, id| {
        let max = if i == 0 { 16_383 } else { 1_048_575 };
        format!(r#"<{prefix}brk id="{id}" max="{max}" man="1"/>"#)
    };
    visit_break_groups(xml, |i, input, group| {
        let range = group.range();
        let raw = &input[range.clone()];
        let mut extra: std::collections::BTreeSet<_> = desired[i].iter().copied().collect();
        if extra.iter().copied().eq(manual_breaks(group)) {
            lists[i] = Some(raw.to_owned());
            return Ok(());
        }
        let mut edits = Vec::new();
        let mut total = 0;
        let mut manual = 0;
        for n in break_records(group) {
            let id = n
                .unqualified_attr("id")
                .context("缺少分页位置")?
                .trim()
                .parse::<u32>()?;
            let was_manual = matches!(n.unqualified_attr("man").map(str::trim), Some("1" | "true"));
            if extra.remove(&id) {
                if !was_manual {
                    crate::xml_scope::set_number(input, n, "man", 1, &mut edits)?;
                }
                manual += 1;
            } else if was_manual {
                edits.push((n.range(), String::new()));
                continue;
            }
            total += 1;
        }
        let n_new = i64::try_from(extra.len())?;
        crate::xml_scope::set_number(input, group, "count", total + n_new, &mut edits)?;
        crate::xml_scope::set_number(input, group, "manualBreakCount", manual + n_new, &mut edits)?;
        let mut inner = crate::xml_scope::edited_fragment(input, range, edits)?;
        if !extra.is_empty() {
            let prefix = crate::xml_scope::tag_prefix(raw);
            let additions: String = extra.into_iter().map(|id| record(i, prefix, id)).collect();
            inner = append_to_range(&inner, 0..inner.len(), &additions)?;
        }
        lists[i] = Some(inner);
        Ok(())
    })?;
    let mut out = String::new();
    for (i, name) in ["rowBreaks", "colBreaks"].into_iter().enumerate() {
        if let Some(raw) = &lists[i] {
            out.push_str(raw);
        } else if !desired[i].is_empty() {
            let count = desired[i].len();
            out.push_str(&format!(
                r#"<{pfx}{name} count="{count}" manualBreakCount="{count}">"#
            ));
            for &id in desired[i] {
                out.push_str(&record(i, pfx, id));
            }
            out.push_str(&format!("</{pfx}{name}>"));
        }
    }
    Ok(out)
}

pub fn set_page_setup(xml: &str, p: &crate::page::PageSetup) -> String {
    try_set_page_setup(xml, p).unwrap_or_else(|_| xml.to_owned())
}

/// Production callers must report an ambiguous break list instead of replacing it.
pub(crate) fn try_set_page_setup(xml: &str, p: &crate::page::PageSetup) -> Result<String> {
    let pfx = worksheet_root_prefix(xml);
    let mut x = xml.to_string();
    for tag in ["printOptions", "pageMargins", "pageSetup", "headerFooter", "rowBreaks", "colBreaks"] {
        x = strip_tag_for_prefix(&x, tag, pfx);
    }
    let page_setup_el = page_setup_attrs_xml(p);
    let hf_el = header_footer_xml(p);
    let raw_block = format!(
        "<printOptions gridLines=\"{}\" headings=\"{}\" horizontalCentered=\"{}\" verticalCentered=\"{}\"/>\
<pageMargins left=\"{}\" right=\"{}\" top=\"{}\" bottom=\"{}\" header=\"{}\" footer=\"{}\"/>\
{page_setup_el}{hf_el}",
        if p.gridlines { 1 } else { 0 },
        if p.headings { 1 } else { 0 },
        if p.center_h { 1 } else { 0 },
        if p.center_v { 1 } else { 0 },
        p.margins[0], p.margins[1], p.margins[2], p.margins[3], p.margins[4], p.margins[5],
    );
    let mut block = apply_xml_prefix(&raw_block, pfx);
    block.push_str(&page_break_xml(xml, p, pfx)?);
    // fitToPage 由 sheetPr/pageSetUpPr 控制；不关掉的话 Excel 会忽略 scale
    let fit_flag = if p.fit_to_page { "1" } else { "0" };
    let sp_open = format!("<{pfx}sheetPr");
    let sp_close = format!("</{pfx}sheetPr>");
    let psp_open = format!("<{pfx}pageSetUpPr");
    if let Some(sp) = find_exact_open_tag(&x, &sp_open) {
        let end = x[sp..].find('>').map(|e| sp + e + 1).unwrap_or(sp);
        if x[sp..end].ends_with("/>") {
            let inner = format!("<{pfx}pageSetUpPr fitToPage=\"{fit_flag}\"/>");
            let open = format!("{}>", x[sp..end - 1].trim_end().trim_end_matches('/'));
            x.replace_range(sp..end, &format!("{open}{inner}{sp_close}"));
        } else {
            let sp_end = x[end..].find(&sp_close).map(|e| end + e).unwrap_or(x.len());
            if let Some(psp_rel) = find_exact_open_tag(&x[end..sp_end], &psp_open) {
                let at = end + psp_rel;
                let pe = x[at..].find('>').map(|e| at + e).unwrap_or(at);
                let tag = &x[at..=pe];
                let mut newtag = tag.to_string();
                if let Some(re_start) = tag.find("fitToPage=\"") {
                    let v0 = re_start + "fitToPage=\"".len();
                    let v1 = tag[v0..].find('"').map(|q| v0 + q).unwrap_or(v0);
                    newtag.replace_range(v0..v1, fit_flag);
                } else if let Some(re_start) = tag.find("fitToPage='") {
                    let v0 = re_start + "fitToPage='".len();
                    let v1 = tag[v0..].find('\'').map(|q| v0 + q).unwrap_or(v0);
                    newtag.replace_range(v0..v1, fit_flag);
                } else {
                    newtag = newtag.replacen(
                        &psp_open,
                        &format!("{psp_open} fitToPage=\"{fit_flag}\""),
                        1,
                    );
                }
                x.replace_range(at..=pe, &newtag);
            } else {
                fn after_child(xml: &str, start: usize, limit: usize, pfx: &str, tag: &str) -> Option<usize> {
                    let open = format!("<{pfx}{tag}");
                    let rel = find_exact_open_tag(xml.get(start..limit)?, &open)?;
                    let at = start + rel;
                    let tail = &xml[at..limit];
                    let gt = tail.find('>')?;
                    if tail[..gt].ends_with('/') {
                        Some(at + gt + 1)
                    } else {
                        let close = format!("</{pfx}{tag}>");
                        tail.find(&close)
                            .map(|e| at + e + close.len())
                            .or(Some(at + gt + 1))
                    }
                }
                let at = after_child(&x, end, sp_end, pfx, "outlinePr")
                    .or_else(|| after_child(&x, end, sp_end, pfx, "tabColor"))
                    .unwrap_or(end);
                x.insert_str(at, &format!("<{pfx}pageSetUpPr fitToPage=\"{fit_flag}\"/>"));
            }
        }
    } else if let Some(ws) = find_exact_open_tag(&x, &format!("<{pfx}worksheet"))
        && let Some(gt) = x[ws..].find('>')
    {
        let at = ws + gt + 1;
        x.insert_str(
            at,
            &format!("<{pfx}sheetPr><{pfx}pageSetUpPr fitToPage=\"{fit_flag}\"/></{pfx}sheetPr>"),
        );
    }
    const AFTER_PAGE_SETUP: &[&str] = &[
        "customProperties",
        "cellWatches",
        "ignoredErrors",
        "smartTags",
        "drawing",
        "legacyDrawing",
        "drawingHF",
        "picture",
        "oleObjects",
        "controls",
        "webPublishItems",
        "tableParts",
        "extLst",
    ];
    let at = find_worksheet_insert_pos(&x, pfx, AFTER_PAGE_SETUP);
    x.insert_str(at, &block);
    Ok(x)
}

/// 保存收尾：只给改过页面设置的表写回（含工作簿级 Print_Area / Print_Titles 定义名称）
pub fn apply_page_setup(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.page_dirty) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<String, crate::page::PageSetup> =
        std::collections::HashMap::new();
    for s in &wb.sheets {
        if s.page_dirty {
            if let Some(part) = targets.get(&s.name) {
                map.insert(part.clone(), s.page.clone());
            }
        }
    }
    if !map.is_empty() {
        rewrite_sheet_metadata(path, &map, |xml, p| try_set_page_setup(xml, p))?;
    }
    if let Some(wb_bytes) = stage_read_part(path, "xl/workbook.xml") {
        let wb_xml = crate::xlsx::patch_xml_text(&wb_bytes, "xl/workbook.xml")?;
        let mut next = wb_xml.to_string();
        for (idx, sheet) in wb.sheets.iter().enumerate() {
            if sheet.page_dirty {
                next = set_print_names(&next, idx as u32, &sheet.name, &sheet.page);
            }
        }
        if next != wb_xml {
            append_entry(path, "xl/workbook.xml", next.as_bytes())?;
        }
    }
    Ok(())
}

/// 保存收尾：把改过的富文本单元格写成 inlineStr
pub fn apply_rich(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.rich_dirty && !s.rich.is_empty()) {
        return Ok(());
    }
    let targets = sheet_targets(path)?;
    let mut map: std::collections::HashMap<
        String,
        crate::model::CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>,
    > = std::collections::HashMap::new();
    for s in &wb.sheets {
        if s.rich_dirty && !s.rich.is_empty() {
            if let Some(part) = targets.get(&s.name) {
                map.insert(part.clone(), s.rich.clone());
            }
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    rewrite_sheet_xml(path, &map, |xml, cells| crate::richtext::patch_sheet_rich(xml, cells))
}

/// 读 workbook.xml 里每张表的可见性：true = hidden / veryHidden
pub fn read_sheet_states(path: &std::path::Path) -> std::collections::HashMap<String, bool> {
    workbook_xml(path).map(|xml| sheet_states_xml(&xml)).unwrap_or_default()
}

pub(crate) fn sheet_states_xml(xml: &str) -> std::collections::HashMap<String, bool> {
    sheet_visibility_xml(xml)
        .into_iter()
        .map(|(k, v)| (k, v != crate::model::SheetVisibility::Visible))
        .collect()
}

pub(crate) fn workbook_active_tab_xml(xml: &str) -> Option<usize> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let views = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "bookViews" && n.tag_name().namespace() == ns)?;
    let view = views
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "workbookView" && n.tag_name().namespace() == ns)?;
    view.unqualified_attr("activeTab")?.trim().parse::<usize>().ok()
}

/// 更新 `xl/workbook.xml` 主 `<workbookView>` 的 `activeTab` 属性（保留其余属性和元素）。
pub fn set_workbook_active_tab_xml(xml: &str, active_tab: usize) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let pfx = prefix_of_qname(qname_at(xml, root.range().start));
    let mut out = xml.to_string();
    if let Some(views) = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "bookViews" && n.tag_name().namespace() == ns)
    {
        if let Some(view) = views
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "workbookView" && n.tag_name().namespace() == ns)
        {
            if let Some(attr) = view.unqualified_attr_node("activeTab") {
                if active_tab == 0 {
                    let mut r = attr.range();
                    while r.start > view.range().start
                        && xml.as_bytes()[r.start - 1].is_ascii_whitespace()
                    {
                        r.start -= 1;
                    }
                    out.replace_range(r, "");
                } else {
                    let val = active_tab.to_string();
                    if attr.value() != val {
                        out.replace_range(attr.range_value(), &val);
                    }
                }
            } else if active_tab > 0 {
                let Some(gt) = open_tag_end(xml, view.range().start) else {
                    return xml.to_string();
                };
                let insert_at = if xml.as_bytes().get(gt.saturating_sub(1)) == Some(&b'/') {
                    gt - 1
                } else {
                    gt
                };
                out.insert_str(insert_at, &format!(" activeTab=\"{active_tab}\""));
            }
            return out;
        }
        if active_tab > 0 {
            let Some(gt) = open_tag_end(xml, views.range().start) else {
                return xml.to_string();
            };
            let self_closing = gt + 1 == views.range().end
                && xml[views.range().start..gt].trim_end().ends_with('/');
            if self_closing {
                out.replace_range(
                    views.range(),
                    &format!(
                        "<{pfx}bookViews><{pfx}workbookView activeTab=\"{active_tab}\"/></{pfx}bookViews>"
                    ),
                );
            } else {
                out.insert_str(
                    gt + 1,
                    &format!("<{pfx}workbookView activeTab=\"{active_tab}\"/>"),
                );
            }
        }
        return out;
    }
    if active_tab > 0
        && let Some(sheets) = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "sheets" && n.tag_name().namespace() == ns)
    {
        out.insert_str(
            sheets.range().start,
            &format!("<{pfx}bookViews><{pfx}workbookView activeTab=\"{active_tab}\"/></{pfx}bookViews>"),
        );
    }
    out
}

/// 更新工作表主 `<sheetView>` 的 `tabSelected` 属性（避免切换活动表后 Excel 误进多表组合态）。
pub fn set_sheet_tab_selected_xml(xml: &str, selected: bool) -> String {
    let Some((header, tail, root_qname)) = split_worksheet_header(xml) else {
        return xml.to_string();
    };
    let head_doc = if tail.is_empty() {
        std::borrow::Cow::Borrowed(header)
    } else {
        std::borrow::Cow::Owned(format!("{header}</{root_qname}>"))
    };
    let Ok(doc) = roxmltree::Document::parse(&head_doc) else {
        return xml.to_string();
    };
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let pfx = prefix_of_qname(&root_qname);
    let is_ws = |n: roxmltree::Node<'_, '_>, local: &str| {
        n.is_element() && n.tag_name().name() == local && n.tag_name().namespace() == ns
    };
    let Some(svs) = root.children().find(|n| is_ws(*n, "sheetViews")) else {
        if !selected {
            return xml.to_string();
        }
        let anchor = root
            .children()
            .find(|n| {
                n.is_element()
                    && n.tag_name().namespace() == ns
                    && !matches!(n.tag_name().name(), "sheetPr" | "dimension")
            })
            .map(|n| n.range().start)
            .or_else(|| (!tail.is_empty()).then_some(header.len()));
        let Some(at) = anchor else {
            return xml.to_string();
        };
        let mut out = header.to_string();
        out.insert_str(
            at,
            &format!("<{pfx}sheetViews><{pfx}sheetView tabSelected=\"1\" workbookViewId=\"0\"/></{pfx}sheetViews>"),
        );
        out.push_str(tail);
        return out;
    };
    let Some(sv) = svs.children().find(|n| is_ws(*n, "sheetView")) else {
        return xml.to_string();
    };
    let mut out = header.to_string();
    if let Some(attr) = sv.unqualified_attr_node("tabSelected") {
        let cur = attr.value() == "1" || attr.value().eq_ignore_ascii_case("true");
        if selected {
            if !cur {
                out.replace_range(attr.range_value(), "1");
            } else {
                return xml.to_string();
            }
        } else {
            let mut r = attr.range();
            while r.start > sv.range().start
                && header.as_bytes()[r.start - 1].is_ascii_whitespace()
            {
                r.start -= 1;
            }
            out.replace_range(r, "");
        }
    } else if selected {
        let Some(gt) = open_tag_end(header, sv.range().start) else {
            return xml.to_string();
        };
        let insert_at = if header.as_bytes().get(gt.saturating_sub(1)) == Some(&b'/') {
            gt - 1
        } else {
            gt
        };
        out.insert_str(insert_at, " tabSelected=\"1\"");
    } else {
        return xml.to_string();
    }
    out.push_str(tail);
    out
}

fn sheet_header_tab_selected_prefix(prefix_xml: &str) -> Option<bool> {
    let mut reader = quick_xml::Reader::from_str(prefix_xml);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e)) => {
                let nm = e.name();
                let name = nm.as_ref();
                if name == "sheetView" || name.ends_with(":sheetView") {
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "tabSelected" {
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            return Some(v == "1" || v.eq_ignore_ascii_case("true"));
                        }
                    }
                    return Some(false);
                }
                if name == "sheetData" || name.ends_with(":sheetData") {
                    return Some(false);
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

fn decode_xml_header_prefix<'a>(buf: &'a [u8], part: &str) -> Option<std::borrow::Cow<'a, str>> {
    crate::xlsx::patch_xml_prefix(buf, part)
}

/// 保存收尾：活动表相对原文件变更时写回 `workbookView/@activeTab` 并对齐受影响表的 `tabSelected`。
pub fn apply_workbook_active_tab(
    path: &std::path::Path,
    wb: &crate::model::Workbook,
) -> anyhow::Result<()> {
    if !wb.active_sheet_dirty || wb.sheets.is_empty() {
        return Ok(());
    }
    let target = wb.effective_active_sheet();
    let part = "xl/workbook.xml";
    let bytes = stage_read_part(path, part).context("缺少工作簿部件")?;
    let xml = crate::xlsx::patch_xml_text(&bytes, part)?;
    let next_xml = set_workbook_active_tab_xml(&xml, target);
    if next_xml != xml {
        crate::patch::append_entry(path, part, next_xml.as_bytes())?;
    }

    let rels_bytes = stage_read_part(path, "xl/_rels/workbook.xml.rels");
    let rels_xml = rels_bytes
        .as_deref()
        .and_then(|b| crate::xlsx::patch_xml_text(b, "xl/_rels/workbook.xml.rels").ok());
    let targets = sheet_targets_xml(Some(&next_xml), rels_xml.as_deref());
    let mut want_updates: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let staged_here = stage_active_for(path);
    let read_path = stage_read_path(path);
    let mut disk_zip = (!staged_here)
        .then(|| {
            std::fs::File::open(&read_path)
                .ok()
                .and_then(|f| zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, f)).ok())
        })
        .flatten();
    const HEADER_PEEK_CAP: usize = 16 * 1024;
    for (idx, sh) in wb.sheets.iter().enumerate() {
        let Some(sheet_part) = targets.get(&sh.name) else {
            continue;
        };
        let want_selected = idx == target;
        // 仅读取工作表前 16 KiB 头部判断 `tabSelected`，避免解压未改动的大表；
        // 优先读暂存缓冲，再回退 `stage_read_path(path)`（支持 `defer_base_copy = true`），
        // 并按编码解码（支持 UTF-16 工作表头）。
        let header_selected: Option<Option<bool>> = match staged_shared_at(path, sheet_part) {
            Some(Some(body)) => {
                let prefix = &body[..body.len().min(HEADER_PEEK_CAP)];
                Some(
                    decode_xml_header_prefix(prefix, sheet_part)
                        .and_then(|head| sheet_header_tab_selected_prefix(&head)),
                )
            }
            Some(None) => continue,
            None => {
                let read_prefix = |z: &mut zip::ZipArchive<BufReader<std::fs::File>>| -> Option<Vec<u8>> {
                    use std::io::Read as _;
                    let entry = z.by_name(sheet_part).ok()?;
                    let mut buf = Vec::with_capacity(4096);
                    let _ = entry.take(HEADER_PEEK_CAP as u64).read_to_end(&mut buf);
                    Some(buf)
                };
                let buf = if staged_here {
                    with_stage_zip(path, read_prefix).flatten()
                } else {
                    disk_zip.as_mut().and_then(read_prefix)
                };
                buf.map(|b| {
                    decode_xml_header_prefix(&b, sheet_part)
                        .and_then(|head| sheet_header_tab_selected_prefix(&head))
                })
            }
        };
        let needs_rewrite = match header_selected {
            Some(current) => current != Some(want_selected),
            None => want_selected,
        };
        if needs_rewrite {
            want_updates.insert(sheet_part.clone(), want_selected);
        }
    }
    drop(disk_zip);
    if !want_updates.is_empty() {
        rewrite_sheet_metadata(path, &want_updates, |xml, &sel| {
            Ok(set_sheet_tab_selected_xml(xml, sel))
        })?;
    }
    Ok(())
}

pub(crate) fn sheet_visibility_xml(
    xml: &str,
) -> std::collections::HashMap<String, crate::model::SheetVisibility> {
    let Ok(doc) = roxmltree::Document::parse(xml) else { return Default::default() };
    let Ok(members) = crate::xml_scope::sheet_list(&doc) else { return Default::default() };
    crate::xml_scope::sheet_nodes(members).filter_map(|sheet| {
        let vis = match sheet.unqualified_attr("state") {
            Some("veryHidden") => crate::SheetVisibility::VeryHidden,
            Some("hidden") => crate::SheetVisibility::Hidden,
            _ => crate::SheetVisibility::Visible,
        };
        Some((sheet.unqualified_attr("name")?.to_owned(), vis))
    }).collect()
}

/// 保存收尾：把工作表可见性（visible / hidden / veryHidden）写回 workbook.xml（只处理 dirty 的表）
pub fn apply_sheet_states(path: &std::path::Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    let want: std::collections::HashMap<String, crate::model::SheetVisibility> = wb
        .sheets
        .iter()
        .filter(|s| s.hidden_dirty)
        .map(|s| (s.name.clone(), s.visibility()))
        .collect();
    if want.is_empty() {
        return Ok(());
    }
    let part = "xl/workbook.xml";
    let bytes = stage_read_part(path, part).context("缺少工作簿部件")?;
    let xml = crate::xlsx::patch_xml_text(&bytes, part)?;
    // 至少要留一张可见表
    if !wb.sheets.iter().any(|s| !s.is_hidden()) {
        return Err(anyhow::anyhow!("不能把全部工作表都隐藏"));
    }
    let doc = roxmltree::Document::parse(&xml)?;
    let mut out = xml.to_string();
    let sheets = crate::xml_scope::sheet_list(&doc)?;
    for node in crate::xml_scope::sheet_nodes(sheets).rev() {
        let Some(state) = node.unqualified_attr("name").and_then(|name| want.get(name)) else { continue };
        let value = match state {
            crate::SheetVisibility::Visible=>"visible",
            crate::SheetVisibility::Hidden=>"hidden",
            crate::SheetVisibility::VeryHidden=>"veryHidden",
        };
        if let Some(attr) = node.unqualified_attr_node("state") {
            out.replace_range(attr.range_value(),value);
        } else if *state != crate::SheetVisibility::Visible {
            let at = node.range().start + 1 + xml[node.range().start+1..].find(|c:char| c.is_whitespace() || c=='/' || c=='>').unwrap_or(0);
            out.insert_str(at,&format!(r#" state="{value}""#));
        }
    }
    crate::patch::append_entry(path, "xl/workbook.xml", out.as_bytes())?;
    Ok(())
}

/// 读取 workbook.xml 的 calcPr/@calcMode；手动模式返回 true。
pub fn read_calc_manual(path: &Path) -> bool {
    workbook_xml(path).is_some_and(|xml| calc_manual_xml(&xml))
}

pub(crate) fn precision_as_displayed_xml(xml: &str) -> bool {
    roxmltree::Document::parse(xml).ok().is_some_and(|doc| {
        let root = doc.root_element();
        root.children().any(|node| node.tag_name().name() == "calcPr" && node.tag_name().namespace() == root.tag_name().namespace()
            && matches!(node.unqualified_attr("fullPrecision"), Some("0" | "false")))
    })
}

pub(crate) fn set_displayed_precision(xml: &mut String, displayed: bool) -> anyhow::Result<()> {
    if !displayed && !xml.contains("fullPrecision") { return Ok(()); }
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let children = || root.children().filter(|n| n.is_element() && n.tag_name().namespace() == root.tag_name().namespace());
    let (range, replacement) = if let Some(pr) = children().find(|n| n.tag_name().name() == "calcPr") {
        if let Some(attr) = pr.unqualified_attr_node("fullPrecision") {
            if matches!(attr.value(), "false" | "0") == displayed { return Ok(()); }
            (attr.range_value(), if displayed { "0" } else { "1" }.to_owned())
        } else {
            if !displayed { return Ok(()); }
            let start = pr.range().start + 1;
            let at = start + xml[start..].find(|c: char| c == '/' || c == '>' || c.is_whitespace()).unwrap();
            (at..at, " fullPrecision=\"0\"".to_owned())
        }
    } else {
        if !displayed { return Ok(()); }
        let at = workbook_insert_at(xml, root, false).context("缺少 workbook 结束标签")?;
        let prefix = crate::xml_scope::tag_prefix(&xml[root.range()]).strip_suffix(':');
        let tag = prefix.map_or_else(|| "calcPr".to_owned(), |p| format!("{p}:calcPr"));
        (at..at, format!("<{tag} fullPrecision=\"0\"/>"))
    };
    xml.replace_range(range, &replacement);
    Ok(())
}

pub(crate) fn calc_manual_xml(xml: &str) -> bool {
    workbook_child_open(xml, "calcPr").is_some_and(|e| {
        e.attributes().flatten().any(|a| a.key.as_ref() == "calcMode" &&
            quick_xml::escape::unescape(&a.value).is_ok_and(|v| v.eq_ignore_ascii_case("manual")))
    })
}

/// Both normal saves and delta saves must edit the same native calculation
/// properties. Do not reserialize the tag: other prefixes and attributes stay put.
pub(crate) fn edit_calc_properties(
    xml: &str,
    remove: &[&str],
    append: &str,
    create: Option<&str>,
) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    anyhow::ensure!(root.has_tag_name("workbook"), "不是工作簿部件");
    let mut found = root.children().filter(|n| n.has_tag_name("calcPr")
        && n.tag_name().namespace() == root.tag_name().namespace());
    if let Some(calc) = found.next() {
        anyhow::ensure!(found.next().is_none(), "工作簿有重复计算设置");
        let mut edits = Vec::new();
        for attr in calc.attributes() {
            if attr.namespace().is_none() && remove.contains(&attr.name()) {
                let r = attr.range();
                let start = xml[..r.start].trim_end().len();
                edits.push((start..r.end, String::new()));
            }
        }
        if !append.is_empty() {
            let end = crate::xml_scope::open_tag_end(xml, calc.range().start)?;
            let at = xml[..end].strip_suffix('/').map_or(end, str::len);
            edits.push((at..at, append.to_owned()));
        }
        return crate::xml_scope::edited_fragment(xml, 0..xml.len(), edits);
    }
    let mut out = xml.to_owned();
    if let Some(attrs) = create {
        let at = workbook_insert_at(xml, root, false).context("缺少 workbook 结束标签")?;
        let prefix = crate::xml_scope::tag_prefix(&xml[root.range()]);
        out.insert_str(at, &format!("<{prefix}calcPr{attrs}/>"));
    }
    Ok(out)
}

/// 手动模式加 calcMode="manual"，自动模式删除该属性（Excel 默认 auto）。
pub fn set_calc_mode(xml: &str, manual: bool) -> String {
    edit_calc_properties(
        xml,
        &["calcMode", "fullCalcOnLoad"],
        if manual { " calcMode=\"manual\"" } else { "" },
        manual.then_some(" calcId=\"191029\" calcMode=\"manual\""),
    ).unwrap_or_else(|_| xml.to_owned())
}

#[cfg(test)]
mod calc_mode_tests {
    #[test]
    fn compatibility_version_preserves_sibling_extensions_and_downgrades_warning() {
        use super::{COMPAT_EXTENSION, COMPAT_VERSION_NS, compatibility_version_xml, set_compatibility_version};
        let sibling = r#"<m:ext uri="test"><other:version xmlns:other="other" setVersion="9"/></m:ext>"#;
        let mut xml = format!(r#"<m:workbook xmlns:m="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><m:extLst>{sibling}</m:extLst></m:workbook>"#);
        assert_eq!(compatibility_version_xml(&xml), 1);
        set_compatibility_version(&mut xml, 4).unwrap();
        assert_eq!(compatibility_version_xml(&xml), 4);
        assert!(xml.contains(sibling) && xml.contains(COMPAT_EXTENSION) && xml.contains(COMPAT_VERSION_NS));
        let mut xml = xml.replace("setVersion=\"4\"", "warnBelowVersion=\"3\" setVersion=\"4\"");
        set_compatibility_version(&mut xml, 2).unwrap();
        assert_eq!(compatibility_version_xml(&xml), 2);
        assert!(xml.contains(sibling) && xml.contains("warnBelowVersion=\"2\""));
    }

    use super::set_calc_mode;

    #[test]
    fn inserts_manual_calc_pr_when_missing() {
        let xml = "<workbook><sheets/></workbook>";
        let out = set_calc_mode(xml, true);
        assert!(out.contains("<calcPr"));
        assert!(out.contains("calcMode=\"manual\""));
        assert!(out.contains("</workbook>"));
    }

    #[test]
    fn replaces_existing_calc_mode_and_drops_full_calc_on_load() {
        let xml = "<workbook><calcPr calcId=\"123\" calcMode=\"auto\" fullCalcOnLoad=\"1\"/></workbook>";
        let out = set_calc_mode(xml, true);
        assert!(out.contains("calcId=\"123\""));
        assert!(out.contains("calcMode=\"manual\""));
        assert!(!out.contains("fullCalcOnLoad"));
        assert_eq!(out.matches("calcMode=").count(), 1);
    }

    #[test]
    fn auto_removes_manual_mode_but_keeps_other_attributes() {
        let xml = "<workbook><calcPr calcId=\"123\" calcMode=\"manual\"/></workbook>";
        let out = set_calc_mode(xml, false);
        assert!(out.contains("calcId=\"123\""));
        assert!(!out.contains("calcMode"));
    }

    #[test]
    fn prefixed_workbook_and_calc_pr_are_handled() {
        let xml = "<x:workbook xmlns:x=\"urn:test\"><x:sheets/><x:calcPr calcId=\"7\"/></x:workbook>";
        let out = set_calc_mode(xml, true);
        assert!(out.contains("<x:calcPr calcId=\"7\" calcMode=\"manual\"/>"), "{out}");
        assert!(!out.contains("<calcPr"), "{out}");
        let back = set_calc_mode(&out, false);
        assert!(!back.contains("calcMode"), "{back}");
        assert!(back.contains("<x:calcPr calcId=\"7\"/>"), "{back}");
    }

    #[test]
    fn non_self_closing_calc_pr_is_not_double_closed() {
        let xml = "<workbook><calcPr calcId=\"1\"></calcPr></workbook>";
        let out = set_calc_mode(xml, true);
        assert_eq!(out.matches("<calcPr").count(), 1);
        assert!(out.contains("calcMode=\"manual\""));
        assert!(out.contains("></calcPr>"));
        assert!(!out.contains(">>"));
    }

    #[test]
    fn prefixed_workbook_without_calc_pr_gets_prefixed_tag() {
        let xml = "<x:workbook xmlns:x=\"urn:test\"><x:sheets/></x:workbook>";
        let out = set_calc_mode(xml, true);
        assert!(out.contains("<x:calcPr calcId=\"191029\" calcMode=\"manual\"/>"), "{out}");
        assert!(!out.contains("<calcPr"), "{out}");
    }
}

#[test]
fn read_prefixed_calc_pr_from_zip() {
    let path = std::env::temp_dir().join(format!(
        "sc_calc_prefix_{}_{}.xlsx",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let file = std::fs::File::create(&path).unwrap();
    let mut zw = zip::ZipWriter::new(file);
    zw.start_file(
        "xl/workbook.xml",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zw.write_all(
        b"<x:workbook xmlns:x=\"urn:test\"><x:calcPr calcId=\"7\" calcMode=\"manual\"/></x:workbook>",
    )
    .unwrap();
    zw.finish().unwrap();
    assert!(read_calc_manual(&path));
    let _ = std::fs::remove_file(&path);
}


// ---- QA-01 特性矩阵带出来的三个缺陷回归 ----

#[test]
fn dxfs_already_at_tail_is_moved_before_table_styles() {
    // umya 写出来的样子：dxfs 排在 <extLst> 后面
    let xml = concat!(
        "<styleSheet><cellXfs/><dxfs count=\"0\"/><tableStyles count=\"0\"/>",
        "<extLst><ext uri=\"{X}\"/></extLst></styleSheet>"
    );
    let dxf = crate::cf::Dxf { bold: true, ..Default::default() };
    let out = replace_dxfs(xml, &[dxf]);
    assert_eq!(out.matches("<dxfs").count(), 1, "只能有一份 dxfs：{out}");
    let d = out.find("<dxfs").unwrap();
    let ts = out.find("<tableStyles").unwrap();
    let ex = out.find("<extLst").unwrap();
    assert!(d < ts && d < ex, "dxfs 必须在 tableStyles/extLst 之前：{out}");
    assert!(out.contains("count=\"1\""), "{out}");
}

#[test]
fn empty_dxfs_placeholder_is_replaced_not_duplicated() {
    let xml = "<styleSheet><cellXfs/><dxfs count=\"0\"/><tableStyles/></styleSheet>";
    let out = replace_dxfs(xml, &[]);
    assert_eq!(out.matches("<dxfs").count(), 1, "{out}");
    assert!(out.contains("<dxfs count=\"0\"></dxfs>"), "{out}");
}

#[test]
fn freeze_on_sheet_without_sheet_views_creates_them() {
    // 新建工作簿的 sheet XML 没有 <sheetViews>，以前冻结直接丢掉
    let xml = concat!(
        "<worksheet><dimension ref=\"A1\"/><sheetFormatPr defaultRowHeight=\"15\"/>",
        "<cols><col min=\"1\" max=\"1\" width=\"9\"/></cols><sheetData/></worksheet>"
    );
    let out = set_freeze_xml(xml, Some((1, 2)));
    assert!(out.contains("<sheetViews><sheetView workbookViewId=\"0\">"), "{out}");
    assert!(
        out.contains("<pane xSplit=\"2\" ySplit=\"1\" topLeftCell=\"C2\""),
        "{out}"
    );
    // 顺序：sheetViews 在 sheetFormatPr 之前、sheetData 之前
    let v = out.find("<sheetViews").unwrap();
    let f = out.find("<sheetFormatPr").unwrap();
    let d = out.find("<sheetData").unwrap();
    assert!(v < f && v < d, "{out}");
    // 清除时整段仍然合法
    let cleared = set_freeze_xml(&out, None);
    assert!(!cleared.contains("<pane"), "{cleared}");
    assert!(cleared.contains("<sheetViews>"), "{cleared}");
}

/// 读取 workbook.xml 的迭代计算设置：`calcPr/@iterate`、`@iterateCount`、`@iterateDelta`
/// （同时兼容旧版 CELLAN 写出的 `@maxIterations`、`@maxChange`）。
/// 没有 calcPr 或没有 iterate 属性时返回 None（Excel 默认关闭迭代）。
pub fn read_calc_iteration(path: &Path) -> Option<(bool, u32, f64)> {
    calc_iteration_xml(&workbook_xml(path)?)
}

pub(crate) fn calc_iteration_xml(xml: &str) -> Option<(bool, u32, f64)> {
    let e = workbook_child_open(xml, "calcPr")?;
    let (mut iterate, mut count, mut delta, mut legacy_count, mut legacy_delta) =
        (None, None, None, None, None);
    for a in e.attributes().flatten() {
        let value = quick_xml::escape::unescape(&a.value).ok()?;
        match a.key.as_ref() {
            "iterate" => iterate = Some(value == "1" || value.eq_ignore_ascii_case("true")),
            "iterateCount" => count = value.parse::<u32>().ok(),
            "maxIterations" => legacy_count = value.parse::<u32>().ok(),
            "iterateDelta" => delta = value.parse::<f64>().ok().filter(|n| n.is_finite()),
            "maxChange" => legacy_delta = value.parse::<f64>().ok().filter(|n| n.is_finite()),
            _ => {}
        }
    }
    Some((
        iterate?,
        count.or(legacy_count).unwrap_or(100).clamp(1, crate::formula::MAX_CALC_ITERATIONS),
        delta.or(legacy_delta).unwrap_or(0.001).max(0.0),
    ))
}

/// 写 calcPr 的 ECMA-376 标准迭代计算三属性（`iterate` / `iterateCount` / `iterateDelta`），
/// 同时清理可能残留的旧版 `maxIterations` / `maxChange`；`iterate=false` 时全部移除。
/// 前缀感知，保留 calcPr 里其它属性（calcMode/calcId/fullCalcOnLoad 等）。
pub fn set_calc_iteration(xml: &str, iterate: bool, max_iterations: u32, max_change: f64) -> String {
    let clamped_iter = max_iterations.clamp(1, 32_767);
    let clamped_change = if max_change.is_finite() && max_change >= 0.0 {
        max_change
    } else {
        0.001
    };
    if !iterate && !xml.contains("iterate") && !xml.contains("maxIterations") && !xml.contains("maxChange") {
        return xml.to_owned();
    }
    let attrs = if iterate {
        format!(" iterate=\"1\" iterateCount=\"{clamped_iter}\" iterateDelta=\"{}\"", fmt_change(clamped_change))
    } else {
        String::new()
    };
    let create = iterate.then(|| format!(" calcId=\"191029\"{attrs}"));
    edit_calc_properties(
        xml,
        &["iterate", "iterateCount", "iterateDelta", "maxIterations", "maxChange"],
        &attrs,
        create.as_deref(),
    ).unwrap_or_else(|_| xml.to_owned())
}

fn fmt_change(v: f64) -> String {
    let s = format!("{v}");
    if s.contains('e') || s.contains('E') {
        let trimmed = format!("{v:.12}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string();
        if trimmed.is_empty() || trimmed == "-0" {
            "0".to_string()
        } else {
            trimmed
        }
    } else {
        s
    }
}

#[cfg(test)]
mod scmh2_tests {
    use super::*;

    #[test]
    fn scmh2_manual_hidden_intervals_and_scmh1_backward_compat() {
        let mut map = std::collections::BTreeMap::new();
        map.insert("Sheet1".to_string(), vec![(0, 4), (9, 9), (20, 100_000)]);
        let encoded = encode_manual_hidden_intervals(&map).unwrap();
        assert!(encoded.starts_with("\"SCMH2:"));

        let names = vec![(MANUAL_HIDDEN_NAME.to_string(), None, encoded)];
        let ivs = manual_hidden_intervals_from_names(&names).unwrap();
        assert_eq!(ivs["Sheet1"], vec![(0, 4), (9, 9), (20, 100_000)]);

        // Legacy SCMH1 backward compatibility
        let mut old_map = std::collections::BTreeMap::new();
        old_map.insert("Sheet1".to_string(), vec![1u32, 3, 4]);
        let old_hex = hex_encode(&serde_json::to_vec(&old_map).unwrap());
        let old_names = vec![(
            MANUAL_HIDDEN_NAME.to_string(),
            None,
            format!("\"SCMH1:{old_hex}\""),
        )];
        let old_ivs = manual_hidden_intervals_from_names(&old_names).unwrap();
        assert_eq!(old_ivs["Sheet1"], vec![(1, 1), (3, 4)]);
        let legacy_sets = manual_hidden_from_names(&old_names).unwrap();
        assert!(
            legacy_sets["Sheet1"].contains(&1)
                && legacy_sets["Sheet1"].contains(&3)
                && legacy_sets["Sheet1"].contains(&4)
        );
    }

    #[test]
    fn precompressed_media_uses_stored_and_xml_stays_deflated() {
        for name in [
            "xl/media/image1.png",
            "xl/media/PHOTO.PNG",
            "xl/media/a.jpg",
            "xl/media/b.JPEG",
            "xl/media/c.gif",
            "xl/media/d.webp",
            "xl/media/e.avif",
            "xl/media/f.heic",
            "xl/media/g.mp3",
            "xl/media/h.mp4",
            "xl/media/i.m4a",
            "xl/embeddings/j.zip",
            "xl/embeddings/k.gz",
            "xl/embeddings/l.7z",
            "xl/embeddings/m.pdf",
            "xl/fonts/n.woff2",
        ] {
            assert!(is_precompressed_part(name), "{name} should be precompressed");
        }
        for name in [
            "xl/workbook.xml",
            "xl/worksheets/sheet1.xml",
            "xl/_rels/workbook.xml.rels",
            "xl/drawings/vmlDrawing1.vml",
            "xl/media/vector.emf",
            "xl/media/legacy.wmf",
            "xl/media/raw.bmp",
            "xl/media/icon.svg",
            "xl/media/no_extension",
            "xl/dir.png/file.xml",
        ] {
            assert!(!is_precompressed_part(name), "{name} should use Deflated");
        }

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.xlsx");
        {
            let file = std::fs::File::create(&base).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip_options_for_part("xl/workbook.xml", Some(4));
            zw.start_file("xl/workbook.xml", opts).unwrap();
            zw.write_all(b"<workbook/>").unwrap();
            zw.finish().unwrap();
        }
        let png_bytes = vec![0x89u8, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];
        let jpg_bytes = vec![0xFFu8, 0xD8, 0xFF, 0xE0, 9, 8, 7, 6];
        let dst = dir.path().join("staged_out.xlsx");
        begin_stage_with_base(&dst, &base);
        append_entries(
            &dst,
            &[
                ("xl/media/pic1.png".into(), png_bytes.clone()),
                ("xl/media/pic2.JPG".into(), jpg_bytes.clone()),
                ("xl/drawings/drawing1.xml".into(), b"<wsDr/>".to_vec()),
            ],
        )
        .unwrap();
        assert_eq!(commit_stage(&dst).unwrap(), 3);
        assert!(dst.exists());
        // Original base archive must remain untouched.
        let mut base_zip = zip::ZipArchive::new(std::fs::File::open(&base).unwrap()).unwrap();
        assert_eq!(base_zip.len(), 1);
        assert!(base_zip.by_name("xl/media/pic1.png").is_err());

        let mut dst_zip = zip::ZipArchive::new(std::fs::File::open(&dst).unwrap()).unwrap();
        let e_png = dst_zip.by_name("xl/media/pic1.png").unwrap();
        assert_eq!(e_png.compression(), zip::CompressionMethod::Stored);
        drop(e_png);
        let e_jpg = dst_zip.by_name("xl/media/pic2.JPG").unwrap();
        assert_eq!(e_jpg.compression(), zip::CompressionMethod::Stored);
        drop(e_jpg);
        let e_xml = dst_zip.by_name("xl/drawings/drawing1.xml").unwrap();
        assert_eq!(e_xml.compression(), zip::CompressionMethod::Deflated);
    }

    #[test]
    fn workbook_active_tab_and_sheet_tab_selected_xml_roundtrip() {
        let wb_default = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <bookViews><workbookView xWindow="0" yWindow="0"/></bookViews>
  <sheets><sheet name="A" sheetId="1" r:id="rId1" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/></sheets>
</workbook>"#;
        assert_eq!(workbook_active_tab_xml(wb_default), None);
        let wb_tab2 = set_workbook_active_tab_xml(wb_default, 2);
        assert_eq!(workbook_active_tab_xml(&wb_tab2), Some(2));
        let wb_tab1 = set_workbook_active_tab_xml(&wb_tab2, 1);
        assert_eq!(workbook_active_tab_xml(&wb_tab1), Some(1));
        let wb_tab0 = set_workbook_active_tab_xml(&wb_tab1, 0);
        assert_eq!(workbook_active_tab_xml(&wb_tab0), None);
        assert!(!wb_tab0.contains("activeTab"));

        // Workbook without <bookViews> gets one inserted cleanly before <sheets>.
        let wb_no_views = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheets><sheet name="A" sheetId="1" r:id="rId1" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/></sheets>
</workbook>"#;
        let wb_added = set_workbook_active_tab_xml(wb_no_views, 3);
        assert_eq!(workbook_active_tab_xml(&wb_added), Some(3));
        assert!(wb_added.find("<bookViews>").unwrap() < wb_added.find("<sheets>").unwrap());

        // Sheet tabSelected add / update / clear without corrupting sibling attrs or sheetData.
        let ws_plain = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetViews><sheetView workbookViewId="0"><selection activeCell="B3" sqref="B3"/></sheetView></sheetViews>
  <sheetData><row r="1"><c r="A1"><v>42</v></c></row></sheetData>
</worksheet>"#;
        assert_eq!(sheet_header_tab_selected_prefix(ws_plain), Some(false));
        let ws_sel = set_sheet_tab_selected_xml(ws_plain, true);
        assert_eq!(sheet_header_tab_selected_prefix(&ws_sel), Some(true));
        assert!(ws_sel.contains("<v>42</v>"));
        let ws_cleared = set_sheet_tab_selected_xml(&ws_sel, false);
        assert_eq!(sheet_header_tab_selected_prefix(&ws_cleared), Some(false));
        assert!(!ws_cleared.contains("tabSelected"));
        assert!(ws_cleared.contains("workbookViewId=\"0\""));
        assert!(ws_cleared.contains("<v>42</v>"));
    }

    #[test]
    fn m4_pivot_source_ref_and_shift_handle_prefixes_quotes_entities_and_whole_cols() {
        let xml = r#"<x:pivotCacheDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:cacheSource type="worksheet"><x:worksheetSource ref='A:D' sheet='P&amp;L'/></x:cacheSource></x:pivotCacheDefinition>"#;
        // 1) Whole-column shift on column insert at col 0 (A:D -> B:E), preserving single quotes & entity sheet match.
        let shifted = shift_pivot_cache_xml(xml, &[("P&L".into(), 1, 0, 1, false)]);
        assert!(shifted.contains("ref='B:E'"), "expected whole-col B:E, got: {shifted}");
        // Row insert on P&L must keep whole-column B:E intact.
        let shifted_row = shift_pivot_cache_xml(&shifted, &[("P&L".into(), 0, 2, 3, false)]);
        assert!(shifted_row.contains("ref='B:E'"), "row insert must preserve whole-col ref: {shifted_row}");
        // 2) pivot_source_ref_edit also handles prefixed tag + single quotes + whole_columns.
        let edit = pivot_source_ref_edit(
            &shifted,
            PivotCacheSource {
                rect: (0, 2, 50, 5),
                whole_columns: true,
            },
        )
        .expect("whole-col source edit must match prefixed single-quoted worksheetSource");
        let mut updated = shifted.clone();
        updated.replace_range(edit.0, &edit.1);
        assert!(updated.contains("ref='C:F'"), "{updated}");

        // 3) Finite range with XML entity sheet name shifts on row/col insert.
        let finite = r#"<x:pivotCacheDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:cacheSource type="worksheet"><x:worksheetSource ref='A2:C6' sheet='P&amp;L'/></x:cacheSource></x:pivotCacheDefinition>"#;
        let finite_shifted = shift_pivot_cache_xml(
            finite,
            &[("P&L".into(), 0, 0, 2, false), ("P&L".into(), 1, 0, 1, false)],
        );
        assert!(finite_shifted.contains("ref='B4:D8'"), "{finite_shifted}");
    }

    #[test]
    fn h6_x14_dv_and_cf_shift_rename_delete_and_preserve_guid_links() {
        // 1) Paired <cfRule><extLst><ext><x14:id> preservation & <xm:sqref> sync across insert_cf.
        let guid = "{11111111-2222-3333-4444-555555555555}";
        let ws_cf = format!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><sheetData/><conditionalFormatting sqref="A2:A5"><cfRule type="dataBar" priority="1"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar><extLst><ext uri="{{B025F937-C7B1-47D3-B67F-A62EFF666E3E}}"><x14:id>{guid}</x14:id></ext></extLst></cfRule></conditionalFormatting><extLst><ext uri="{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}"><x14:conditionalFormattings><x14:conditionalFormatting><x14:cfRule type="dataBar" id="{guid}"><x14:dataBar><x14:cfvo type="formula"><xm:f>Lists!$C$2</xm:f></x14:cfvo></x14:dataBar></x14:cfRule><xm:sqref>A2:A5</xm:sqref></x14:conditionalFormatting><x14:conditionalFormatting><x14:cfRule type="expression" priority="2"><xm:f>Lists!$D$2&gt;0</xm:f></x14:cfRule><xm:sqref>B2:B5</xm:sqref></x14:conditionalFormatting></x14:conditionalFormattings></ext></extLst></worksheet>"#
        );
        let new_cf_block = r#"<conditionalFormatting sqref="A4:A7"><cfRule type="dataBar" priority="1"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar></cfRule></conditionalFormatting>"#;
        let after_insert = insert_cf(&ws_cf, new_cf_block);
        assert!(
            after_insert.contains(&format!("<x14:id>{guid}</x14:id>")),
            "insert_cf must preserve <x14:id> GUID on patched <cfRule>: {after_insert}"
        );
        assert!(
            after_insert.contains("<xm:sqref>A4:A7</xm:sqref>"),
            "insert_cf must sync paired <x14:conditionalFormatting><xm:sqref>: {after_insert}"
        );
        // Now run rewrite_worksheet_x14_extensions_xml with cf_rewritten=true, row shift +2 on Sheet1 & +1 on Lists,
        // and sheet rename Lists -> "Ref Lists": paired sqref must stay A4:A7 (no double-shift!), standalone sqref
        // shifts B2:B5 -> B4:B7, and BOTH <xm:f> formulas update to 'Ref Lists'!$C$3 / 'Ref Lists'!$D$3>0!
        let after_sync = rewrite_worksheet_x14_extensions_xml(
            &after_insert,
            "Sheet1",
            &[("Lists".into(), Some("Ref Lists".into()))],
            &[("Sheet1".into(), 0, 0, 2, false), ("Ref Lists".into(), 0, 0, 1, false)],
            true,
            true,
        );
        assert!(after_sync.contains("<xm:sqref>A4:A7</xm:sqref>"), "paired sqref must not double shift: {after_sync}");
        assert!(after_sync.contains("<xm:sqref>B4:B7</xm:sqref>"), "standalone x14 sqref must shift: {after_sync}");
        assert!(after_sync.contains("<xm:f>'Ref Lists'!$C$3</xm:f>"), "{after_sync}");
        assert!(after_sync.contains("<xm:f>'Ref Lists'!$D$3&gt;0</xm:f>"), "{after_sync}");
        // Deleting all main CF rules prunes the paired x14 rule while keeping the standalone x14 rule!
        let after_clear = insert_cf(&after_sync, "");
        assert!(!after_clear.contains(guid), "deleted main CF must prune paired x14 cfRule: {after_clear}");
        assert!(after_clear.contains("<xm:sqref>B4:B7</xm:sqref>"), "standalone x14 rule must survive: {after_clear}");

        // 2) End-to-end incremental `.xlsx` save roundtrip for <x14:dataValidations> + <x14:conditionalFormattings>.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h6_x14_roundtrip.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Main".into();
        wb.sheets.push(crate::model::Sheet::new("Lists"));
        wb.sheets[1].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("Opt1".into()), formula: None });
        wb.sheets[1].set(1, 0, crate::model::Cell { value: crate::model::Value::Text("Opt2".into()), formula: None });
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(1, 1, 4, 1)],
            kind: crate::dv::DvKind::List,
            f1: "Lists!$A$1:$A$2".into(),
            ..Default::default()
        });
        wb.sheets[0].dv_dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();

        // Cross-sheet DV must be emitted in root <extLst> <x14:dataValidations> (not bare <dataValidations>).
        let s1_xml = String::from_utf8(crate::fixups::read_part(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        assert!(s1_xml.contains("<x14:dataValidations"), "{s1_xml}");
        assert!(s1_xml.contains("<xm:f>Lists!$A$1:$A$2</xm:f>"), "{s1_xml}");
        assert!(s1_xml.contains("<xm:sqref>B2:B5</xm:sqref>"), "{s1_xml}");

        // Also inject a standalone <x14:conditionalFormattings> referencing Lists!$A$1 into sheet1.xml.
        let x14_cf_ext = r#"<ext uri="{78C0D931-6437-407d-A8EE-F0AAD7539E65}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:conditionalFormattings><x14:conditionalFormatting xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x14:cfRule type="expression" priority="1"><xm:f>Lists!$A$1&lt;&gt;""</xm:f></x14:cfRule><xm:sqref>C2:C5</xm:sqref></x14:conditionalFormatting></x14:conditionalFormattings></ext>"#;
        let s1_with_cf = try_upsert_root_ext(&s1_xml, is_x14_cf_ext, "conditionalFormattings", Some(x14_cf_ext)).unwrap();
        append_entry(&path, "xl/worksheets/sheet1.xml", s1_with_cf.as_bytes()).unwrap();

        // Load -> parse_validations loads <x14:dataValidation> -> insert rows on Main & Lists -> rename Lists -> incremental save.
        let mut loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheets[0].dv.len(), 1);
        assert_eq!(loaded.sheets[0].dv[0].ranges, vec![(1, 1, 4, 1)]);
        assert_eq!(loaded.sheets[0].dv[0].f1, "Lists!$A$1:$A$2");

        crate::structural::apply_structural_wb(
            &mut loaded,
            0,
            &crate::structural::Structural::InsertRows { at: 0, n: 2 },
        );
        crate::structural::apply_structural_wb(
            &mut loaded,
            1,
            &crate::structural::Structural::InsertRows { at: 0, n: 1 },
        );
        let _ = crate::sheet_ops::rename_with_history(&mut loaded, 1, "Ref Lists").unwrap();
        crate::xlsx::save(&path, &loaded).unwrap();

        let s1_after = String::from_utf8(crate::fixups::read_part(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        assert!(s1_after.contains("<xm:f>'Ref Lists'!$A$2:$A$3</xm:f>"), "{s1_after}");
        assert!(s1_after.contains("<xm:sqref>B4:B7</xm:sqref>"), "{s1_after}");
        assert!(s1_after.contains("<xm:sqref>C4:C7</xm:sqref>"), "{s1_after}");
        assert!(s1_after.contains("'Ref Lists'!$A$2&lt;&gt;&quot;&quot;"), "{s1_after}");

        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].dv.len(), 1);
        assert_eq!(reopened.sheets[0].dv[0].ranges, vec![(3, 1, 6, 1)]);
        assert_eq!(reopened.sheets[0].dv[0].f1, "'Ref Lists'!$A$2:$A$3");
    }

    /// Rules without a model are moved once, no matter how often the open workbook is saved.
    #[test]
    fn h6_repeated_saves_move_x14_rules_only_once_and_undo_moves_them_back() {
        use crate::structural::{apply_structural_wb, Structural};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x14_repeated.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Number(1.0), formula: None });
        crate::xlsx::save(&path, &wb).unwrap();
        let part = "xl/worksheets/sheet1.xml";
        let read = || String::from_utf8(crate::fixups::read_part(&path, part).unwrap()).unwrap();
        let rule = r#"<ext uri="{78C0D931-6437-407d-A8EE-F0AAD7539E65}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:conditionalFormattings><x14:conditionalFormatting xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x14:cfRule type="expression" priority="1"><xm:f>$C$2&gt;0</xm:f></x14:cfRule><xm:sqref>C2:C5</xm:sqref></x14:conditionalFormatting></x14:conditionalFormattings></ext>"#;
        let with_cf = try_upsert_root_ext(&read(), is_x14_cf_ext, "conditionalFormattings", Some(rule)).unwrap();
        append_entry(&path, part, with_cf.as_bytes()).unwrap();

        let mut wb = crate::xlsx::load(&path).unwrap();
        let save = |wb: &mut crate::model::Workbook| {
            wb.dirty = true;
            let receipt = crate::xlsx::save_atomic_with_receipt(&path, wb).unwrap();
            receipt.apply_to(wb);
        };
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 2 });
        for round in 0..3 {
            wb.sheets[0].set(20 + round, 0, crate::model::Cell { value: crate::model::Value::Number(2.0), formula: None });
            save(&mut wb);
            let xml = read();
            assert!(xml.contains("<xm:sqref>C4:C7</xm:sqref>"), "save {round}: {xml}");
            assert!(xml.contains("<xm:f>$C$4&gt;0</xm:f>"), "save {round}: {xml}");
        }
        // A further move starts from what is in the file.
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        save(&mut wb);
        assert!(read().contains("<xm:sqref>C5:C8</xm:sqref>"), "{}", read());
        apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 0, n: 3 });
        save(&mut wb);
        save(&mut wb);
        assert!(read().contains("<xm:sqref>C2:C5</xm:sqref>"), "{}", read());
    }

    #[test]
    fn h1_active_tab_only_save_clears_old_tab_selected_under_defer_base_copy() {
        fn encode_utf16le_with_bom(s: &str) -> Vec<u8> {
            let mut out = vec![0xFF, 0xFE];
            for u in s.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out
        }

        // 1) End-to-end active-tab-only save (no cell edits -> defer_base_copy = true)
        //    must clear old tabSelected="1" on Sheet1 so Excel never opens in [Group] mode.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h1_active_tab_defer.xlsx");
        let mut seed = crate::model::Workbook::new_blank();
        seed.sheets[0].name = "总账".into();
        seed.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Number(10.0),
                formula: None,
            },
        );
        let mut s2 = crate::model::Sheet::new("明细");
        s2.set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Number(20.0),
                formula: None,
            },
        );
        seed.sheets.push(s2);
        seed.active_sheet = Some(0);
        seed.active_sheet_dirty = true;
        crate::xlsx::save_atomic(&path, &seed).unwrap();

        let s1_initial = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        assert_eq!(sheet_header_tab_selected_prefix(&s1_initial), Some(true));

        let mut loaded = crate::xlsx::load(&path).unwrap();
        loaded.active_sheet = Some(1);
        loaded.active_sheet_dirty = true;
        loaded.dirty = true;
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
        receipt.adopt_document(&mut loaded, &path, true);

        let wb_xml = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/workbook.xml").unwrap(),
        )
        .unwrap();
        let s1_after = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        let s2_after = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/worksheets/sheet2.xml").unwrap(),
        )
        .unwrap();
        assert_eq!(workbook_active_tab_xml(&wb_xml), Some(1));
        assert_eq!(
            sheet_header_tab_selected_prefix(&s1_after),
            Some(false),
            "old active sheet must have tabSelected cleared under defer_base_copy: {s1_after}"
        );
        assert_eq!(
            sheet_header_tab_selected_prefix(&s2_after),
            Some(true),
            "new active sheet must have tabSelected=1: {s2_after}"
        );

        // 2) UTF-16LE worksheet header + virtual read_base (dst not yet on disk) + staged override.
        let base_u16 = dir.path().join("h1_utf16_base.xlsx");
        std::fs::copy(&path, &base_u16).unwrap();
        let s2_u16 = encode_utf16le_with_bom(&s2_after.replace(
            "encoding=\"UTF-8\"",
            "encoding=\"UTF-16\"",
        ));
        append_entry(&base_u16, "xl/worksheets/sheet2.xml", &s2_u16).unwrap();

        let dst_virtual = dir.path().join("h1_virtual_dst.xlsx");
        assert!(!dst_virtual.exists());
        loaded.active_sheet = Some(0);
        loaded.active_sheet_dirty = true;
        begin_stage_with_base(&dst_virtual, &base_u16);
        apply_workbook_active_tab(&dst_virtual, &loaded).unwrap();
        commit_stage(&dst_virtual).unwrap();

        let s1_v = String::from_utf8(
            crate::fixups::read_part_file(&dst_virtual, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        let s2_v = crate::xlsx::patch_xml_text(
            &crate::fixups::read_part_file(&dst_virtual, "xl/worksheets/sheet2.xml").unwrap(),
            "xl/worksheets/sheet2.xml",
        )
        .unwrap()
        .into_owned();
        assert_eq!(sheet_header_tab_selected_prefix(&s1_v), Some(true));
        assert_eq!(
            sheet_header_tab_selected_prefix(&s2_v),
            Some(false),
            "UTF-16LE sheet2 tabSelected must be cleared from read_base: {s2_v}"
        );

        // 3) Staged buffer takes precedence over disk base when a prior Stage 3 step already staged a sheet.
        let dst_staged = dir.path().join("h1_staged_override.xlsx");
        begin_stage_with_base(&dst_staged, &dst_virtual);
        // Disk base has sheet2 unselected, but staged buffer sets tabSelected="1" on sheet2.
        let s2_staged_sel = set_sheet_tab_selected_xml(&s2_v, true);
        stage_put("xl/worksheets/sheet2.xml", s2_staged_sel.into_bytes());
        loaded.active_sheet = Some(0);
        loaded.active_sheet_dirty = true;
        apply_workbook_active_tab(&dst_staged, &loaded).unwrap();
        commit_stage(&dst_staged).unwrap();
        let s2_final = String::from_utf8(
            crate::fixups::read_part_file(&dst_staged, "xl/worksheets/sheet2.xml").unwrap(),
        )
        .unwrap();
        assert_eq!(
            sheet_header_tab_selected_prefix(&s2_final),
            Some(false),
            "apply_workbook_active_tab must read staged buffer and clear stale tabSelected: {s2_final}"
        );
    }

    #[test]
    fn h3_patch_esc_strips_illegal_control_chars_in_cf_dv_filter_and_names() {
        let dirty = "财务\x00\x07\x08\x0B\x0C\x1F\u{FFFE}\u{FFFF}\t\n\r&<>\"测试";
        assert_eq!(crate::xml_text::text(dirty), "财务\t\n&#13;&amp;&lt;&gt;&quot;测试");
        assert_eq!(crate::xml_text::attr(dirty), "财务&#9;&#10;&#13;&amp;&lt;&gt;&quot;测试");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h3_control_chars.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Text("科目".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            crate::model::Cell {
                value: crate::model::Value::Text("收入\x0B明细".into()),
                formula: None,
            },
        );
        wb.sheets[0].cf.dxfs.push(crate::cf::Dxf::default());
        wb.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(1, 0, 5, 0)],
            pivot: false,
            rules: vec![crate::cf::CfRule {
                priority: 1,
                stop: false,
                kind: crate::cf::CfKind::Text {
                    contains: "收入\x0B\x0C\u{FFFE}明细".into(),
                    dxf: 0,
                },
            }],
        });
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(1, 1, 5, 1)],
            kind: crate::dv::DvKind::List,
            f1: "甲\x0B项,乙\x0C项".into(),
            prompt_title: "提示\x0B标题".into(),
            prompt_msg: "第一行\x0C\n第二行".into(),
            error_title: "错误\x00标题".into(),
            error_msg: "非法\u{FFFF}输入".into(),
            ..Default::default()
        });
        wb.sheets[0].dv_dirty = true;
        let mut allows = std::collections::HashMap::new();
        let mut set = std::collections::HashSet::new();
        set.insert("收入\x0B明细".to_string());
        allows.insert(0, set);
        wb.sheets[0].filter = Some(crate::sort_filter::Filter {
            range: (0, 0, 5, 0),
            allows: allows.into(),
            ..Default::default()
        });
        wb.sheets[0].filter_dirty = true;
        wb.names.push(("销售\x0B报表".into(), None, "Sheet1!$A$1".into()));
        wb.names_dirty = true;

        crate::xlsx::save_atomic(&path, &wb).expect("save with sanitized control chars must pass verify");
        crate::xlsx::verify_saved_package(&path).expect("saved package must be valid XML 1.0");
        for part in ["xl/workbook.xml", "xl/worksheets/sheet1.xml"] {
            let xml = String::from_utf8(crate::fixups::read_part_file(&path, part).unwrap()).unwrap();
            roxmltree::Document::parse(&xml)
                .unwrap_or_else(|e| panic!("{part} must parse cleanly in roxmltree: {e}\n{xml}"));
            assert!(
                !xml.chars().any(crate::model::is_illegal_xml_char),
                "{part} must contain zero illegal XML 1.0 chars"
            );
        }
    }

    #[test]
    fn h4_sheet_targets_xml_normalizes_opc_paths_and_strictly_matches_sheets() {
        let wb_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:foo="http://example.com/foo">
  <x:sheets>
    <x:sheet foo:name="Wrong" name="总账&amp;明细" sheetId="1" r:id="rId1"/>
    <x:sheet name="表2" sheetId="2" r:id="rId2"/>
    <x:sheet name="表3" sheetId="3" r:id="rId3"/>
    <x:sheet name="表4" sheetId="4" r:id="rId4"/>
    <foo:mysheet name="DecoySuffix" sheetId="9" r:id="rId9"/>
  </x:sheets>
  <x:extLst>
    <x:ext uri="{00000000-0000-0000-0000-000000000000}">
      <x:sheet name="DecoyOutsideSheets" sheetId="99" r:id="rId99"/>
    </x:ext>
  </x:extLst>
</x:workbook>"#;
        let rels_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="./worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="../xl/worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets\sheet3.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/./worksheets/sheet4.xml"/>
  <Relationship Id="rId99" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com" TargetMode="External"/>
</Relationships>"#;

        let map = sheet_targets_xml(Some(wb_xml), Some(rels_xml));
        assert_eq!(map.len(), 4, "must ignore decoys outside <sheets> and suffix-matched tags: {map:?}");
        assert_eq!(map.get("总账&明细").map(String::as_str), Some("xl/worksheets/sheet1.xml"));
        assert_eq!(map.get("表2").map(String::as_str), Some("xl/worksheets/sheet2.xml"));
        assert_eq!(map.get("表3").map(String::as_str), Some("xl/worksheets/sheet3.xml"));
        assert_eq!(map.get("表4").map(String::as_str), Some("xl/worksheets/sheet4.xml"));
        assert!(!map.contains_key("DecoySuffix"));
        assert!(!map.contains_key("DecoyOutsideSheets"));
        assert!(!map.contains_key("Wrong"));
    }

    #[test]
    fn m1_cf_text_and_dv_inline_list_double_embedded_quotes_in_formulas() {
        let cf_blocks = vec![crate::cf::CfBlock {
            ranges: vec![(0, 0, 9, 0)],
            pivot: false,
            rules: vec![
                crate::cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: crate::cf::CfKind::Text {
                        contains: "12\" 管件".into(),
                        dxf: 0,
                    },
                },
                crate::cf::CfRule {
                    priority: 2,
                    stop: false,
                    kind: crate::cf::CfKind::TextMatch {
                        op: crate::cf::TextOp::NotContains,
                        text: "A\"B".into(),
                        dxf: 0,
                    },
                },
                crate::cf::CfRule {
                    priority: 3,
                    stop: false,
                    kind: crate::cf::CfKind::TextMatch {
                        op: crate::cf::TextOp::BeginsWith,
                        text: "12\" 管件".into(),
                        dxf: 0,
                    },
                },
                crate::cf::CfRule {
                    priority: 4,
                    stop: false,
                    kind: crate::cf::CfKind::TextMatch {
                        op: crate::cf::TextOp::EndsWith,
                        text: "12\" 管件".into(),
                        dxf: 0,
                    },
                },
            ],
        }];
        let cf_xml = format!("<root>{}</root>", cf_blocks_xml(&cf_blocks));
        let cf_doc = roxmltree::Document::parse(&cf_xml).expect("CF XML must be valid");
        let formulas: Vec<&str> = cf_doc
            .descendants()
            .filter(|n| n.has_tag_name("formula"))
            .filter_map(|n| n.text())
            .collect();
        assert_eq!(
            formulas,
            vec![
                r#"NOT(ISERROR(SEARCH("12"" 管件",A1)))"#,
                r#"ISERROR(SEARCH("A""B",A1))"#,
                r#"LEFT(A1,6)= "12"" 管件""#,
                r#"RIGHT(A1,6)="12"" 管件""#,
            ]
        );
        let text_attrs: Vec<&str> = cf_doc
            .descendants()
            .filter(|n| n.has_tag_name("cfRule"))
            .filter_map(|n| n.attribute("text"))
            .collect();
        assert_eq!(text_attrs[0], "12\" 管件");

        let dvs = vec![crate::dv::DataValidation {
            ranges: vec![(0, 1, 9, 1)],
            kind: crate::dv::DvKind::List,
            f1: r#"甲,12"管件,16"管件,乙"#.into(),
            ..Default::default()
        }];
        let dv_out = dv_xml(&dvs);
        let dv_doc = roxmltree::Document::parse(&dv_out).expect("DV XML must be valid");
        let f1_text = dv_doc
            .descendants()
            .find(|n| n.has_tag_name("formula1"))
            .and_then(|n| n.text())
            .unwrap();
        assert_eq!(f1_text, r#""甲,12""管件,16""管件,乙""#);

        // End-to-end save verification with both rules.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m1_embedded_quotes.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].cf.dxfs.push(crate::cf::Dxf::default());
        wb.sheets[0].cf.blocks = cf_blocks;
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv = dvs;
        wb.sheets[0].dv_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();
    }

    #[test]
    fn m3_utf16_workbook_and_content_types_save_filter_names_calc_and_ct_cleanly() {
        fn encode_utf16le_xml(utf8_xml: &str) -> Vec<u8> {
            let redecl = if utf8_xml.contains("encoding=\"UTF-8\"") {
                utf8_xml.replace("encoding=\"UTF-8\"", "encoding=\"UTF-16\"")
            } else if utf8_xml.starts_with("<?xml") {
                utf8_xml.to_string()
            } else {
                format!("<?xml version=\"1.0\" encoding=\"UTF-16\"?>{utf8_xml}")
            };
            let mut out = vec![0xFF, 0xFE];
            for u in redecl.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m3_utf16.xlsx");
        let mut seed = crate::model::Workbook::new_blank();
        seed.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Text("项目".into()),
                formula: None,
            },
        );
        seed.sheets[0].set(
            1,
            0,
            crate::model::Cell {
                value: crate::model::Value::Number(100.0),
                formula: None,
            },
        );
        seed.sheets[0].set(
            2,
            0,
            crate::model::Cell {
                value: crate::model::Value::Number(200.0),
                formula: None,
            },
        );
        crate::xlsx::save_atomic(&path, &seed).unwrap();

        // Rewrite xl/workbook.xml (with _xlnm._FilterDatabase) as UTF-16LE.
        let wb_utf8 = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/workbook.xml").unwrap(),
        )
        .unwrap();
        let wb_with_fdb = insert_defined_names_xml(
            &wb_utf8,
            "<definedName name=\"_xlnm._FilterDatabase\" localSheetId=\"0\" hidden=\"1\">Sheet1!$A$1:$A$2</definedName>",
        );
        append_entry(&path, "xl/workbook.xml", &encode_utf16le_xml(&wb_with_fdb)).unwrap();

        // 1) Delta path (names_dirty = false): edit cell + toggle calc_manual/calc_iterate on UTF-16LE workbook.xml.
        let mut wb1 = crate::xlsx::load(&path).unwrap();
        wb1.sheets[0].set(
            1,
            0,
            crate::model::Cell {
                value: crate::model::Value::Number(150.0),
                formula: None,
            },
        );
        wb1.calc_manual = true;
        wb1.calc_iterate = true;
        wb1.calc_max_iterations = 42;
        wb1.calc_max_change = 0.002;
        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb1).unwrap();
        r1.adopt_document(&mut wb1, &path, true);
        let reopened1 = crate::xlsx::load(&path).unwrap();
        assert!(reopened1.calc_manual);
        assert!(reopened1.calc_iterate);
        assert_eq!(reopened1.calc_max_iterations, 42);

        // 2) Re-encode xl/workbook.xml to UTF-16LE and test AutoFilter update, user defined name, manual hidden, calc_manual.
        let wb_utf8_2 = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/workbook.xml").unwrap(),
        )
        .unwrap();
        append_entry(&path, "xl/workbook.xml", &encode_utf16le_xml(&wb_utf8_2)).unwrap();

        let mut wb2 = crate::xlsx::load(&path).unwrap();
        wb2.sheets[0].filter = Some(crate::sort_filter::Filter {
            range: (0, 0, 2, 0),
            ..Default::default()
        });
        wb2.sheets[0].filter_dirty = true;
        wb2.sheets[0].hidden_rows_user.insert(2);
        wb2.sheets[0].layout_dirty = true;
        wb2.names.push(("销售总额".into(), None, "Sheet1!$A$2:$A$3".into()));
        wb2.names_dirty = true;
        wb2.calc_manual = false;
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &wb2).unwrap();
        r2.adopt_document(&mut wb2, &path, true);

        let reopened2 = crate::xlsx::load(&path).unwrap();
        assert!(!reopened2.calc_manual);
        assert!(
            reopened2.names.iter().any(|(n, _, _)| n == "销售总额"),
            "defined name must persist on UTF-16 workbook.xml: {:?}",
            reopened2.names
        );
        assert!(reopened2.sheets[0].hidden_rows_user.contains(&2));
        let final_wb = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/workbook.xml").unwrap(),
        )
        .unwrap();
        assert!(
            final_wb.contains("$A$1:$A$3"),
            "_FilterDatabase must update on UTF-16 workbook.xml: {final_wb}"
        );

        // 3) Re-encode xl/workbook.xml to UTF-16LE and remove AutoFilter (`remove_filter_database`).
        append_entry(&path, "xl/workbook.xml", &encode_utf16le_xml(&final_wb)).unwrap();
        let mut wb3 = crate::xlsx::load(&path).unwrap();
        wb3.sheets[0].filter = None;
        wb3.sheets[0].filter_dirty = true;
        crate::xlsx::save_atomic(&path, &wb3).unwrap();
        let wb_after_rm = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/workbook.xml").unwrap(),
        )
        .unwrap();
        assert!(
            !wb_after_rm.contains("_xlnm._FilterDatabase"),
            "remove_filter_database must strip _FilterDatabase from UTF-16 workbook.xml: {wb_after_rm}"
        );

        // 4) UTF-16LE `[Content_Types].xml`: prune dangling Override + normalize template main CT to sheet.main+xml.
        let ct_path = dir.path().join("m3_utf16_ct.xlsx");
        std::fs::copy(&path, &ct_path).unwrap();
        let ct_utf8 = String::from_utf8(
            crate::fixups::read_part_file(&ct_path, "[Content_Types].xml").unwrap(),
        )
        .unwrap()
        .replace(
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml",
        )
        .replace(
            "</Types>",
            "<Override PartName=\"/xl/ghostPart.xml\" ContentType=\"application/xml\"/></Types>",
        );
        append_entry(&ct_path, "[Content_Types].xml", &encode_utf16le_xml(&ct_utf8)).unwrap();
        begin_stage_for(&ct_path);
        let pruned = prune_content_types_staged(&ct_path).unwrap();
        assert_eq!(pruned, 1, "prune_content_types_staged must prune dangling Override in UTF-16 [Content_Types].xml");
        normalise_workbook_ct_staged(&ct_path, false).unwrap();
        commit_stage(&ct_path).unwrap();
        let final_ct = String::from_utf8(
            crate::fixups::read_part_file(&ct_path, "[Content_Types].xml").unwrap(),
        )
        .unwrap();
        assert!(!final_ct.contains("ghostPart.xml"), "{final_ct}");
        assert!(
            final_ct.contains("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"),
            "UTF-16 [Content_Types].xml template type must be normalized to sheet.main+xml: {final_ct}"
        );
        crate::xlsx::verify_saved_package(&ct_path).unwrap();
    }

    #[test]
    fn m4_unstaged_zip_helpers_use_atomic_tempfiles_with_zero_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m4_unstaged.zip");
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip_options_for_part("a.xml", Some(4));
            zw.start_file("a.xml", opts).unwrap();
            zw.write_all(b"<a/>").unwrap();
            zw.start_file("b.xml", opts).unwrap();
            zw.write_all(b"<b/>").unwrap();
            zw.finish().unwrap();
        }
        let assert_no_stray_files = |step: &str| {
            let entries: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            assert_eq!(
                entries,
                vec!["m4_unstaged.zip".to_string()],
                "unexpected leftover temp files after {step}: {entries:?}"
            );
        };

        append_entry(&path, "c.xml", b"<c/>").unwrap();
        assert_no_stray_files("append_entry");
        assert_eq!(crate::fixups::read_part_file(&path, "c.xml").unwrap(), b"<c/>");

        append_entries(
            &path,
            &[("a.xml".into(), b"<a2/>".to_vec()), ("d.xml".into(), b"<d/>".to_vec())],
        )
        .unwrap();
        assert_no_stray_files("append_entries");
        assert_eq!(crate::fixups::read_part_file(&path, "a.xml").unwrap(), b"<a2/>");
        assert_eq!(crate::fixups::read_part_file(&path, "d.xml").unwrap(), b"<d/>");

        remove_entries(&path, &["b.xml".into()]).unwrap();
        assert_no_stray_files("remove_entries");
        assert!(!has_entry(&path, "b.xml"));

        let skip: std::collections::HashSet<String> = ["c.xml".into()].into_iter().collect();
        rewrite_zip_skip_where(
            &path,
            &skip,
            |n| n == "d.xml",
            |_, _| b"<d2/>".to_vec(),
        )
        .unwrap();
        assert_no_stray_files("rewrite_zip_skip_where(change)");
        assert!(!has_entry(&path, "c.xml"));
        assert_eq!(crate::fixups::read_part_file(&path, "d.xml").unwrap(), b"<d2/>");

        // No-op rewrite_zip_skip_where must also leave zero temp files.
        rewrite_zip_skip_where(
            &path,
            &std::collections::HashSet::new(),
            |n| n == "d.xml",
            |_, b| b,
        )
        .unwrap();
        assert_no_stray_files("rewrite_zip_skip_where(noop)");
    }
}

#[cfg(test)]
#[test]
fn caller_names_keep_explicit_choices_and_do_not_grow_when_an_office_save_drops_hints() {
    const CHOICE: &str = r#"CHOOSE(1,INDIRECT("$A$1"),$A$1)"#;
    let write = |text: &str| {
        let mut xml = String::from("<workbook><definedNames>");
        append_user_name_xml(
            &mut xml, "", "Amount", None, text, false, &crate::FormulaNames::default(),
        ).unwrap();
        xml.push_str("</definedNames></workbook>");
        xml
    };
    for text in [
        CHOICE, r#"CHOOSE(1,INDIRECT("$A$1"),$B$2)"#, r#"INDIRECT("B2")"#,
        r#"SUM(A1:B2,$D4,F$5,First!$G$1,INDIRECT("A1"))"#,
        r#"IF("A1"="A1",OFFSET($B1,0,0),First!D5)"#, "SUM(A:A)+SUM(1:2)",
    ] {
        let xml = write(text);
        let roundtrip = &defined_names_xml(&xml)[0].2;
        assert_eq!(roundtrip, text);
        assert_eq!(write(roundtrip), xml);
    }
    let original = write("A1");
    let other = original.replace(NAME_ANCHORS_NS, "urn:foreign");
    let mut read = defined_names_xml(&other).remove(0).2;
    assert_eq!(read, CHOICE);
    for _ in 0..3 {
        let xml = write(&read);
        assert_eq!(xml.matches("CHOOSE(").count(), 1);
        assert!(!xml.contains(NAME_ANCHORS_NS));
        read = defined_names_xml(&xml).remove(0).2;
        assert_eq!(read, CHOICE);
    }
    // Older records only described the dollar signs, without a wrapper.
    let stamp = name_anchor_stamp("Amount", "!$B$2", "1,3");
    let old = format!(
        r#"<workbook><definedNames><definedName name="Amount" xmlns:c="{NAME_ANCHORS_NS}" c:relative="{stamp}:1,3">!$B$2</definedName></definedNames></workbook>"#
    );
    assert_eq!(defined_names_xml(&old)[0].2, "B2");
}

#[cfg(test)]
#[test]
fn caller_spill_name_without_hints_uses_the_same_fixed_cells_after_reopen() {
    use crate::{Sheet, Value, Workbook, formula, xlsx};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("caller-spill.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Other"));
    let raw = r#"SUM(_xlfn.ANCHORARRAY(CHOOSE(1,INDIRECT("$A$1"),$A$1)))"#;
    assert_eq!(crate::formula_from_ooxml(raw), "SUM($A$1#)");
    wb.names.push(("Amount".into(), None, raw.into()));
    wb.names_dirty = true;
    for (i, sheet) in wb.sheets.iter_mut().enumerate() {
        let f = format!("=SEQUENCE({})", i + 2);
        formula::set_formula(sheet, 0, 0, &f, formula::FValue::Empty);
        formula::set_formula(sheet, 3, 1, "=Amount", formula::FValue::Empty);
    }
    for step in 0..3 {
        if step == 1 {
            xlsx::save_atomic(&path, &wb).unwrap();
            wb = xlsx::load(&path).unwrap();
        } else {
            formula::recalc_all_force(&mut wb);
        }
        assert_eq!(wb.names[0].2, raw);
        assert_eq!(wb.sheet(0).value(3, 1), Value::Number(3.));
        assert_eq!(wb.sheet(1).value(3, 1), Value::Number(6.));
    }
}

#[cfg(test)]
#[test]
fn caller_name_size_is_checked_after_export_before_either_save_can_replace_the_file() {
    use crate::{xlsx, Workbook};
    let root = tempfile::tempdir().unwrap();
    let base = std::iter::repeat_n("A1", 247).collect::<Vec<_>>().join("+");
    let emitted = std::iter::repeat_n(r#"CHOOSE(1,INDIRECT("$A$1"),!$A$1)"#, 247)
        .collect::<Vec<_>>().join("+");
    // An external save can drop the hints but keep every CHOOSE. Restoring
    // just the empty sheet qualifiers also counts toward the export limit.
    let dropped = std::iter::repeat_n(r#"CHOOSE(1,INDIRECT("$A$1"),$A$1)"#, 249)
        .collect::<Vec<_>>().join("+");
    assert_eq!(dropped.len(), 7967);
    for patch in [false, true] {
        for length in [8191usize, 8192, 8216] {
            let path = root.path().join(format!("caller-{patch}-{length}.xlsx"));
            let mut w = Workbook::new_blank();
            xlsx::save_atomic(&path, &w).unwrap();
            if patch { w = xlsx::load(&path).unwrap(); }
            let before = std::fs::read(&path).unwrap();
            let text = if length == dropped.len() + 249 {
                dropped.clone()
            } else {
                format!("{base}+0.{}", "0".repeat(length - emitted.len() - 3))
            };
            w.names.push(("Amount".into(), None, text.clone()));
            w.names_dirty = true;
            w.dirty = true;
            let result = xlsx::save_atomic(&path, &w);
            if length == 8191 {
                result.unwrap();
                assert_eq!(xlsx::load(&path).unwrap().names[0].2, text);
            } else {
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains("8191") && err.contains("Amount"), "{err}");
                assert!(w.dirty && w.names_dirty && w.names[0].2 == text);
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn workbook_name_anchor_hints_are_local_and_require_an_exact_formula() {
    use crate::FormulaNames;
    let body = r#"IF("A1"="A1",SUM($A1:B$2),SUM('A1'!B1:C2))"#;
    let fixed = r#"IF("A1"="A1",SUM(CHOOSE(1,INDIRECT("$A$1:$B$2"),$A$1:$B$2)),SUM('A1'!B1:C2))"#;
    let names = FormulaNames::default();
    for pfx in ["", "cln:", "mc:"] {
        let mut xml = if pfx.is_empty() {
            "<workbook>".to_owned()
        } else {
            format!(r#"<{pfx}workbook xmlns:{}="urn:ss">"#, pfx.trim_end_matches(':'))
        };
        xml.push_str(&format!("<{pfx}definedNames>"));
        append_user_name_xml(&mut xml, pfx, "Mixed", None, body, false, &names).unwrap();
        append_user_name_xml(&mut xml, pfx, "Native", None, "SUM(!$A1:B$2)+!A1", false, &names).unwrap();
        append_user_name_xml(&mut xml, pfx, "Local", Some(0), "SUM(A1:B2)", false, &names).unwrap();
        append_user_name_xml(&mut xml, pfx, "Fixed", None, "SUM($A$1:$B$2)", true, &names).unwrap();
        xml.push_str(&format!("</{pfx}definedNames></{pfx}workbook>"));
        let (read, hidden) = defined_names_with_hidden_xml(&xml);
        assert_eq!(read.len(), 4, "{xml}");
        assert_eq!(read[0].2, body);
        assert_eq!(read[1].2, "SUM(!$A1:B$2)+!A1");
        assert_eq!(read[2].2, "SUM(A1:B2)");
        assert_eq!(read[3].2, "SUM($A$1:$B$2)");
        assert!(hidden.contains(&("fixed".into(), None)));
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let attributed: Vec<_> = name_entries(doc.root_element()).filter_map(|n|
            n.attributes().find(|a| a.namespace() == Some(NAME_ANCHORS_NS) && a.name() == "relative")
        ).collect();
        assert_eq!(attributed.len(), 2);
        let attr = attributed[0];
        let mut removed = xml.clone();
        removed.replace_range(attr.range(), "");
        for other in [
            removed,
            xml.replace(NAME_ANCHORS_NS, "urn:foreign"),
            xml.replace(attr.value(), "invalid:0,1"),
            xml.replace("Mixed", "Other"),
            xml.replace(r#"name="Mixed""#, r#"name="Mixed" localSheetId="0""#),
        ] {
            assert_eq!(defined_names_xml(&other)[0].2, fixed, "{other}");
        }
        let changed = xml.replace("$A$1", "$D$4");
        assert_eq!(defined_names_xml(&changed)[0].2, fixed.replace("$A$1", "$D$4"));
        let half = xml.replace("!$A$1", "!$D$4");
        assert_eq!(defined_names_xml(&half)[0].2, fixed.replace(",$A$1", ",$D$4"));
    }
}
