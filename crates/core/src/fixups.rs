//! 保存后的收尾修补：umya 会重写 drawing rels（丢掉图表关系）、
//! 把批注写到新路径（旧部件留成孤儿）、重复挂表格部件。
//!
//! 这里做两件事：
//! 1. 按基准文件把 drawing rels 里被改坏的关系改回去（图表 / 图片）；
//! 2. 删掉没有任何关系指向的表格、批注、图表部件（孤儿）。

use crate::xml_scope::UnqualifiedAttrs;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;


/// 包里有哪些部件（含暂存中的改动）
pub fn parts(path: &Path) -> Vec<String> {
    entries(path)
}

/// 一次写入多个部件
pub fn write_parts(path: &Path, items: &[(String, Vec<u8>)]) -> Result<()> {
    crate::patch::append_entries(path, items)
}

/// 默认元信息/关系部件的解压安全上限（64 MiB）
pub(crate) const MAX_META_PART_BYTES: u64 = 64 * 1024 * 1024;
/// 工作表与共享字符串等大型 XML 部件的解压安全上限（512 MiB）
pub(crate) const MAX_SHEET_PART_BYTES: u64 = 512 * 1024 * 1024;

/// 带防 zip 炸弹上限的安全读流：先核验头部声明大小，再用 `.take(cap + 1)` 防止伪造 header。
pub(crate) fn read_zip_entry_limited<R: Read>(
    entry: &mut zip::read::ZipFile<'_, R>,
    cap: u64,
) -> std::io::Result<Vec<u8>> {
    if entry.size() > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("ZIP 部件解压大小超出安全上限（{} > {} 字节）", entry.size(), cap),
        ));
    }
    let init_cap = (entry.size() as usize).min(cap as usize).min(4 * 1024 * 1024);
    let mut buf = Vec::with_capacity(init_cap);
    entry.take(cap.saturating_add(1)).read_to_end(&mut buf)?;
    if (buf.len() as u64) > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("ZIP 部件实际解压内容超出安全上限（> {} 字节）", cap),
        ));
    }
    Ok(buf)
}

pub(crate) fn read_zip_entry_string_limited<R: Read>(
    entry: &mut zip::read::ZipFile<'_, R>,
    cap: u64,
) -> std::io::Result<String> {
    let bytes = read_zip_entry_limited(entry, cap)?;
    String::from_utf8(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// 按名读取已打开包内的部件（带解压上限）；缺失、超限或读失败均返回 `None`（调用方跳过该部件）。
pub(crate) fn read_zip_part_limited<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
    cap: u64,
) -> Option<Vec<u8>> {
    let mut entry = zip.by_name(name).ok()?;
    read_zip_entry_limited(&mut entry, cap).ok()
}

/// The first `limit` bytes of a part, without unpacking the rest.
pub(crate) fn read_zip_head<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
    limit: usize,
) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    zip.by_name(name).ok()?.take(limit as u64).read_to_end(&mut head).ok()?;
    Some(head)
}

/// [`read_zip_part_limited`] 的 UTF-8 文本版。
pub(crate) fn read_zip_part_string_limited<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
    cap: u64,
) -> Option<String> {
    let mut entry = zip.by_name(name).ok()?;
    read_zip_entry_string_limited(&mut entry, cap).ok()
}

/// 打开路径上按部件选择上限：承载数据的透视缓存/透视表、批注与外部链接缓存沿用 512 MiB，
/// 其余元信息部件 64 MiB。
pub(crate) fn open_part_cap(name: &str) -> u64 {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("xl/worksheets/") && !lower.contains("/_rels/")
        || lower == "xl/sharedstrings.xml"
        || lower == "xl/sharedstrings.bin"
        || lower.contains("pivotcachedefinition")
        || lower.contains("pivotcacherecords")
        || lower.starts_with("xl/pivottables/") && !lower.contains("/_rels/")
        || lower.starts_with("xl/externallinks/") && !lower.contains("/_rels/")
        || (lower.contains("comments") || lower.contains("threadedcomment")) && !lower.ends_with(".rels")
    {
        MAX_SHEET_PART_BYTES
    } else {
        MAX_META_PART_BYTES
    }
}

/// 只读磁盘上的包，不看暂存（用于读"基准文件"，那是另一个文件）
pub fn read_part_file(path: &Path, name: &str) -> Option<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
    let mut f = zip.by_name(name).ok()?;
    read_zip_entry_limited(&mut f, MAX_SHEET_PART_BYTES).ok()
}

