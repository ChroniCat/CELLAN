//! 图片（drawing 里的 `<xdr:pic>`）：找出工作表上的图，给出位置与部件路径。
//!
//! 结构：sheet → `<drawing r:id>` → drawingN.xml → 每个 anchor 里的 `<xdr:pic>` →
//! `<a:blip r:embed="rIdN"/>` → drawing rels → `../media/imageN.png`

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

#[inline]
fn f32_eq(a: f32, b: f32) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

#[derive(Clone, Debug)]
pub struct Picture {
    /// 落在哪几张格上 (r1, c1, r2, c2)
    pub rect: (u32, u32, u32, u32),
    /// from/to 的 EMU 偏移（dx1, dy1, dx2, dy2）；新插入/拖动后为 0
    pub off: [i64; 4],
    /// zip 里的部件名，例如 xl/media/image1.jpeg；新插入的图在保存前就有稳定名字
    pub part: String,
    /// 内存里的原始字节（新插入的图；从文件读出来的图这里为空，按 part 读）。
    /// 使用 `Arc` 引用计数共享，避免每帧绘制、`wb.clone()` 与撤销快照重复拷贝数 MB 图片字节。
    pub data: Option<std::sync::Arc<Vec<u8>>>,
    /// png / jpeg / gif / bmp
    pub ext: String,
    /// 可读名字（“图片 1”），写进 cNvPr
    pub name: String,
    /// 顺时针旋转角度（度，对应 OOXML `<a:xfrm rot="..."/>`，1 度 = 60000 单位）
    pub rot_deg: f32,
    /// 裁剪比例 `[left, top, right, bottom]`（0.0..0.9，对应 OOXML `<a:srcRect l/t/r/b/>`）
    pub crop: [f32; 4],
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            rect,
            off,
            part,
            data,
            ext,
            name,
            rot_deg,
            crop,
        } = self;
        *rect == other.rect
            && *off == other.off
            && *part == other.part
            && *data == other.data
            && *ext == other.ext
            && *name == other.name
            && f32_eq(*rot_deg, other.rot_deg)
            && crop.iter().zip(other.crop.iter()).all(|(&a, &b)| f32_eq(a, b))
    }
}

impl Picture {
    /// Cached SHA-256 digest of in-memory `data` (`None` for lazy disk-backed pictures).
    #[inline]
    pub fn media_digest(&self) -> Option<MediaDigest> {
        self.data.as_ref().map(MediaDigest::of_arc)
    }
}

impl Default for Picture {
    fn default() -> Self {
        Self {
            rect: (0, 0, 1, 1),
            off: [0; 4],
            part: String::new(),
            data: None,
            ext: "png".into(),
            name: String::new(),
            rot_deg: 0.0,
            crop: [0.0; 4],
        }
    }
}

fn attr(tag: &str, key: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let kbytes = key.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = tag[from..].find(key) {
        let i = from + rel;
        let prev_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        let mut p = i + kbytes.len();
        if prev_ok {
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p < bytes.len() && bytes[p] == b'=' {
                p += 1;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if let Some(&quote) = bytes.get(p).filter(|&&b| b == b'"' || b == b'\'') {
                    let val_start = p + 1;
                    if let Some(end_rel) = tag[val_start..].find(quote as char) {
                        return Some(crate::model::xml_unescape(
                            &tag[val_start..val_start + end_rel],
                        ));
                    }
                }
            }
        }
        from = i + kbytes.len();
    }
    None
}

fn is_tag_boundary(ch: Option<char>) -> bool {
    matches!(
        ch,
        Some(' ') | Some('>') | Some('/') | Some('\t') | Some('\n') | Some('\r')
    )
}

fn find_tag_pos(xml: &str, tag: &str) -> Option<usize> {
    let pat = format!("<{tag}");
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&pat) {
        let idx = from + rel;
        let after = xml[idx + pat.len()..].chars().next();
        if is_tag_boundary(after) {
            return Some(idx);
        }
        from = idx + pat.len();
    }
    None
}

fn has_tag(xml: &str, tag: &str) -> bool {
    find_tag_pos(xml, tag).is_some()
}

