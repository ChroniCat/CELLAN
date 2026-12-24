//! WPS in-cell pictures are workbook assets referenced by DISPIMG, not drawing anchors.
use crate::{
    formula::{Calc, FValue, Node},
    model::Workbook,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{Read, Seek},
    path::Path,
    sync::Arc,
};
const PART: &str = "xl/cellimages.xml";
const RELS: &str = "xl/_rels/cellimages.xml.rels";
const OFFICE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const WPS: &str = "http://www.wps.cn/officeDocument/2017/etCustomData";
const SIZE_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CellImage {
    #[serde(with = "image_bytes")]
    pub data: Arc<Vec<u8>>,
    pub ext: String,
    pub alt: String,
    pub width: u32,
    pub height: u32,
}
pub type Assets = BTreeMap<String, CellImage>;

impl CellImage {
    /// Cached SHA-256 digest of this in-cell image's immutable byte buffer.
    #[inline]
    pub fn media_digest(&self) -> crate::pic::MediaDigest {
        crate::pic::MediaDigest::of_arc(&self.data)
    }
}

mod image_bytes {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(
        value: &Arc<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(value.as_slice()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Arc<Vec<u8>>, D::Error> {
        let text = std::borrow::Cow::<'de, str>::deserialize(de)?;
        if text.len() > (SIZE_LIMIT as usize).div_ceil(3) * 4 {
            return Err(D::Error::custom("image exceeds workbook asset limit"));
        }
        let bytes = STANDARD.decode(text.as_bytes()).map_err(D::Error::custom)?;
        if bytes.len() as u64 > SIZE_LIMIT {
            return Err(D::Error::custom("image exceeds workbook asset limit"));
        }
        Ok(Arc::new(bytes))
    }
}

pub(crate) fn valid_asset(id: &str, asset: &CellImage) -> bool {
    !id.is_empty()
        && id.len() <= 32_767
        && !id.chars().any(char::is_control)
        && !asset.data.is_empty()
        && asset.data.len() as u64 <= SIZE_LIMIT
        && !asset.ext.is_empty()
        && asset.ext.len() <= 16
        && asset.ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && asset.alt.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES
        && asset.width > 0
        && asset.height > 0
}

fn xml<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, part: &str) -> Result<Option<String>> {
    match zip.by_name(part) {
        Ok(f) => {
            ensure!(f.size() <= SIZE_LIMIT, "图片索引超过大小限制");
            let mut s = String::new();
            f.take(SIZE_LIMIT + 1).read_to_string(&mut s)?;
            Ok(Some(s))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn named<'a, 'b>(node: roxmltree::Node<'a, 'b>, name: &str) -> Option<roxmltree::Node<'a, 'b>> {
    node.descendants()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

pub fn read<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Result<Assets> {
    let Some(index) = xml(zip, PART)? else {
        return Ok(Assets::new());
    };
    let rels = xml(zip, RELS)?.context("单元格图片关系部件缺失")?;
    let relation = roxmltree::Document::parse(&rels)?;
    let mut paths = HashMap::new();
    for rel in relation
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
    {
        if rel.attribute("TargetMode") == Some("External") {
            continue;
        }
        if let (Some(id), Some(target)) = (rel.attribute("Id"), rel.attribute("Target")) {
            paths.insert(id, crate::fixups::resolve_target(RELS, target));
        }
    }
    let doc = roxmltree::Document::parse(&index)?;
    let mut out = Assets::new();
    let mut blobs: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
    for node in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "cellImage")
    {
        let Some(props) = named(node, "cNvPr") else {
            continue;
        };
        let Some(id) = props.attribute("name") else {
            continue;
        };
        let Some(rid) = named(node, "blip").and_then(|n| n.attribute((OFFICE_REL, "embed"))) else {
            continue;
        };
        let path = paths.get(rid).context("单元格图片缺少关系")?;
        let data = if let Some(bytes) = blobs.get(path) {
            bytes.clone()
        } else {
            let media = zip
                .by_name(path)
                .with_context(|| format!("缺少单元格图片 {path}"))?;
            ensure!(media.size() <= SIZE_LIMIT, "单元格图片超过 64 MiB");
            let mut bytes = Vec::new();
            media.take(SIZE_LIMIT + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 <= SIZE_LIMIT, "单元格图片超过 64 MiB");
            let bytes = Arc::new(bytes);
            blobs.insert(path.clone(), bytes.clone());
            bytes
        };
        let ext = Path::new(path)
            .extension()
            .and_then(|p| p.to_str())
            .unwrap_or("png")
            .to_lowercase();
        let dims = named(node, "xfrm").and_then(|n| named(n, "ext"));
        let dimension = |attr| {
            dims.and_then(|n| n.attribute(attr))
                .and_then(|s| s.parse::<u64>().ok())
                .map_or(1, |v| (v / 9525).clamp(1, u32::MAX as u64) as u32)
        };
        out.insert(
            id.to_owned(),
            CellImage {
                data,
                ext,
                alt: props.attribute("descr").unwrap_or("").to_string(),
                width: dimension("cx"),
                height: dimension("cy"),
            },
        );
    }
    Ok(out)
}

fn append_xml(out: &mut String, fragment: &str) -> Result<()> {
    if let Some(at) = out.rfind("</") {
        out.insert_str(at, fragment);
        return Ok(());
    }
    // Empty roots can be self-closing in preexisting files.
    let doc = roxmltree::Document::parse(out)?;
    let root = doc.root_element();
    let start = root.range().start;
    let name = out[start + 1..]
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .context("无效的图片 XML 根节点")?
        .to_string();
    let at = out.rfind("/>").context("无效的图片 XML")?;
    out.replace_range(at..at + 2, &format!(">{fragment}</{name}>"));
    Ok(())
}

/// Collect literal IDs in native WPS and normalized formulas, including nested
/// calls. False means that evaluation is needed to resolve a computed ID.
pub fn referenced_ids(formula: &str, row: u32, col: u32, ids: &mut HashSet<String>) -> bool {
    fn visit(node: &Node, ids: &mut HashSet<String>) -> bool {
        match node {
            Node::Func(name, args) if name.as_str().rsplit('.').next() == Some("DISPIMG") => {
                match args.first() {
                    Some(Node::Text(id)) => {
                        ids.insert(id.to_string());
                        true
                    }
                    _ => false,
                }
            }
            Node::Func(_, args) | Node::Union(args) => {
                let mut complete = true;
                for arg in args {
                    complete &= visit(arg, ids);
                }
                complete
            }
            Node::Unary(_, n) | Node::Percent(n) | Node::Implicit(n) => visit(n, ids),
            Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
                visit(a, ids) & visit(b, ids)
            }
            _ => true,
        }
    }
    if !formula
        .as_bytes()
        .windows(7)
        .any(|s| s.eq_ignore_ascii_case(b"DISPIMG"))
    {
        return true;
    }
    crate::formula::compile_at(formula.trim_start_matches('='), row, col)
        .is_ok_and(|n| visit(&n, ids))
}

/// Embedded image IDs referenced by this workbook's formulas. A split export
/// uses these IDs to copy only the photos belonging to its output sheets.
pub fn formula_image_ids(book: &Workbook) -> HashSet<String> {
    let (mut ids, mut calc) = (HashSet::new(), None);
    for si in 0..book.sheets.len() {
        collect_sheet_image_ids(book, si, &mut calc, &mut ids);
    }
    ids
}

/// Embedded image IDs that the formulas of one sheet reference.
pub fn sheet_image_ids(book: &Workbook, si: usize) -> HashSet<String> {
    let mut ids = HashSet::new();
    collect_sheet_image_ids(book, si, &mut None, &mut ids);
    ids
}

/// Returns `true` when any formula in any sheet (or defined name) calls `DISPIMG`
/// with a non-literal (computed/dynamic) image ID, so inactive `cell_image_catalog`
/// entries may become active when inputs change and must not be deleted as orphans.
pub fn has_dynamic_dispimg_formulas(book: &Workbook) -> bool {
    let mut ids = HashSet::new();
    for sh in &book.sheets {
        if !sh.has_formulas() {
            continue;
        }
        for (loc, cell) in sh.formula_cells() {
            if let Some(fr) = cell.formula_ref()
                && !referenced_ids(&fr.as_cow(), loc.row, loc.col, &mut ids)
            {
                return true;
            }
        }
    }
    for (_, _, formula) in &book.names {
        if !referenced_ids(formula, 0, 0, &mut ids) {
            return true;
        }
    }
    false
}

/// Collect embedded cell-image assets referenced by cells inside `rect` (optionally
/// narrowed to sorted `visible_rows` and/or `visible_cols`) on sheet `si` of `book`.
/// Resolves both literal (including nested `IF`/`IFERROR`) and computed `DISPIMG` calls.
pub fn collect_range_assets(
    book: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    visible_rows: Option<&[u32]>,
    visible_cols: Option<&[u32]>,
) -> Assets {
    if book.cell_images.is_empty() {
        return Assets::new();
    }
    let Some(sh) = book.sheets.get(si) else {
        return Assets::new();
    };
    if !sh.has_formulas() {
        return Assets::new();
    }
    let mut ids = HashSet::new();
    let mut calc: Option<Calc<'_>> = None;
    for (loc, view) in sh.iter_rect_views(rect) {
        if let Some(rows) = visible_rows
            && rows.binary_search(&loc.row).is_err()
        {
            continue;
        }
        if let Some(cols) = visible_cols
            && cols.binary_search(&loc.col).is_err()
        {
            continue;
        }
        if let Some(fr) = view.formula_ref() {
            let formula = fr.as_cow();
            if !referenced_ids(&formula, loc.row, loc.col, &mut ids) {
                calc.get_or_insert_with(|| Calc::new(book))
                    .collect_image_ids(si, loc.row, loc.col, &mut ids);
            }
        }
    }
    ids.into_iter()
        .filter_map(|id| book.cell_images.get(&id).cloned().map(|asset| (id, asset)))
        .collect()
}

/// Deterministically allocate a valid, non-colliding `DISPIMG` image ID based on `base`.
pub fn allocate_non_colliding_id(base: &str, used: &HashSet<String>) -> String {
    let base = if base.is_empty() { "ID_IMG" } else { base };
    for n in 2u32.. {
        let suffix = format!("_{n}");
        // Keep well under `crate::sync::MAX_SHORT_TEXT` (256 bytes) while preserving UTF-8 boundaries.
        let max_base = 240usize.saturating_sub(suffix.len());
        let mut prefix_end = base.len().min(max_base);
        while prefix_end > 0 && !base.is_char_boundary(prefix_end) {
            prefix_end -= 1;
        }
        let candidate = format!("{}{suffix}", &base[..prefix_end]);
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("u32 range exhausted while allocating image id")
}

fn encode_excel_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

/// Rewrite string-literal first arguments of `DISPIMG(...)` / `_xlfn.DISPIMG(...)` calls
/// inside `formula` according to `remap`, leaving all other strings and syntax untouched.
pub fn rewrite_formula_image_ids(formula: &str, remap: &HashMap<String, String>) -> String {
    if remap.is_empty()
        || !formula
            .as_bytes()
            .windows(7)
            .any(|s| s.eq_ignore_ascii_case(b"DISPIMG"))
    {
        return formula.to_owned();
    }
    let bytes = formula.as_bytes();
    let mut replacements: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut i = 0usize;
    let mut name = 0..0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                // Skip single-quoted sheet name (handling Excel `''` escapes) so a sheet name
                // containing `"` (e.g. `='A"B'!C1 & DISPIMG("ID_A",1)`) cannot desync scanning.
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        i += 1;
                        if bytes.get(i) == Some(&b'\'') {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                name = i..i;
            }
            b'"' => {
                // Skip string literal (handling Excel `""` escapes).
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        i += 1;
                        if bytes.get(i) == Some(&b'"') {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                name = i..i;
            }
            b'(' => {
                let word = &bytes[name.clone()];
                let tail = word.rsplit(|&b| b == b'.').next().unwrap_or(word);
                i += 1;
                name = i..i;
                if tail.eq_ignore_ascii_case(b"DISPIMG") {
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'"') {
                        let lit_start = j;
                        j += 1;
                        let mut decoded = String::new();
                        let mut closed = false;
                        while j < bytes.len() {
                            if bytes[j] == b'"' {
                                if bytes.get(j + 1) == Some(&b'"') {
                                    decoded.push('"');
                                    j += 2;
                                } else {
                                    j += 1;
                                    closed = true;
                                    break;
                                }
                            } else {
                                let ch_start = j;
                                j += 1;
                                while j < bytes.len() && (bytes[j] & 0xC0) == 0x80 {
                                    j += 1;
                                }
                                if let Ok(s) = std::str::from_utf8(&bytes[ch_start..j]) {
                                    decoded.push_str(s);
                                }
                            }
                        }
                        if closed {
                            let lit_end = j;
                            let mut after = lit_end;
                            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                                after += 1;
                            }
                            if matches!(bytes.get(after), Some(b',' | b')'))
                                && let Some(new_id) = remap.get(&decoded)
                            {
                                replacements
                                    .push((lit_start..lit_end, encode_excel_string_literal(new_id)));
                            }
                            i = lit_end;
                            name = i..i;
                        }
                    }
                }
            }
            b' ' | b'\t' => {
                i += 1;
            }
            b if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.') || b >= 0x80 => {
                name = if name.end == i {
                    name.start..i + 1
                } else {
                    i..i + 1
                };
                i += 1;
            }
            _ => {
                i += 1;
                name = i..i;
            }
        }
    }
    if replacements.is_empty() {
        return formula.to_owned();
    }
    let mut out = String::with_capacity(formula.len() + 16);
    let mut cursor = 0usize;
    for (span, repl) in replacements {
        out.push_str(&formula[cursor..span.start]);
        out.push_str(&repl);
        cursor = span.end;
    }
    out.push_str(&formula[cursor..]);
    out
}