pub fn read_part(path: &Path, name: &str) -> Option<Vec<u8>> {
    if let Some(v) = crate::patch::staged_at(path, name) {
        return v;
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
    let mut f = zip.by_name(name).ok()?;
    read_zip_entry_limited(&mut f, MAX_SHEET_PART_BYTES).ok()
}

/// 包内全部条目名（含暂存），供需要按后缀扫描的调用方使用
pub fn entries_of(path: &Path) -> Vec<String> {
    entries(path)
}

fn entries(path: &Path) -> Vec<String> {
    let deleted = crate::patch::staged_deleted_at(path);
    let mut list: Vec<String> = match std::fs::File::open(path).ok().and_then(|f| zip::ZipArchive::new(f).ok()) {
        Some(mut zip) => (0..zip.len())
            .filter_map(|i| zip.by_index_raw(i).ok().and_then(|e| e.name().ok().map(|n| n.into_owned())))
            .filter(|n| !deleted.contains(n))
            .collect(),
        None => Vec::new(),
    };
    // 暂存里的改动还没落盘，这里要一并算上
    for n in crate::patch::staged_names_at(path) {
        if !list.contains(&n) {
            list.push(n);
        }
    }
    list
}


/// 把 drawing rels 里被改坏或丢掉的关系按基准文件改回来，新文件多出的关系保留。
pub fn fix_drawing_rels(path: &Path, base: &Path) -> Result<Vec<String>> {
    use crate::package_rels as rels;
    let mut fixed = Vec::new();
    if !base.exists() {
        return Ok(fixed);
    }
    for name in entries(path) {
        if !name.starts_with("xl/drawings/_rels/") || !name.ends_with(".rels") {
            continue;
        }
        let Some(old) = read_part_file(base, &name) else { continue };
        let old = rels::list(&crate::xlsx::patch_xml_text(&old, &name)?);
        let new = rels::require(path, &name)?;
        let current = rels::parse(&new)?;
        let lost: Vec<_> = old.into_iter().filter(|rel| !current.contains(rel)).collect();
        if lost.is_empty() {
            continue;
        }
        let rest = rels::remove(&new, |rel| lost.iter().any(|old| old.id == rel.id))?.unwrap_or(new);
        crate::patch::append_entry(path, &name, rels::append(&rest, &lost)?.as_bytes())?;
        fixed.push(format!("{name}（补回 {} 条关系）", lost.len()));
    }
    Ok(fixed)
}


#[cfg(test)]
pub(crate) const RAW_SHEET_MIN_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn can_restore_sheet_xml(sheet: &crate::model::Sheet) -> bool {
    !(sheet.cell_data_needs_save()
        || sheet.styles_dirty
        || sheet.row_styles_dirty
        || sheet.col_styles_dirty
        || !sheet.style_edits.is_empty()
        || sheet.merges_dirty
        || sheet.cf_dirty
        || sheet.dv_dirty
        || sheet.notes_dirty
        || sheet.freeze_dirty
        || sheet.filter_dirty
        || sheet.page_dirty
        || sheet.charts_dirty
        || sheet
            .source_cells
            .as_ref()
            .is_some_and(|s| s.rich_vm != sheet.rich_vm))
}


/// 工作表名字与顺序没变时，workbook.xml / workbook.xml.rels 整段用基准的。
///
/// umya 重写工作簿骨架时会丢掉 definedNames、pivotCaches、外部连接这些东西，
/// 而透视表、打印区域都靠它们；丢一个 Excel 就拒收整个文件。
pub fn restore_workbook_skeleton(path: &Path, base: &Path, wb: &crate::model::Workbook) -> Result<bool> {
    if !base.exists() {
        return Ok(false);
    }
    let mut base_xml = match read_part_file(base, "xl/workbook.xml").and_then(|b| String::from_utf8(b).ok()) {
        Some(v) => v,
        None => return Ok(false),
    };
    let mut base_names: Vec<String> = Vec::new();
    let mut rest = base_xml.as_str();
    while let Some(i) = rest.find("<sheet ") {
        rest = &rest[i + 7..];
        let end = match rest.find('>') {
            Some(e) => e,
            None => break,
        };
        let tag = &rest[..end];
        if let Some(p) = tag.find("name=\"") {
            let after = &tag[p + 6..];
            if let Some(q) = after.find('"') {
                base_names.push(crate::model::xml_unescape(&after[..q]));
            }
        }
    }
    let here: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    if here != base_names {
        return Ok(false);
    }
    // Name/page edits affect only definedNames. Overlay that section while
    // retaining unrelated workbook extensions, pivot caches and properties.
    if wb.names_dirty || wb.sheets.iter().any(|s| s.page_dirty) {
        let current = read_part(path, "xl/workbook.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .ok_or_else(|| anyhow::anyhow!("无法读取已修改的工作簿名称"))?;
        let names = defined_names_span(&current).map(|(a, b)| &current[a..b]).unwrap_or("");
        if let Some((a, b)) = defined_names_span(&base_xml) {
            base_xml.replace_range(a..b, names);
        } else if !names.is_empty() {
            if let Some(i) = base_xml.find("</sheets>") {
                base_xml.insert_str(i + "</sheets>".len(), names);
            }
        }
    }
    let mut pending: Vec<(String, Vec<u8>)> = vec![("xl/workbook.xml".to_string(), base_xml.into_bytes())];
    if let Some(rels) = read_part_file(base, "xl/_rels/workbook.xml.rels") {
        pending.push(("xl/_rels/workbook.xml.rels".to_string(), rels));
    }
    crate::patch::append_entries(path, &pending)?;
    Ok(true)
}

fn defined_names_span(xml: &str) -> Option<(usize, usize)> {
    let start = xml.find("<definedNames")?;
    let head_end = start + xml[start..].find('>')? + 1;
    let end = if xml[start..head_end].ends_with("/>") {
        head_end
    } else {
        head_end + xml[head_end..].find("</definedNames>")? + "</definedNames>".len()
    };
    Some((start, end))
}


const TYPES_PART: &str = "[Content_Types].xml";
pub(crate) const TYPES_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";

pub(crate) fn types_document(xml: &str) -> Result<roxmltree::Document<'_>> {
    let doc = roxmltree::Document::parse(xml)?;
    anyhow::ensure!(
        doc.root_element().has_tag_name((TYPES_NS, "Types")),
        "{TYPES_PART} 缺少包内容类型命名空间的 Types 根元素"
    );
    Ok(doc)
}

/// 只在 Types 的直接子节点中删除完整声明。成对标签、属性顺序及引号都不改变边界。
pub(crate) fn remove_overrides(xml: &str, remove: impl Fn(&str, &str) -> bool) -> Result<(String, usize)> {
    let doc = types_document(xml)?;
    let mut out = String::new();
    let mut cursor = 0;
    let mut count = 0;
    for node in doc.root_element().children().filter(|n| n.has_tag_name((TYPES_NS, "Override"))) {
        let Some(part) = node.unqualified_attr("PartName").and_then(|name| name.strip_prefix('/')) else { continue };
        if !part.is_empty() && remove(part, node.unqualified_attr("ContentType").unwrap_or("")) {
            let range = node.range();
            out.push_str(&xml[cursor..range.start]);
            cursor = range.end;
            count += 1;
        }
    }
    out.push_str(&xml[cursor..]);
    Ok((out, count))
}

/// 复用父节点的词法前缀。参数为不带前导 / 的包内路径，按输入顺序添加。
pub(crate) fn append_content_types<'a>(
    xml: &str,
    default: Option<(&str, &str)>,
    overrides: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<Option<String>> {
    use crate::xml_text::attr;
    let doc = types_document(xml)?;
    let root = doc.root_element();
    let prefix = crate::xml_scope::tag_prefix(&xml[root.range()]);
    let mut added = String::new();
    if let Some((ext, ty)) = default {
        let found = root.children().find(|n| n.has_tag_name((TYPES_NS, "Default"))
            && n.unqualified_attr("Extension").is_some_and(|name| name.eq_ignore_ascii_case(ext)));
        if let Some(old) = found {
            anyhow::ensure!(old.unqualified_attr("ContentType") == Some(ty), "{ext} 的默认内容类型冲突");
        } else {
            added.push_str(&format!("<{prefix}Default Extension=\"{}\" ContentType=\"{}\"/>", attr(ext), attr(ty)));
        }
    }
    let mut known = HashMap::new();
    for node in root.children().filter(|n| n.has_tag_name((TYPES_NS, "Override"))) {
        if let Some(part) = node.unqualified_attr("PartName").and_then(|name| name.strip_prefix('/')) {
            known.insert(part.to_ascii_lowercase(), node.unqualified_attr("ContentType").unwrap_or(""));
        }
    }
    for (part, ty) in overrides {
        anyhow::ensure!(!part.is_empty() && !part.starts_with('/'),
            "内容类型需要包内相对路径，不能使用空路径或前导斜杠：{part}");
        if let Some(old) = known.insert(part.to_ascii_lowercase(), ty) {
            anyhow::ensure!(old == ty, "部件 {part} 的内容类型冲突");
        } else {
            added.push_str(&format!("<{prefix}Override PartName=\"/{}\" ContentType=\"{}\"/>", attr(part), attr(ty)));
        }
    }
    if added.is_empty() { Ok(None) } else { crate::patch::append_to_node(xml, root, &added).map(Some) }
}

/// 同时考虑暂存中的新增和删除。保留真实 ZIP 名或按 URI 解码后仍能匹配的声明。
pub fn prune_content_types(path: &Path) -> Result<usize> {
    let names: HashSet<String> = crate::patch::stage_entries_checked(path)?
        .into_iter()
        .map(|n| n.trim_start_matches('/').to_ascii_lowercase())
        .collect();
    if !names.contains("[content_types].xml") {
        return Ok(0);
    }
    let bytes = crate::patch::stage_read_part(path, TYPES_PART)
        .ok_or_else(|| anyhow::anyhow!("读取 {TYPES_PART} 失败"))?;
    let xml = crate::xlsx::patch_xml_text(&bytes, TYPES_PART)?;
    let (out, removed) = remove_overrides(&xml, |part, _| !contains_declared_part(&names, part))?;
    if removed != 0 {
        crate::patch::append_entry(path, TYPES_PART, out.as_bytes())?;
    }
    Ok(removed)
}

/// 重算 styles.xml 里各容器的 count 属性。
///
/// 我们补 dxf 时是往后追加的，count 没跟着变；Excel 对不上就判文件损坏。
pub fn normalize_styles_counts(path: &Path) -> Result<bool> {
    let Some(xml) = read_part(path, "xl/styles.xml").and_then(|b| String::from_utf8(b).ok()) else {
        return Ok(false);
    };
    let groups: [(&str, &[&str]); 9] = [
        ("numFmts", &["numFmt"]),
        ("fonts", &["font"]),
        ("fills", &["fill"]),
        ("borders", &["border"]),
        ("cellStyleXfs", &["xf"]),
        ("cellXfs", &["xf"]),
        ("cellStyles", &["cellStyle"]),
        ("dxfs", &["dxf"]),
        ("tableStyles", &["tableStyle"]),
    ];
    let mut out = xml;
    let mut changed = false;
    for (group, kids) in groups {
        let open = format!("<{group}");
        let Some(start) = out.find(&open) else { continue };
        let Some(gt) = out[start..].find('>').map(|i| start + i) else { continue };
        let open_tag = out[start..gt + 1].to_string();
        if open_tag.ends_with("/>") {
            continue;
        }
        let close = format!("</{group}>");
        let Some(cend) = out[start..].find(&close).map(|i| start + i) else { continue };
        let body = out[gt + 1..cend].to_string();
        let mut n = 0usize;
        for k in kids {
            let pat = format!("<{k}");
            let mut from = 0usize;
            while let Some(i) = body[from..].find(&pat) {
                let idx = from + i;
                let next = body[idx + pat.len()..].chars().next().unwrap_or(' ');
                if matches!(next, '>' | ' ' | '/' | '\r' | '\n') {
                    n += 1;
                }
                from = idx + pat.len();
            }
        }
        let new_tag = match open_tag.find("count=\"") {
            Some(p) => {
                let after = &open_tag[p + 7..];
                let q = after.find('"').unwrap_or(after.len());
                format!("{}count=\"{}\"{}", &open_tag[..p], n, &after[(q + 1).min(after.len())..])
            }
            None => {
                let mut t = open_tag.clone();
                let at = t.len() - 1;
                t.insert_str(at, &format!(" count=\"{n}\""));
                t
            }
        };
        if new_tag != open_tag {
            out = format!("{}{}{}", &out[..start], new_tag, &out[gt + 1..]);
            changed = true;
        }
    }
    if changed {
        crate::patch::append_entry(path, "xl/styles.xml", out.as_bytes())?;
    }
    Ok(changed)
}


/// 只把单元格数据换进去，工作表其余骨架沿用基准。
///
/// umya 重写整张表时会丢 <sheetPr>、绘图引用、扩展区等；这里保留基准的
/// 头尾，只替换 <sheetData>，改动最小、保真度最高。
pub fn merge_sheet_data(path: &Path, base: &Path, wb: &crate::model::Workbook) -> Result<Vec<String>> {
    if !base.exists() {
        return Ok(Vec::new());
    }
    let base_targets = crate::patch::sheet_targets(base)?;
    let new_targets = crate::patch::sheet_targets(path)?;
    let mut pending: Vec<(String, Vec<u8>)> = Vec::new();
    let mut done = Vec::new();

    for sheet in wb.sheets.iter() {
        // 只处理"单纯改了单元格"的表；批注/条件格式/合并等改动由各自的补丁负责，
        // 混在一起会被基准骨架覆盖掉
        let plain_edit = sheet.cell_data_needs_save()
            && !sheet.notes_dirty
            && !sheet.cf_dirty
            && !sheet.dv_dirty
            && !sheet.merges_dirty
            && !sheet.charts_dirty;
        if !plain_edit {
            continue;
        }
        let (Some(bpart), Some(npart)) = (base_targets.get(&sheet.name), new_targets.get(&sheet.name))
        else {
            continue;
        };
        let (Some(bxml), Some(nxml)) = (
            read_part_file(base, bpart).and_then(|b| String::from_utf8(b).ok()),
            read_part(path, npart).and_then(|b| String::from_utf8(b).ok()),
        ) else {
            continue;
        };
        let (Some(b_start), Some(b_end)) = (bxml.find("<sheetData"), bxml.find("</sheetData>")) else {
            continue;
        };
        let (Some(n_start), Some(n_end)) = (nxml.find("<sheetData"), nxml.find("</sheetData>")) else {
            continue;
        };
        let b_end = b_end + "</sheetData>".len();
        let n_end = n_end + "</sheetData>".len();
        let mut head = if sheet.source_needs_dom_repair {
            crate::patch::layout_xml::repair_column_bounds(&bxml[..b_start])?
        } else {
            bxml[..b_start].to_owned()
        };
        if sheet.col_styles_dirty {
            if let (Some(ns_c), Some(ne_c)) = (nxml[..n_start].find("<cols"), nxml[..n_start].find("</cols>")) {
                let ncol = &nxml[ns_c..ne_c + "</cols>".len()];
                if let (Some(hs_c), Some(he_c)) = (head.find("<cols"), head.find("</cols>")) {
                    head.replace_range(hs_c..he_c + "</cols>".len(), ncol);
                } else {
                    head.push_str(ncol);
                }
            }
        }
        // dimension 用新算出来的（行列范围可能变了）
        let new_head = &nxml[..n_start];
        if let (Some(ns), Some(hs)) = (
            crate::patch::find_exact_open_tag(new_head, "<dimension"),
            crate::patch::find_exact_open_tag(&head, "<dimension"),
        ) {
            if let (Some(ne), Some(he)) = (
                crate::patch::xml_element_end(new_head, ns, "</dimension>"),
                crate::patch::xml_element_end(&head, hs, "</dimension>"),
            ) {
                head.replace_range(hs..he, &new_head[ns..ne]);
            }
        }
        // The writer already produced the right worksheet when only cell data
        // changed and the surrounding XML matches. Keep that compressed entry.
        if head != new_head || bxml[b_end..] != nxml[n_end..] {
            let merged = format!("{}{}{}", head, &nxml[n_start..n_end], &bxml[b_end..]);
            pending.push((npart.clone(), merged.into_bytes()));
        }
        done.push(sheet.name.clone());
    }

    if !pending.is_empty() {
        crate::patch::append_entries(path, &pending)?;
    }
    Ok(done)
}


/// 内容类型以基准为准重建：只保留实际存在的部件。
///
/// 归位后部件路径和 umya 写的那套对不上，CT 里就会缺 Override，
/// 工作表退回 Default(xml) → Excel 认为类型非法、拒收。
pub fn rebuild_content_types(path: &Path, base: &Path) -> Result<bool> {
    if !base.exists() {
        return Ok(false);
    }
    let (Some(bct), Some(oct)) = (
        read_part_file(base, "[Content_Types].xml").and_then(|b| String::from_utf8(b).ok()),
        read_part(path, "[Content_Types].xml").and_then(|b| String::from_utf8(b).ok()),
    ) else {
        return Ok(false);
    };
    let names: std::collections::HashSet<String> = entries(path).into_iter().collect();
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
    );
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push_overrides = |src: &str, out: &mut String, seen: &mut std::collections::HashSet<String>| {
        let mut rest = src;
        while let Some(i) = crate::patch::find_exact_open_tag(rest, "<Override") {
            rest = &rest[i..];
            let Some(end) = crate::patch::xml_element_end(rest, 0, "</Override>") else {
                break;
            };
            let tag = &rest[..end];
            let name = tag
                .find("PartName=\"")
                .map(|p| {
                    let after = &tag[p + 10..];
                    after.split('"').next().unwrap_or("").trim_start_matches('/').to_string()
                })
                .unwrap_or_default();
            let ct = tag
                .find("ContentType=\"")
                .map(|p| {
                    let after = &tag[p + 13..];
                    after.split('"').next().unwrap_or("").to_string()
                })
                .unwrap_or_default();
            if !name.is_empty() && names.contains(&name) && seen.insert(name.clone()) {
                out.push_str(&format!(
                    "<Override PartName=\"/{name}\" ContentType=\"{ct}\"/>"
                ));
            }
            rest = &rest[end..];
        }
    };
    // 默认项：以基准为主，补上输出里独有扩展名
    for tag in ["Default"] {
        let mut rest = bct.as_str();
        while let Some(i) = crate::patch::find_exact_open_tag(rest, &format!("<{tag}")) {
            rest = &rest[i..];
            let Some(end) = crate::patch::xml_element_end(rest, 0, &format!("</{tag}>")) else {
                break;
            };
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        }
    }
    push_overrides(&bct, &mut out, &mut seen);
    push_overrides(&oct, &mut out, &mut seen);
    out.push_str("</Types>");
    crate::patch::append_entry(path, "[Content_Types].xml", out.as_bytes())?;
    Ok(true)
}