/// 跳过嵌套同名元素，返回从 `start` 开始的整段标签字节长度（含闭合标签）。
fn balanced_tag_len(xml: &str, tag: &str) -> Option<usize> {
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    if !xml.starts_with(&open_pat)
        || !is_tag_boundary(xml[open_pat.len()..].chars().next())
    {
        return None;
    }
    let head_end = xml.find('>')?;
    if xml[..head_end].ends_with('/') {
        return Some(head_end + 1);
    }
    let mut depth = 1usize;
    let mut from = head_end + 1;
    while depth > 0 {
        let next_open = find_tag_pos(&xml[from..], tag).map(|r| from + r);
        let next_close = xml[from..].find(&close_pat).map(|r| from + r);
        let next_open = next_open.filter(|&ix| {
            let end = xml[ix..].find('>').map(|e| ix + e).unwrap_or(ix);
            !xml[ix..end].ends_with('/')
        });
        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                from = o + open_pat.len();
            }
            (_, Some(c)) => {
                depth -= 1;
                from = c + close_pat.len();
                if depth == 0 {
                    return Some(from);
                }
            }
            _ => return Some(xml.len()),
        }
    }
    Some(from)
}

/// 返回 drawing XML 中所有顶层锚点（`twoCellAnchor` / `oneCellAnchor` / `absoluteAnchor`）的字节区间，
/// 自动跳过顶层 `<mc:AlternateContent>...</mc:AlternateContent>` 包装块（如 ChartEx 的 Choice/Fallback）。
pub(crate) fn top_level_anchor_ranges(xml: &str) -> Vec<(usize, usize)> {
    const TAGS: [&str; 8] = [
        "mc:AlternateContent",
        "AlternateContent",
        "xdr:twoCellAnchor",
        "twoCellAnchor",
        "xdr:oneCellAnchor",
        "oneCellAnchor",
        "xdr:absoluteAnchor",
        "absoluteAnchor",
    ];
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < xml.len() {
        let mut best: Option<(usize, &str)> = None;
        for &tag in &TAGS {
            if let Some(rel) = find_tag_pos(&xml[pos..], tag) {
                let abs = pos + rel;
                if best.is_none_or(|(b, _)| abs < b) {
                    best = Some((abs, tag));
                }
            }
        }
        let Some((start, tag)) = best else { break };
        let Some(len) = balanced_tag_len(&xml[start..], tag) else {
            break;
        };
        let end = (start + len).min(xml.len());
        if tag != "mc:AlternateContent" && tag != "AlternateContent" {
            ranges.push((start, end));
        }
        pos = end.max(start + 1);
    }
    ranges
}

/// 判断单个锚点块是否为独立的浮动图片锚点：
/// 排除组合图形（`grpSp`）、图表/SmartArt（`graphicFrame`）、连接线（`cxnSp`）、
/// 独立形状（`sp`）以及在对象层级包裹的非纯图片 `<mc:AlternateContent>`。
pub(crate) fn is_standalone_pic_anchor(chunk: &str) -> bool {
    let Some(pic_pos) = find_tag_pos(chunk, "xdr:pic").or_else(|| find_tag_pos(chunk, "pic")) else {
        return false;
    };
    if has_tag(chunk, "xdr:grpSp")
        || has_tag(chunk, "grpSp")
        || has_tag(chunk, "xdr:graphicFrame")
        || has_tag(chunk, "graphicFrame")
        || has_tag(chunk, "xdr:cxnSp")
        || has_tag(chunk, "cxnSp")
        || has_tag(chunk, "xdr:sp")
        || has_tag(chunk, "sp")
    {
        return false;
    }
    if let Some(alt_pos) =
        find_tag_pos(chunk, "mc:AlternateContent").or_else(|| find_tag_pos(chunk, "AlternateContent"))
        && alt_pos < pic_pos
    {
        return false;
    }
    true
}

/// 提取单个图片锚点中 `cNvPr/@name`。
fn parse_pic_name(chunk: &str) -> String {
    let scope = find_tag_pos(chunk, "xdr:pic")
        .or_else(|| find_tag_pos(chunk, "pic"))
        .map_or(chunk, |i| &chunk[i..]);
    let Some(i) = find_tag_pos(scope, "xdr:cNvPr").or_else(|| find_tag_pos(scope, "cNvPr")) else {
        return String::new();
    };
    let Some(gt) = scope[i..].find('>') else {
        return String::new();
    };
    attr(&scope[i..=i + gt], "name").unwrap_or_default()
}