/// Rewrite literal `DISPIMG` image IDs across every formula cell on `sh`.
pub fn rewrite_sheet_image_ids(sh: &mut crate::model::Sheet, remap: &HashMap<String, String>) {
    if remap.is_empty() || !sh.has_formulas() {
        return;
    }
    let mut updates: Vec<(u32, u32, crate::model::Cell, bool)> = Vec::new();
    for (loc, view) in sh.formula_cells() {
        if let Some(fr) = view.formula_ref() {
            let old_f = fr.as_cow();
            let new_f = rewrite_formula_image_ids(&old_f, remap);
            if new_f != old_f.as_ref() {
                let mut cell = view.to_cell();
                cell.formula = Some(Arc::from(new_f));
                let declared = sh.is_declared_dynamic_formula(loc.row, loc.col);
                updates.push((loc.row, loc.col, cell, declared));
            }
        }
    }
    for (r, c, cell, declared) in updates {
        sh.set_with_dynamic_declaration(r, c, cell, declared);
    }
}

/// Import `needed_ids` from `src_assets` into workbook image collections with deterministic
/// ID-collision remapping, removing imported IDs from `retired_cell_images` and recording
/// them in `cell_image_catalog`.
///
/// Returns `(remap, newly_added_ids)` where `remap` maps original IDs that collided with
/// different assets in `cell_images` to their freshly allocated IDs, and `newly_added_ids`
/// lists IDs newly inserted into `cell_images`.
pub fn import_cell_images_into_collections(
    cell_images: &mut Assets,
    cell_image_catalog: &mut std::collections::BTreeSet<String>,
    retired_cell_images: &mut std::collections::BTreeSet<String>,
    src_assets: &Assets,
    needed_ids: &HashSet<String>,
) -> (HashMap<String, String>, Vec<String>) {
    let mut remap = HashMap::new();
    let mut newly_added = Vec::new();
    if needed_ids.is_empty() || src_assets.is_empty() {
        return (remap, newly_added);
    }
    let mut used: HashSet<String> = cell_images
        .keys()
        .chain(cell_image_catalog.iter())
        .chain(retired_cell_images.iter())
        .chain(needed_ids.iter())
        .cloned()
        .collect();
    let sorted_ids: std::collections::BTreeSet<&String> = needed_ids.iter().collect();
    for id in sorted_ids {
        let Some(asset) = src_assets.get(id) else {
            continue;
        };
        if !valid_asset(id, asset) {
            continue;
        }
        match cell_images.get(id) {
            Some(existing) if existing == asset => {
                retired_cell_images.remove(id);
                cell_image_catalog.insert(id.clone());
            }
            Some(_) => {
                let new_id = allocate_non_colliding_id(id, &used);
                used.insert(new_id.clone());
                retired_cell_images.remove(&new_id);
                cell_image_catalog.insert(new_id.clone());
                cell_images.insert(new_id.clone(), asset.clone());
                remap.insert(id.clone(), new_id.clone());
                newly_added.push(new_id);
            }
            None => {
                retired_cell_images.remove(id);
                cell_image_catalog.insert(id.clone());
                cell_images.insert(id.clone(), asset.clone());
                newly_added.push(id.clone());
            }
        }
    }
    (remap, newly_added)
}