/// 工作表用了共享字符串（t="s"）就必须有 sharedStrings 关系。
///
/// 骨架沿用基准时，基准用的是内联字符串、没有这条关系；
/// 而改写过的表按共享字符串写，缺关系 Excel 解析不出来，整包拒收。
pub fn ensure_shared_strings_rel(path: &Path) -> Result<bool> {
    let names: std::collections::HashSet<String> = entries(path).into_iter().collect();
    if !names.contains("xl/sharedStrings.xml") {
        return Ok(false);
    }
    use crate::package_rels as rels;
    let Some(xml) = rels::read(path, rels::WORKBOOK)? else { return Ok(false) };
    let link = |id| rels::Rel::office(id, "sharedStrings", "sharedStrings.xml");
    let Some(out) = rels::ensure_type(&xml, "sharedStrings", link)? else { return Ok(false) };
    crate::patch::append_entry(path, rels::WORKBOOK, out.as_bytes())?;
    Ok(true)
}

/// 绘图里的非法属性值清理：umya 会写出 prst=""（空预设形状），Excel 判非法。
pub fn sanitize_drawings(path: &Path) -> Result<Vec<String>> {
    let mut fixed = Vec::new();
    for name in entries(path) {
        if !name.starts_with("xl/") || !name.contains("/drawings/") || !name.ends_with(".xml") {
            continue;
        }
        let Some(xml) = read_part(path, &name).and_then(|b| String::from_utf8(b).ok()) else {
            continue;
        };
        if !xml.contains("prst=\"\"") && !xml.contains("prstGeom prst=\"\"") {
            continue;
        }
        let fixed_xml = xml.replace("prst=\"\"", "prst=\"rect\"");
        crate::patch::append_entry(path, &name, fixed_xml.as_bytes())?;
        fixed.push(name);
    }
    Ok(fixed)
}

/// 取出某个标签对应的完整片段（含自闭合）
fn take_element(xml: &str, tag: &str) -> Option<String> {
    // 按完整标签名找起点（避免 legacyDrawing 命中 legacyDrawingHF）
    let pat = format!("<{tag}");
    let mut start = None;
    let mut from = 0usize;
    while let Some(i) = xml[from..].find(&pat) {
        let at = from + i + pat.len();
        match xml[at..].chars().next() {
            Some(' ') | Some('/') | Some('>') | Some('\r') | Some('\n') => {
                start = Some(from + i);
                break;
            }
            _ => from = at,
        }
    }
    let start = start?;
    let rest = &xml[start..];
    let head_end = rest.find('>')?;
    if rest[..=head_end].ends_with("/>") {
        return Some(rest[..=head_end].to_string());
    }
    let close = format!("</{tag}>");
    let end = rest.find(&close)?;
    Some(rest[..end + close.len()].to_string())
}

/// umya 重写工作表时会丢掉 <drawing>/<tableParts>/<pivotTable> 这些「引用元素」，
/// 部件和关系都在、表里却没指过去 —— Excel 直接判包损坏。这里按基准补回来。
/// 标签名必须完整匹配：`<legacyDrawing` 不能命中 `<legacyDrawingHF`
fn has_tag(xml: &str, tag: &str) -> bool {
    let pat = format!("<{tag}");
    let mut from = 0usize;
    while let Some(i) = xml[from..].find(&pat) {
        let at = from + i + pat.len();
        match xml[at..].chars().next() {
            Some(' ') | Some('/') | Some('>') | Some('\r') | Some('\n') => return true,
            _ => from = at,
        }
    }
    false
}

