//! 单元格批注：同时支持 `.xlsx`（传统 `comments*.xml` + 新版 Excel `threadedComments`）与 `.xls`（BIFF8 `OBJ`+`TXO`+`NOTE`）。

mod edits;
pub(crate) use edits::edited_parts;

use crate::xml_scope::{self, UnqualifiedAttrs};
use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Note {
    pub r: u32,
    pub c: u32,
    pub text: String,
    pub author: String,
}

/// 校验字符串是否为合法的 OOXML `ST_Guid`（`{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`）。
pub fn is_valid_ooxml_guid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 38 || b[0] != b'{' || b[37] != b'}' {
        return false;
    }
    for (i, &ch) in b[1..37].iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn format_ooxml_guid(mut bytes: [u8; 16], version: u8) -> String {
    bytes[6] = (bytes[6] & 0x0F) | ((version & 0x0F) << 4);
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    format!(
        "{{{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

/// 生成符合 MS-XLSX `ST_Guid` 规范的随机 RFC 4122 v4 GUID（大写十六进制、花括号包裹）。
pub fn new_ooxml_guid() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        use sha2::{Digest, Sha256};
        static FALLBACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = FALLBACK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = Sha256::new();
        h.update(b"CELLAN-GUID-FALLBACK-V1");
        h.update(now.to_le_bytes());
        h.update(seq.to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        bytes.copy_from_slice(&h.finalize()[..16]);
    }
    format_ooxml_guid(bytes, 4)
}

/// 基于确定性种子派生符合 `ST_Guid` 规范的 RFC 4122 v5 风格 GUID（同一作者在同簿内稳定复用）。
fn deterministic_ooxml_guid(namespace: &[u8], seed: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(namespace);
    h.update(seed.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    format_ooxml_guid(bytes, 5)
}

/// Excel 365 原生线程批注中的单条发言（主贴或回复）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThreadEntry {
    pub id: String,
    pub author: String,
    pub timestamp: String,
    pub text: String,
}

/// Excel 365 原生线程批注会话（绑定到单元格，支持多轮回复与已解决/重新打开状态）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThreadedComment {
    pub r: u32,
    pub c: u32,
    pub resolved: bool,
    pub entries: Vec<ThreadEntry>,
}

/// When neither side has a thread, its traditional note distinguishes an empty cell,
/// a restored note, and a subsequent edit to that note.
pub fn traditional_baseline_matches(
    live: Option<&ThreadedComment>, live_note: Option<&Note>, before: Option<&ThreadedComment>,
    before_note: Option<&Note>, after: Option<&ThreadedComment>, after_note: Option<&Note>,
) -> bool {
    live.is_some() || (before.is_none() && live_note == before_note)
        || (after.is_none() && live_note == after_note)
}

/// Applies the change between two recorded versions while preserving replies added since.
pub fn merge_thread_change(
    live: Option<&ThreadedComment>,
    before: Option<&ThreadedComment>,
    after: Option<&ThreadedComment>,
) -> Result<Option<ThreadedComment>, &'static str> {
    if live == before || live == after {
        return Ok(after.cloned());
    }
    let conflict = "该批注已被其他成员更改";
    let (Some(live), Some(before), Some(after)) = (live, before, after) else {
        return Err(conflict);
    };
    if before.entries.first().map(|e| &e.id) != after.entries.first().map(|e| &e.id)
        || before.entries.first().map(|e| &e.id) != live.entries.first().map(|e| &e.id)
        || [before, after, live].iter().any(|tc| {
            let mut ids = std::collections::HashSet::new();
            tc.entries.iter().any(|e| e.id.is_empty() || !ids.insert(&e.id))
        })
    {
        return Err(conflict);
    }
    let mut merged = live.clone();
    for old in &before.entries {
        let target = after.entries.iter().find(|e| e.id == old.id);
        if target == Some(old) { continue; }
        let pos = merged.entries.iter().position(|e| e.id == old.id);
        let current = pos.map(|i| &merged.entries[i]);
        if current == target { continue; }
        if current != Some(old) { return Err(conflict); }
        let i = pos.unwrap();
        if let Some(new) = target {
            merged.entries[i] = new.clone();
        } else {
            merged.entries.remove(i);
        }
    }
    for (index, new) in after.entries.iter().enumerate() {
        if before.entries.iter().any(|e| e.id == new.id) { continue; }
        if let Some(current) = merged.entries.iter().find(|e| e.id == new.id) {
            if current != new { return Err(conflict); }
            continue;
        }
        let pos = after.entries[..index].iter().rev()
            .find_map(|prior| merged.entries.iter().position(|e| e.id == prior.id))
            .map_or(0, |i| i + 1);
        merged.entries.insert(pos, new.clone());
    }
    if merged.entries.len() > crate::sync::MAX_THREAD_ENTRIES { return Err(conflict); }
    if before.resolved != after.resolved { merged.resolved = after.resolved; }
    Ok(Some(merged))
}

impl ThreadedComment {
    pub fn summary_note(&self) -> Note {
        Note { r: self.r, c: self.c, text: self.summary_text(), author: self.root_author().to_owned() }
    }

    /// 供旧版只读摘要与悬浮预览展示的纯文本汇总。
    pub fn summary_text(&self) -> String {
        let mut lines = Vec::with_capacity(self.entries.len());
        for (i, e) in self.entries.iter().enumerate() {
            if i == 0 {
                lines.push(e.text.clone());
            } else if e.author.is_empty() {
                lines.push(e.text.clone());
            } else {
                lines.push(format!("{}：{}", e.author, e.text));
            }
        }
        if self.resolved {
            lines.push("[已解决]".into());
        }
        lines.join("\n")
    }

    pub fn root_author(&self) -> &str {
        self.entries
            .first()
            .map(|e| e.author.as_str())
            .unwrap_or("")
    }
}

/// 加载整本工作簿中所有 Excel 365 原生线程批注（`xl/threadedComments/threadedCommentN.xml` + `xl/persons/person.xml`）。
pub fn load_threaded_comments(path: &Path) -> Result<HashMap<String, Vec<ThreadedComment>>> {
    let head = {
        let mut f = std::fs::File::open(path)?;
        let mut b = [0u8; 4];
        let n = f.read(&mut b).unwrap_or(0);
        (n, b)
    };
    if head.0 >= 4 && head.1 == [0xD0, 0xCF, 0x11, 0xE0] {
        return Ok(HashMap::new());
    }
    let targets = crate::patch::sheet_targets(path)?;
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    load_threaded_comments_from_zip(&mut zip, &targets)
}

pub(crate) fn load_threaded_comments_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
) -> Result<HashMap<String, Vec<ThreadedComment>>> {
    let persons = read_people(zip)?;
    let mut out = HashMap::new();
    for (name, sheet_path) in targets.iter() {
        let dir = sheet_path.rsplit_once('/').map_or("xl/worksheets", |(dir, _)| dir);
        let rels = crate::package_rels::part_for(sheet_path);
        let Ok(xml) = crate::xlsx::read_zip_text(zip, &rels) else { continue };
        let (_, threaded_targets) = find_comment_targets(&xml);
        if threaded_targets.is_empty() {
            continue;
        }
        let mut list = Vec::new();
        for target in threaded_targets {
            let entry = resolve_comment_part(dir, &target);
            if let Some(tx) = crate::fixups::read_zip_part_string_limited(
                zip,
                &entry,
                crate::fixups::open_part_cap(&entry),
            ) {
                list.extend(parse_threaded_comments_structured(&tx, &persons));
            }
        }
        if !list.is_empty() {
            out.insert(name.clone(), list);
        }
    }
    Ok(out)
}