/// Import `needed_ids` from `src_assets` into `dst` with deterministic ID-collision remapping,
/// removing imported IDs from `dst.retired_cell_images` and recording them in `dst.cell_image_catalog`.
///
/// Returns `(remap, newly_added_ids)` where `remap` maps original IDs that collided with
/// different assets in `dst` to their freshly allocated IDs, and `newly_added_ids` lists IDs
/// newly inserted into `dst.cell_images`.
pub fn import_cell_images_into_workbook(
    dst: &mut Workbook,
    src_assets: &Assets,
    needed_ids: &HashSet<String>,
) -> (HashMap<String, String>, Vec<String>) {
    import_cell_images_into_collections(
        &mut dst.cell_images,
        &mut dst.cell_image_catalog,
        &mut dst.retired_cell_images,
        src_assets,
        needed_ids,
    )
}

fn collect_sheet_image_ids<'a>(
    book: &'a Workbook,
    si: usize,
    calc: &mut Option<Calc<'a>>,
    ids: &mut HashSet<String>,
) {
    let mut computed = false;
    for (loc, cell) in book.sheets[si].formula_cells() {
        if let Some(fr) = cell.formula_ref()
            && !referenced_ids(&fr.as_cow(), loc.row, loc.col, ids)
        {
            computed = true;
            calc.get_or_insert_with(|| Calc::new(book))
                .collect_image_ids(si, loc.row, loc.col, ids);
        }
    }
    // A computed number shows one picture now and another once its input changes. Keep every
    // picture whose number is listed on this sheet.
    if computed && !book.cell_images.is_empty() {
        for (_, cell) in book.sheets[si].iter() {
            if let Some(id) = cell.value.as_str()
                && book.cell_images.contains_key(id)
            {
                ids.insert(id.to_string());
            }
        }
    }
}