pub fn restore_sheet_refs(path: &Path, base: &Path) -> Result<Vec<String>> {
    if !base.exists() {
        return Ok(Vec::new());
    }
    let base_targets = crate::patch::sheet_targets(base)?;
    let new_targets = crate::patch::sheet_targets(path)?;
    let order = [
        "drawing",
        "legacyDrawing",
        "legacyDrawingHF",
        "picture",
        "oleObjects",
        "controls",
        "tableParts",
        "extLst",
    ];
    let mut pending: Vec<(String, Vec<u8>)> = Vec::new();
    let mut log = Vec::new();

    for (sheet, base_part) in base_targets.iter() {
        let Some(new_part) = new_targets.get(sheet) else { continue };
        let Some(base_xml) = read_part_file(base, base_part).and_then(|b| String::from_utf8(b).ok()) else {
            continue;
        };
        let Some(mut new_xml) = read_part(path, new_part).and_then(|b| String::from_utf8(b).ok()) else {
            continue;
        };
        // pivotTable 元素不是尾部元素，单独处理
        let mut add = String::new();
        let mut added = 0usize;
        for tag in order {
            if has_tag(&new_xml, tag) {
                continue;
            }
            if let Some(frag) = take_element(&base_xml, tag) {
                add.push_str(&frag);
                added += 1;
            }
        }
        if let Some(close) = new_xml.rfind("</worksheet>") {
            if added > 0 {
                new_xml.insert_str(close, &add);
            }
        }
        // pivotTable：基准里每个 <pivotTable r:id> 都补回去（放在 tableParts 之前）
        let mut piv = String::new();
        let mut rest = base_xml.as_str();
        while let Some(pos) = rest.find("<pivotTable ") {
            let end = rest[pos..].find("/>").map(|e| pos + e + 2).unwrap_or(rest.len());
            let frag = &rest[pos..end];
            let id = frag
                .find("r:id=\"")
                .and_then(|i| frag[i + 6..].find('"').map(|q| frag[i + 6..i + 6 + q].to_string()));
            if let Some(id) = id {
                if !new_xml.contains(&format!("r:id=\"{id}\"")) {
                    piv.push_str(frag);
                    added += 1;
                }
            }
            rest = &rest[end.min(rest.len())..];
        }
        if !piv.is_empty() {
            if let Some(pos) = new_xml.find("<tableParts")
                .or_else(|| new_xml.rfind("</worksheet>"))
            {
                new_xml.insert_str(pos, &piv);
            }
        }
        if added > 0 {
            pending.push((new_part.clone(), new_xml.into_bytes()));
            log.push(format!("{sheet}: 补回 {added} 个引用元素"));
        }
    }
    crate::patch::append_entries(path, &pending)?;
    Ok(log)
}


/// 补齐内容类型：从基准文件把缺的 Default（按扩展名）和 Override（按部件）抄过来。
/// 少一条 Excel 就判整个包损坏（WPS 不校验，所以能开）。
pub fn ensure_content_types(path: &Path, base: &Path) -> Result<Vec<String>> {
    let Some(base_ct) = read_part_file(base, "[Content_Types].xml").and_then(|b| String::from_utf8(b).ok()) else {
        return Ok(Vec::new());
    };
    let Some(new_ct) = read_part(path, "[Content_Types].xml").and_then(|b| String::from_utf8(b).ok()) else {
        return Ok(Vec::new());
    };
    let parts = entries(path);
    let mut add = String::new();
    let mut added = 0usize;

    // 1) Default：按扩展名
    let mut rest = base_ct.as_str();
    while let Some(pos) = rest.find("<Default") {
        let end = rest[pos..].find("/>").map(|e| pos + e + 2).unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if let Some(ext) = tag
            .find("Extension=\"")
            .and_then(|i| tag[i + 11..].find('"').map(|q| tag[i + 11..i + 11 + q].to_string()))
        {
            let pat = format!("Extension=\"{ext}\"");
            if !new_ct.contains(&pat) && !add.contains(&pat) {
                add.push_str(tag);
                added += 1;
            }
        }
        rest = &rest[end.min(rest.len())..];
    }

    // 2) Override：只补「新包里存在但没声明」的部件
    let mut rest = base_ct.as_str();
    while let Some(pos) = rest.find("<Override") {
        let end = rest[pos..].find("/>").map(|e| pos + e + 2).unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if let Some(part) = tag
            .find("PartName=\"")
            .and_then(|i| tag[i + 10..].find('"').map(|q| tag[i + 10..i + 10 + q].to_string()))
        {
            let name = part.trim_start_matches('/').to_string();
            let exists = parts.iter().any(|p| p == &name);
            let declared = new_ct.contains(&format!("PartName=\"{part}\""));
            // 不能因为存在同扩展名的 Default 就跳过 Override：Default 的
            // `xml -> application/xml` 不是 worksheet/chart 的具体类型，
            // 少这一条 Excel 会判整包损坏（WPS 不校验，照样能开）。
            if exists && !declared {
                add.push_str(tag);
                added += 1;
            }
        }
        rest = &rest[end.min(rest.len())..];
    }

    if added == 0 {
        return Ok(Vec::new());
    }
    let merged = new_ct.replacen("</Types>", &format!("{add}</Types>"), 1);
    crate::patch::append_entry(path, "[Content_Types].xml", merged.as_bytes())?;
    Ok(vec![format!("[Content_Types] 补 {added} 条声明")])
}


/// 严格解析 `.rels`；解析失败或关系缺少目标时返回 `Err`，供孤立媒体裁剪保守中止。
fn parse_rels_strict(xml: &str) -> Result<Vec<crate::package_rels::Rel>> {
    let doc = roxmltree::Document::parse(xml)?;
    crate::package_rels::elements(&doc)?
        .map(|node| {
            anyhow::ensure!(node.unqualified_attr("Target").is_some(), "Relationship element missing Target attribute");
            Ok(crate::package_rels::Rel::read(node))
        })
        .collect()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 对 OOXML `.rels` 的 URI 百分号编码（如 `%20`、`%26`、`%E5%85%AC%E5%8F%B8`）做 UTF-8 解码，
/// 非法 `%` 序列与非 UTF-8 字节原样保留，绝不 panic。
pub(crate) fn contains_declared_part(names: &HashSet<String>, part: &str) -> bool {
    names.contains(&part.to_ascii_lowercase())
        || (part.contains('%') && names.contains(&percent_decode_uri(part).to_ascii_lowercase()))
}

pub(crate) fn percent_decode_uri(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut raw: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            raw.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        raw.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(raw) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

fn collect_rel_target_variants(rels_part: &str, raw_target: &str, referenced: &mut HashSet<String>) {
    let norm = raw_target.trim().replace('\\', "/");
    if norm.is_empty() {
        return;
    }
    let mut record = |candidate: &str| {
        if !candidate.is_empty() {
            referenced.insert(resolve_target(rels_part, candidate).to_ascii_lowercase());
        }
    };
    record(&norm);
    let no_frag = norm.split_once('#').map_or(norm.as_str(), |(p, _)| p);
    if no_frag != norm {
        record(no_frag);
    }
    let decoded_full = percent_decode_uri(no_frag);
    if decoded_full != no_frag {
        record(&decoded_full);
    }
    // 同步按段解码（同时兼容字面 `%2F`、大小写 `_rels/` 与标准路径分隔符）
    let mut dir_parts = if no_frag.starts_with('/') {
        Vec::new()
    } else {
        let lower_rels = rels_part.to_ascii_lowercase();
        let dir = lower_rels
            .rfind("_rels/")
            .map(|idx| &rels_part[..idx])
            .unwrap_or("");
        split_path(dir)
    };
    for seg in no_frag.split('/').filter(|s| !s.is_empty()) {
        let dec_seg = percent_decode_uri(seg);
        match dec_seg.as_str() {
            ".." => {
                dir_parts.pop();
            }
            "." => {}
            other => dir_parts.push(other.to_owned()),
        }
    }
    if !dir_parts.is_empty() {
        referenced.insert(dir_parts.join("/").to_ascii_lowercase());
    }
}

/// 阶段感知孤立媒体清理：严格 XML 解析当前暂存包内全部 `.rels` 文件收集所有被引用的目标路径
/// （含 XML 实体解码与 URI 百分号解码），仅移除 `xl/media/` 下零引用的冗余媒体部件；
/// 若任意 `.rels` 读取或解析失败则保守中止本次清理，绝不误删活媒体。
pub(crate) fn prune_orphan_media_staged(path: &Path) -> Result<Vec<String>> {
    let all = crate::patch::stage_entries(path);
    let media_parts: Vec<String> = all
        .iter()
        .filter(|n| n.to_ascii_lowercase().starts_with("xl/media/") && !n.ends_with('/'))
        .cloned()
        .collect();
    if media_parts.is_empty() {
        return Ok(Vec::new());
    }
    let mut referenced: HashSet<String> = HashSet::new();
    for rels_part in all
        .iter()
        .filter(|n| n.to_ascii_lowercase().ends_with(".rels"))
    {
        let Some(bytes) = crate::patch::stage_read_part(path, rels_part) else {
            return Ok(Vec::new());
        };
        let Ok(xml) = crate::xlsx::patch_xml_text(&bytes, rels_part) else {
            return Ok(Vec::new());
        };
        let Ok(rels) = parse_rels_strict(&xml) else {
            return Ok(Vec::new());
        };
        for rel in rels {
            if rel.external {
                continue;
            }
            collect_rel_target_variants(rels_part, &rel.target, &mut referenced);
        }
    }
    let removed: Vec<String> = media_parts
        .into_iter()
        .filter(|m| !referenced.contains(&m.to_ascii_lowercase()))
        .collect();
    if !removed.is_empty() {
        crate::patch::remove_entries(path, &removed)?;
    }
    Ok(removed)
}

// ---------------- 工作表关系迁移 ----------------

fn split_path(p: &str) -> Vec<String> {
    p.split('/').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect()
}

/// 把 rels 里的相对 Target 解析成包内绝对路径
pub fn resolve_target(rels_name: &str, target: &str) -> String {
    let dir = rels_name.rsplit_once("_rels/").map(|(d, _)| d).unwrap_or("");
    let mut parts = if target.starts_with('/') { Vec::new() } else { split_path(dir) };
    for seg in split_path(target) {
        match seg.as_str() {
            ".." => {
                parts.pop();
            }
            "." => {}
            other => parts.push(other.to_string()),
        }
    }
    parts.join("/")
}

/// 从某个目录出发，算出到目标部件的相对路径
pub(crate) fn relative_to(from_rels: &str, abs: &str) -> String {
    let dir = from_rels.rsplit_once("_rels/").map(|(d, _)| d).unwrap_or("");
    let from: Vec<String> = split_path(dir);
    let to: Vec<String> = split_path(abs);
    let mut common = 0;
    while common < from.len() && common < to.len() && from[common] == to[common] {
        common += 1;
    }
    let mut out: Vec<String> = vec!["..".to_string(); from.len() - common];
    out.extend(to[common..].iter().cloned());
    if out.is_empty() {
        ".".to_string()
    } else {
        out.join("/")
    }
}


fn xml_tag_attr_value<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let kb = key.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if bytes[i..].starts_with(kb) {
                let mut j = i + kb.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'=') {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if let Some(&q @ (b'"' | b'\'')) = bytes.get(j) {
                        let vstart = j + 1;
                        if let Some(rel) = bytes[vstart..].iter().position(|&b| b == q) {
                            return Some(&tag[vstart..vstart + rel]);
                        }
                    }
                }
            }
        } else if matches!(bytes[i], b'"' | b'\'') {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
        }
        i += 1;
    }
    None
}