/// 提取图片 `<a:blip>`（或兜底整个锚点块）的 `r:embed` / `embed` 关系 ID。
fn parse_pic_embed_rid(chunk: &str) -> Option<String> {
    if let Some(i) = find_tag_pos(chunk, "a:blip").or_else(|| find_tag_pos(chunk, "blip"))
        && let Some(gt) = chunk[i..].find('>')
    {
        let tag = &chunk[i..=i + gt];
        if let Some(rid) = attr(tag, "r:embed").or_else(|| attr(tag, "embed")) {
            return Some(rid);
        }
    }
    attr(chunk, "r:embed").or_else(|| attr(chunk, "embed"))
}

/// 每个 anchor 里的 from/to 格坐标
fn cell_of(chunk: &str, which: &str) -> Option<(u32, u32)> {
    let start = find_tag_pos(chunk, &format!("xdr:{which}"))
        .or_else(|| find_tag_pos(chunk, which))
        .or_else(|| chunk.find(&format!(":{which}")))?;
    let seg = &chunk[start..];
    let end = seg
        .find(&format!("</xdr:{which}>"))
        .or_else(|| seg.find(&format!("</{which}>")))
        .or_else(|| seg.find(&format!(":{which}>")).filter(|&e| e > 0))
        .unwrap_or(seg.len());
    let body = &seg[..end];
    // <xdr:col>1</xdr:col> —— 是元素文本，不是属性
    let text = |key: &str| -> Option<u32> {
        let i = find_tag_pos(body, &format!("xdr:{key}"))
            .or_else(|| find_tag_pos(body, key))?;
        let start = i + body[i..].find('>')? + 1;
        let rest = &body[start..];
        let end = rest.find('<')?;
        rest[..end].trim().parse().ok()
    };
    let c = text("col")?;
    let r = text("row")?;
    Some((r, c))
}

/// anchor 里 from/to 的 colOff/rowOff（EMU）
fn off_of(chunk: &str, which: &str) -> (i64, i64) {
    let Some(start) = find_tag_pos(chunk, &format!("xdr:{which}"))
        .or_else(|| find_tag_pos(chunk, which))
    else {
        return (0, 0);
    };
    let seg = &chunk[start..];
    let end = seg
        .find(&format!("</xdr:{which}>"))
        .or_else(|| seg.find(&format!("</{which}>")))
        .unwrap_or(seg.len());
    let body = &seg[..end];
    let text = |key: &str| -> i64 {
        let Some(i) = find_tag_pos(body, &format!("xdr:{key}"))
            .or_else(|| find_tag_pos(body, key))
        else {
            return 0;
        };
        let Some((_, rest)) = body[i..].split_once('>') else {
            return 0;
        };
        let Some(end) = rest.find('<') else {
            return 0;
        };
        rest[..end].trim().parse().unwrap_or(0)
    };
    (text("colOff"), text("rowOff"))
}

/// 解析 `<xdr:pos x="..." y="..."/>` 或 `<xdr:ext cx="..." cy="..."/>` 坐标/尺寸（EMU）。
fn tag_pair_i64(chunk: &str, tag_local: &str, k1: &str, k2: &str) -> Option<(i64, i64)> {
    let i = find_tag_pos(chunk, &format!("xdr:{tag_local}"))
        .or_else(|| find_tag_pos(chunk, tag_local))?;
    let gt = chunk[i..].find('>')?;
    let tag = &chunk[i..=i + gt];
    let v1 = attr(tag, k1)?.trim().parse::<i64>().ok()?;
    let v2 = attr(tag, k2)?.trim().parse::<i64>().ok()?;
    Some((v1, v2))
}

/// 解析图片块中的旋转角度（`xfrm rot="..."`）和裁剪比例（`srcRect l/t/r/b`）。
pub fn parse_pic_transform(chunk: &str) -> (f32, [f32; 4]) {
    let mut rot_deg = 0.0f32;
    if let Some(i) = chunk.find("<a:xfrm").or_else(|| chunk.find("<xfrm")) {
        if let Some(gt) = chunk[i..].find('>') {
            let tag = &chunk[i..=i + gt];
            if let Some(rv) = attr(tag, "rot").and_then(|s| s.parse::<f64>().ok()) {
                rot_deg = ((rv / 60_000.0) % 360.0) as f32;
                if rot_deg < 0.0 {
                    rot_deg += 360.0;
                }
            }
        }
    }
    let mut crop = [0.0f32; 4];
    if let Some(i) = chunk.find("<a:srcRect").or_else(|| chunk.find("<srcRect")) {
        if let Some(gt) = chunk[i..].find('>') {
            let tag = &chunk[i..=i + gt];
            let parse_c = |k: &str| -> f32 {
                attr(tag, k)
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|v| (v / 100_000.0).clamp(0.0, 0.9) as f32)
                    .unwrap_or(0.0)
            };
            crop = [parse_c("l"), parse_c("t"), parse_c("r"), parse_c("b")];
        }
    }
    (rot_deg, crop)
}