pub(crate) fn used_assets(book: &Workbook) -> Assets {
    if book
        .cell_images
        .keys()
        .all(|id| book.cell_image_catalog.contains(id))
    {
        return book.cell_images.clone();
    }
    let mut ids = formula_image_ids(book);
    ids.extend(book.cell_image_catalog.iter().cloned());
    ids.into_iter()
        .filter_map(|id| book.cell_images.get(&id).map(|asset| (id, asset.clone())))
        .collect()
}

/// The receipt still owns its bytes for redo. A separate surviving formula may own the same image.
pub(crate) fn undo_image_additions(book: &mut Workbook, introduced: impl Iterator<Item = String>) {
    let ids: Vec<_> = introduced.collect();
    if ids.is_empty() {
        return;
    }
    let live = formula_image_ids(book);
    for id in ids {
        if !live.contains(&id) {
            book.cell_image_catalog.remove(&id);
            book.cell_images.remove(&id);
            book.retired_cell_images.insert(id);
        }
    }
}

/// Save the workbook's gallery, including assets added through the core API
/// before a formula selects them. Undo transfers private bytes to the receipt.
pub(crate) fn write_workbook(path: &Path, book: &Workbook) -> Result<()> {
    if book.cell_images.is_empty() && book.retired_cell_images.is_empty() && !book.cell_images_dirty {
        return Ok(());
    }
    if book.cell_images_dirty {
        let mut assets = book.cell_images.clone();
        assets.retain(|id, _| !book.retired_cell_images.contains(id));
        return rebuild_gallery(path, &assets);
    }
    if book.retired_cell_images.is_empty() {
        return write(path, &book.cell_images);
    }
    // 已有活动暂存时直接复用（并入同一遍 ZIP 落盘）；否则开启局部暂存，
    // 将 write + prune_retired 的写入与删条目合并为单遍 ZIP 重写。
    let started_local_stage = !crate::patch::stage_active_for(path);
    struct LocalStageGuard(bool);
    impl Drop for LocalStageGuard {
        fn drop(&mut self) {
            if self.0 {
                crate::patch::clear_stage();
            }
        }
    }
    if started_local_stage {
        crate::patch::begin_stage_for(path);
    }
    let mut guard = LocalStageGuard(started_local_stage);
    let mut assets = book.cell_images.clone();
    assets.retain(|id, _| !book.retired_cell_images.contains(id));
    write(path, &assets)?;
    prune_retired(path, &book.retired_cell_images, &assets)?;
    if started_local_stage {
        crate::patch::commit_stage(path)?;
        guard.0 = false;
    }
    Ok(())
}

fn without_nodes(xml: &str, nodes: Vec<std::ops::Range<usize>>) -> String {
    let mut result = xml.to_owned();
    for range in nodes.into_iter().rev() {
        result.replace_range(range, "");
    }
    result
}

fn read_part_xml(
    path: &Path,
    zip: Option<&mut zip::ZipArchive<std::io::BufReader<std::fs::File>>>,
    name: &str,
) -> Result<Option<String>> {
    if crate::patch::stage_active_for(path) {
        return crate::patch::stage_read_part(path, name)
            .map(|bytes| {
                ensure!(bytes.len() as u64 <= SIZE_LIMIT, "图片部件过大");
                Ok(String::from_utf8(bytes)?)
            })
            .transpose();
    }
    if let Some(staged) = crate::patch::staged_at(path, name) {
        return staged
            .map(|bytes| {
                ensure!(bytes.len() as u64 <= SIZE_LIMIT, "图片部件过大");
                Ok(String::from_utf8(bytes)?)
            })
            .transpose();
    }
    match zip {
        Some(z) => xml(z, name),
        None => Ok(None),
    }
}