fn set_xml_tag_attr(tag: &mut String, key: &str, val: &str) {
    let bytes = tag.as_bytes();
    let kb = key.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if bytes[i..].starts_with(kb) {
                let mut j = i + kb.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'=') {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if let Some(&q @ (b'"' | b'\'')) = bytes.get(j) {
                        let vstart = j + 1;
                        if let Some(rel) = bytes[vstart..].iter().position(|&b| b == q) {
                            tag.replace_range(vstart..vstart + rel, val);
                            return;
                        }
                    }
                }
            }
        } else if matches!(bytes[i], b'"' | b'\'') {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
        }
        i += 1;
    }
    if let Some(g) = tag.find('>') {
        let at = if g > 0 && tag.as_bytes()[g - 1] == b'/' {
            g - 1
        } else {
            g
        };
        tag.insert_str(at, &format!(" {key}=\"{val}\""));
    }
}

fn find_alignment_tag_span(xf: &str) -> Option<(usize, usize)> {
    let mut cursor = 0;
    while let Some(rel) = xf[cursor..].find("<alignment") {
        let start = cursor + rel;
        let after = start + "<alignment".len();
        if matches!(
            xf.as_bytes().get(after),
            Some(b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>')
        ) && let Some(gt_rel) = xf[after..].find('>')
        {
            return Some((start, after + gt_rel));
        }
        cursor = after;
    }
    None
}

/// quotePrefix 是 xf 上的未建模属性，umya 不认它：一旦保存时重建样式表就会丢。
/// 保存后按「哪些格需要它」补一条带 quotePrefix="1" 的 xf，并把格的 s= 指过去。
/// 采用单遍 O(XML_LEN) 线性扫描与一次性批量回写，彻底消除万格表的二次方查找与 memmove。
pub fn ensure_quote_prefix(path: &Path, sheets: &[(String, Vec<(u32, u32)>)]) -> Result<usize> {
    if sheets.iter().all(|(_, cells)| cells.is_empty()) {
        return Ok(0);
    }
    let Some(xml) = read_part(path, "xl/styles.xml").and_then(|b| String::from_utf8(b).ok()) else {
        return Ok(0);
    };
    let Some(start) = xml.find("<cellXfs") else { return Ok(0) };
    let Some(gt) = xml[start..].find('>').map(|i| start + i) else { return Ok(0) };
    let Some(end) = xml[start..].find("</cellXfs>").map(|i| start + i) else { return Ok(0) };
    let block = &xml[gt + 1..end];
    let orig_xf_count = split_xf(block).len();
    let mut xfs = split_xf(block);
    let mut added = HashMap::<usize, usize>::new();
    let mut total = 0usize;
    let mut modified_parts: Vec<(String, Vec<u8>)> = Vec::new();

    let mut get_quote_xf = |old: usize| -> usize {
        if let Some(&idx) = added.get(&old) {
            return idx;
        }
        if let Some(existing) = xfs.get(old) {
            let open_end = existing.find('>').map_or(existing.len(), |g| g + 1);
            if matches!(
                xml_tag_attr_value(&existing[..open_end], "quotePrefix"),
                Some("1" | "true")
            ) {
                added.insert(old, old);
                return old;
            }
        }
        let mut base = xfs.get(old).cloned().unwrap_or_else(|| {
            "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>".to_string()
        });
        if let Some(g) = base.find('>') {
            let mut open = base[..=g].to_string();
            set_xml_tag_attr(&mut open, "quotePrefix", "1");
            base.replace_range(..=g, &open);
        }
        xfs.push(base);
        let idx = xfs.len() - 1;
        added.insert(old, idx);
        idx
    };

    for (part, cells) in sheets {
        if cells.is_empty() {
            continue;
        }
        let Some(bytes) = read_part(path, part) else { continue };
        let Ok(sheet) = String::from_utf8(bytes) else { continue };
        let want: HashSet<(u32, u32)> = cells.iter().copied().collect();
        let mut out = String::new();
        let mut emit = 0usize;
        let mut cursor = 0usize;
        let mut touched = false;

        while let Some(rel) = sheet[cursor..].find("<c r=\"") {
            let pos = cursor + rel;
            let coord_start = pos + 6;
            let Some(q_rel) = sheet[coord_start..].find('"') else {
                break;
            };
            let coord_end = coord_start + q_rel;
            let Some(gt_rel) = sheet[coord_end..].find('>') else {
                break;
            };
            let tag_end = coord_end + gt_rel;
            let coord_str = &sheet[coord_start..coord_end];
            if let Some(rc) = crate::a1::parse_cell(coord_str) {
                if want.contains(&rc) {
                    let tag = &sheet[pos..=tag_end];
                    let had_s = tag.contains(" s=\"");
                    let old = attr_num(tag, "s").unwrap_or(0);
                    let new_idx = get_quote_xf(old);
                    if new_idx != old || !had_s {
                        if !touched {
                            out.reserve(sheet.len() + want.len() * 10);
                            touched = true;
                        }
                        out.push_str(&sheet[emit..pos]);
                        if had_s {
                            out.push_str(&tag.replacen(
                                &format!(" s=\"{old}\""),
                                &format!(" s=\"{new_idx}\""),
                                1,
                            ));
                        } else {
                            out.push_str(&sheet[pos..=coord_end]);
                            out.push_str(&format!(" s=\"{new_idx}\""));
                            out.push_str(&sheet[coord_end + 1..=tag_end]);
                        }
                        emit = tag_end + 1;
                        total += 1;
                    }
                }
            }
            cursor = tag_end + 1;
        }
        if touched {
            out.push_str(&sheet[emit..]);
            modified_parts.push((part.clone(), out.into_bytes()));
        }
    }
    if modified_parts.is_empty() && xfs.len() == orig_xf_count {
        return Ok(0);
    }
    if xfs.len() != orig_xf_count {
        let mut joined = String::new();
        for xf in &xfs {
            joined.push_str(xf);
        }
        let mut new_open = xml[start..=gt].to_string();
        if let Some(cpos) = new_open.find("count=\"") {
            let rest = &new_open[cpos + 7..];
            if let Some(q) = rest.find('"') {
                new_open.replace_range(cpos..cpos + 7 + q + 1, &format!("count=\"{}\"", xfs.len()));
            }
        }
        let rebuilt = format!("{}{}{}{}", &xml[..start], new_open, joined, &xml[end..]);
        modified_parts.push(("xl/styles.xml".to_string(), rebuilt.into_bytes()));
    }
    if !modified_parts.is_empty() {
        write_parts(path, &modified_parts)?;
    }
    Ok(total)
}


/// 保存后按「哪些格/行/列需要缩小字体填充」补一条带 shrinkToFit="1" 的 xf，并更新 s= / style= 索引。
/// 单遍 O(XML_LEN) 线性扫描替换，避免大表逐格 sheet.find + replace_range 造成数十秒卡顿。
pub fn ensure_shrink_to_fit(
    path: &Path,
    targets: &[(String, Vec<(u32, u32)>, Vec<u32>, Vec<u32>)],
) -> Result<usize> {
    if targets
        .iter()
        .all(|(_, cells, rows, cols)| cells.is_empty() && rows.is_empty() && cols.is_empty())
    {
        return Ok(0);
    }
    let Some(xml) = read_part(path, "xl/styles.xml").and_then(|b| String::from_utf8(b).ok()) else {
        return Ok(0);
    };
    let Some(start) = xml.find("<cellXfs") else { return Ok(0) };
    let Some(gt) = xml[start..].find('>').map(|i| start + i) else { return Ok(0) };
    let Some(end) = xml[start..].find("</cellXfs>").map(|i| start + i) else { return Ok(0) };
    let block = &xml[gt + 1..end];
    let orig_xf_count = split_xf(block).len();
    let mut xfs = split_xf(block);
    let mut added = HashMap::<usize, usize>::new();
    let mut total = 0usize;
    let sheet_map = crate::patch::sheet_targets(path).unwrap_or_default();

    let sp_attr_num = |tag: &str, key: &str| -> Option<usize> {
        let pat = format!(" {key}=\"");
        let i = tag.find(&pat)? + pat.len();
        let rest = &tag[i..];
        let e = rest.find('"')?;
        rest[..e].parse().ok()
    };

    let set_sp_attr = |tag: &mut String, key: &str, val: &str| {
        let pat = format!(" {key}=\"");
        if let Some(p) = tag.find(&pat) {
            let vstart = p + pat.len();
            if let Some(vend) = tag[vstart..].find('"') {
                tag.replace_range(vstart..vstart + vend, val);
                return;
            }
        }
        let g = tag.len() - 1;
        let at = if g > 0 && tag.as_bytes()[g - 1] == b'/' { g - 1 } else { g };
        tag.insert_str(at, &format!(" {key}=\"{val}\""));
    };

    let mut get_shrink_xf = |old: usize| -> usize {
        if let Some(&idx) = added.get(&old) {
            return idx;
        }
        if let Some(existing) = xfs.get(old) {
            let open_end = existing.find('>').map_or(existing.len(), |g| g + 1);
            let apply_ok = !matches!(
                xml_tag_attr_value(&existing[..open_end], "applyAlignment"),
                Some("0" | "false")
            );
            let shrink_ok = find_alignment_tag_span(existing).is_some_and(|(a, b)| {
                matches!(
                    xml_tag_attr_value(&existing[a..=b], "shrinkToFit"),
                    Some("1" | "true")
                )
            });
            if apply_ok && shrink_ok {
                added.insert(old, old);
                return old;
            }
        }
        let mut base = xfs.get(old).cloned().unwrap_or_else(|| {
            "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>".to_string()
        });
        if let Some(g) = base.find('>') {
            let mut open = base[..=g].to_string();
            set_xml_tag_attr(&mut open, "applyAlignment", "1");
            base.replace_range(..=g, &open);
        }
        if base.ends_with("/>") {
            base.truncate(base.len() - 2);
            base.push_str("><alignment shrinkToFit=\"1\"/></xf>");
        } else if let Some((a, b)) = find_alignment_tag_span(&base) {
            let mut align_tag = base[a..=b].to_string();
            set_xml_tag_attr(&mut align_tag, "shrinkToFit", "1");
            base.replace_range(a..=b, &align_tag);
        } else if let Some(ce) = base.rfind("</xf>") {
            base.insert_str(ce, "<alignment shrinkToFit=\"1\"/>");
        }
        xfs.push(base);
        let idx = xfs.len() - 1;
        added.insert(old, idx);
        idx
    };

    let mut modified_parts: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, cells, rows, cols) in targets {
        if cells.is_empty() && rows.is_empty() && cols.is_empty() {
            continue;
        }
        let Some(part) = sheet_map.get(name) else { continue };
        let Some(bytes) = read_part(path, part) else { continue };
        let Ok(mut sheet) = String::from_utf8(bytes) else { continue };
        let mut touched = false;

        if !cells.is_empty() {
            let want_cells: HashSet<(u32, u32)> = cells.iter().copied().collect();
            let mut out = String::new();
            let mut emit = 0usize;
            let mut cursor = 0usize;
            let mut cell_touched = false;

            while let Some(rel) = sheet[cursor..].find("<c r=\"") {
                let pos = cursor + rel;
                let coord_start = pos + 6;
                let Some(q_rel) = sheet[coord_start..].find('"') else {
                    break;
                };
                let coord_end = coord_start + q_rel;
                let Some(gt_rel) = sheet[coord_end..].find('>') else {
                    break;
                };
                let tag_end = coord_end + gt_rel;
                if let Some(rc) = crate::a1::parse_cell(&sheet[coord_start..coord_end]) {
                    if want_cells.contains(&rc) {
                        let orig_tag = &sheet[pos..=tag_end];
                        let old_opt = sp_attr_num(orig_tag, "s");
                        let old = old_opt.unwrap_or(0);
                        let new_idx = get_shrink_xf(old);
                        if new_idx != old || old_opt.is_none() {
                            if !cell_touched {
                                out.reserve(sheet.len() + want_cells.len() * 10);
                                cell_touched = true;
                            }
                            out.push_str(&sheet[emit..pos]);
                            let mut tag = orig_tag.to_string();
                            set_sp_attr(&mut tag, "s", &new_idx.to_string());
                            out.push_str(&tag);
                            emit = tag_end + 1;
                            total += 1;
                        }
                    }
                }
                cursor = tag_end + 1;
            }
            if cell_touched {
                out.push_str(&sheet[emit..]);
                sheet = out;
                touched = true;
            }
        }

        if !rows.is_empty() {
            let want_rows1: HashSet<u32> = rows.iter().map(|r| *r + 1).collect();
            let mut out = String::new();
            let mut emit = 0usize;
            let mut cursor = 0usize;
            let mut row_touched = false;

            while let Some(rel) = sheet[cursor..].find("<row ") {
                let pos = cursor + rel;
                let Some(gt_rel) = sheet[pos..].find('>') else {
                    break;
                };
                let tag_end = pos + gt_rel;
                let orig_tag = &sheet[pos..=tag_end];
                let r1 = orig_tag.find(" r=\"").and_then(|p| {
                    let after = &orig_tag[p + 4..];
                    let q = after.find('"')?;
                    after[..q].parse::<u32>().ok()
                });
                if let Some(r1) = r1 {
                    if want_rows1.contains(&r1) {
                        let old_opt = sp_attr_num(orig_tag, "s");
                        let old = old_opt.unwrap_or(0);
                        let new_idx = get_shrink_xf(old);
                        if new_idx != old || old_opt.is_none() {
                            if !row_touched {
                                out.reserve(sheet.len() + want_rows1.len() * 24);
                                row_touched = true;
                            }
                            out.push_str(&sheet[emit..pos]);
                            let mut tag = orig_tag.to_string();
                            set_sp_attr(&mut tag, "s", &new_idx.to_string());
                            if !tag.contains(" customFormat=") {
                                set_sp_attr(&mut tag, "customFormat", "1");
                            }
                            out.push_str(&tag);
                            emit = tag_end + 1;
                            total += 1;
                        }
                    }
                }
                cursor = tag_end + 1;
            }
            if row_touched {
                out.push_str(&sheet[emit..]);
                sheet = out;
                touched = true;
            }
        }

        for &c in cols {
            let col1 = (c + 1) as usize;
            let Some(cs) = sheet.find("<cols") else { break };
            let Some(ce) = sheet[cs..].find("</cols>").map(|i| cs + i) else { break };
            let cols_inner = &sheet[cs..ce];
            let mut scan = 0;
            let mut rep: Option<(usize, usize, String)> = None;
            while let Some(rel) = cols_inner[scan..].find("<col ") {
                let abs = cs + scan + rel;
                let Some(end_rel) = sheet[abs..].find("/>").map(|i| abs + i + 2) else { break };
                let tag = &sheet[abs..end_rel];
                let min_v = sp_attr_num(tag, "min").unwrap_or(0);
                let max_v = sp_attr_num(tag, "max").unwrap_or(0);
                if min_v <= col1 && col1 <= max_v {
                    let old = sp_attr_num(tag, "style").unwrap_or(0);
                    let new_idx = get_shrink_xf(old);
                    if new_idx != old || sp_attr_num(tag, "style").is_none() {
                        let mut rebuilt = String::new();
                        if min_v < col1 {
                            let mut left = tag.to_string();
                            set_sp_attr(&mut left, "max", &(col1 - 1).to_string());
                            rebuilt.push_str(&left);
                        }
                        let mut mid = tag.to_string();
                        set_sp_attr(&mut mid, "min", &col1.to_string());
                        set_sp_attr(&mut mid, "max", &col1.to_string());
                        set_sp_attr(&mut mid, "style", &new_idx.to_string());
                        rebuilt.push_str(&mid);
                        if col1 < max_v {
                            let mut right = tag.to_string();
                            set_sp_attr(&mut right, "min", &(col1 + 1).to_string());
                            rebuilt.push_str(&right);
                        }
                        rep = Some((abs, end_rel, rebuilt));
                    }
                    break;
                }
                scan += rel + 5;
            }
            if let Some((a, b, rtxt)) = rep {
                sheet.replace_range(a..b, &rtxt);
                touched = true;
                total += 1;
            }
        }

        if touched {
            modified_parts.push((part.clone(), sheet.into_bytes()));
        }
    }

    if total == 0 && xfs.len() == orig_xf_count && modified_parts.is_empty() {
        return Ok(0);
    }
    if xfs.len() != orig_xf_count {
        let mut joined = String::new();
        for xf in &xfs {
            joined.push_str(xf);
        }
        let mut new_open = xml[start..=gt].to_string();
        if let Some(cpos) = new_open.find("count=\"") {
            let rest = &new_open[cpos + 7..];
            if let Some(q) = rest.find('"') {
                new_open.replace_range(cpos..cpos + 7 + q + 1, &format!("count=\"{}\"", xfs.len()));
            }
        }
        let rebuilt = format!("{}{}{}{}", &xml[..start], new_open, joined, &xml[end..]);
        modified_parts.push(("xl/styles.xml".to_string(), rebuilt.into_bytes()));
    }
    if !modified_parts.is_empty() {
        write_parts(path, &modified_parts)?;
    }
    Ok(total)
}