/// 将 `xl/threadedComments/threadedCommentN.xml` 解析为结构化线程批注（保留每条发言 ID、作者、时间戳与 `done="1"` 已解决标志）。
pub fn parse_threaded_comments_structured(
    xml: &str,
    persons: &HashMap<String, String>,
) -> Vec<ThreadedComment> {
    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(false);
    let mut grouped: HashMap<(u32, u32), ThreadedComment> = HashMap::new();
    let mut order: Vec<(u32, u32)> = Vec::new();
    // (r, c, id, author, dt, done, is_reply, text)
    let mut cur: Option<(u32, u32, String, String, String, bool, bool, String)> = None;
    let mut in_text = false;

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let name = local(e.name().as_ref()).to_string();
                if name == "threadedComment" {
                    let mut coord = String::new();
                    let mut pid = String::new();
                    let mut id = String::new();
                    let mut dt = String::new();
                    let mut done = false;
                    let mut has_parent = false;
                    for a in e.attributes().flatten() {
                        let k = local(a.key.as_ref());
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        match k {
                            "ref" => coord = v,
                            "personId" => pid = v,
                            "id" => id = v,
                            "dT" => dt = v,
                            "done" => done = v == "1" || v.eq_ignore_ascii_case("true"),
                            "parentId" if !v.is_empty() => has_parent = true,
                            _ => {}
                        }
                    }
                    if let Some((row, col)) = crate::a1::parse_cell_ignoring_dollar(&coord) {
                        let author = persons.get(&pid).cloned().unwrap_or_default();
                        cur = Some((row, col, id, author, dt, done, has_parent, String::new()));
                    }
                } else if cur.is_some() && (name == "text" || name == "t") {
                    in_text = true;
                }
            }
            Ok(Event::Text(t)) if in_text => {
                if let Some(c) = cur.as_mut() {
                    c.7.push_str(&crate::model::xml_unescape(&t));
                }
            }
            Ok(Event::CData(c)) if in_text => {
                if let Some(st) = cur.as_mut() {
                    st.7.push_str(c.as_ref());
                }
            }
            Ok(Event::GeneralRef(g)) if in_text => {
                let gname = String::from_utf8_lossy(g.as_ref().as_ref()).to_string();
                if let Some(ch) = decode_general_ref(&gname) {
                    if let Some(st) = cur.as_mut() {
                        st.7.push(ch);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = local(e.name().as_ref()).to_string();
                if name == "text" || name == "t" {
                    in_text = false;
                } else if name == "threadedComment" {
                    if let Some((row, col, id, author, timestamp, done, has_parent, raw_txt)) = cur.take() {
                        let txt = normalize_note_text(&raw_txt);
                        if !txt.is_empty() {
                            let key = (row, col);
                            let entry = ThreadEntry {
                                id,
                                author,
                                timestamp,
                                text: txt,
                            };
                            if let Some(existing) = grouped.get_mut(&key) {
                                if !has_parent && done {
                                    existing.resolved = true;
                                }
                                existing.entries.push(entry);
                            } else {
                                order.push(key);
                                grouped.insert(
                                    key,
                                    ThreadedComment {
                                        r: row,
                                        c: col,
                                        resolved: done,
                                        entries: vec![entry],
                                    },
                                );
                            }
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    order
        .into_iter()
        .filter_map(|k| grouped.remove(&k))
        .collect()
}

const THREAD_NS: &str = "http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments";
const PERSON_REL: &str = "http://schemas.microsoft.com/office/2017/10/relationships/person";
const PERSON_DEFAULT: &str = "xl/persons/person.xml";

fn people_target(xml: &str) -> Result<Option<String>> {
    use crate::package_rels as rels;
    let links = rels::parse(xml)?;
    Ok(
        rels::sole_internal(rels::WORKBOOK, &links, |k| k == PERSON_REL, "讨论人员")?
            .map(|(_, p)| p),
    )
}

fn read_people<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<HashMap<String, String>> {
    let owner = crate::package_rels::WORKBOOK;
    let part = if zip.index_for_name(owner).is_some() {
        people_target(&crate::xlsx::read_zip_text(zip, owner)?)?
    } else {
        None
    };
    let name = part.as_deref().unwrap_or(PERSON_DEFAULT);
    let Some(data) =
        crate::fixups::read_zip_part_string_limited(zip, name, crate::fixups::MAX_META_PART_BYTES)
    else {
        return Ok(HashMap::new());
    };
    Ok(parse_persons(&data))
}

fn prior_authors(xml: &str) -> Result<HashMap<String, String>> {
    use anyhow::Context;
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    anyhow::ensure!(
        root.has_tag_name((THREAD_NS, "ThreadedComments")),
        "原讨论根元素不明确"
    );
    let mut authors = HashMap::new();
    for row in root
        .children()
        .filter(|n| n.has_tag_name((THREAD_NS, "threadedComment")))
    {
        let id = row
            .unqualified_attr("id")
            .context("原讨论缺少消息 ID")?
            .to_ascii_uppercase();
        let pid = row
            .unqualified_attr("personId")
            .context("原讨论缺少作者 ID")?;
        anyhow::ensure!(
            authors.insert(id, pid.to_string()).is_none(),
            "原讨论的消息 ID 重复"
        );
    }
    Ok(authors)
}

fn update_people(xml: &str, rows: &[(String, String)]) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    anyhow::ensure!(
        root.has_tag_name((THREAD_NS, "personList")),
        "人员列表根元素不明确"
    );
    let prefix = crate::xml_scope::tag_prefix(&xml[root.range()]);
    let mut add = String::new();
    for (id, name) in rows {
        let display = crate::xml_text::attr(name);
        add.push_str(&format!(
            r#"<{prefix}person displayName="{display}" id="{}" userId="{display}" providerId="None"/>"#,
            crate::xml_text::attr(id)
        ));
    }
    if add.is_empty() {
        return Ok(xml.to_owned());
    }
    if let Some(ext) = root
        .children()
        .find(|n| n.has_tag_name((THREAD_NS, "extLst")))
    {
        let mut out = xml.to_owned();
        out.insert_str(ext.range().start, &add);
        return Ok(out);
    }
    crate::patch::append_to_node(xml, root, &add)
}

/// Preserve original nodes (including unmodeled fields) on the common reply path.
/// A non-additive update may use normal serialization only for the known subset.
fn merge_thread_rows(before: &str, after: String) -> Result<String> {
    use anyhow::Context;
    let doc = roxmltree::Document::parse(before)?;
    let root = doc.root_element();
    let next = roxmltree::Document::parse(&after)?;
    let mut by_id = HashMap::new();
    let mut modeled = root.attributes().len() == 0;
    for old in root.children().filter(|n| n.is_element()) {
        if !old.has_tag_name((THREAD_NS, "threadedComment")) {
            modeled = false;
            continue;
        }
        let id = old
            .unqualified_attr("id")
            .context("讨论缺少消息 ID")?
            .to_ascii_uppercase();
        by_id.insert(id, old);
        modeled &= old.attributes().all(|a| {
            a.namespace().is_none()
                && matches!(
                    a.name(),
                    "id" | "personId" | "ref" | "dT" | "parentId" | "done"
                )
        }) && old.children().filter(|n| n.is_element()).all(|n| {
            n.has_tag_name((THREAD_NS, "text"))
                && n.attributes().len() == 0
                && !n.children().any(|child| child.is_element())
        });
    }
    let mut new_rows = String::new();
    let mut same = true;
    for row in next
        .root_element()
        .children()
        .filter(|n| n.has_tag_name((THREAD_NS, "threadedComment")))
    {
        let id = row
            .unqualified_attr("id")
            .context("新讨论缺少消息 ID")?
            .to_ascii_uppercase();
        if let Some(old) = by_id.remove(&id) {
            for key in ["ref", "personId", "dT"] {
                same &= old.unqualified_attr(key) == row.unqualified_attr(key);
            }
            let flag = |n: roxmltree::Node<'_, '_>| {
                matches!(n.unqualified_attr("done"), Some("true" | "1"))
            };
            let text = |n: roxmltree::Node<'_, '_>| {
                n.children()
                    .find(|x| x.has_tag_name((THREAD_NS, "text")))
                    .map(|x| {
                        x.children()
                            .filter(|c| c.is_text())
                            .filter_map(|c| c.text())
                            .collect::<String>()
                    })
            };
            same &= flag(old) == flag(row)
                && text(old) == text(row)
                && old.unqualified_attr("parentId").is_some()
                    == row.unqualified_attr("parentId").is_some();
        } else {
            let raw = &after[row.range()];
            new_rows.push_str(&raw.replacen(
                "<threadedComment ",
                &format!(r#"<threadedComment xmlns="{THREAD_NS}" "#),
                1,
            ));
        }
    }
    if !same || !by_id.is_empty() {
        anyhow::ensure!(
            modeled,
            "原讨论含有附加字段，不能直接覆盖。请保留原件并另存副本"
        );
        drop(next);
        return Ok(after);
    }
    if new_rows.is_empty() {
        return Ok(before.to_owned());
    }
    if let Some(ext) = root
        .children()
        .find(|n| n.has_tag_name((THREAD_NS, "extLst")))
    {
        let mut out = before.to_owned();
        out.insert_str(ext.range().start, &new_rows);
        Ok(out)
    } else {
        crate::patch::append_to_node(before, root, &new_rows)
    }
}

/// 将指定工作表的 Excel 365 原生线程批注写入 `xl/threadedComments/threadedCommentN.xml`
/// 并维护工作簿级 `xl/persons/person.xml`、sheet rels、workbook rels 及 `[Content_Types].xml`。
pub fn write_sheet_threaded_comments(
    path: &Path,
    sheet_name: &str,
    threads: &HashMap<crate::model::CellRef, ThreadedComment>,
) -> Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(part) = targets.get(sheet_name).cloned() else {
        return Ok(());
    };
    use crate::package_rels::{self as rels, Rel};
    let rels_part = rels::part_for(&part);
    let all_entries: std::collections::HashSet<String> =
        crate::patch::stage_entries(path).into_iter().collect();

    let old_rels = rels::read(path, &rels_part)?.unwrap_or_else(|| rels::document(&[]));
    let tc_links = rels::parse(&old_rels)?;
    let existing_tc_part = rels::sole_internal(
        &rels_part,
        &tc_links,
        |kind| {
            kind.rsplit_once('/').is_some_and(|(base, suffix)| {
                suffix == "threadedComment"
                    && (xml_scope::is_office_rels_ns(base)
                        || base == "http://schemas.microsoft.com/office/2017/10/relationships")
            })
        },
        "线程批注",
    )?
    .map(|(_, p)| p);
    let original_tc = existing_tc_part
        .as_deref()
        .map(|name| rels::require(path, name))
        .transpose()?;
    let is_thread = |rel: &Rel| is_note_relationship(rel, "threadedComment");
    let kept_rels = rels::remove(&old_rels, is_thread)?.unwrap_or_else(|| old_rels.clone());

    if threads.is_empty() {
        if let Some(old_tc) = existing_tc_part {
            crate::patch::append_entries(path, &[(rels_part, kept_rels.into_bytes())])?;
            let _ = crate::patch::remove_entry(path, &old_tc);
        }
        return Ok(());
    }

    let tc_part = existing_tc_part.unwrap_or_else(|| {
        let mut n = 1usize;
        loop {
            let cand = format!("xl/threadedComments/threadedComment{n}.xml");
            if !all_entries.contains(&cand) {
                break cand;
            }
            n += 1;
        }
    });

    let book = rels::require(path, rels::WORKBOOK)?;
    let owner = people_target(&book)?;
    let person_part = if let Some(existing) = &owner {
        existing.clone()
    } else if !all_entries.contains(PERSON_DEFAULT) {
        PERSON_DEFAULT.to_owned()
    } else {
        (2..)
            .map(|i| format!("xl/persons/person{i}.xml"))
            .find(|name| !all_entries.contains(name))
            .unwrap()
    };
    let prior_people = owner
        .as_deref()
        .map(|p| rels::require(path, p))
        .transpose()?;
    let blank = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><personList xmlns="{THREAD_NS}"/>"#
    );
    let people = prior_people
        .as_deref()
        .map(parse_persons)
        .unwrap_or_default();
    let mut person_by_name = HashMap::new();
    let mut person_list: Vec<(String, String)> = Vec::new();
    let mut used_person_ids = std::collections::HashSet::new();
    let mut ambiguous = std::collections::HashSet::new();
    for (id, disp) in &people {
        used_person_ids.insert(id.to_ascii_uppercase());
        if person_by_name.insert(disp.clone(), id.clone()).is_some() {
            ambiguous.insert(disp.clone());
        }
    }
    person_by_name.retain(|disp, _| !ambiguous.contains(disp));
    let prior = original_tc
        .as_deref()
        .map(prior_authors)
        .transpose()?
        .unwrap_or_default();
    let mut ensure_person = |name: &str| -> String {
        let disp = if name.trim().is_empty() { "CELLAN" } else { name.trim() };
        if let Some(id) = person_by_name.get(disp) {
            return id.clone();
        }
        let mut id = deterministic_ooxml_guid(b"CELLAN-OOXML-PERSON-V1:", disp);
        while !used_person_ids.insert(id.to_ascii_uppercase()) {
            id = new_ooxml_guid();
        }
        person_by_name.insert(disp.to_string(), id.clone());
        person_list.push((id.clone(), disp.to_string()));
        id
    };

    let mut items: Vec<(u32, u32, &ThreadedComment)> = threads
        .iter()
        .map(|(k, tc)| (k.row, k.col, tc))
        .collect();
    items.sort_unstable_by_key(|&(r, c, _)| (r, c));

    let mut tc_xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><ThreadedComments xmlns=\"http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments\">",
    );
    let mut used_comment_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for &(r, c, tc) in &items {
        let coord = crate::model::cell_name(r, c);
        let mut root_id = String::new();
        for (i, entry) in tc.entries.iter().enumerate() {
            let trimmed_id = entry.id.trim();
            let pid = prior
                .get(&trimmed_id.to_ascii_uppercase())
                .filter(|id| people.get(*id) == Some(&entry.author))
                .cloned()
                .unwrap_or_else(|| ensure_person(&entry.author));
            let eid = if is_valid_ooxml_guid(trimmed_id)
                && used_comment_ids.insert(trimmed_id.to_ascii_uppercase())
            {
                trimmed_id.to_ascii_uppercase()
            } else {
                let mut g = new_ooxml_guid();
                while !used_comment_ids.insert(g.to_ascii_uppercase()) {
                    g = new_ooxml_guid();
                }
                g
            };
            if i == 0 {
                root_id = eid.clone();
            }
            let dt = if entry.timestamp.trim().is_empty() {
                "2026-01-01T00:00:00.00"
            } else {
                entry.timestamp.as_str()
            };
            let parent_attr = if i > 0 && !root_id.is_empty() {
                format!(" parentId=\"{}\"", crate::xml_text::attr(&root_id))
            } else {
                String::new()
            };
            let done_attr = if i == 0 && tc.resolved { " done=\"1\"" } else { "" };
            tc_xml.push_str(&format!(
                "<threadedComment ref=\"{coord}\" dT=\"{}\" personId=\"{}\" id=\"{}\"{parent_attr}{done_attr}><text>{}</text></threadedComment>",
                crate::xml_text::attr(dt),
                crate::xml_text::attr(&pid),
                crate::xml_text::attr(&eid),
                crate::xml_text::text(&entry.text)
            ));
        }
    }
    tc_xml.push_str("</ThreadedComments>");

    let mut pending = Vec::new();
    if let Some(original) = original_tc {
        let next = merge_thread_rows(&original, tc_xml)?;
        if original != next {
            pending.push((tc_part.clone(), next.into_bytes()));
        }
    } else {
        pending.push((tc_part.clone(), tc_xml.into_bytes()));
        let link = Rel::new(
            rels::next_id_in(&kept_rels),
            "http://schemas.microsoft.com/office/2017/10/relationships/threadedComment",
            crate::fixups::relative_to(&rels_part, &tc_part),
        );
        let output = rels::append(&kept_rels, &[link])?;
        pending.push((rels_part, output.into_bytes()));
    }
    if !person_list.is_empty() || owner.is_none() {
        let people_xml = update_people(prior_people.as_deref().unwrap_or(&blank), &person_list)?;
        pending.push((person_part.clone(), people_xml.into_bytes()));
    }
    if owner.is_none() {
        let link = Rel::new(
            rels::next_id_in(&book),
            PERSON_REL,
            crate::fixups::relative_to(rels::WORKBOOK, &person_part),
        );
        let updated = rels::append(&book, &[link])?;
        pending.push((rels::WORKBOOK.into(), updated.into_bytes()));
    }

    // [Content_Types].xml
    if let Some(raw_ct) = crate::fixups::read_part(path, "[Content_Types].xml") {
        let ct_xml = crate::xlsx::patch_xml_text(&raw_ct, "[Content_Types].xml")?;
        let overrides = [
            (tc_part.as_str(), "application/vnd.ms-excel.threadedcomments+xml"),
            (person_part.as_str(), "application/vnd.ms-excel.person+xml"),
        ];
        if let Some(ct) = crate::fixups::append_content_types(&ct_xml, None, overrides)? {
            pending.push(("[Content_Types].xml".to_string(), ct.into_bytes()));
        }
    }

    crate::patch::append_entries(path, &pending)?;
    Ok(())
}

/// 表名 → 批注列表（自动识别 .xlsx 与 .xls）
pub fn load_notes(path: &Path) -> Result<HashMap<String, Vec<Note>>> {
    let head = {
        let mut f = std::fs::File::open(path)?;
        let mut b = [0u8; 4];
        let n = f.read(&mut b).unwrap_or(0);
        (n, b)
    };
    if head.0 >= 4 && head.1 == [0xD0, 0xCF, 0x11, 0xE0] {
        return Ok(load_xls_notes(path));
    }

    let targets = crate::patch::sheet_targets(path)?;
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    load_notes_from_zip(&mut zip, &targets)
}

pub(crate) fn load_notes_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
) -> Result<HashMap<String, Vec<Note>>> {
    let persons = read_people(zip)?;

    let mut out = HashMap::new();
    for (name, sheet_path) in targets.iter() {
        let dir = sheet_path.rsplit_once('/').map_or("xl/worksheets", |(dir, _)| dir);
        let rels = crate::package_rels::part_for(sheet_path);
        let Ok(xml) = crate::xlsx::read_zip_text(zip, &rels) else { continue };
        let (legacy_targets, threaded_targets) = find_comment_targets(&xml);
        if legacy_targets.is_empty() && threaded_targets.is_empty() {
            continue;
        }
        let mut by_cell: HashMap<(u32, u32), Note> = HashMap::new();
        let mut order: Vec<(u32, u32)> = Vec::new();

        for target in legacy_targets {
            let entry = resolve_comment_part(dir, &target);
            if let Some(cx) = crate::fixups::read_zip_part_string_limited(
                zip,
                &entry,
                crate::fixups::open_part_cap(&entry),
            ) {
                for n in parse_comments(&cx) {
                    let key = (n.r, n.c);
                    if !by_cell.contains_key(&key) {
                        order.push(key);
                    }
                    by_cell.insert(key, n);
                }
            }
        }

        // 新版 Excel 2019/2021/365「新建批注」默认写入 threadedComment，且常在旧 comments 里留兼容提示占位文；
        // 用真实线程批注覆盖同坐标的旧占位提示。
        for target in threaded_targets {
            let entry = resolve_comment_part(dir, &target);
            if let Some(tx) = crate::fixups::read_zip_part_string_limited(
                zip,
                &entry,
                crate::fixups::open_part_cap(&entry),
            ) {
                for n in parse_threaded_comments(&tx, &persons) {
                    let key = (n.r, n.c);
                    if !by_cell.contains_key(&key) {
                        order.push(key);
                    }
                    by_cell.insert(key, n);
                }
            }
        }

        if !by_cell.is_empty() {
            let notes: Vec<Note> = order
                .into_iter()
                .filter_map(|k| by_cell.remove(&k))
                .collect();
            if !notes.is_empty() {
                out.insert(name.clone(), notes);
            }
        }
    }
    Ok(out)
}

fn resolve_comment_part(sheet_dir: &str, target: &str) -> String {
    if let Some(t) = target.strip_prefix('/') {
        return t.to_string();
    }
    if target.starts_with("xl/") {
        return target.to_string();
    }
    crate::fixups::resolve_target(&format!("{sheet_dir}/_rels/"), target)
}

#[cfg(test)]
fn find_comments_target(rels_xml: &str) -> Option<String> {
    let (legacy, _) = find_comment_targets(rels_xml);
    legacy
        .into_iter()
        .next()
        .map(|t| t.trim_start_matches("../").to_string())
}

// The type URI, not just its final word, identifies the owner of a part.
// Private relationships can use the same trailing name as a comment or drawing.
fn is_note_relationship(rel: &crate::package_rels::Rel, kind: &str) -> bool {
    let Some((base, name)) = rel.kind.trim_end_matches('/').rsplit_once('/') else { return false };
    !rel.external && name == kind && (xml_scope::is_office_rels_ns(base)
        || (kind == "threadedComment" && base == "http://schemas.microsoft.com/office/2017/10/relationships"))
}

fn find_comment_targets(rels_xml: &str) -> (Vec<String>, Vec<String>) {
    let mut legacy = Vec::new();
    let mut threaded = Vec::new();
    for rel in crate::package_rels::list(rels_xml).into_iter().filter(|rel| !rel.target.is_empty()) {
        if is_note_relationship(&rel, "comments") {
            legacy.push(rel.target);
        } else if is_note_relationship(&rel, "threadedComment") {
            threaded.push(rel.target);
        }
    }
    (legacy, threaded)
}

/// 取本地名（去掉前缀）
fn local(name: &str) -> &str {
    match name.rsplit_once(':') {
        Some((_, l)) => l,
        None => name,
    }
}

fn decode_general_ref(raw: &str) -> Option<char> {
    match raw {
        "lt" => Some('<'),
        "gt" => Some('>'),
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            if let Some(hex) = raw.strip_prefix("#x").or_else(|| raw.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = raw.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                None
            }
        }
    }
}