/// Remove a previously saved insertion only after its owning undo has removed it.
/// Images can share a relationship or media part with surviving photos or drawings.
fn prune_retired(
    path: &Path,
    retired: &std::collections::BTreeSet<String>,
    active: &Assets,
) -> Result<()> {
    let staged = crate::patch::stage_active_for(path);
    let mut disk_zip = if staged {
        None
    } else {
        Some(zip::ZipArchive::new(std::io::BufReader::with_capacity(
            64 * 1024,
            std::fs::File::open(path)?,
        ))?)
    };
    let Some(index) = read_part_xml(path, disk_zip.as_mut(), PART)? else {
        return Ok(());
    };
    let doc = roxmltree::Document::parse(&index)?;
    let mut removed = Vec::new();
    let mut links = HashSet::new();
    for picture in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "cellImage")
    {
        let Some(id) = named(picture, "cNvPr").and_then(|n| n.attribute("name")) else {
            continue;
        };
        if retired.contains(id) && !active.contains_key(id) {
            if let Some(link) =
                named(picture, "blip").and_then(|n| n.attribute((OFFICE_REL, "embed")))
            {
                links.insert(link.to_owned());
            }
            removed.push(picture.range());
        }
    }
    if removed.is_empty() {
        return Ok(());
    }
    let index = without_nodes(&index, removed);
    for n in roxmltree::Document::parse(&index)?.descendants() {
        if let Some(link) = n.attribute((OFFICE_REL, "embed")) {
            links.remove(link);
        }
    }
    let relations = read_part_xml(path, disk_zip.as_mut(), RELS)?.context("缺少工作簿图片关系")?;
    let mut removed = Vec::new();
    let mut media = HashSet::new();
    for rel in roxmltree::Document::parse(&relations)?
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
    {
        if rel.attribute("Id").is_some_and(|id| links.contains(id)) {
            if let Some(target) = rel.attribute("Target") {
                let part = crate::fixups::resolve_target(RELS, target);
                if part.starts_with("xl/media/cellan_") {
                    media.insert(part);
                }
            }
            removed.push(rel.range());
        }
    }
    let relations = without_nodes(&relations, removed);
    let relation_parts: Vec<_> = if staged {
        crate::patch::stage_entries(path)
            .into_iter()
            .filter(|s| s.ends_with(".rels"))
            .collect()
    } else {
        crate::fixups::entries_of(path)
            .into_iter()
            .filter(|s| s.ends_with(".rels"))
            .collect()
    };
    for part in relation_parts {
        if media.is_empty() {
            break;
        }
        let text = if part == RELS {
            relations.clone()
        } else {
            read_part_xml(path, disk_zip.as_mut(), &part)?.unwrap_or_default()
        };
        for n in roxmltree::Document::parse(&text)?.descendants() {
            if let Some(target) = n.attribute("Target") {
                media.remove(&crate::fixups::resolve_target(&part, target));
            }
        }
    }
    drop(disk_zip);
    crate::patch::append_entries(
        path,
        &[
            (PART.into(), index.into_bytes()),
            (RELS.into(), relations.into_bytes()),
        ],
    )?;
    crate::patch::remove_entries(path, &media.into_iter().collect::<Vec<_>>())
}