type ParsedDrawingPic = (u32, u32, u32, u32, [i64; 4], String, f32, [f32; 4], String);

fn parse_pic_anchor_entry(chunk: &str) -> Option<ParsedDrawingPic> {
    if !is_standalone_pic_anchor(chunk) {
        return None;
    }
    let rid = parse_pic_embed_rid(chunk)?;
    let is_abs = chunk.starts_with("<xdr:absoluteAnchor") || chunk.starts_with("<absoluteAnchor");
    let (fr, fc, tr, tc, off) = if is_abs {
        const COL_EMU: i64 = 104 * 9525;
        const ROW_EMU: i64 = 22 * 9525;
        let (x, y) = tag_pair_i64(chunk, "pos", "x", "y").unwrap_or((0, 0));
        let (cx, cy) = tag_pair_i64(chunk, "ext", "cx", "cy").unwrap_or((1_900_000, 1_000_000));
        let x = x.max(0);
        let y = y.max(0);
        let cx = cx.max(9525);
        let cy = cy.max(9525);
        let fc = (x / COL_EMU) as u32;
        let fx = x % COL_EMU;
        let fr = (y / ROW_EMU) as u32;
        let fy = y % ROW_EMU;
        let x2 = x.saturating_add(cx);
        let y2 = y.saturating_add(cy);
        let tc = (x2 / COL_EMU) as u32;
        let tx = x2 % COL_EMU;
        let tr = (y2 / ROW_EMU) as u32;
        let ty = y2 % ROW_EMU;
        (
            fr,
            fc,
            tr.max(if ty > fy { fr } else { fr + 1 }),
            tc.max(if tx > fx { fc } else { fc + 1 }),
            [fx, fy, tx, ty],
        )
    } else {
        let (fr, fc) = cell_of(chunk, "from")?;
        let (tr, tc) = cell_of(chunk, "to").unwrap_or_else(|| {
            let (cx_emu, cy_emu) =
                tag_pair_i64(chunk, "ext", "cx", "cy").unwrap_or((1_900_000, 1_000_000));
            let cx = cx_emu as f32 / 9525.0;
            let cy = cy_emu as f32 / 9525.0;
            (
                fr + (cy / 22.0).round().max(1.0) as u32,
                fc + (cx / 104.0).round().max(1.0) as u32,
            )
        });
        let (fx, fy) = off_of(chunk, "from");
        let (tx, ty) = off_of(chunk, "to");
        (
            fr,
            fc,
            tr.max(if ty > fy { fr } else { fr + 1 }),
            tc.max(if tx > fx { fc } else { fc + 1 }),
            [fx, fy, tx, ty],
        )
    };
    let (rot_deg, crop) = parse_pic_transform(chunk);
    let name = parse_pic_name(chunk);
    Some((fr, fc, tr, tc, off, rid, rot_deg, crop, name))
}

fn parse_drawing_with_names(xml: &str) -> Vec<ParsedDrawingPic> {
    if !xml.contains("pic") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (start, end) in top_level_anchor_ranges(xml) {
        if let Some(entry) = parse_pic_anchor_entry(&xml[start..end]) {
            out.push(entry);
        }
    }
    out
}

/// 从 drawing XML 里挑出图片（不含图表与组合形状），带旋转与裁剪元数据。
pub fn parse_drawing_full(xml: &str) -> Vec<(u32, u32, u32, u32, [i64; 4], String, f32, [f32; 4])> {
    parse_drawing_with_names(xml)
        .into_iter()
        .map(|(fr, fc, tr, tc, off, rid, rot_deg, crop, _)| {
            (fr, fc, tr, tc, off, rid, rot_deg, crop)
        })
        .collect()
}

/// 从 drawing XML 里挑出图片（不含图表与组合形状）
pub fn parse_drawing(xml: &str) -> Vec<(u32, u32, u32, u32, [i64; 4], String)> {
    parse_drawing_with_names(xml)
        .into_iter()
        .map(|(fr, fc, tr, tc, off, rid, _, _, _)| (fr, fc, tr, tc, off, rid))
        .collect()
}