fn split_xf(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = block[i..].find("<xf") {
        let s = i + p;
        let after = &block[s..];
        let next = after.as_bytes().get(3).copied().unwrap_or(b'>');
        if !(next == b' ' || next == b'>' || next == b'/') {
            i = s + 3;
            continue;
        }
        if let Some(gt) = after.find('>') {
            if after[..gt].ends_with('/') {
                out.push(after[..=gt].to_string());
                i = s + gt + 1;
                continue;
            }
        }
        let Some(c) = after.find("</xf>") else { break };
        out.push(after[..c + 5].to_string());
        i = s + c + 5;
    }
    out
}


fn attr_num(tag: &str, key: &str) -> Option<usize> {
    let pat = format!("{key}=\"");
    let i = tag.find(&pat)? + pat.len();
    let rest = &tag[i..];
    let e = rest.find('"')?;
    rest[..e].parse().ok()
}

/// 线程批注（xl/threadedComments/*、xl/persons/*）我们没建模，umya 会把
/// person 列表清空、属性重排。保存后用基准文件里的字节原样覆盖，保证线程批注
/// 与作者信息不退化；部件本身的存在/关系与 Content-Type 已由前面的补丁负责。
pub fn restore_threaded_parts(path: &Path, base: &Path) -> Result<usize> {
    if std::env::var("SC_NO_FIXUPS").is_ok() {
        return Ok(0);
    }
    let mut pending: Vec<(String, Vec<u8>)> = Vec::new();
    let names = parts(base);
    let has_threaded = names.iter().any(|n| n.starts_with("xl/threadedComments/"));
    for name in names {
        let mirror_comments = has_threaded
            && name.starts_with("xl/comments")
            && name.ends_with(".xml");
        if !(name.starts_with("xl/threadedComments/")
            || name.starts_with("xl/persons/")
            || mirror_comments)
        {
            continue;
        }
        let Some(body) = read_part_file(base, &name) else { continue };
        if read_part(path, &name).as_deref() == Some(body.as_slice()) {
            continue;
        }
        pending.push((name, body));
    }
    let restored = pending.len();
    if !pending.is_empty() {
        write_parts(path, &pending)?;
    }
    Ok(restored)
}