/// Rebuild `xl/cellimages.xml` and `xl/_rels/cellimages.xml.rels` cleanly from the active
/// gallery (used when existing cell images were compressed, deduplicated, or orphaned assets
/// were removed). Identical SHA-256 blobs share a single `xl/media/cellan_<sha256>.<ext>` part.
fn rebuild_gallery(path: &Path, assets: &Assets) -> Result<()> {
    use sha2::{Digest, Sha256};
    let started_local_stage = !crate::patch::stage_active_for(path);
    struct LocalStageGuard(bool);
    impl Drop for LocalStageGuard {
        fn drop(&mut self) {
            if self.0 {
                crate::patch::clear_stage();
            }
        }
    }
    if started_local_stage {
        crate::patch::begin_stage_for(path);
    }
    let mut guard = LocalStageGuard(started_local_stage);

    if assets.is_empty() {
        // 移除空的 cellimages.xml 与其 rels 及 workbook.xml.rels 中的关系，避免残留空壳部件
        if let Some(wb_rels) = read_part_xml(path, None, "xl/_rels/workbook.xml.rels")? {
            if let Ok(doc) = roxmltree::Document::parse(&wb_rels) {
                let mut drop_ranges = Vec::new();
                for n in doc
                    .descendants()
                    .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
                {
                    if n.attribute("Target")
                        .is_some_and(|t| t.ends_with("cellimages.xml"))
                    {
                        drop_ranges.push(n.range());
                    }
                }
                if !drop_ranges.is_empty() {
                    let cleaned = without_nodes(&wb_rels, drop_ranges);
                    crate::patch::append_entry(
                        path,
                        "xl/_rels/workbook.xml.rels",
                        cleaned.as_bytes(),
                    )?;
                }
            }
        }
        crate::patch::remove_entries(path, &[PART.to_owned(), RELS.to_owned()])?;
        if started_local_stage {
            crate::patch::commit_stage(path)?;
            guard.0 = false;
        }
        return Ok(());
    }

    let mut pictures = format!(r#"<etc:cellImages xmlns:etc="{WPS}"></etc:cellImages>"#);
    let mut rels =
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"></Relationships>"#
            .to_owned();
    let mut types = read_part_xml(path, None, "[Content_Types].xml")?.context("缺少内容类型")?;
    let mut wb_rels =
        read_part_xml(path, None, "xl/_rels/workbook.xml.rels")?.context("缺少工作簿关系")?;
    let mut entries = Vec::new();
    let mut media_names: HashSet<String> = crate::patch::stage_entries(path).into_iter().collect();
    // 同一 SHA-256 媒体在 cellimages.xml.rels 中共享同一个 rId 与同一个 xl/media/ 部件
    let mut media_to_rid: HashMap<String, String> = HashMap::new();
    let mut number = 1usize;
    let mut drawing_id = 0u32;

    for (id, img) in assets {
        let ext = img.ext.to_ascii_lowercase();
        ensure!(
            ext.bytes().all(|b| b.is_ascii_alphanumeric()) && !ext.is_empty(),
            "无效图片扩展名"
        );
        let hash = Sha256::digest(img.data.as_slice())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let media = format!("media/cellan_{hash}.{ext}");
        let media_part = format!("xl/{media}");
        if media_names.insert(media_part.clone()) {
            entries.push((media_part, img.data.as_ref().clone()));
        }
        let rid = if let Some(existing_rid) = media_to_rid.get(&media) {
            existing_rid.clone()
        } else {
            let next = format!("rIdCellan{number}");
            number += 1;
            append_xml(
                &mut rels,
                &format!(r#"<Relationship Id="{next}" Type="{OFFICE_REL}/image" Target="{media}"/>"#),
            )?;
            media_to_rid.insert(media.clone(), next.clone());
            next
        };
        let (id_esc, alt_esc) = (
            crate::model::xml_escape(id),
            crate::model::xml_escape(&img.alt),
        );
        drawing_id = drawing_id.checked_add(1).context("图片标识已用尽")?;
        let (cx, cy) = (u64::from(img.width) * 9525, u64::from(img.height) * 9525);
        append_xml(
            &mut pictures,
            &format!(
                r#"<etc:cellImage xmlns:etc="{WPS}" xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="{OFFICE_REL}"><xdr:pic><xdr:nvPicPr><xdr:cNvPr id="{drawing_id}" name="{id_esc}" descr="{alt_esc}"/><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="{rid}"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill><xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr></xdr:pic></etc:cellImage>"#
            ),
        )?;
        if !roxmltree::Document::parse(&types)?.descendants().any(|n| {
            n.attribute("Extension")
                .is_some_and(|v| v.eq_ignore_ascii_case(&ext))
        }) {
            let mime = match ext.as_str() {
                "jpg" | "jpeg" => "image/jpeg",
                "png" => "image/png",
                "gif" => "image/gif",
                "bmp" => "image/bmp",
                "webp" => "image/webp",
                "ico" => "image/x-icon",
                "tif" | "tiff" => "image/tiff",
                _ => "application/octet-stream",
            };
            append_xml(
                &mut types,
                &format!(r#"<Default Extension="{ext}" ContentType="{mime}"/>"#),
            )?;
        }
    }
    if !types.contains("/xl/cellimages.xml") {
        append_xml(
            &mut types,
            r#"<Override PartName="/xl/cellimages.xml" ContentType="application/vnd.wps-officedocument.cellimage+xml"/>"#,
        )?;
    }
    if !roxmltree::Document::parse(&wb_rels)?
        .descendants()
        .any(|n| {
            n.attribute("Target")
                .is_some_and(|t| t.ends_with("cellimages.xml"))
        })
    {
        let mut n = 1;
        while wb_rels.contains(&format!("rIdCellAssets{n}")) {
            n += 1;
        }
        append_xml(
            &mut wb_rels,
            &format!(
                r#"<Relationship Id="rIdCellAssets{n}" Type="http://www.wps.cn/officeDocument/2020/cellImage" Target="cellimages.xml"/>"#
            ),
        )?;
    }
    entries.extend([
        (PART.into(), pictures.into_bytes()),
        (RELS.into(), rels.into_bytes()),
        ("[Content_Types].xml".into(), types.into_bytes()),
        ("xl/_rels/workbook.xml.rels".into(), wb_rels.into_bytes()),
    ]);
    crate::patch::append_entries(path, &entries)?;
    if started_local_stage {
        crate::patch::commit_stage(path)?;
        guard.0 = false;
    }
    Ok(())
}

fn write(path: &Path, assets: &Assets) -> Result<()> {
    use sha2::{Digest, Sha256};
    if assets.is_empty() {
        return Ok(());
    }
    let staged = crate::patch::stage_active_for(path);
    let mut disk_zip = if staged {
        None
    } else {
        Some(zip::ZipArchive::new(std::io::BufReader::with_capacity(
            64 * 1024,
            std::fs::File::open(path)?,
        ))?)
    };
    let index = read_part_xml(path, disk_zip.as_mut(), PART)?
        .unwrap_or_else(|| format!(r#"<etc:cellImages xmlns:etc="{WPS}"></etc:cellImages>"#));
    let doc = roxmltree::Document::parse(&index)?;
    let ids: HashSet<_> = doc
        .descendants()
        .filter_map(|n| n.attribute("name"))
        .collect();
    let new: Vec<_> = assets
        .iter()
        .filter(|(k, _)| !ids.contains(k.as_str()))
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    let mut pictures = index.clone();
    let mut rels = read_part_xml(path, disk_zip.as_mut(), RELS)?.unwrap_or_else(|| {
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"></Relationships>"#.into()
    });
    let mut types = read_part_xml(path, disk_zip.as_mut(), "[Content_Types].xml")?.context("缺少内容类型")?;
    let mut wb_rels = read_part_xml(path, disk_zip.as_mut(), "xl/_rels/workbook.xml.rels")?.context("缺少工作簿关系")?;
    let mut entries = vec![];
    let mut media_names: HashSet<String> = if staged {
        crate::patch::stage_entries(path).into_iter().collect()
    } else {
        disk_zip
            .as_ref()
            .map(|z| z.file_names().map(str::to_owned).collect())
            .unwrap_or_default()
    };
    let mut number = 1usize;
    let mut drawing_id = doc
        .descendants()
        .filter(|n| {
            n.has_tag_name((
                "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing",
                "cNvPr",
            ))
        })
        .filter_map(|n| n.attribute("id")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    for (id, img) in new {
        let ext = img.ext.to_ascii_lowercase();
        ensure!(
            ext.bytes().all(|b| b.is_ascii_alphanumeric()) && !ext.is_empty(),
            "无效图片扩展名"
        );
        let hash = Sha256::digest(img.data.as_slice())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let media = format!("media/cellan_{hash}.{ext}");
        let media_part = format!("xl/{media}");
        if media_names.insert(media_part.clone()) {
            entries.push((media_part, img.data.as_ref().clone()));
        }
        let rid = loop {
            let next = format!("rIdCellan{number}");
            number += 1;
            if !rels.contains(&next) {
                break next;
            }
        };
        append_xml(
            &mut rels,
            &format!(r#"<Relationship Id="{rid}" Type="{OFFICE_REL}/image" Target="{media}"/>"#),
        )?;
        let (id, alt) = (
            crate::model::xml_escape(id),
            crate::model::xml_escape(&img.alt),
        );
        drawing_id = drawing_id.checked_add(1).context("图片标识已用尽")?;
        let (cx, cy) = (u64::from(img.width) * 9525, u64::from(img.height) * 9525);
        append_xml(
            &mut pictures,
            &format!(
                r#"<etc:cellImage xmlns:etc="{WPS}" xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="{OFFICE_REL}"><xdr:pic><xdr:nvPicPr><xdr:cNvPr id="{drawing_id}" name="{id}" descr="{alt}"/><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="{rid}"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill><xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr></xdr:pic></etc:cellImage>"#
            ),
        )?;
        if !roxmltree::Document::parse(&types)?.descendants().any(|n| {
            n.attribute("Extension")
                .is_some_and(|v| v.eq_ignore_ascii_case(&ext))
        }) {
            let mime = match ext.as_str() {
                "jpg" | "jpeg" => "image/jpeg",
                "png" => "image/png",
                "gif" => "image/gif",
                "bmp" => "image/bmp",
                "webp" => "image/webp",
                "ico" => "image/x-icon",
                "tif" | "tiff" => "image/tiff",
                _ => "application/octet-stream",
            };
            append_xml(
                &mut types,
                &format!(r#"<Default Extension="{ext}" ContentType="{mime}"/>"#),
            )?;
        }
    }
    if !types.contains("/xl/cellimages.xml") {
        append_xml(
            &mut types,
            r#"<Override PartName="/xl/cellimages.xml" ContentType="application/vnd.wps-officedocument.cellimage+xml"/>"#,
        )?;
    }
    if !roxmltree::Document::parse(&wb_rels)?
        .descendants()
        .any(|n| {
            n.attribute("Target")
                .is_some_and(|t| t.ends_with("cellimages.xml"))
        })
    {
        let mut n = 1;
        while wb_rels.contains(&format!("rIdCellAssets{n}")) {
            n += 1;
        }
        append_xml(
            &mut wb_rels,
            &format!(
                r#"<Relationship Id="rIdCellAssets{n}" Type="http://www.wps.cn/officeDocument/2020/cellImage" Target="cellimages.xml"/>"#
            ),
        )?;
    }
    drop(disk_zip);
    entries.extend([
        (PART.into(), pictures.into_bytes()),
        (RELS.into(), rels.into_bytes()),
        ("[Content_Types].xml".into(), types.into_bytes()),
        ("xl/_rels/workbook.xml.rels".into(), wb_rels.into_bytes()),
    ]);
    crate::patch::append_entries(path, &entries)
}

#[derive(Clone, Debug)]
pub struct ImageSpec {
    pub source: String,
    pub remote: bool,
    pub alt: String,
    pub size: u8,
    pub height: Option<f32>,
    pub width: Option<f32>,
}
pub fn spec_from_args(remote: bool, args: &[FValue]) -> Option<ImageSpec> {
    let Some(FValue::Text(source)) = args.first() else {
        return None;
    };
    let mut spec = ImageSpec {
        source: source.to_string(),
        remote,
        alt: String::new(),
        size: 0,
        height: None,
        width: None,
    };
    if !remote {
        return (!source.is_empty() && args.len() <= 2).then_some(spec);
    }
    if args.len() > 5 || !source.to_ascii_lowercase().starts_with("https://") {
        return None;
    }
    if let Some(alt) = args.get(1) {
        match alt {
            FValue::Text(s) => spec.alt = s.to_string(),
            FValue::Empty => {}
            _ => return None,
        }
    }
    if let Some(s) = args.get(2).filter(|a| !matches!(a, FValue::Empty)) {
        let v = s.to_number().ok()?;
        if !(0.0..=3.0).contains(&v) || v.fract() != 0.0 {
            return None;
        }
        spec.size = v as u8;
    }
    let dimension = |a: Option<&FValue>| -> Option<Option<f32>> {
        match a {
            None | Some(FValue::Empty) => Some(None),
            Some(v) => {
                let n = v.to_number().ok()?;
                (n.is_finite() && n >= 1.).then_some(Some(n as f32))
            }
        }
    };
    spec.height = dimension(args.get(3))?;
    spec.width = dimension(args.get(4))?;
    let custom = spec.height.is_some() || spec.width.is_some();
    (custom == (spec.size == 3)).then_some(spec)
}

/// Whether `raw` calls `DISPIMG` or `IMAGE` anywhere outside a string. Allocation-free, so it can
/// screen every visible formula before the formula is parsed.
pub fn calls_image_function(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let (mut quoted, mut name) = (false, 0..0);
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            _ if quoted => {}
            b'(' => {
                let word = &bytes[name.clone()];
                let tail = word.rsplit(|&b| b == b'.').next().unwrap_or(word);
                if tail.eq_ignore_ascii_case(b"DISPIMG") || tail.eq_ignore_ascii_case(b"IMAGE") {
                    return true;
                }
                name = i + 1..i + 1;
            }
            // `DISPIMG (` is still a call.
            b' ' => {}
            _ if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.') || b >= 0x80 => {
                name = if name.end == i { name.start..i + 1 } else { i..i + 1 };
            }
            _ => name = i + 1..i + 1,
        }
    }
    false
}

/// The text `DISPIMG` and `IMAGE` give a cell when the picture has no description.
pub(crate) const DEFAULT_IMAGE_TEXT: &str = "图片";

/// Cheap screen for a cell that may show a picture, either from its own image function or from the
/// picture cell it refers to. `gallery` says whether the workbook has embedded pictures.
pub fn may_show_image(formula: &str, value: &crate::Value, gallery: bool) -> bool {
    use crate::Value;
    let text = match value {
        Value::Text(t) => t.as_ref(),
        Value::Empty => "",
        _ => return calls_image_function(formula),
    };
    gallery || text == DEFAULT_IMAGE_TEXT || is_plain_reference(formula) || calls_image_function(formula)
}

/// `B1`, `$B$1`, `Sheet2!B1` or `'My sheet'!B1`, optionally after `=`, `+` or `@`.
fn is_plain_reference(formula: &str) -> bool {
    let body = formula.trim().trim_start_matches(['=', '+', '@']);
    let cell = body.rsplit('!').next().unwrap_or(body);
    cell.len() <= 12
        && cell.bytes().next_back().is_some_and(|b| b.is_ascii_digit())
        && cell.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'$')
        && !cell.starts_with(|c: char| c.is_ascii_digit())
}

pub(crate) fn parse_image_formula(book: &Workbook, si: usize, at: (u32, u32), formula: &str) -> Option<Arc<Node>> {
    let src = formula.trim().trim_start_matches('=');
    let expanded = (src.contains('[') && book.sheets.iter().any(|s| !s.tables.is_empty()))
        .then(|| crate::table::expand_structured_at(book, si, Some(at.0), Some(at.1), src))
        .flatten();
    crate::formula::compile_at(expanded.as_deref().unwrap_or(src), at.0, at.1).ok()
}

/// Whether the image function is the whole formula, as WPS and Excel write an inserted picture.
pub fn is_direct_image_formula(raw: &str) -> bool {
    let body = raw.trim().trim_start_matches('=').trim_start_matches('@');
    let Some((head, _)) = body.split_once('(') else { return false };
    let tail = head.trim().rsplit('.').next().unwrap_or_default();
    tail.eq_ignore_ascii_case("IMAGE") || tail.eq_ignore_ascii_case("DISPIMG")
}

/// The form `wps_data::image_value_sheet` writes: a literal source that no longer depends on cells.
pub(crate) fn is_frozen_image_formula(f: &str) -> bool {
    f.starts_with("_xlfn.DISPIMG(\"") || f.starts_with("_xlfn.IMAGE(\"")
}

/// Blank for table tools: no visible text and no picture. A picture whose cached text is empty
/// still counts as content. Expects a sheet from `wps_data::image_value_sheet`.
pub(crate) fn view_is_blank(view: &crate::store::CellView<'_>) -> bool {
    let empty = match view.as_str() {
        Some(s) => s.trim().is_empty(),
        None => view.value_is_empty(),
    };
    empty && !view.formula_cow().is_some_and(|f| is_frozen_image_formula(&f))
}

/// Resolves the pictures of many cells with shared evaluators.
pub struct ImageResolver<'a> {
    book: &'a Workbook,
    gallery: &'a Assets,
    /// Whether the evaluator trusts cached cell results, and the evaluator. An evaluator restores
    /// the previous date system when dropped, so the newest must go first.
    calcs: Vec<(bool, Calc<'a>)>,
    /// Descriptions of the embedded pictures, collected when the first reference needs them.
    descriptions: Option<HashSet<&'a str>>,
}

impl<'a> ImageResolver<'a> {
    pub fn new(book: &'a Workbook) -> Self {
        Self::with_gallery(book, &book.cell_images)
    }

    /// For a calculation snapshot of `book` that left its pictures in `gallery`.
    pub fn with_gallery(book: &'a Workbook, gallery: &'a Assets) -> Self {
        Self { book, gallery, calcs: Vec::new(), descriptions: None }
    }

    pub fn resolve(&mut self, si: usize, r: u32, c: u32, formula: &str) -> Option<ImageSpec> {
        let direct = is_direct_image_formula(formula);
        if !direct && !calls_image_function(formula) && !self.may_refer_to_image(si, r, c, formula) {
            return None;
        }
        let node = parse_image_formula(self.book, si, (r, c), formula)?;
        // The condition around a wrapped picture can depend on a long chain of formulas. The
        // picture follows the results on screen instead of recalculating that chain.
        let cached = !direct;
        let i = match self.calcs.iter().position(|(kind, _)| *kind == cached) {
            Some(i) => i,
            None => {
                let calc = if cached { Calc::new_cached(self.book) } else { Calc::new(self.book) };
                self.calcs.push((cached, calc));
                self.calcs.len() - 1
            }
        };
        self.calcs[i].1.image_spec_at(&node, si, (r, c))
    }

    /// A cell that passes on a picture also passes on its text. Comparing the text first spares
    /// ordinary lookups a second search.
    fn may_refer_to_image(&mut self, si: usize, r: u32, c: u32, formula: &str) -> bool {
        if is_plain_reference(formula) {
            return true;
        }
        let value = self.book.sheets.get(si).map(|s| s.value(r, c));
        let text = match &value {
            Some(crate::Value::Text(t)) => t.trim(),
            None | Some(crate::Value::Empty) => "",
            _ => return false,
        };
        // WPS stores the picture's own formula as the text of the cell.
        text == DEFAULT_IMAGE_TEXT
            || is_direct_image_formula(text)
            || (!self.gallery.is_empty()
                && (text.is_empty()
                    || self
                        .descriptions
                        .get_or_insert_with(|| self.gallery.values().map(|i| i.alt.trim()).collect())
                        .contains(text)))
    }
}

impl Drop for ImageResolver<'_> {
    fn drop(&mut self) {
        while self.calcs.pop().is_some() {}
    }
}

pub fn resolve(book: &Workbook, si: usize, r: u32, c: u32, formula: &str) -> Option<ImageSpec> {
    ImageResolver::new(book).resolve(si, r, c, formula)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value};

    /// 大表里多数查找返回普通文字，不能为了找图片再查一遍。
    #[test]
    fn ordinary_lookups_are_not_searched_for_pictures() {
        let mut book = Workbook::new_blank();
        let formula = "=VLOOKUP(A1,C:D,2,FALSE)";
        let asset = CellImage { data: Arc::new(vec![1]), ext: "png".into(), alt: "头像".into(), width: 1, height: 1 };
        book.cell_images.insert("A".into(), asset);
        for (r, value) in [Value::text("张三"), Value::Number(3.0), Value::text("头像"), Value::text("图片")].into_iter().enumerate() {
            book.sheets[0].set(r as u32, 0, Cell { value, formula: Some(formula.into()) });
        }
        let mut images = ImageResolver::new(&book);
        for r in 0..2 {
            assert!(images.resolve(0, r, 0, formula).is_none());
            assert!(images.calcs.is_empty(), "第 {r} 行不该启动求值");
        }
        for r in 2..4 {
            assert!(images.may_refer_to_image(0, r, 0, formula));
        }
        for f in ["=B1", "=$B$1", "=Sheet2!B12", "='我的 表'!B1", "+B1", "@B1"] {
            assert!(is_plain_reference(f), "{f}");
        }
        for f in ["=B1+1", "=B:B", "=B1:B2", "=SUM(B1)", "=TaxRate", "=12", ""] {
            assert!(!is_plain_reference(f), "{f}");
        }
    }
}