/// 读 drawing 的关系表：rId → 部件名（相对 xl/）
fn rels_map(xml: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        for n in doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
        {
            if let (Some(id), Some(target)) = (n.attribute("Id"), n.attribute("Target")) {
                m.insert(id.to_string(), target.to_string());
            }
        }
    }
    m
}

/// 读整本文件：表名 → 图片列表
pub fn load(path: &Path) -> HashMap<String, Vec<Picture>> {
    let Ok(targets) = crate::patch::sheet_targets(path) else {
        return HashMap::new();
    };
    let Ok(file) = std::fs::File::open(path) else {
        return HashMap::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return HashMap::new();
    };
    load_from_zip(&mut zip, &targets, None)
}

pub(crate) fn load_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
) -> HashMap<String, Vec<Picture>> {
    let mut out: HashMap<String, Vec<Picture>> = HashMap::new();

    for (sheet_name, part) in targets.iter() {
        let rels_path = crate::textbox::rels_part(part);
        let Ok(rels_xml) = crate::xlsx::read_zip_text(zip, &rels_path) else { continue };
        // 找 drawing 关系（兼容自闭合与 </Relationship> 写法）
        let mut drawing_part = None;
        if let Ok(doc) = roxmltree::Document::parse(&rels_xml) {
            for n in doc
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
            {
                if n.attribute("Type")
                    .is_some_and(|t| t.ends_with("/drawing"))
                    && n.attribute("TargetMode") != Some("External")
                    && let Some(target) = n.attribute("Target")
                {
                    // 相对路径要按 rels 所在目录解析（表可能不在 xl/worksheets/）
                    drawing_part = Some(crate::fixups::resolve_target(&rels_path, target));
                }
            }
        }
        let Some(drawing) = drawing_part else { continue };
        let drawing_xml: std::sync::Arc<str> = match drawing_cache {
            Some(cache) => {
                let Some(xml) = cache.get_or_read(zip, &drawing) else { continue };
                xml
            }
            None => {
                let Ok(xml) = crate::xlsx::read_zip_text(zip, &drawing) else { continue };
                xml.into()
            }
        };
        let parsed = parse_drawing_with_names(&drawing_xml);
        if parsed.is_empty() {
            continue;
        }
        let drawing_rels_path = crate::textbox::rels_part(&drawing);
        let mut draw_rels = HashMap::new();
        if let Ok(xml) = crate::xlsx::read_zip_text(zip, &drawing_rels_path) {
            for (key, target) in rels_map(&xml) {
                draw_rels.insert(key, crate::fixups::resolve_target(&drawing_rels_path, &target));
            }
        }
        let list: Vec<Picture> = parsed
            .into_iter()
            .filter_map(|(r1, c1, r2, c2, off, rid, rot_deg, crop, name)| {
                draw_rels.get(&rid).map(|p| Picture {
                    rect: (r1, c1, r2, c2),
                    off,
                    part: p.clone(),
                    data: None,
                    ext: p
                        .rsplit_once('.')
                        .map(|(_, e)| e.to_ascii_lowercase())
                        .unwrap_or_else(|| "png".into()),
                    name,
                    rot_deg,
                    crop,
                })
            })
            .collect();
        if !list.is_empty() {
            out.insert(sheet_name.clone(), list);
        }
    }
    out
}

/// 读出一个部件的原始字节（给解码器用）
pub fn read_part(path: &Path, part: &str) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    crate::fixups::read_zip_part_limited(&mut zip, part, crate::fixups::MAX_META_PART_BYTES)
}

/// Content-addressed SHA-256 digest and exact uncompressed byte length of a media asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MediaDigest {
    pub sha256: [u8; 32],
    pub byte_len: u64,
}