fn normalize_note_text(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end_matches('\0')
        .to_string()
}

pub fn parse_comments(xml: &str) -> Vec<Note> {
    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(false);
    // Empty authors own an index just like <author></author>.
    r.config_mut().expand_empty_elements = true;
    let mut ns = crate::xlsx::sheets::PartNamespace::default();
    let mut depth = 0usize;
    let mut authors: Vec<String> = Vec::new();
    let mut notes: Vec<Note> = Vec::new();
    let mut in_authors = false;
    let mut in_comments = false;
    let mut in_author = false;
    let mut author_buf = String::new();
    let mut cur: Option<Note> = None;
    let mut author_id = 0usize;
    let mut in_text = false;
    let mut in_t = false;
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref());
                if depth == 0 {
                    if name != "comments" || ns.set_root(&e).is_err() {
                        break;
                    }
                } else if name == "extLst" || !ns.enter(&e, true).unwrap_or(false) {
                    if r.read_to_end(e.name()).is_err() {
                        break;
                    }
                    continue;
                }
                depth += 1;
                if depth == 2 && name == "authors" {
                    in_authors = true;
                } else if depth == 3 && in_authors && name == "author" {
                    in_author = true;
                    author_buf.clear();
                } else if depth == 2 && name == "commentList" {
                    in_comments = true;
                } else if depth == 3 && in_comments && name == "comment" {
                    let mut coord = String::new();
                    let mut aid = 0usize;
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        if k == "ref" {
                            coord = v;
                        } else if k == "authorId" {
                            aid = v.parse().unwrap_or(0);
                        }
                    }
                    if let Some((row, col)) = crate::a1::parse_cell_ignoring_dollar(&coord) {
                        author_id = aid;
                        cur = Some(Note {
                            r: row,
                            c: col,
                            text: String::new(),
                            author: String::new(),
                        });
                    }
                } else if cur.is_some() && name == "text" {
                    in_text = true;
                } else if (in_text || cur.is_some()) && name == "t" {
                    in_t = true;
                }
            }
            Ok(Event::Text(t)) => {
                let raw: &str = &t;
                let txt = crate::model::xml_unescape(raw);
                if in_author {
                    author_buf.push_str(&txt);
                } else if in_t {
                    if let Some(n) = cur.as_mut() {
                        n.text.push_str(&txt);
                    }
                }
            }
            Ok(Event::CData(c)) => {
                let txt: &str = c.as_ref();
                if in_author {
                    author_buf.push_str(txt);
                } else if in_t || in_text {
                    if let Some(n) = cur.as_mut() {
                        n.text.push_str(txt);
                    }
                }
            }
            Ok(Event::GeneralRef(g)) => {
                let gname = String::from_utf8_lossy(g.as_ref().as_ref()).to_string();
                if let Some(ch) = decode_general_ref(&gname) {
                    if in_author {
                        author_buf.push(ch);
                    } else if in_t {
                        if let Some(n) = cur.as_mut() {
                            n.text.push(ch);
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref());
                ns.leave();
                depth = depth.saturating_sub(1);
                if name == "author" && in_author {
                    authors.push(author_buf.trim().to_string());
                    in_author = false;
                } else if depth == 1 && name == "authors" {
                    in_authors = false;
                } else if depth == 1 && name == "commentList" {
                    in_comments = false;
                } else if name == "t" {
                    in_t = false;
                } else if name == "text" {
                    in_text = false;
                } else if name == "comment" {
                    if let Some(mut n) = cur.take() {
                        n.author = authors.get(author_id).cloned().unwrap_or_default();
                        n.text = normalize_note_text(&n.text);
                        if !n.text.is_empty() {
                            notes.push(n);
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    notes
}

fn parse_persons(xml: &str) -> HashMap<String, String> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return HashMap::new();
    };
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    if root.tag_name().name() != "personList" || !matches!(ns, None | Some(THREAD_NS)) {
        return HashMap::new();
    }
    root.children()
        .filter(|n| {
            n.is_element() && n.tag_name().name() == "person" && n.tag_name().namespace() == ns
        })
        .filter_map(|node| {
            let id = node.unqualified_attr("id")?.to_string();
            Some((
                id,
                node.unqualified_attr("displayName")
                    .unwrap_or("")
                    .to_string(),
            ))
        })
        .collect()
}

pub fn parse_threaded_comments(xml: &str, persons: &HashMap<String, String>) -> Vec<Note> {
    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(false);
    let mut grouped: HashMap<(u32, u32), Note> = HashMap::new();
    let mut order: Vec<(u32, u32)> = Vec::new();
    let mut cur: Option<(u32, u32, String, String)> = None; // (r, c, author, text)
    let mut in_text = false;

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let name = local(e.name().as_ref()).to_string();
                if name == "threadedComment" {
                    let mut coord = String::new();
                    let mut pid = String::new();
                    for a in e.attributes().flatten() {
                        let k = local(a.key.as_ref());
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        if k == "ref" {
                            coord = v;
                        } else if k == "personId" {
                            pid = v;
                        }
                    }
                    if let Some((row, col)) = crate::a1::parse_cell_ignoring_dollar(&coord) {
                        let author = persons.get(&pid).cloned().unwrap_or_default();
                        cur = Some((row, col, author, String::new()));
                    }
                } else if cur.is_some() && (name == "text" || name == "t") {
                    in_text = true;
                }
            }
            Ok(Event::Text(t)) if in_text => {
                if let Some((_, _, _, buf)) = cur.as_mut() {
                    buf.push_str(&crate::model::xml_unescape(&t));
                }
            }
            Ok(Event::CData(c)) if in_text => {
                if let Some((_, _, _, buf)) = cur.as_mut() {
                    buf.push_str(c.as_ref());
                }
            }
            Ok(Event::GeneralRef(g)) if in_text => {
                let gname = String::from_utf8_lossy(g.as_ref().as_ref()).to_string();
                if let Some(ch) = decode_general_ref(&gname) {
                    if let Some((_, _, _, buf)) = cur.as_mut() {
                        buf.push(ch);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = local(e.name().as_ref()).to_string();
                if name == "text" || name == "t" {
                    in_text = false;
                } else if name == "threadedComment" {
                    if let Some((row, col, author, raw_txt)) = cur.take() {
                        let txt = normalize_note_text(&raw_txt);
                        if !txt.is_empty() {
                            let key = (row, col);
                            if let Some(existing) = grouped.get_mut(&key) {
                                let reply_line = if author.is_empty() {
                                    txt
                                } else {
                                    format!("{author}：{txt}")
                                };
                                existing.text.push('\n');
                                existing.text.push_str(&reply_line);
                            } else {
                                order.push(key);
                                grouped.insert(
                                    key,
                                    Note {
                                        r: row,
                                        c: col,
                                        text: txt,
                                        author,
                                    },
                                );
                            }
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    order
        .into_iter()
        .filter_map(|k| grouped.remove(&k))
        .collect()
}

// ---------------- BIFF8 (.xls) 批注解析 ----------------

fn u16le(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

fn u32le(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(i)?,
        *b.get(i + 1)?,
        *b.get(i + 2)?,
        *b.get(i + 3)?,
    ]))
}

fn read_biff_unicode(b: &[u8], at: usize) -> Option<String> {
    let cch = u16le(b, at)? as usize;
    let flags = *b.get(at + 2)?;
    let wide = flags & 1 != 0;
    let byte_len = if wide { cch * 2 } else { cch };
    let raw = b.get(at + 3..at + 3 + byte_len)?;
    let s = if wide {
        let units: Vec<u16> = raw
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        raw.iter().map(|&ch| ch as char).collect()
    };
    Some(s)
}

/// 单表 BIFF8 批注（OBJ + TXO + CONTINUE + NOTE）状态机，供 `parse_xls_notes_stream` 与
/// 单遍 BIFF8 加载器共享，避免为批注二次扫描整条 Workbook 流。
#[derive(Default)]
pub(crate) struct XlsSheetNoteState {
    obj_texts: HashMap<u16, String>,
    raw_notes: Vec<(u32, u32, u16, String, String)>,
    last_comment_obj: Option<u16>,
    pending_txo: Option<(u16, usize, Vec<u16>)>,
}

impl XlsSheetNoteState {
    pub(crate) fn reset(&mut self) {
        self.obj_texts.clear();
        self.raw_notes.clear();
        self.last_comment_obj = None;
        self.pending_txo = None;
    }

    pub(crate) fn feed(&mut self, typ: u16, body: &[u8]) {
        const OBJ: u16 = 0x005D;
        const TXO: u16 = 0x01B6;
        const CONTINUE_REC: u16 = 0x003C;
        const NOTE_REC: u16 = 0x001C;

        if typ != CONTINUE_REC {
            if let Some((oid, _, acc)) = self.pending_txo.take() {
                self.obj_texts.insert(oid, String::from_utf16_lossy(&acc));
            }
        }
        match typ {
            OBJ if body.len() >= 8 => {
                let ft = u16le(body, 0).unwrap_or(0);
                let ot = u16le(body, 4).unwrap_or(0);
                let id = u16le(body, 6).unwrap_or(0);
                if ft == 0x0015 && ot == 0x0019 {
                    self.last_comment_obj = Some(id);
                } else {
                    self.last_comment_obj = None;
                }
            }
            TXO if body.len() >= 14 => {
                if let Some(oid) = self.last_comment_obj.take() {
                    let cch = u16le(body, 10).unwrap_or(0) as usize;
                    if cch > 0 {
                        self.pending_txo = Some((oid, cch, Vec::with_capacity(cch)));
                    } else {
                        self.obj_texts.insert(oid, String::new());
                    }
                }
            }
            CONTINUE_REC => {
                if let Some((oid, rem, mut acc)) = self.pending_txo.take() {
                    let Some((&flags, raw)) = body.split_first() else {
                        self.pending_txo = Some((oid, rem, acc));
                        return;
                    };
                    let take = if flags & 1 != 0 {
                        let n = (raw.len() / 2).min(rem);
                        acc.extend(raw[..2 * n].chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])));
                        n
                    } else {
                        let n = raw.len().min(rem);
                        acc.extend(raw[..n].iter().copied().map(u16::from));
                        n
                    };
                    if take < rem {
                        self.pending_txo = Some((oid, rem - take, acc));
                    } else {
                        self.obj_texts.insert(oid, String::from_utf16_lossy(&acc));
                    }
                }
            }
            NOTE_REC if body.len() >= 8 => {
                let rw = u16le(body, 0).unwrap_or(0) as u32;
                let col = u16le(body, 2).unwrap_or(0) as u32;
                let id_obj = u16le(body, 6).unwrap_or(0);
                let author = read_biff_unicode(body, 8).unwrap_or_default();
                let inline = if id_obj == 0 {
                    let cch = u16le(body, 4).unwrap_or(0) as usize;
                    if cch > 0 && 6 + cch <= body.len() {
                        body[6..6 + cch].iter().map(|&b| char::from(b)).collect()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                self.raw_notes.push((rw, col, id_obj, author, inline));
            }
            _ => {}
        }
    }

    pub(crate) fn flush(&mut self) -> Vec<Note> {
        if let Some((oid, _, acc)) = self.pending_txo.take() {
            self.obj_texts.insert(oid, String::from_utf16_lossy(&acc));
        }
        self.last_comment_obj = None;
        if self.raw_notes.is_empty() {
            self.obj_texts.clear();
            return Vec::new();
        }
        let mut sheet_notes = Vec::with_capacity(self.raw_notes.len());
        for (r, c, id_obj, author, inline_txt) in self.raw_notes.drain(..) {
            // An empty TxO still represents an authored comment on this cell.
            if let Some(text) = self.obj_texts.get(&id_obj).cloned()
                .or_else(|| (!inline_txt.is_empty()).then_some(inline_txt)) {
                sheet_notes.push(Note {
                    r,
                    c,
                    text,
                    author,
                });
            }
        }
        self.obj_texts.clear();
        sheet_notes
    }
}

pub fn parse_xls_notes_stream(stream: &[u8]) -> HashMap<String, Vec<Note>> {
    const BOUNDSHEET: u16 = 0x0085;
    const EOF_REC: u16 = 0x000A;

    let mut bounds: Vec<(u32, String)> = Vec::new();
    let mut min_bound = usize::MAX;
    let mut i = 0usize;
    while i + 4 <= stream.len() {
        if i >= min_bound {
            break;
        }
        let typ = u16le(stream, i).unwrap_or(0);
        let len = u16le(stream, i + 2).unwrap_or(0) as usize;
        if typ == EOF_REC {
            break;
        }
        let body = &stream[(i + 4).min(stream.len())..(i + 4 + len).min(stream.len())];
        if typ == BOUNDSHEET && body.len() >= 8 {
            let off = u32le(body, 0).unwrap_or(0);
            if (off as usize) > i {
                min_bound = min_bound.min(off as usize);
            }
            let cch = body[6] as usize;
            let flags = body[7];
            let wide = flags & 1 != 0;
            let raw = &body[8..(8 + if wide { cch * 2 } else { cch }).min(body.len())];
            let name = if wide {
                let u: Vec<u16> = raw
                    .chunks(2)
                    .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                    .collect();
                String::from_utf16_lossy(&u)
            } else {
                raw.iter().map(|&ch| char::from(ch)).collect()
            };
            bounds.push((off, name));
        }
        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }
    bounds.sort_by_key(|(off, _)| *off);

    let mut out: HashMap<String, Vec<Note>> = HashMap::new();
    if bounds.is_empty() {
        return out;
    }

    let mut cur_sheet: Option<usize> = None;
    let mut stream_depth = 0u32;
    let mut next_bound = 0usize;
    let mut state = XlsSheetNoteState::default();

    let mut i = (bounds[0].0 as usize).min(stream.len());
    while i + 4 <= stream.len() {
        while next_bound < bounds.len() && (i as u32) >= bounds[next_bound].0 {
            if let Some(prev_si) = cur_sheet.take() {
                let list = state.flush();
                if !list.is_empty()
                    && let Some((_, name)) = bounds.get(prev_si)
                {
                    out.insert(name.clone(), list);
                }
            }
            cur_sheet = Some(next_bound);
            stream_depth = 0;
            state.reset();
            next_bound += 1;
        }
        let typ = u16le(stream, i).unwrap_or(0);
        let len = u16le(stream, i + 2).unwrap_or(0) as usize;
        let body = &stream[(i + 4).min(stream.len())..(i + 4 + len).min(stream.len())];

        if cur_sheet.is_some() {
            match typ {
                0x0809 => stream_depth += 1,
                EOF_REC if stream_depth > 1 => stream_depth -= 1,
                _ if stream_depth > 1 => {}
                EOF_REC => {
                    if let Some(si) = cur_sheet.take() {
                        let list = state.flush();
                        if !list.is_empty()
                            && let Some((_, name)) = bounds.get(si)
                        {
                            out.insert(name.clone(), list);
                        }
                    }
                }
                _ => state.feed(typ, body),
            }
        }

        let next = (i + 4 + len).min(stream.len());
        if next <= i {
            break;
        }
        i = next;
    }

    if let Some(si) = cur_sheet.take() {
        let list = state.flush();
        if !list.is_empty()
            && let Some((_, name)) = bounds.get(si)
        {
            out.insert(name.clone(), list);
        }
    }
    out
}

fn load_xls_notes(path: &Path) -> HashMap<String, Vec<Note>> {
    let Some(stream) = crate::cfb::read_workbook_stream_file(path) else {
        return HashMap::new();
    };
    parse_xls_notes_stream(&stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_drawing_uses_sheet_namespace_and_respects_existing_role_bindings() {
        for (s, rel) in [
            ("http://schemas.openxmlformats.org/spreadsheetml/2006/main", xml_scope::OFFICE_RELS),
            ("http://purl.oclc.org/ooxml/spreadsheetml/main", xml_scope::STRICT_RELS),
        ] {
            let xml = format!(r#"<s:worksheet xmlns:s="{s}" xmlns:r="urn:vendor" label="a>b"><s:sheetData/><r:legacyDrawing r:id="vendor"/><s:extLst/></s:worksheet>"#);
            let edited = set_legacy_drawing(&xml, "rId7").unwrap();
            let doc = roxmltree::Document::parse(&edited).unwrap();
            let node = xml_scope::child(doc.root_element(), "legacyDrawing").unwrap();
            assert_eq!(node.attribute((rel, "id")), Some("rId7"));
            assert_eq!(node.lookup_namespace_uri(Some("r")), Some("urn:vendor"));
            assert_eq!(node.next_sibling_element().unwrap().tag_name().name(), "extLst");
            assert_eq!(strip_legacy_drawing(&edited, &["rId7".into()]).unwrap(), xml);
        }
        let ambiguous = format!(r#"<worksheet xmlns:r="{}" xmlns:q="{}"><legacyDrawing r:id="a" q:id="b"/></worksheet>"#,
            xml_scope::OFFICE_RELS, xml_scope::STRICT_RELS);
        assert!(set_legacy_drawing(&ambiguous, "c").is_err());
        assert!(strip_legacy_drawing(&ambiguous, &["a".into()]).is_err());
    }

    #[test]
    fn parses_comments_xml_and_cdata() {
        let xml = r#"<comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <authors><author>张三</author><author>李四</author></authors>
          <commentList>
            <comment ref="B2" authorId="0"><text><r><t>这行要复核</t></r></text></comment>
            <comment ref="A3" authorId="1"><text><r><t>第一段</t></r><r><t>第二段</t></r></text></comment>
            <comment ref="C4" authorId="0"><text><t><![CDATA[WPS CDATA 批注]]></t></text></comment>
          </commentList>
        </comments>"#;
        let notes = parse_comments(xml);
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[0].r, 1);
        assert_eq!(notes[0].c, 1);
        assert_eq!(notes[0].author, "张三");
        assert_eq!(notes[0].text, "这行要复核");
        assert_eq!(notes[1].text, "第一段第二段", "多段富文本要拼起来");
        assert_eq!(notes[1].author, "李四");
        assert_eq!(notes[2].text, "WPS CDATA 批注");
    }

    #[test]
    fn parses_threaded_comments_with_persons() {
        let persons_xml = r#"<personList><person id="{P-1}" displayName="王五"/><person id="{P-2}" displayName="赵六"/></personList>"#;
        let tc_xml = r#"<ThreadedComments>
            <threadedComment ref="D5" personId="{P-1}" id="{C-1}"><text>请确认含税单价</text></threadedComment>
            <threadedComment ref="D5" personId="{P-2}" parentId="{C-1}" id="{C-2}"><text>已与供应商核实无误</text></threadedComment>
        </ThreadedComments>"#;
        let persons = parse_persons(persons_xml);
        let notes = parse_threaded_comments(tc_xml, &persons);
        assert_eq!(notes.len(), 1);
        assert_eq!((notes[0].r, notes[0].c), (4, 3));
        assert_eq!(notes[0].author, "王五");
        assert_eq!(notes[0].text, "请确认含税单价\n赵六：已与供应商核实无误");
    }

    #[test]
    fn load_notes_from_zip_and_write_threaded_comments_resolve_persons_without_by_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("persons-no-by-index.xlsx");
        let wb = crate::Workbook::new_blank();
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let mut threads = HashMap::new();
        threads.insert(
            crate::model::CellRef::new(1, 2),
            ThreadedComment {
                r: 1,
                c: 2,
                resolved: false,
                entries: vec![
                    ThreadEntry {
                        id: "{E-1}".into(),
                        author: "财务甲".into(),
                        timestamp: "2026-03-01T10:00:00Z".into(),
                        text: "核对税金".into(),
                    },
                    ThreadEntry {
                        id: "{E-2}".into(),
                        author: "审计乙".into(),
                        timestamp: "2026-03-01T11:00:00Z".into(),
                        text: "已确认无误".into(),
                    },
                ],
            },
        );
        // Exercises `write_sheet_threaded_comments` (`z.file_names()` instead of `z.by_index(i)`).
        write_sheet_threaded_comments(&path, "Sheet1", &threads).unwrap();

        // Inject a secondary `xl/persons/person2.xml` plus extra non-person entries to verify
        // central-directory `file_names()` scanning picks up all `xl/persons/*.xml` parts.
        crate::fixups::write_parts(
            &path,
            &[
                (
                    "xl/persons/person2.xml".into(),
                    r#"<?xml version="1.0" encoding="UTF-8"?><personList><person id="{EXTRA-P}" displayName="复核丙"/></personList>"#.as_bytes().to_vec(),
                ),
                ("xl/customExtra/dummy.bin".into(), vec![0u8; 256]),
            ],
        )
        .unwrap();

        let from_path = load_notes(&path).unwrap();
        let targets = crate::patch::sheet_targets(&path).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let from_zip = load_notes_from_zip(&mut zip, &targets).unwrap();
        drop(zip);

        assert_eq!(from_path, from_zip);
        let sheet_notes = &from_zip["Sheet1"];
        assert_eq!(sheet_notes.len(), 1);
        assert_eq!((sheet_notes[0].r, sheet_notes[0].c), (1, 2));
        assert_eq!(sheet_notes[0].author, "财务甲");
        assert_eq!(sheet_notes[0].text, "核对税金\n审计乙：已确认无误");

        // Second write-back with an appended reply must round-trip cleanly.
        let mut updated = load_threaded_comments(&path).unwrap().remove("Sheet1").unwrap();
        updated[0].entries.push(ThreadEntry {
            id: "{E-3}".into(),
            author: "经理丁".into(),
            timestamp: "2026-03-01T12:00:00Z".into(),
            text: "同意入账".into(),
        });
        let map: HashMap<_, _> = updated
            .into_iter()
            .map(|tc| (crate::model::CellRef::new(tc.r, tc.c), tc))
            .collect();
        write_sheet_threaded_comments(&path, "Sheet1", &map).unwrap();

        let reopened = load_notes(&path).unwrap();
        assert_eq!(
            reopened["Sheet1"][0].text,
            "核对税金\n审计乙：已确认无误\n经理丁：同意入账"
        );
    }

    #[test]
    fn parses_biff8_xls_notes_stream() {
        fn rec(typ: u16, body: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(&typ.to_le_bytes());
            v.extend_from_slice(&(body.len() as u16).to_le_bytes());
            v.extend_from_slice(body);
            v
        }
        let mut s = Vec::new();
        s.extend(rec(0x0809, &[0u8; 4]));
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(6);
        bs.push(0);
        bs.extend_from_slice(b"Sheet1");
        let bs_rec = rec(0x0085, &bs);
        let off = (s.len() + bs_rec.len() + 4) as u32;
        let mut bs_fixed = bs_rec;
        bs_fixed[4..8].copy_from_slice(&off.to_le_bytes());
        s.extend(bs_fixed);
        s.extend(rec(0x000A, &[]));

        // Worksheet substream
        s.extend(rec(0x0809, &[0u8; 4]));
        // OBJ: ftCmo(0x0015), cb=18, ot=0x0019(Comment), id=7
        let mut obj = vec![0u8; 22];
        obj[0..2].copy_from_slice(&0x0015u16.to_le_bytes());
        obj[2..4].copy_from_slice(&18u16.to_le_bytes());
        obj[4..6].copy_from_slice(&0x0019u16.to_le_bytes());
        obj[6..8].copy_from_slice(&7u16.to_le_bytes());
        s.extend(rec(0x005D, &obj));

        // TXO + CONTINUE (UTF-16LE "核对发票")
        let text_utf16: Vec<u16> = "核对发票".encode_utf16().collect();
        let mut txo = vec![0u8; 18];
        txo[10..12].copy_from_slice(&(text_utf16.len() as u16).to_le_bytes());
        s.extend(rec(0x01B6, &txo));
        let mut cont = vec![1u8]; // UTF-16LE flag
        for u in &text_utf16 {
            cont.extend_from_slice(&u.to_le_bytes());
        }
        s.extend(rec(0x003C, &cont));

        // NOTE: row=1, col=2, grbit=0, idObj=7, author="财务部"
        let author_utf16: Vec<u16> = "财务部".encode_utf16().collect();
        let mut note = Vec::new();
        note.extend_from_slice(&1u16.to_le_bytes());
        note.extend_from_slice(&2u16.to_le_bytes());
        note.extend_from_slice(&0u16.to_le_bytes());
        note.extend_from_slice(&7u16.to_le_bytes());
        note.extend_from_slice(&(author_utf16.len() as u16).to_le_bytes());
        note.push(1);
        for u in &author_utf16 {
            note.extend_from_slice(&u.to_le_bytes());
        }
        s.extend(rec(0x001C, &note));
        s.extend(rec(0x000A, &[]));

        let parsed = parse_xls_notes_stream(&s);
        let list = parsed.get("Sheet1").expect("Sheet1 notes");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].r, 1);
        assert_eq!(list[0].c, 2);
        assert_eq!(list[0].author, "财务部");
        assert_eq!(list[0].text, "核对发票");
    }

    #[test]
    fn rela_paths() {
        let rels = r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="../comments/comment1.xml"/></Relationships>"#;
        assert_eq!(find_comments_target(rels), Some("comments/comment1.xml".into()));
        assert_eq!(
            resolve_comment_part("xl/worksheets", "../comments1.xml"),
            "xl/comments1.xml"
        );
        assert_eq!(
            resolve_comment_part("xl/worksheets", "xl/comments1.xml"),
            "xl/comments1.xml"
        );
        assert_eq!(
            resolve_comment_part("xl/worksheets", "/xl/comments1.xml"),
            "xl/comments1.xml"
        );
    }

    #[test]
    fn h1_multi_sheet_threaded_comments_in_same_stage_allocate_distinct_parts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h1_staged_threads.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "S1".into();
        wb.sheets.push(crate::model::Sheet::new("S2"));
        wb.sheets.push(crate::model::Sheet::new("S3"));
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let make_thread = |author: &str, text: &str| {
            let mut m = HashMap::new();
            m.insert(
                crate::model::CellRef::new(0, 0),
                ThreadedComment {
                    r: 0,
                    c: 0,
                    resolved: false,
                    entries: vec![ThreadEntry {
                        id: new_ooxml_guid(),
                        author: author.into(),
                        timestamp: "2026-01-01T00:00:00Z".into(),
                        text: text.into(),
                    }],
                },
            );
            m
        };

        // 1) Direct stage test: write 3 sheets' threaded comments in ONE PATCH_STAGE without flushing.
        let t1 = make_thread("Alice", "Sheet1 thread");
        let t2 = make_thread("Bob", "Sheet2 thread");
        let t3 = make_thread("Carol", "Sheet3 thread");
        crate::patch::begin_stage_for(&path);
        write_sheet_threaded_comments(&path, "S1", &t1).unwrap();
        write_sheet_threaded_comments(&path, "S2", &t2).unwrap();
        write_sheet_threaded_comments(&path, "S3", &t3).unwrap();
        crate::patch::commit_stage(&path).unwrap();

        assert!(crate::xlsx::read_part(&path, "xl/threadedComments/threadedComment1.xml").is_some());
        assert!(crate::xlsx::read_part(&path, "xl/threadedComments/threadedComment2.xml").is_some());
        assert!(crate::xlsx::read_part(&path, "xl/threadedComments/threadedComment3.xml").is_some());
        let loaded = load_threaded_comments(&path).unwrap();
        assert_eq!(loaded["S1"][0].entries[0].text, "Sheet1 thread");
        assert_eq!(loaded["S2"][0].entries[0].text, "Sheet2 thread");
        assert_eq!(loaded["S3"][0].entries[0].text, "Sheet3 thread");

        // 2) Full xlsx::save_atomic roundtrip across 3 sheets with dirty threads simultaneously.
        let path2 = dir.path().join("h1_save_atomic_threads.xlsx");
        wb.sheets[0].threads = make_thread("Alice", "Save S1").into();
        wb.sheets[0].threads_dirty = true;
        wb.sheets[1].threads = make_thread("Bob", "Save S2").into();
        wb.sheets[1].threads_dirty = true;
        wb.sheets[2].threads = make_thread("Carol", "Save S3").into();
        wb.sheets[2].threads_dirty = true;
        crate::xlsx::save_atomic(&path2, &wb).unwrap();

        let (reopened, diag) = crate::xlsx::load_diag(&path2).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(
            reopened.sheets[0].threads[&crate::model::CellRef::new(0, 0)].entries[0].text,
            "Save S1"
        );
        assert_eq!(
            reopened.sheets[1].threads[&crate::model::CellRef::new(0, 0)].entries[0].text,
            "Save S2"
        );
        assert_eq!(
            reopened.sheets[2].threads[&crate::model::CellRef::new(0, 0)].entries[0].text,
            "Save S3"
        );
        assert!(crate::xlsx::read_part(&path2, "xl/threadedComments/threadedComment1.xml").is_some());
        assert!(crate::xlsx::read_part(&path2, "xl/threadedComments/threadedComment2.xml").is_some());
        assert!(crate::xlsx::read_part(&path2, "xl/threadedComments/threadedComment3.xml").is_some());
    }

    #[test]
    fn m309_note_boxes_at_the_sheet_edges_stay_inside_the_sheet() {
        use crate::model::{Cell, CellRef, Value, Workbook};
        let (bottom, right) = (crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge-notes.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(19.0), formula: None });
        let spots = [(2, 1), (bottom - 4, 1), (bottom - 3, 1), (bottom, 1), (2, right - 3),
            (2, right - 2), (2, right), (bottom, right)];
        for (r, c) in spots {
            wb.sheets[0].notes.insert(CellRef::new(r, c),
                Note { r, c, author: "核对".into(), text: format!("{r}/{c}") });
        }
        wb.sheets[0].notes_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let vml = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/drawings/vmlDrawing1.vml").unwrap()).unwrap();
        let boxes: Vec<Vec<u32>> = vml.split("<x:Anchor>").skip(1)
            .map(|t| t.split('<').next().unwrap().split(',').map(|n| n.trim().parse().unwrap()).collect())
            .collect();
        assert_eq!(boxes.len(), spots.len());
        assert!(boxes.contains(&vec![2, 15, 2, 10, 4, 15, 6, 4]), "an ordinary note keeps its place");
        for b in &boxes {
            assert!(b[0] < b[4] && b[4] <= right && b[2] < b[6] && b[6] <= bottom, "{b:?}");
        }
        let back = crate::xlsx::load(&path).unwrap();
        for (r, c) in spots {
            assert_eq!(back.sheets[0].notes[&CellRef::new(r, c)].text, format!("{r}/{c}"));
        }
    }

    #[test]
    fn clearing_last_note_preserves_the_next_type_declaration() {
        use crate::model::{Cell, CellRef, Value, Workbook};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired-comment.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(19.0), formula: None });
        seed.sheets[0].notes.insert(CellRef::new(0, 0),
            Note { r: 0, c: 0, author: "核对".into(), text: "保留金额".into() });
        seed.sheets[0].notes_dirty = true;
        crate::xlsx::save_atomic(&path, &seed).unwrap();

        let read = || String::from_utf8(crate::fixups::read_part_file(&path, "[Content_Types].xml").unwrap()).unwrap();
        let original = read();
        let doc = roxmltree::Document::parse(&original).unwrap();
        let comment = doc.root_element().children().find(|n| n.attribute("ContentType")
            .is_some_and(|ty| ty.ends_with(".comments+xml"))).unwrap();
        let part = comment.attribute("PartName").unwrap();
        let paired = format!(r#"<Override PartName="{part}" ContentType="{}"></Override>"#,
            comment.attribute("ContentType").unwrap());
        let styles = doc.root_element().children().find(|n| n.attribute("PartName") == Some("/xl/styles.xml")).unwrap();
        let following = &original[styles.range()];
        assert!(following.ends_with("/>"));
        let before = original.replace(&original[comment.range()], "")
            .replacen(following, &format!("{paired}{following}"), 1);
        crate::patch::append_entry(&path, "[Content_Types].xml", before.as_bytes()).unwrap();

        let mut edited = crate::xlsx::load(&path).unwrap();
        assert_eq!(edited.sheets[0].notes.len(), 1);
        edited.sheets[0].notes.clear();
        edited.sheets[0].notes_dirty = true;
        crate::xlsx::save_atomic(&path, &edited).unwrap();
        let after = read();
        let checked = roxmltree::Document::parse(&after).unwrap();
        assert!(!checked.root_element().children().any(|n| n.attribute("PartName") == Some(part)));
        assert!(crate::fixups::read_part_file(&path, part.trim_start_matches('/')).is_none());
        assert!(after.contains(following), "紧邻的样式声明不应被连带裁掉");
        let (back, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert!(back.sheets[0].notes.is_empty());
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(19.0));
    }

    #[test]
    fn h9_write_and_clear_notes_preserve_non_note_vml_controls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h9_vml_controls.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "FormSheet".into();
        wb.sheets.push(crate::model::Sheet::new("NotesOnly"));
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        // Seed FormSheet with an existing VML drawing containing a Checkbox form control + `<legacyDrawing>` + `<controls>`.
        let form_vml = concat!(
            r#"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel">"#,
            r#"<o:shapelayout v:ext="edit"><o:idmap v:ext="edit" data="1"/></o:shapelayout>"#,
            r#"<v:shapetype id="_x0000_t201" coordsize="21600,21600" o:spt="201" path="m,l,21600r21600,l21600,xe"><v:stroke joinstyle="miter"/></v:shapetype>"#,
            r##"<v:shape id="_x0000_s1025" type="#_x0000_t201" style="position:absolute;z-index:3"><x:ClientData ObjectType="Checkbox"><x:Checked>1</x:Checked></x:ClientData></v:shape>"##,
            r#"</xml>"#,
        );
        let sheet1_rels = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/>"#,
            r#"</Relationships>"#,
        );
        let orig_sheet1 = String::from_utf8(crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        let sheet1_with_ctrl = orig_sheet1.replacen(
            "</worksheet>",
            r#"<legacyDrawing xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rId1"/><controls><control shapeId="1025" name="Check Box 1"/></controls></worksheet>"#,
            1,
        );
        crate::fixups::write_parts(
            &path,
            &[
                ("xl/drawings/vmlDrawing1.vml".into(), form_vml.as_bytes().to_vec()),
                ("xl/worksheets/_rels/sheet1.xml.rels".into(), sheet1_rels.as_bytes().to_vec()),
                ("xl/worksheets/sheet1.xml".into(), sheet1_with_ctrl.into_bytes()),
            ],
        )
        .unwrap();

        // 1) Adding notes must preserve the Checkbox shape + shapetype and shift Note shapeIds past 1025.
        let mut notes_map = HashMap::new();
        notes_map.insert(
            crate::model::CellRef::new(0, 0),
            Note { r: 0, c: 0, author: "审计".into(), text: "批注A1".into() },
        );
        notes_map.insert(
            crate::model::CellRef::new(1, 1),
            Note { r: 1, c: 1, author: "审计".into(), text: "批注B2".into() },
        );
        write_sheet_notes(&path, "FormSheet", &notes_map).unwrap();

        let vml_after_write =
            String::from_utf8(crate::fixups::read_part_file(&path, "xl/drawings/vmlDrawing1.vml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&vml_after_write).expect("merged VML must be valid XML");
        assert!(vml_after_write.contains(r#"id="_x0000_t201""#), "control shapetype lost: {vml_after_write}");
        assert!(vml_after_write.contains(r#"ObjectType="Checkbox""#), "Checkbox control lost: {vml_after_write}");
        assert!(vml_after_write.contains(r#"id="_x0000_s1025""#), "Checkbox shapeId lost: {vml_after_write}");
        assert!(vml_after_write.contains(r#"id="_x0000_s1026""#), "first Note must shift past 1025: {vml_after_write}");
        assert!(vml_after_write.contains(r#"id="_x0000_s1027""#), "second Note must shift past 1026: {vml_after_write}");
        assert!(vml_after_write.contains("z-index:4"), "Note z-index must shift past 3: {vml_after_write}");
        assert_eq!(
            doc.descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "shapetype" && n.attribute("id") == Some("_x0000_t202"))
                .count(),
            1
        );

        // 2) Rewriting notes must not duplicate `_x0000_t202` or inflate Note shapeIds.
        notes_map.remove(&crate::model::CellRef::new(1, 1));
        write_sheet_notes(&path, "FormSheet", &notes_map).unwrap();
        let vml_after_edit =
            String::from_utf8(crate::fixups::read_part_file(&path, "xl/drawings/vmlDrawing1.vml").unwrap()).unwrap();
        let doc_edit = roxmltree::Document::parse(&vml_after_edit).unwrap();
        assert_eq!(
            doc_edit
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "shapetype" && n.attribute("id") == Some("_x0000_t202"))
                .count(),
            1
        );
        assert!(vml_after_edit.contains(r#"ObjectType="Checkbox""#));
        assert!(vml_after_edit.contains(r#"id="_x0000_s1026""#));
        assert!(!vml_after_edit.contains(r#"id="_x0000_s1027""#));

        // 3) Clearing all notes on FormSheet must remove comments & Note shapes, yet KEEP vmlDrawing, rel, and `<legacyDrawing>`.
        clear_sheet_notes(&path, "FormSheet").unwrap();
        let vml_after_clear = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/drawings/vmlDrawing1.vml")
                .expect("vmlDrawing with Checkbox must NOT be deleted"),
        )
        .unwrap();
        roxmltree::Document::parse(&vml_after_clear).expect("rewritten VML after clear must be valid XML");
        assert!(vml_after_clear.contains(r#"ObjectType="Checkbox""#), "{vml_after_clear}");
        assert!(!vml_after_clear.contains(r#"ObjectType="Note""#), "Note shape must be stripped: {vml_after_clear}");
        let rels_after_clear =
            String::from_utf8(crate::fixups::read_part_file(&path, "xl/worksheets/_rels/sheet1.xml.rels").unwrap()).unwrap();
        assert!(rels_after_clear.contains("/vmlDrawing"), "vmlDrawing rel must remain: {rels_after_clear}");
        assert!(!rels_after_clear.contains("/comments"), "comments rel must be removed: {rels_after_clear}");
        let ws_after_clear =
            String::from_utf8(crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        assert!(ws_after_clear.contains("<legacyDrawing"), "legacyDrawing must remain for controls: {ws_after_clear}");

        // 4) On a Note-only sheet, clear_sheet_notes must still remove the VML part and `<legacyDrawing>`.
        write_sheet_notes(&path, "NotesOnly", &notes_map).unwrap();
        assert!(crate::fixups::read_part_file(&path, "xl/drawings/vmlDrawing2.vml").is_some());
        clear_sheet_notes(&path, "NotesOnly").unwrap();
        assert!(crate::fixups::read_part_file(&path, "xl/drawings/vmlDrawing2.vml").is_none());
        let ws2 = String::from_utf8(crate::fixups::read_part_file(&path, "xl/worksheets/sheet2.xml").unwrap()).unwrap();
        assert!(!ws2.contains("<legacyDrawing"), "{ws2}");
    }
}

/// 删掉某张表的批注部件（comments + VML 批注形状）及其工作表关系。
///
/// 若 `vmlDrawing` 同时承载非批注图形（如传统表单控件复选框/按钮/下拉框），仅剥离
/// `<x:ClientData ObjectType="Note">` 形状并原地重写 `vmlDrawing`，保留部件、关系与
/// `<legacyDrawing>`，避免销毁控件并留下悬空 `<controls>` 引用。
pub fn clear_sheet_notes(path: &std::path::Path, sheet_name: &str) -> anyhow::Result<()> {
    clear_note_parts(path, sheet_name, true)
}

pub(crate) fn clear_note_parts(
    path: &Path,
    sheet_name: &str,
    remove_discussions: bool,
) -> Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(part) = targets.get(sheet_name) else { return Ok(()) };
    let rels_part = crate::package_rels::part_for(part);
    let Some(raw_rels) = crate::fixups::read_part(path, &rels_part) else {
        return Ok(());
    };
    let rels_cow = crate::xlsx::patch_xml_text(&raw_rels, &rels_part)?;
    let rels = rels_cow.as_ref();
    let relationships = crate::package_rels::parse(rels)
        .map_err(|e| anyhow::anyhow!("关系部件 {rels_part} 不是合法 XML：{e}"))?;
    let mut removed: Vec<String> = Vec::new();
    let mut removed_vml_ids: Vec<String> = Vec::new();
    let mut keep_ids: Vec<String> = Vec::new();
    let mut rewritten_vmls: Vec<(String, Vec<u8>)> = Vec::new();
    let mut rels_changed = false;
    let legacy = legacy_drawing_ids(path, part, &relationships)?;
    for rel in relationships {
        if is_note_relationship(&rel, "comments")
            || (remove_discussions && is_note_relationship(&rel, "threadedComment"))
        {
            rels_changed = true;
            if let Some(target) = rel.part(&rels_part) {
                if is_note_relationship(&rel, "comments") {
                    edits::preserve_source(path, &target, None)?;
                }
                removed.push(target);
            }
        } else if is_note_relationship(&rel, "vmlDrawing") {
            let vml_part = rel.part(&rels_part);
            let preserved = vml_part.as_deref().and_then(|vp| {
                let raw = crate::fixups::read_part(path, vp)?;
                let text = crate::xlsx::patch_xml_text(&raw, vp).ok()?;
                let stripped = strip_note_shapes_from_vml(&text);
                Some((text.into_owned(), stripped))
            });
            let id = rel.id.as_str();
            if legacy.header.contains(id) {
                // 页眉页脚图片：关系和部件都留下，只去掉旧版本误并进来的批注形状。
                keep_ids.push(id.to_string());
                if let (Some((orig_text, info)), Some(vp)) = (preserved, vml_part) {
                    if legacy.note.as_deref() == Some(id) && !has_vml_controls(&info.stripped_xml) {
                        removed_vml_ids.push(id.to_string());
                    }
                    if info.stripped_xml != orig_text {
                        rewritten_vmls.push((vp, info.stripped_xml.into_bytes()));
                    }
                }
            } else if let Some((orig_text, info)) = preserved
                && info.has_non_note_shapes
            {
                keep_ids.push(rel.id);
                if info.stripped_xml != orig_text
                    && let Some(vp) = vml_part
                {
                    rewritten_vmls.push((vp, info.stripped_xml.into_bytes()));
                }
            } else {
                rels_changed = true;
                removed_vml_ids.push(rel.id);
                if let Some(vp) = vml_part {
                    removed.push(vp);
                }
            }
        } else {
            keep_ids.push(rel.id);
        }
    }
    if !rels_changed && removed.is_empty() && removed_vml_ids.is_empty() && rewritten_vmls.is_empty() {
        return Ok(());
    }
    let mut pending = rewritten_vmls;
    if rels_changed {
        let out = crate::package_rels::remove(rels, |rel| !keep_ids.contains(&rel.id))?.unwrap_or_else(|| rels.to_owned());
        pending.push((rels_part, out.into_bytes()));
    }
    if !removed_vml_ids.is_empty() {
        let raw = crate::fixups::read_part(path, part)
            .ok_or_else(|| anyhow::anyhow!("无法读取批注所在的工作表 {part}"))?;
        let xml = crate::xlsx::patch_xml_text(&raw, part)?;
        let updated = strip_legacy_drawing(&xml, &removed_vml_ids)?;
        if updated != xml.as_ref() {
            pending.push((part.clone(), updated.into_bytes()));
        }
    }
    let prune = !removed.is_empty();
    apply_note_parts(path, &pending, &removed, prune)
}

/// Direct calls need the same single ZIP replacement as workbook saves. Reuse the
/// caller's stage for this file, and never commit or discard a different stage.
fn apply_note_parts(
    path: &Path,
    pending: &[(String, Vec<u8>)],
    removed: &[String],
    prune: bool,
) -> anyhow::Result<()> {
    use crate::patch;
    struct OwnedStage;
    impl Drop for OwnedStage {
        fn drop(&mut self) {
            patch::clear_stage();
        }
    }
    let owned = if patch::stage_active_for(path) {
        None
    } else {
        anyhow::ensure!(!patch::stage_active() && !patch::raw_pending(), "正在处理另一份工作簿，不能写入批注");
        patch::begin_stage_for(path);
        Some(OwnedStage)
    };
    for part in removed {
        patch::remove_entry(path, part)?;
    }
    if !pending.is_empty() {
        crate::fixups::write_parts(path, pending)?;
    }
    if prune {
        crate::fixups::prune_content_types(path)?;
    }
    if owned.is_some() {
        patch::commit_stage(path)?;
    }
    Ok(())
}

/// The exact XML emitted for an ordinary note. Deletion checks use the same
/// writer with no original VML, as for a newly created worksheet.
pub(crate) fn encode_legacy_notes(
    notes: &HashMap<crate::model::CellRef, Note>,
    existing_vml: Option<&str>,
) -> (String, String) {
    // 1) comments XML
    let mut items: Vec<(u32, u32, &Note)> = notes
        .iter()
        .map(|(k, n)| (k.row, k.col, n))
        .collect();
    items.sort_unstable_by_key(|&(r, c, _)| (r, c));

    let mut authors: Vec<String> = Vec::new();
    let mut author_map: HashMap<String, usize> = HashMap::new();
    let mut comment_list = String::new();
    for &(r, c, note) in &items {
        let author = if note.author.is_empty() {
            "Hermes"
        } else {
            note.author.as_str()
        };
        let aid = if let Some(&id) = author_map.get(author) {
            id
        } else {
            let id = authors.len();
            authors.push(author.to_string());
            author_map.insert(author.to_string(), id);
            id
        };
        let coord = crate::model::cell_name(r, c);
        let text_xml = crate::xml_text::text(&note.text);
        comment_list.push_str(&format!(
            "<comment ref=\"{coord}\" authorId=\"{aid}\"><text><r><rPr><sz val=\"9\"/><color indexed=\"81\"/><rFont val=\"Calibri\"/></rPr><t xml:space=\"preserve\">{text_xml}</t></r></text></comment>"
        ));
    }
    let mut comments_xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><comments xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><authors>",
    );
    for a in &authors {
        comments_xml.push_str("<author>");
        comments_xml.push_str(&crate::xml_text::text(a));
        comments_xml.push_str("</author>");
    }
    comments_xml.push_str("</authors><commentList>");
    comments_xml.push_str(&comment_list);
    comments_xml.push_str("</commentList></comments>");
    (comments_xml, build_vml_with_notes(existing_vml, &items))
}

/// 原生写入工作表批注（`xl/commentsN.xml` + `xl/drawings/vmlDrawingN.vml` + 关系 + `<legacyDrawing>` + Content_Types）。
pub fn write_sheet_notes(
    path: &std::path::Path,
    sheet_name: &str,
    notes: &HashMap<crate::model::CellRef, Note>,
) -> anyhow::Result<()> {
    if notes.is_empty() {
        return clear_sheet_notes(path, sheet_name);
    }
    let targets = crate::patch::sheet_targets(path)?;
    let Some(part) = targets.get(sheet_name).cloned() else {
        return Ok(());
    };
    use crate::package_rels::{self as rels, Rel};
    let rels_part = rels::part_for(&part);
    let all_entries: std::collections::HashSet<String> = crate::fixups::entries_of(path).into_iter().collect();

    let mut existing_comments: Option<String> = None;
    let mut existing_vml: Option<(String, String)> = None; // (rid, part)
    let mut header_vmls: Vec<String> = Vec::new();
    let mut extra_removed: Vec<String> = Vec::new();
    let old_rels = rels::read(path, &rels_part)?.unwrap_or_else(|| rels::document(&[]));
    let relationships = rels::parse(&old_rels).map_err(|e| anyhow::anyhow!("关系部件 {rels_part} 不是合法 XML：{e}"))?;
    let legacy = legacy_drawing_ids(path, &part, &relationships)?;
    for rel in relationships {
        let Some(target) = rel.part(&rels_part) else { continue };
        if is_note_relationship(&rel, "comments") {
            if existing_comments.is_none() {
                existing_comments = Some(target);
            } else {
                edits::preserve_source(path, &target, None)?;
                extra_removed.push(target);
            }
        } else if is_note_relationship(&rel, "vmlDrawing") {
            if legacy.header.contains(&rel.id) {
                header_vmls.push(target);
            } else if existing_vml.is_none() || legacy.note.as_deref() == Some(rel.id.as_str()) {
                let old = existing_vml.replace((rel.id, target));
                extra_removed.extend(old.map(|(_, part)| part));
            } else {
                extra_removed.push(target);
            }
        }
    }
    // 页眉页脚图片也用 vmlDrawing 关系，不是批注的，原样保留。
    let kept_rels = rels::remove(&old_rels, |rel| {
        is_note_relationship(rel, "comments") || (is_note_relationship(rel, "vmlDrawing") && !legacy.header.contains(&rel.id))
    })?
    .unwrap_or(old_rels);
    let mut taken_ids: std::collections::HashSet<String> =
        rels::list(&kept_rels).into_iter().map(|rel| rel.id).collect();

    extra_removed.retain(|p| !header_vmls.contains(p));
    // 旧版本会把批注形状并进页眉图片的部件。拆开：图片留在原处，批注另起一个部件。
    let mut cleaned_headers: Vec<(String, Vec<u8>)> = Vec::new();
    for vp in &header_vmls {
        let Some(raw) = crate::fixups::read_part(path, vp) else { continue };
        let Ok(text) = crate::xlsx::patch_xml_text(&raw, vp) else { continue };
        let stripped = strip_note_shapes_from_vml(&text).stripped_xml;
        if has_vml_controls(&stripped) {
            // 里面还有表单控件，分不清归属，继续共用这个部件。
            existing_vml.get_or_insert_with(|| (String::new(), vp.clone()));
        } else {
            if existing_vml.as_ref().is_some_and(|(_, p)| p == vp) {
                existing_vml = None;
            }
            if stripped != text.as_ref() {
                cleaned_headers.push((vp.clone(), stripped.into_bytes()));
            }
        }
    }

    let preserved = match &existing_comments {
        Some(part) => edits::preserve_source(path, part, Some(notes))?,
        None => None,
    };
    let comments_part = existing_comments.unwrap_or_else(|| {
        let mut n = 1usize;
        loop {
            let cand = format!("xl/comments{n}.xml");
            if !all_entries.contains(&cand) {
                break cand;
            }
            n += 1;
        }
    });
    let (vml_rid, vml_part) = match existing_vml {
        Some((rid, p)) if !rid.is_empty() && !taken_ids.contains(&rid) => {
            taken_ids.insert(rid.clone());
            (rid, p)
        }
        Some((_, p)) => {
            let rid = rels::next_id(taken_ids.iter().map(String::as_str));
            taken_ids.insert(rid.clone());
            (rid, p)
        }
        None => {
            let rid = rels::next_id(taken_ids.iter().map(String::as_str));
            taken_ids.insert(rid.clone());
            let mut n = 1usize;
            let p = loop {
                let cand = format!("xl/drawings/vmlDrawing{n}.vml");
                if !all_entries.contains(&cand) {
                    break cand;
                }
                n += 1;
            };
            (rid, p)
        }
    };
    let comments_rid = rels::next_id(taken_ids.iter().map(String::as_str));

    // 2) VML drawing XML（保留原有非批注形状/shapetype，如传统表单控件，并避让已有 shapeId/z-index）
    let existing_vml_text = crate::fixups::read_part(path, &vml_part)
        .and_then(|raw| crate::xlsx::patch_xml_text(&raw, &vml_part).ok().map(|c| c.into_owned()));
    let (comments_xml, vml_xml) = encode_legacy_notes(notes, existing_vml_text.as_deref());
    let comments_xml = preserved.unwrap_or(comments_xml);

    // 3) sheet rels XML
    let rels_out = rels::append(&kept_rels, &[
        Rel::office(vml_rid.as_str(), "vmlDrawing", crate::fixups::relative_to(&rels_part, &vml_part)),
        Rel::office(comments_rid, "comments", crate::fixups::relative_to(&rels_part, &comments_part)),
    ])?;

    // 4) worksheet XML: ensure <legacyDrawing r:id="..."/> and xmlns:r
    let mut pending: Vec<(String, Vec<u8>)> = vec![
        (comments_part.clone(), comments_xml.into_bytes()),
        (vml_part, vml_xml.into_bytes()),
        (rels_part, rels_out.into_bytes()),
    ];
    pending.extend(cleaned_headers);
    if let Some(raw_sheet) = crate::fixups::read_part(path, &part) {
        let sheet_xml = crate::xlsx::patch_xml_text(&raw_sheet, &part)?;
        let updated = set_legacy_drawing(&sheet_xml, &vml_rid)?;
        if updated != sheet_xml.as_ref() {
            pending.push((part, updated.into_bytes()));
        }
    }

    // 5) [Content_Types].xml
    if let Some(raw_ct) = crate::fixups::read_part(path, "[Content_Types].xml") {
        let ct_xml = crate::xlsx::patch_xml_text(&raw_ct, "[Content_Types].xml")?;
        let default = ("vml", "application/vnd.openxmlformats-officedocument.vmlDrawing");
        let overrides = [(comments_part.as_str(), "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml")];
        if let Some(ct) = crate::fixups::append_content_types(&ct_xml, Some(default), overrides)? {
            pending.push(("[Content_Types].xml".to_string(), ct.into_bytes()));
        }
    }

    extra_removed.retain(|p| p != &comments_part);
    apply_note_parts(path, &pending, &extra_removed, false)
}

/// Which relationship each legacy drawing element of a worksheet uses.
#[derive(Default)]
struct LegacyDrawingIds {
    /// `<legacyDrawing>`: comments and form controls.
    note: Option<String>,
    /// `<legacyDrawingHF>`: header and footer pictures.
    header: std::collections::HashSet<String>,
}

/// Comments and header/footer pictures share one relationship type, so only the worksheet itself
/// can tell them apart. Sheets without header pictures skip the XML parse.
fn legacy_drawing_ids(path: &Path, part: &str, rels: &[crate::package_rels::Rel]) -> anyhow::Result<LegacyDrawingIds> {
    let mut ids = LegacyDrawingIds::default();
    if !rels.iter().any(|rel| is_note_relationship(rel, "vmlDrawing")) {
        return Ok(ids);
    }
    let raw = crate::fixups::read_part(path, part).ok_or_else(|| anyhow::anyhow!("无法读取批注所在的工作表 {part}"))?;
    let xml = crate::xlsx::patch_xml_text(&raw, part)?;
    if !xml.contains("legacyDrawingHF") {
        return Ok(ids);
    }
    let doc = roxmltree::Document::parse(&xml)?;
    let root = doc.root_element();
    for node in root.children().filter(|n| n.is_element() && n.tag_name().namespace() == root.tag_name().namespace()) {
        let tag = node.tag_name().name();
        if !matches!(tag, "legacyDrawing" | "legacyDrawingHF") {
            continue;
        }
        let id = xml_scope::sheet_rid(node).ok_or_else(|| anyhow::anyhow!("工作表 {part} 的 {tag} 缺少有效的关系 id"))?;
        if tag == "legacyDrawing" {
            ids.note = Some(id.to_owned());
        } else {
            ids.header.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// After the note shapes are gone, any remaining `ClientData` belongs to a form control.
fn has_vml_controls(stripped: &str) -> bool {
    stripped.to_ascii_lowercase().contains("clientdata")
}

fn strip_legacy_drawing(xml: &str, removed: &[String]) -> anyhow::Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let mut out = xml.to_owned();
    for child in root.children().rev().filter(|n| n.is_element()
        && n.tag_name().namespace() == root.tag_name().namespace()
        && n.tag_name().name() == "legacyDrawing")
    {
        let id = xml_scope::sheet_rid(child).ok_or_else(|| anyhow::anyhow!("工作表批注图形缺少有效的关系 id"))?;
        if removed.iter().any(|v| v == id) {
            out.replace_range(child.range(), "");
        }
    }
    Ok(out)
}

fn set_legacy_drawing(xml: &str, rid: &str) -> anyhow::Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let mut out = xml.to_owned();
    let mut children = root.children().filter(|n| n.is_element()
        && n.tag_name().namespace() == root.tag_name().namespace());
    let mut drawings = children.clone().filter(|n| n.tag_name().name() == "legacyDrawing");
    if let Some(node) = drawings.next() {
        anyhow::ensure!(drawings.next().is_none(), "工作表有多个批注图形引用");
        let attr = xml_scope::office_rid_attr(node).ok_or_else(|| anyhow::anyhow!("工作表批注图形缺少有效的关系 id"))?;
        if attr.value() != rid {
            out.replace_range(attr.range_value(), &quick_xml::escape::escape(rid));
        }
        return Ok(out);
    }
    let insert_at = children.find(|n| matches!(n.tag_name().name(),
        "legacyDrawingHF" | "picture" | "oleObjects" | "controls" | "webPublishItems" | "tableParts" | "extLst"
    )).map(|n| n.range().start)
        .or_else(|| xml[root.range()].rfind("</").map(|i| root.range().start + i))
        .ok_or_else(|| anyhow::anyhow!("工作表缺少结束标签"))?;
    let prefix = xml_scope::tag_prefix(&xml[root.range()]);
    let uri = xml_scope::spreadsheet_rels(root);
    let (rel, declare) = xml_scope::prefix_for(root, root, uri, "r");
    let binding = if declare { format!(r#" xmlns:{rel}="{uri}""#) } else { String::new() };
    let rid = quick_xml::escape::escape(rid);
    out.insert_str(insert_at, &format!(r#"<{prefix}legacyDrawing {rel}:id="{rid}"{binding}/>"#));
    Ok(out)
}

const NOTE_VML_SHAPETYPE: &str = "<v:shapetype id=\"_x0000_t202\" coordsize=\"21600,21600\" o:spt=\"202\" path=\"m,l,21600r21600,l21600,xe\">\
<v:stroke joinstyle=\"miter\"/><v:path gradientshapeok=\"t\" o:connecttype=\"rect\"/>\
</v:shapetype>";

struct PreservedVml {
    stripped_xml: String,
    has_non_note_shapes: bool,
    has_note_shapetype: bool,
    max_shape_id: usize,
    max_z_index: usize,
}

fn extract_vml_shape_id(val: &str) -> Option<usize> {
    let trimmed = val.trim();
    for pat in ["_s", "_S"] {
        if let Some((_, tail)) = trimmed.rsplit_once(pat)
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            return tail.parse().ok();
        }
    }
    if let Some(tail) = trimmed.strip_prefix('s').or_else(|| trimmed.strip_prefix('S'))
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return tail.parse().ok();
    }
    None
}

fn extract_vml_z_index(style: &str) -> Option<usize> {
    for part in style.split(';') {
        if let Some((k, v)) = part.split_once(':')
            && k.trim().eq_ignore_ascii_case("z-index")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            return Some(n);
        }
    }
    None
}

fn is_vml_note_shape(node: roxmltree::Node<'_, '_>) -> bool {
    node.is_element()
        && node.tag_name().name().eq_ignore_ascii_case("shape")
        && node.descendants().any(|d| {
            d.is_element()
                && d.tag_name().name().eq_ignore_ascii_case("ClientData")
                && d.unqualified_attr("ObjectType")
                    .is_some_and(|v| v.eq_ignore_ascii_case("Note"))
        })
}

fn scan_vml_ids_and_z(xml: &str, max_shape_id: &mut usize, max_z_index: &mut usize) {
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i] == b'_' && matches!(bytes[i + 1], b's' | b'S') && bytes[i + 2].is_ascii_digit()
        {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if let Ok(n) = xml[i + 2..j].parse::<usize>() {
                *max_shape_id = (*max_shape_id).max(n);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    let lower = xml.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("z-index") {
        rest = &rest[pos + "z-index".len()..];
        let trimmed = rest.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let digits: String = after_colon
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<usize>() {
                *max_z_index = (*max_z_index).max(n);
            }
        }
    }
}

fn strip_note_shapes_from_vml(vml: &str) -> PreservedVml {
    strip_removed_notes(vml, |_| false)
}

fn note_position(node: roxmltree::Node<'_, '_>) -> Option<(u32, u32)> {
    const XL: &str = "urn:schemas-microsoft-com:office:excel";
    let client = node.children().find(|el| {
        el.has_tag_name((XL, "ClientData")) && el.unqualified_attr("ObjectType") == Some("Note")
    })?;
    let value = |name: &str| {
        let mut fields = client.children().filter(|el| el.has_tag_name((XL, name)));
        let v = fields.next()?.text()?.trim().parse::<u32>().ok()?;
        fields.next().is_none().then_some(v)
    };
    Some((value("Row")?, value("Column")?))
}

fn strip_removed_notes(vml: &str, mut keep: impl FnMut((u32, u32)) -> bool) -> PreservedVml {
    if let Ok(doc) = roxmltree::Document::parse(vml) {
        let root = doc.root_element();
        if root.tag_name().name().eq_ignore_ascii_case("xml") {
            let mut note_ranges = Vec::new();
            let mut has_non_note_shapes = false;
            let mut has_note_shapetype = false;
            let mut max_shape_id = 0usize;
            let mut max_z_index = 0usize;
            for child in root.children().filter(|n| n.is_element()) {
                if is_vml_note_shape(child)
                    && child
                        .tag_name()
                        .namespace()
                        .is_none_or(|uri| uri == "urn:schemas-microsoft-com:vml")
                    && !note_position(child).is_some_and(&mut keep)
                {
                    note_ranges.push(child.range());
                    continue;
                }
                let lname = child.tag_name().name();
                if lname.eq_ignore_ascii_case("shapetype") {
                    if child.unqualified_attr("id") == Some("_x0000_t202") {
                        has_note_shapetype = true;
                    }
                } else if !lname.eq_ignore_ascii_case("shapelayout") {
                    has_non_note_shapes = true;
                }
                for d in child.descendants().filter(|n| n.is_element()) {
                    for a in d.attributes() {
                        if a.name().eq_ignore_ascii_case("id")
                            || a.name().eq_ignore_ascii_case("spid")
                        {
                            if let Some(id) = extract_vml_shape_id(a.value()) {
                                max_shape_id = max_shape_id.max(id);
                            }
                        } else if a.name().eq_ignore_ascii_case("style")
                            && let Some(z) = extract_vml_z_index(a.value())
                        {
                            max_z_index = max_z_index.max(z);
                        }
                    }
                }
            }
            let mut stripped_xml = vml.to_string();
            for range in note_ranges.into_iter().rev() {
                stripped_xml.replace_range(range, "");
            }
            return PreservedVml {
                stripped_xml,
                has_non_note_shapes,
                has_note_shapetype,
                max_shape_id,
                max_z_index,
            };
        }
    }

    // Fallback for real-world VML parts that contain non-strict HTML tags (e.g. `<br>` in `<v:textbox>`).
    let mut out = String::with_capacity(vml.len());
    let mut rest = vml;
    let mut has_non_note_shapes = false;
    while !rest.is_empty() {
        let next_v = crate::patch::find_exact_open_tag(rest, "<v:shape");
        let next_bare = crate::patch::find_exact_open_tag(rest, "<shape");
        let chosen = match (next_v, next_bare) {
            (Some(a), Some(b)) => {
                if a <= b {
                    Some((a, "</v:shape>"))
                } else {
                    Some((b, "</shape>"))
                }
            }
            (Some(a), None) => Some((a, "</v:shape>")),
            (None, Some(b)) => Some((b, "</shape>")),
            (None, None) => None,
        };
        let Some((pos, close_tag)) = chosen else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = crate::patch::xml_element_end(tail, 0, close_tag) else {
            out.push_str(tail);
            has_non_note_shapes = true;
            break;
        };
        let block = &tail[..end];
        let lower = block.to_ascii_lowercase();
        let is_note = lower.contains("clientdata")
            && (lower.contains("objecttype=\"note\"") || lower.contains("objecttype='note'"));
        if !is_note {
            has_non_note_shapes = true;
            out.push_str(block);
        }
        rest = &tail[end..];
    }
    let out_lower = out.to_ascii_lowercase();
    if !has_non_note_shapes {
        for tag in [
            "<v:group", "<group", "<v:rect", "<v:oval", "<v:line", "<v:roundrect", "<v:polyline",
            "<v:arc", "<v:curve", "<v:image",
        ] {
            if crate::patch::find_exact_open_tag(&out_lower, tag).is_some() {
                has_non_note_shapes = true;
                break;
            }
        }
    }
    let has_note_shapetype =
        out.contains("id=\"_x0000_t202\"") || out.contains("id='_x0000_t202'");
    let mut max_shape_id = 0usize;
    let mut max_z_index = 0usize;
    scan_vml_ids_and_z(&out, &mut max_shape_id, &mut max_z_index);
    PreservedVml {
        stripped_xml: out,
        has_non_note_shapes,
        has_note_shapetype,
        max_shape_id,
        max_z_index,
    }
}

fn ensure_vml_namespaces(xml: &str) -> String {
    let Some(open_start) = crate::patch::find_exact_open_tag(xml, "<xml") else {
        return xml.to_string();
    };
    let Some(gt_rel) = xml[open_start..].find('>') else {
        return xml.to_string();
    };
    let open_end = open_start + gt_rel;
    let self_closing = xml[open_start..open_end].trim_end().ends_with('/');
    let insert_at = if self_closing { open_end - 1 } else { open_end };
    let header = &xml[open_start..open_end];
    let mut extra = String::new();
    for (attr_prefix, decl) in [
        ("xmlns:v=", " xmlns:v=\"urn:schemas-microsoft-com:vml\""),
        ("xmlns:o=", " xmlns:o=\"urn:schemas-microsoft-com:office:office\""),
        ("xmlns:x=", " xmlns:x=\"urn:schemas-microsoft-com:office:excel\""),
    ] {
        if !header.contains(attr_prefix) {
            extra.push_str(decl);
        }
    }
    if extra.is_empty() {
        return xml.to_string();
    }
    let mut out = String::with_capacity(xml.len() + extra.len());
    out.push_str(&xml[..insert_at]);
    out.push_str(&extra);
    out.push_str(&xml[insert_at..]);
    out
}

fn build_vml_with_notes(existing_vml: Option<&str>, items: &[(u32, u32, &Note)]) -> String {
    // Keep the original outer shape, geometry, visibility, ordering and ID. Existing
    // note shapes still reserve their identifiers in the same scan as controls.
    let mut retained = std::collections::HashSet::new();
    let preserved = existing_vml.map(|raw| {
        strip_removed_notes(raw, |pos| {
            if items
                .binary_search_by_key(&pos, |&(r, c, _)| (r, c))
                .is_ok()
            {
                retained.insert(pos);
                true
            } else {
                false
            }
        })
    });
    let start_shape_id = preserved
        .as_ref()
        .map_or(1025, |p| p.max_shape_id.max(1024).saturating_add(1));
    let start_z = preserved
        .as_ref()
        .map_or(1, |p| p.max_z_index.saturating_add(1));

    let mut note_shapes = String::new();
    for (idx, &(r, c, _)) in items
        .iter()
        .filter(|(r, c, _)| !retained.contains(&(*r, *c)))
        .enumerate()
    {
        let shape_id = start_shape_id.saturating_add(idx);
        let z = start_z.saturating_add(idx);
        // Excel refuses the whole workbook when a box ends outside the sheet, so a note at
        // the bottom or right edge gets its box moved up or left.
        let c2 = c.saturating_add(3).min(crate::sync::MAX_COLS - 1);
        let r2 = r.saturating_add(4).min(crate::sync::MAX_ROWS - 1);
        let (c1, r1) = (c2 - 2, r2 - 4);
        note_shapes.push_str(&format!(
            "<v:shape id=\"_x0000_s{shape_id}\" type=\"#_x0000_t202\" style=\"position:absolute;margin-left:59.25pt;margin-top:1.5pt;width:108pt;height:59.25pt;z-index:{z};visibility:hidden\" fillcolor=\"#ffffe1\" o:insetmode=\"auto\">\
<v:fill color2=\"#ffffe1\"/><v:shadow on=\"t\" color=\"black\" obscured=\"t\"/><v:path o:connecttype=\"none\"/>\
<v:textbox style=\"mso-direction-alt:auto\"><div style=\"text-align:left\"></div></v:textbox>\
<x:ClientData ObjectType=\"Note\"><x:MoveWithCells/><x:SizeWithCells/>\
<x:Anchor>{c1}, 15, {r1}, 10, {c2}, 15, {r2}, 4</x:Anchor>\
<x:AutoFill>False</x:AutoFill><x:Row>{r}</x:Row><x:Column>{c}</x:Column>\
</x:ClientData></v:shape>"
        ));
    }

    if let Some(p) = preserved
        && (p.has_non_note_shapes || p.stripped_xml.contains("<v:shapetype") || p.stripped_xml.contains("<shapetype"))
    {
        let base = ensure_vml_namespaces(&p.stripped_xml);
        let mut payload = String::new();
        if !p.has_note_shapetype {
            payload.push_str(NOTE_VML_SHAPETYPE);
        }
        payload.push_str(&note_shapes);
        if let Some(close) = base.rfind("</xml>") {
            let mut out = String::with_capacity(base.len() + payload.len());
            out.push_str(&base[..close]);
            out.push_str(&payload);
            out.push_str(&base[close..]);
            return out;
        }
        if let Ok(doc) = roxmltree::Document::parse(&base) {
            let root = doc.root_element();
            if root.tag_name().name().eq_ignore_ascii_case("xml") {
                let range = root.range();
                let raw = &base[range.clone()];
                if raw.ends_with("/>") {
                    let mut out = String::with_capacity(base.len() + payload.len() + 8);
                    out.push_str(&base[..range.end - 2]);
                    out.push('>');
                    out.push_str(&payload);
                    out.push_str("</xml>");
                    out.push_str(&base[range.end..]);
                    return out;
                }
                if let Some(close_rel) = raw.rfind("</") {
                    let insert_at = range.start + close_rel;
                    let mut out = String::with_capacity(base.len() + payload.len());
                    out.push_str(&base[..insert_at]);
                    out.push_str(&payload);
                    out.push_str(&base[insert_at..]);
                    return out;
                }
            }
        }
    }

    format!(
        "<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\">\
<o:shapelayout v:ext=\"edit\"><o:idmap v:ext=\"edit\" data=\"1\"/></o:shapelayout>\
{NOTE_VML_SHAPETYPE}{note_shapes}</xml>"
    )
}


/// Links that leave the package, by relationship part.
pub(crate) fn capture_external_rels(path: &std::path::Path) -> Vec<(String, Vec<crate::package_rels::Rel>)> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return Vec::new();
    };
    let names: Vec<String> = zip.file_names().flatten().filter(|name| name.ends_with(".rels")).map(|n| n.into_owned()).collect();
    let mut out = Vec::new();
    for name in names {
        let Ok(xml) = crate::xlsx::read_zip_text(&mut zip, &name) else { continue };
        if !xml.contains("External") {
            continue;
        }
        let kept: Vec<_> = crate::package_rels::list(&xml).into_iter().filter(|rel| rel.external).collect();
        if !kept.is_empty() {
            out.push((name, kept));
        }
    }
    out
}

pub(crate) fn restore_external_rels(
    path: &std::path::Path,
    captured: &[(String, Vec<crate::package_rels::Rel>)],
) -> anyhow::Result<()> {
    use crate::package_rels as rels;
    let mut updates: Vec<(String, Vec<u8>)> = Vec::new();
    for (part, links) in captured {
        let Ok(Some(xml)) = rels::read(path, part) else { continue };
        let mut fixed = Vec::new();
        for now in rels::list(&xml).into_iter().filter(|rel| !rel.external) {
            // Saving edited sheet objects may reuse the previous hyperlink's rId
            // for an internal comment or drawing. The id alone is not an edge identity.
            let Some(link) = links.iter().find(|link| link.id == now.id && link.kind == now.kind) else { continue };
            let same = now.target.is_empty()
                || engine_mangled(&link.target).trim_end_matches('/') == now.target.trim_end_matches('/');
            fixed.push(if same { link.clone() } else { rels::Rel { external: true, ..now } });
        }
        if !fixed.is_empty() {
            let rest = rels::remove(&xml, |rel| fixed.iter().any(|new| new.id == rel.id))?.unwrap_or(xml);
            updates.push((part.clone(), rels::append(&rest, &fixed)?.into_bytes()));
        }
    }
    if !updates.is_empty() {
        crate::fixups::write_parts(path, &updates)?;
    }
    Ok(())
}

fn engine_mangled(target: &str) -> String {
    let mut out = String::new();
    let mut prev_slash = false;
    for ch in target.chars() {
        if ch == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        out.push(ch);
    }
    out
}
