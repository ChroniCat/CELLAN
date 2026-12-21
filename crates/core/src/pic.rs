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
    let pat = format!("{key}=\"");
    let i = tag.find(&pat)? + pat.len();
    let rest = &tag[i..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// 每个 anchor 里的 from/to 格坐标
fn cell_of(chunk: &str, which: &str) -> Option<(u32, u32)> {
    let start = chunk.find(&format!("<xdr:{which}"))
        .or_else(|| chunk.find(&format!("<{which}")))
        .or_else(|| chunk.find(&format!(":{which}")))
        .or_else(|| chunk.find(&format!("<{which}>")))?;
    let seg = &chunk[start..];
    let end = seg.find(&format!("</xdr:{which}>"))
        .or_else(|| seg.find(&format!("</{which}>")))
        .unwrap_or(seg.len());
    let body = &seg[..end];
    // <xdr:col>1</xdr:col> —— 是元素文本，不是属性
    let text = |key: &str| -> Option<u32> {
        let i = body.find(&format!("<xdr:{key}>")).or_else(|| body.find(&format!("<{key}>")))?;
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
    let start = match chunk.find(&format!("<xdr:{which}")) {
        Some(v) => v,
        None => return (0, 0),
    };
    let seg = &chunk[start..];
    let end = seg
        .find(&format!("</xdr:{which}>"))
        .or_else(|| seg.find(&format!("</{which}>")))
        .unwrap_or(seg.len());
    let body = &seg[..end];
    let text = |key: &str| -> i64 {
        let Some(i) = body.find(&format!("<xdr:{key}>")).or_else(|| body.find(&format!("<{key}>"))) else {
            return 0;
        };
        let Some((_, rest)) = body[i..].split_once('>') else { return 0 };
        let Some(end) = rest.find('<') else { return 0 };
        rest[..end].trim().parse().unwrap_or(0)
    };
    (text("colOff"), text("rowOff"))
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

/// 从 drawing XML 里挑出图片（不含图表），带旋转与裁剪元数据。
pub fn parse_drawing_full(xml: &str) -> Vec<(u32, u32, u32, u32, [i64; 4], String, f32, [f32; 4])> {
    if !xml.contains("pic") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for tag in ["twoCellAnchor", "oneCellAnchor", "absoluteAnchor"] {
        for prefix in ["xdr:", ""] {
            let open = format!("<{prefix}{tag}");
            let close = format!("</{prefix}{tag}>");
            let mut from = 0usize;
            while let Some(rel) = xml[from..].find(&open) {
                let start = from + rel;
                let end = xml[start..]
                    .find(&close)
                    .map(|e| start + e + close.len())
                    .unwrap_or(xml.len());
                let chunk = &xml[start..end];
                let is_pic = chunk.contains("<pic") || chunk.contains("<xdr:pic");
                if is_pic {
                    if let (Some((fr, fc)), Some(rid)) = (
                        cell_of(chunk, "from"),
                        attr(chunk, "r:embed").or_else(|| attr(chunk, "embed")),
                    ) {
                        let (tr, tc) = cell_of(chunk, "to").unwrap_or_else(|| {
                            let cx = attr(chunk, "cx")
                                .and_then(|v| v.parse::<f32>().ok())
                                .unwrap_or(1_900_000.0)
                                / 9525.0;
                            let cy = attr(chunk, "cy")
                                .and_then(|v| v.parse::<f32>().ok())
                                .unwrap_or(1_000_000.0)
                                / 9525.0;
                            (
                                fr + (cy / 22.0).round().max(1.0) as u32,
                                fc + (cx / 104.0).round().max(1.0) as u32,
                            )
                        });
                        let (fx, fy) = off_of(chunk, "from");
                        let (tx, ty) = off_of(chunk, "to");
                        let (rot_deg, crop) = parse_pic_transform(chunk);
                        out.push((start, (
                            fr,
                            fc,
                            tr.max(if ty > fy { fr } else { fr + 1 }),
                            tc.max(if tx > fx { fc } else { fc + 1 }),
                            [fx, fy, tx, ty],
                            rid,
                            rot_deg,
                            crop,
                        )));
                    }
                }
                from = end;
                if from >= xml.len() {
                    break;
                }
            }
        }
    }
    out.sort_unstable_by_key(|(position, _)| *position);
    out.into_iter().map(|(_, picture)| picture).collect()
}

/// 从 drawing XML 里挑出图片（不含图表）
pub fn parse_drawing(xml: &str) -> Vec<(u32, u32, u32, u32, [i64; 4], String)> {
    parse_drawing_full(xml)
        .into_iter()
        .map(|(fr, fc, tr, tc, off, rid, _, _)| (fr, fc, tr, tc, off, rid))
        .collect()
}

/// 读 drawing 的关系表：rId → 部件名（相对 xl/）
fn rels_map(xml: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<Relationship") {
        let end = rest[pos..].find("/>").map(|e| pos + e).unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if let (Some(id), Some(target)) = (attr(tag, "Id"), attr(tag, "Target")) {
            m.insert(id, target);
        }
        rest = &rest[end.min(rest.len())..];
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
        let rels_path = part.replace("worksheets/", "worksheets/_rels/") + ".rels";
        let Ok(rels_xml) = crate::xlsx::read_zip_text(zip, &rels_path) else { continue };
        // 找 drawing 关系
        let mut drawing_part = None;
        let mut rest = rels_xml.as_str();
        while let Some(pos) = rest.find("<Relationship") {
            let end = rest[pos..].find("/>").map(|e| pos + e).unwrap_or(rest.len());
            let tag = &rest[pos..end];
            if tag.contains("/drawing\"") {
                if let Some(target) = attr(tag, "Target") {
                    // 相对路径要按 rels 所在目录解析（表可能不在 xl/worksheets/）
                    drawing_part = Some(crate::fixups::resolve_target(&rels_path, &target));
                }
            }
            rest = &rest[end.min(rest.len())..];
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
        let parsed = parse_drawing_full(&drawing_xml);
        if parsed.is_empty() {
            continue;
        }
        let drawing_rels_path = {
            let dir = drawing.rsplit_once('/').map(|(d, _)| d).unwrap_or("xl");
            let name = drawing.rsplit('/').next().unwrap_or("drawing1.xml");
            format!("{dir}/_rels/{name}.rels")
        };
        let mut draw_rels = HashMap::new();
        if let Ok(xml) = crate::xlsx::read_zip_text(zip, &drawing_rels_path) {
            for (key, target) in rels_map(&xml) {
                draw_rels.insert(key, crate::fixups::resolve_target(&drawing_rels_path, &target));
            }
        }
        let list: Vec<Picture> = parsed
            .into_iter()
            .filter_map(|(r1, c1, r2, c2, off, rid, rot_deg, crop)| {
                draw_rels.get(&rid).map(|p| Picture {
                    rect: (r1, c1, r2, c2),
                    off,
                    part: p.clone(),
                    data: None,
                    ext: p
                        .rsplit_once('.')
                        .map(|(_, e)| e.to_ascii_lowercase())
                        .unwrap_or_else(|| "png".into()),
                    name: String::new(),
                    rot_deg,
                    crop,
                })
            })
            .collect();
        if !list.is_empty() {
            out.insert(sheet_name.clone(), list);
        }
    }
    let _ = rels_map;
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