/// umya 重写 `xl/charts/chartN.xml` 会丢它没建模的属性（次轴 numFmt 等）。
/// 用户没改过、也没因插删行列改过引用的图表，保存后按基准逐字节还原。
pub fn restore_chart_parts(path: &Path, base: &Path, edited: &[String]) -> Result<usize> {
    if base == path || !base.exists() {
        return Ok(0);
    }
    let keep: Vec<String> = edited.to_vec();
    let base_names = parts(base);
    let saved_names = parts(path);
    let mut pending: Vec<(String, Vec<u8>)> = Vec::new();
    for name in base_names.iter().filter(|n| n.starts_with("xl/charts/") && n.ends_with(".xml")) {
        if keep.iter().any(|k| k == name) || !saved_names.contains(name) {
            continue;
        }
        let want = read_part_file(base, name)
            .ok_or_else(|| anyhow::anyhow!("缺部件 {name}"))?;
        let have = read_part(path, name).unwrap_or_default();
        if want != have {
            pending.push((name.to_string(), want));
        }
    }
    let restored = pending.len();
    if !pending.is_empty() {
        write_parts(path, &pending)?;
    }
    Ok(restored)
}

/// 让 [Content_Types].xml 里 workbook 的主类型和输出扩展名一致。
///
/// Excel 认扩展名：`.xlsx` 里声明 `macroEnabled.main+xml`（或反过来）会报
/// 「文件格式或文件扩展名无效」，哪怕包本身结构完整。
pub fn normalise_workbook_ct(path: &std::path::Path, macro_enabled: bool) -> anyhow::Result<()> {
    let Some(bytes) = read_part(path, "[Content_Types].xml") else {
        return Ok(());
    };
    let Ok(xml) = String::from_utf8(bytes) else {
        return Ok(());
    };
    let want = if macro_enabled {
        "application/vnd.ms-excel.sheet.macroEnabled.main+xml"
    } else {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"
    };
    let mut out = xml.clone();
    for old in [
        "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        "application/vnd.ms-excel.template.macroEnabled.main+xml",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml",
    ] {
        out = out.replace(old, want);
    }
    if out == xml {
        return Ok(());
    }
    crate::patch::append_entry(path, "[Content_Types].xml", out.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod types_tests {
    use super::*;

    #[test]
    fn content_types_retain_overrides_with_unrelated_extension_attributes() {
        let src = format!(r#"<Types xmlns="{TYPES_NS}" xmlns:x="urn:vendor"><Default x:Extension="png" Extension="xml" ContentType="text/xml"/><Override x:PartName="/xl/new.xml" PartName="/xl/keep.xml" x:ContentType="wrong" ContentType="real"/></Types>"#);
        let (xml, count) = remove_overrides(&src, |name, _| name == "xl/new.xml").unwrap();
        assert_eq!(count, 0);
        assert_eq!(xml, src);
        let next = append_content_types(&src, Some(("png", "image/png")), [("xl/new.xml", "new")]).unwrap().unwrap();
        let doc = types_document(&next).unwrap();
        assert_eq!(doc.root_element().children().filter(|n| n.is_element()).count(), 4);
        assert!(next.contains("x:PartName=\"/xl/new.xml\""));
        let (xml, count) = remove_overrides(&next, |name, ty| name == "xl/keep.xml" && ty == "real").unwrap();
        assert_eq!(count, 1);
        assert!(!xml.contains("xl/keep.xml"));
        assert!(xml.contains("/xl/new.xml"));
    }

    #[test]
    fn content_types_require_zip_names_and_write_exactly_one_leading_slash() {
        let src = format!(r#"<p:Types xmlns:p="{TYPES_NS}"/>"#);
        for invalid in ["", "/xl/connections.xml", "//xl/connections.xml"] {
            assert!(append_content_types(&src, None, [("xl/valid.xml", "app/xml"), (invalid, "app/xml")]).is_err());
        }
        let paths = [("xl/connections.xml", "app/xml"), ("xl/queryTables/queryTable1.xml", "app/query")];
        let out = append_content_types(&src, None, paths).unwrap().unwrap();
        let doc = types_document(&out).unwrap();
        let declared: Vec<_> = doc.root_element().children()
            .filter(|n| n.has_tag_name((TYPES_NS, "Override")))
            .map(|n| n.unqualified_attr("PartName").unwrap()).collect();
        assert_eq!(declared, ["/xl/connections.xml", "/xl/queryTables/queryTable1.xml"]);
        assert!(append_content_types(&out, None, paths).unwrap().is_none());
    }

    #[test]
    fn atomic_save_and_final_verification_share_native_declaration_rules() {
        use crate::{model::{Cell, Value, Workbook}, xlsx};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verify-types.xlsx");
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let read_types = || String::from_utf8(read_part_file(&path, TYPES_PART).unwrap()).unwrap();
        let original = read_types();
        let extra = concat!(
            "<Override PartName='/xl/A&amp;B.xml' ContentType='application/xml'/>",
            "<Override PartName='/XL/new%20part.xml' ContentType='application/xml'/>",
            "<v:Override xmlns:v='urn:other' PartName='/xl/absent.xml'/>",
            "<v:extra xmlns:v='urn:other'><Override PartName='/xl/absent.xml'/></v:extra>"
        );
        let updated = original.replace("</Types>", &format!("{extra}</Types>"));
        assert!(updated.contains(extra));
        write_parts(&path, &[
            (TYPES_PART.into(), updated.into_bytes()),
            ("xl/A&B.xml".into(), b"<one/>".to_vec()),
            ("xl/new part.xml".into(), b"<two/>".to_vec()),
        ]).unwrap();
        xlsx::verify_saved_package(&path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(73.0), formula: None });
        xlsx::save_atomic(&path, &wb).unwrap();
        xlsx::verify_saved_package(&path).unwrap();
        assert_eq!(xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(73.0));
        assert!(read_types().contains(extra));
        crate::patch::remove_entry(&path, "xl/A&B.xml").unwrap();
        assert!(xlsx::verify_saved_package(&path).is_err());
    }

    #[test]
    fn pruning_checks_the_package_scope_and_staged_part_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("types.xlsx");
        crate::xlsx::save_atomic(&path, &crate::model::Workbook::new_blank()).unwrap();
        let remove = "<a:Override ContentType='xml' PartName='/xl/removed.xml'></a:Override>";
        let xml = format!(concat!(
            "<p:Types xmlns:p='{0}' xmlns:a='{0}' xmlns:v='urn:other'>",
            "<!-- <Override PartName=\"/ghost\"/> -->",
            "<v:Override PartName='/xl/removed.xml'/><Override PartName='/xl/removed.xml'/>",
            "<v:extra><p:Override PartName='/xl/removed.xml'/></v:extra>",
            "{1}<p:Override PartName='/XL/new%20part.xml' ContentType='xml'/>",
            "<p:Override PartName='/xl/A&amp;B.xml' ContentType='xml'/>",
            "<a:Override PartName='/xl/styles.xml' ContentType='xml'/>",
            "</p:Types>"
        ), TYPES_NS, remove);
        write_parts(&path, &[
            (TYPES_PART.into(), xml.as_bytes().to_vec()),
            ("xl/removed.xml".into(), b"<old/>".to_vec()),
        ]).unwrap();
        crate::patch::begin_stage_for(&path);
        crate::patch::remove_entry(&path, "xl/removed.xml").unwrap();
        write_parts(&path, &[
            ("xl/new part.xml".into(), b"<new/>".to_vec()),
            ("xl/A&B.xml".into(), b"<new/>".to_vec()),
        ]).unwrap();
        let pruned = crate::patch::prune_content_types_staged(&path).unwrap();
        crate::patch::commit_stage(&path).unwrap();
        assert_eq!(pruned, 1);
        assert_eq!(read_part_file(&path, TYPES_PART).unwrap(), xml.replace(remove, "").as_bytes());
        assert_eq!(prune_content_types(&path).unwrap(), 0);
        for bad in ["<Types xmlns='urn:other'/>", "<Types>"] {
            crate::patch::append_entry(&path, TYPES_PART, bad.as_bytes()).unwrap();
            let prior = std::fs::read(&path).unwrap();
            assert!(prune_content_types(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), prior);
        }
    }
}

#[cfg(test)]
mod f04_tests {
    use super::*;
    use std::io::Write;

    fn build_high_ratio_zip(entry_name: &str, repeated_byte: u8, uncompressed_len: usize) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file(entry_name, opts).unwrap();
            let block = vec![repeated_byte; 64 * 1024];
            let mut rem = uncompressed_len;
            while rem > 0 {
                let n = rem.min(block.len());
                zw.write_all(&block[..n]).unwrap();
                rem -= n;
            }
            zw.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn spoof_zip_uncompressed_size(zip_bytes: &mut [u8], fake_size: u32) {
        // Patch local file header (PK\x03\x04, uncompressed size at +22..+26)
        // and central directory header (PK\x01\x02, uncompressed size at +24..+28).
        let le = fake_size.to_le_bytes();
        let mut i = 0;
        while i + 30 <= zip_bytes.len() {
            if &zip_bytes[i..i + 4] == b"PK\x03\x04" {
                zip_bytes[i + 22..i + 26].copy_from_slice(&le);
            } else if &zip_bytes[i..i + 4] == b"PK\x01\x02" && i + 46 <= zip_bytes.len() {
                zip_bytes[i + 24..i + 28].copy_from_slice(&le);
            }
            i += 1;
        }
    }

    #[test]
    fn f04_read_zip_entry_limited_rejects_high_ratio_and_spoofed_header_bomb() {
        // 4 MiB of repeated ASCII spaces compresses to ~4 KiB (~1000:1 Deflate ratio).
        let raw = build_high_ratio_zip("customXml/item1.xml", b' ', 4 * 1024 * 1024);
        assert!(raw.len() < 32 * 1024, "fixture must be high compression ratio, got {} B", raw.len());

        // 1. Honest header exceeding cap is rejected before decompressing.
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&raw)).unwrap();
        let mut entry = zip.by_name("customXml/item1.xml").unwrap();
        let err = read_zip_entry_limited(&mut entry, 64 * 1024).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        drop(entry);
        assert!(read_zip_part_string_limited(&mut zip, "customXml/item1.xml", 64 * 1024).is_none());

        // 2. Spoofed ZIP header claiming uncompressed size = 16 bytes while actual Deflate
        //    stream expands to 4 MiB must still stop at cap + 1 and return InvalidData.
        let mut spoofed = raw;
        spoof_zip_uncompressed_size(&mut spoofed, 16);
        let mut zip2 = zip::ZipArchive::new(std::io::Cursor::new(&spoofed)).unwrap();
        let mut entry2 = zip2.by_name("customXml/item1.xml").unwrap();
        assert_eq!(entry2.size(), 16, "header size should be spoofed");
        let err2 = read_zip_entry_limited(&mut entry2, 64 * 1024).unwrap_err();
        assert_eq!(err2.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn f04_open_skips_oversized_high_ratio_auxiliary_parts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f04_bomb_aux.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Text("ok-cell".into()),
                formula: None,
            },
        );
        crate::xlsx::save(&path, &wb).unwrap();

        // Inject high-compression-ratio (>64 MiB uncompressed, ~65 KiB compressed) auxiliary parts
        // into the saved .xlsx: customXml/item1.xml (audit), docProps/custom.xml (audit/sources),
        // and xl/tables/table1.xml (table loader).
        let orig = std::fs::read(&path).unwrap();
        let bomb_path = dir.path().join("f04_bomb_aux_injected.xlsx");
        {
            let mut src = zip::ZipArchive::new(std::io::Cursor::new(&orig)).unwrap();
            let mut dst = zip::ZipWriter::new(std::fs::File::create(&bomb_path).unwrap());
            for i in 0..src.len() {
                let entry = src.by_index(i).unwrap();
                if entry.name().unwrap().as_ref() == "docProps/custom.xml" {
                    continue;
                }
                dst.raw_copy_file(entry).unwrap();
            }
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            let over_cap = (MAX_META_PART_BYTES as usize) + 64 * 1024;
            let block = vec![b' '; 64 * 1024];
            for name in ["customXml/item1.xml", "docProps/custom.xml"] {
                dst.start_file(name, opts).unwrap();
                let mut rem = over_cap;
                while rem > 0 {
                    let n = rem.min(block.len());
                    dst.write_all(&block[..n]).unwrap();
                    rem -= n;
                }
            }
            dst.finish().unwrap();
        }
        let file_len = std::fs::metadata(&bomb_path).unwrap().len();
        assert!(
            file_len < 512 * 1024,
            "injected workbook should stay small (<512 KiB) via high compression ratio, got {file_len}"
        );

        let loaded = crate::xlsx::load(&bomb_path).expect("oversized auxiliary parts must not fail/abort open");
        assert_eq!(
            loaded.sheets[0].value(0, 0),
            crate::model::Value::Text("ok-cell".into())
        );
        assert!(loaded.audit.log.is_none());
        assert!(loaded.audit.stripped_marker.is_none());
        assert!(crate::pic::read_part(&bomb_path, "customXml/item1.xml").is_none());
    }

    #[test]
    fn f04_audit_decode_base64_rejects_oversized_payload() {
        let huge = "A".repeat(48 * 1024 * 1024 + 4);
        let err = crate::audit::AuditLog::decode_base64(&huge).unwrap_err();
        assert!(err.to_string().contains("上限"), "unexpected error: {err:#}");
    }

    #[test]
    fn c3_prune_orphan_media_staged_handles_valid_xml_variants_and_aborts_on_malformed_rels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c3_media_rels.xlsx");

        let make_zip = |target: &Path, extra_rels: &[(&str, &str)], media: &[&str]| {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(target).unwrap());
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, body) in extra_rels {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(body.as_bytes()).unwrap();
            }
            for m in media {
                zw.start_file(*m, opts).unwrap();
                zw.write_all(b"PNGDATA").unwrap();
            }
            zw.finish().unwrap();
        };

        // 1. Live media referenced via expanded <Relationship></Relationship>, single quotes,
        //    namespace prefixes, XML entities (&amp;), and UTF-8 / space percent-encoding (%20, %E5...).
        let vml_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/header_expanded.png"></Relationship>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/after_expanded.png"/>
  <Relationship Id='rId3' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/image' Target='../media/single_quote.png'/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/Company%20Logo%20&amp;%20Co.png"/>
  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/%E5%85%AC%E5%8F%B8.png"/>
  <Relationship Id="rId6" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/media/orphan_unused.png" TargetMode="External"/>