impl MediaDigest {
    /// Compute the SHA-256 digest and byte length of an in-memory byte slice.
    pub fn of_bytes(bytes: &[u8]) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            sha256: Sha256::digest(bytes).into(),
            byte_len: bytes.len() as u64,
        }
    }

    /// Compute or return the cached SHA-256 digest of an immutable `Arc<Vec<u8>>`.
    ///
    /// Keyed by `(Arc::as_ptr, Weak)` so each unique in-memory image allocation is hashed at most
    /// once across repeated overlay captures, host media registrations, and joiner checks without
    /// ABA pointer-reuse risk or unbounded memory growth.
    pub fn of_arc(bytes: &std::sync::Arc<Vec<u8>>) -> Self {
        use std::sync::{Arc, OnceLock, RwLock, Weak};

        const PRUNE_THRESHOLD: usize = 512;
        const MAX_ENTRIES: usize = 4_096;

        static CACHE: OnceLock<RwLock<HashMap<usize, (Weak<Vec<u8>>, MediaDigest)>>> =
            OnceLock::new();
        let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
        let ptr = Arc::as_ptr(bytes) as usize;
        let len = bytes.len() as u64;

        if let Ok(guard) = cache.read()
            && let Some((weak, digest)) = guard.get(&ptr)
            && weak.strong_count() > 0
            && weak.as_ptr() as usize == ptr
            && digest.byte_len == len
        {
            return *digest;
        }

        let digest = Self::of_bytes(bytes.as_slice());
        if let Ok(mut guard) = cache.write() {
            if guard.len() >= PRUNE_THRESHOLD {
                guard.retain(|_, (w, _)| w.strong_count() > 0);
                if guard.len() >= MAX_ENTRIES {
                    // Evict an arbitrary half of entries if live distinct blobs exceed cap.
                    let drop_n = guard.len() / 2;
                    let victims: Vec<usize> = guard.keys().take(drop_n).copied().collect();
                    for k in victims {
                        guard.remove(&k);
                    }
                }
            }
            guard.insert(ptr, (Arc::downgrade(bytes), digest));
        }
        digest
    }
}

/// Validate that a ZIP media part name is bounded, relative, and free of path traversal or control bytes.
pub fn valid_media_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= crate::sync::MAX_SHORT_TEXT
        && !part.starts_with('/')
        && !part.starts_with('\\')
        && !part.contains('\\')
        && !part.bytes().any(|b| b < 0x20 || b == 0x7f)
        && part
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Reusable single-open OOXML ZIP archive for batch-indexing or batch-reading media parts
/// across plain `.xlsx`/`.xlsm` files, decrypted temp files, and once-decrypted encrypted OLE workbooks.
pub enum MediaZipSource {
    File(zip::ZipArchive<std::fs::File>),
    Memory(zip::ZipArchive<std::io::Cursor<Vec<u8>>>),
}

fn index_zip_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    part: &str,
    max_bytes: u64,
    scratch: &mut [u8],
) -> Option<MediaDigest> {
    use sha2::{Digest, Sha256};
    let entry = zip.by_name(part).ok()?;
    if entry.size() == 0 || entry.size() > max_bytes {
        return None;
    }
    let mut limited = entry.take(max_bytes.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let n = limited.read(scratch).ok()?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return None;
        }
        hasher.update(&scratch[..n]);
    }
    if total == 0 {
        return None;
    }
    Some(MediaDigest {
        sha256: hasher.finalize().into(),
        byte_len: total,
    })
}

fn read_zip_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    part: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let max_u64 = max_bytes as u64;
    let entry = zip.by_name(part).ok()?;
    if entry.size() == 0 || entry.size() > max_u64 {
        return None;
    }
    let mut buf = Vec::with_capacity((entry.size() as usize).min(256 * 1024));
    entry.take(max_u64.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

impl MediaZipSource {
    /// Open a plain OOXML `.xlsx`/`.xlsm` ZIP archive once.
    pub fn open_file(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let zip = zip::ZipArchive::new(file).ok()?;
        Some(Self::File(zip))
    }

    /// Decrypt a password-protected OLE OOXML workbook once into memory for batch media reads.
    pub fn open_encrypted_ole(path: &Path, password: &str) -> Option<Self> {
        let decrypted = crate::crypto::decrypt(path, password).ok()?;
        let zip = zip::ZipArchive::new(std::io::Cursor::new(decrypted)).ok()?;
        Some(Self::Memory(zip))
    }

    /// Open a plain ZIP archive at `path`, falling back once to OLE decryption if `password` is provided.
    pub fn open_path_with_optional_password(path: &Path, password: Option<&str>) -> Option<Self> {
        if let Some(plain) = Self::open_file(path) {
            return Some(plain);
        }
        let pw = password?;
        Self::open_encrypted_ole(path, pw)
    }

    /// Collect all entry names present in this archive's central directory without decompressing payloads.
    pub fn part_names(&self) -> std::collections::HashSet<String> {
        match self {
            Self::File(z) => z.file_names().map(str::to_owned).collect(),
            Self::Memory(z) => z.file_names().map(str::to_owned).collect(),
        }
    }

    /// Check whether `part` exists in this archive.
    pub fn has_part(&mut self, part: &str) -> bool {
        match self {
            Self::File(z) => z.by_name(part).is_ok(),
            Self::Memory(z) => z.by_name(part).is_ok(),
        }
    }

    /// Stream-hash a single media part in O(1) RAM (zip-bomb bounded by `max_bytes`).
    pub fn index_part(&mut self, part: &str, max_bytes: u64) -> Option<MediaDigest> {
        let mut scratch = vec![0u8; 64 * 1024];
        match self {
            Self::File(z) => index_zip_entry(z, part, max_bytes, &mut scratch),
            Self::Memory(z) => index_zip_entry(z, part, max_bytes, &mut scratch),
        }
    }

    /// Batch-index multiple media parts in a single open archive with one reused 64 KiB streaming buffer.
    pub fn index_parts<I, S>(
        &mut self,
        parts: I,
        max_bytes: u64,
    ) -> std::collections::BTreeMap<String, MediaDigest>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = std::collections::BTreeMap::new();
        let mut scratch = vec![0u8; 64 * 1024];
        for p in parts {
            let key = p.as_ref();
            if out.contains_key(key) {
                continue;
            }
            let digest = match self {
                Self::File(z) => index_zip_entry(z, key, max_bytes, &mut scratch),
                Self::Memory(z) => index_zip_entry(z, key, max_bytes, &mut scratch),
            };
            if let Some(d) = digest {
                out.insert(key.to_owned(), d);
            }
        }
        out
    }

    /// Read one media part bounded by `max_bytes` from this already-open archive.
    pub fn read_part(&mut self, part: &str, max_bytes: usize) -> Option<Vec<u8>> {
        match self {
            Self::File(z) => read_zip_entry(z, part, max_bytes),
            Self::Memory(z) => read_zip_entry(z, part, max_bytes),
        }
    }

    /// Read a batch of unique media parts bounded by `max_bytes` each from this already-open archive.
    pub fn read_parts_batch<I, S>(
        &mut self,
        parts: I,
        max_bytes: usize,
    ) -> std::collections::BTreeMap<String, Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = std::collections::BTreeMap::new();
        for p in parts {
            let key = p.as_ref();
            if out.contains_key(key) {
                continue;
            }
            if let Some(bytes) = self.read_part(key, max_bytes) {
                out.insert(key.to_owned(), bytes);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_picture_anchor() {
        let xml = r#"<xdr:wsDr xmlns:xdr="x"><xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row></xdr:from><xdr:to><xdr:col>4</xdr:col><xdr:row>9</xdr:row></xdr:to><xdr:pic><xdr:blipFill><a:blip r:embed="rId1"/></xdr:blipFill></xdr:pic></xdr:twoCellAnchor></xdr:wsDr>"#;
        let v = parse_drawing(xml);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].0, v[0].1, v[0].2, v[0].3), (2, 1, 9, 4));
        assert_eq!(v[0].4, [0, 0, 0, 0]);
        assert_eq!(v[0].5, "rId1");

        // from/to 的 EMU 偏移要带出来：打印/屏幕靠它把图片放到 Excel 同一位置
        let xml = r#"<xdr:wsDr xmlns:xdr="x"><xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:colOff>152400</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>127000</xdr:rowOff></xdr:from><xdr:to><xdr:col>4</xdr:col><xdr:colOff>609600</xdr:colOff><xdr:row>9</xdr:row><xdr:rowOff>133350</xdr:rowOff></xdr:to><xdr:pic><xdr:blipFill><a:blip r:embed="rId2"/></xdr:blipFill></xdr:pic></xdr:twoCellAnchor></xdr:wsDr>"#;
        let v = parse_drawing(xml);
        assert_eq!(v[0].4, [152400, 127000, 609600, 133350]);
        assert_eq!(v[0].5, "rId2");
    }

    #[test]
    fn ignores_charts() {
        let xml = r#"<xdr:wsDr><xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:row>0</xdr:row></xdr:from><xdr:graphicFrame><c:chart r:id="rId9"/></xdr:graphicFrame></xdr:twoCellAnchor></xdr:wsDr>"#;
        assert!(parse_drawing(xml).is_empty());
    }

    #[test]
    fn valid_media_part_rejects_traversal_and_control_chars() {
        assert!(valid_media_part("xl/media/image1.png"));
        assert!(valid_media_part("xl/media/sc0123456789abcdef.jpeg"));
        assert!(!valid_media_part(""));
        assert!(!valid_media_part("/xl/media/image1.png"));
        assert!(!valid_media_part("xl/../etc/passwd"));
        assert!(!valid_media_part("xl/./media/image1.png"));
        assert!(!valid_media_part("xl\\media\\image1.png"));
        assert!(!valid_media_part("xl/media/\0evil.png"));
        assert!(!valid_media_part(&"a".repeat(crate::sync::MAX_SHORT_TEXT + 1)));
    }

    #[test]
    fn media_zip_source_batches_plain_and_encrypted_ole_with_bounds() {
        let sample_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut second_png = sample_png.clone();
        second_png.extend_from_slice(b"extra");

        let dir = tempfile::tempdir().unwrap();
        let plain_path = dir.path().join("plain_batch.xlsx");
        let enc_path = dir.path().join("enc_batch.xlsx");

        let mut wb = crate::model::Workbook::new_blank();
        let part1 = crate::pic_write::memory_part(&sample_png, "png");
        let part2 = crate::pic_write::memory_part(&second_png, "png");
        wb.sheets[0].pictures.push(Picture {
            rect: (0, 0, 2, 2),
            part: part1.clone(),
            data: Some(std::sync::Arc::new(sample_png.clone())),
            ..Picture::default()
        });
        wb.sheets[0].pictures.push(Picture {
            rect: (3, 0, 5, 2),
            part: part2.clone(),
            data: Some(std::sync::Arc::new(second_png.clone())),
            ..Picture::default()
        });
        wb.sheets[0].pictures_dirty = true;
        crate::xlsx::save_atomic(&plain_path, &wb).unwrap();

        let loaded_plain = crate::xlsx::load(&plain_path).unwrap();
        assert!(loaded_plain.sheets[0].pictures.iter().all(|p| p.data.is_none()));
        let mut src = loaded_plain.open_media_zip_source().expect("plain zip source");
        let indexed = src.index_parts([&part1, &part2, &part1], crate::sync::MAX_MEDIA_ASSET_BYTES);
        assert_eq!(indexed.len(), 2);
        assert_eq!(indexed[&part1], MediaDigest::of_bytes(&sample_png));
        assert_eq!(indexed[&part2], MediaDigest::of_bytes(&second_png));
        // Bounds check: max_bytes smaller than image size omits entry
        assert!(src.index_part(&part1, 10).is_none());
        assert!(src.read_part(&part1, 10).is_none());
        let batch = src.read_parts_batch([&part1, &part2], crate::sync::MAX_MEDIA_ASSET_BYTES as usize);
        assert_eq!(batch[&part1], sample_png);
        assert_eq!(batch[&part2], second_png);

        // Encrypted OLE workbook: single-decrypt batch indexing & reading
        wb.encryption = Some(crate::crypto::EncryptionSettings::new("secret-pw"));
        crate::xlsx::save_atomic(&enc_path, &wb).unwrap();
        let loaded_enc = crate::xlsx::load_with_password(&enc_path, "secret-pw").unwrap();
        assert!(loaded_enc.sheets[0].pictures.iter().all(|p| p.data.is_none()));
        let enc_digests = loaded_enc.index_picture_media_digests();
        assert_eq!(enc_digests.len(), 2);
        assert_eq!(enc_digests[&part1], MediaDigest::of_bytes(&sample_png));
        assert_eq!(enc_digests[&part2], MediaDigest::of_bytes(&second_png));
        assert_eq!(
            loaded_enc.read_picture_bytes(&loaded_enc.sheets[0].pictures[0]),
            Some(sample_png)
        );
    }

    #[test]
    fn media_digest_of_arc_caches_by_allocation_and_matches_bytes() {
        let payload = std::sync::Arc::new(vec![0x42u8; 4096]);
        let d1 = MediaDigest::of_arc(&payload);
        let d2 = MediaDigest::of_arc(&payload);
        assert_eq!(d1, d2);
        assert_eq!(d1, MediaDigest::of_bytes(&payload));
        let pic = Picture {
            data: Some(std::sync::Arc::clone(&payload)),
            ..Picture::default()
        };
        assert_eq!(pic.media_digest(), Some(d1));
        let other = std::sync::Arc::new(vec![0x99u8; 4096]);
        assert_ne!(MediaDigest::of_arc(&other), d1);
    }
}