</Relationships>"#;
        let diagram_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships">
  <r:Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/smartart_ns.png"></r:Relationship>
</r:Relationships>"#;

        let live_media = [
            "xl/media/header_expanded.png",
            "xl/media/after_expanded.png",
            "xl/media/single_quote.png",
            "xl/media/Company Logo & Co.png",
            "xl/media/公司.png",
            "xl/media/smartart_ns.png",
        ];
        let mut all_media = live_media.to_vec();
        all_media.push("xl/media/orphan_unused.png");

        make_zip(
            &path,
            &[
                ("xl/drawings/_rels/vmlDrawing1.vml.rels", vml_rels),
                ("xl/diagrams/_rels/drawing1.xml.rels", diagram_rels),
            ],
            &all_media,
        );

        crate::patch::begin_stage_for(&path);
        let removed = prune_orphan_media_staged(&path).unwrap();
        crate::patch::commit_stage(&path).unwrap();

        assert_eq!(removed, vec!["xl/media/orphan_unused.png".to_owned()]);
        for m in &live_media {
            assert!(
                read_part_file(&path, m).is_some(),
                "live media {m} must never be deleted by prune_orphan_media_staged"
            );
        }
        assert!(read_part_file(&path, "xl/media/orphan_unused.png").is_none());

        // 2. Malformed .rels anywhere in the package must conservatively abort pruning.
        let corrupt_path = dir.path().join("c3_corrupt_rels.xlsx");
        make_zip(
            &corrupt_path,
            &[
                ("xl/drawings/_rels/vmlDrawing1.vml.rels", vml_rels),
                (
                    "xl/charts/_rels/chart1.xml.rels",
                    "<Relationships><Relationship Id=\"rId1\" Target=\"../media/x.png\"",
                ),
            ],
            &["xl/media/header_expanded.png", "xl/media/orphan_unused.png"],
        );
        crate::patch::begin_stage_for(&corrupt_path);
        let removed_corrupt = prune_orphan_media_staged(&corrupt_path).unwrap();
        crate::patch::commit_stage(&corrupt_path).unwrap();
        assert!(
            removed_corrupt.is_empty(),
            "malformed .rels must abort orphan media pruning: {removed_corrupt:?}"
        );
        assert!(read_part_file(&corrupt_path, "xl/media/orphan_unused.png").is_some());
    }
}
