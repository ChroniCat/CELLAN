//! 出版级矢量 PDF 1.7 生成器：
//! - TrueType 单体字体 + **纯 Rust `.ttc` TrueType Collection 无损拆包器**（直接支持 Windows 微软雅黑 / 宋体 / Cambria 等系统字体集合）；
//! - **多字体 Unicode 回退链**（`/F1` 常规、`/F2` 真粗体、`/F3` 系统 CJK 常规回退、`/F4` 系统 CJK 粗体回退、`/F5` 系统符号回退）：
//!   生僻汉字、繁日韩、财务与统计符号自动无缝路由到系统全字库并按实有字形精准裁剪，彻底消除豆腐块；
//! - 完整矢量路径原语：裁剪区（`W n`）、13 种 Excel 边框虚实线型（`d`）、半透明填充与水印（`ExtGState`）、
//!   描边/填充多边形、斜体/旋转文本、PDF 文档元信息（`/Info`）与多工作表侧边栏书签目录（`/Outlines`）。

use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

enum FontBytes {
    Owned(Vec<u8>),
    Static(&'static [u8]),
}

impl std::ops::Deref for FontBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Static(s) => s,
        }
    }
}

/// One PDF character code per Unicode character. Keep physical glyph metrics intact.
#[derive(Default)]
struct PdfAliases {
    codes: HashMap<char, u16>,
    gids: HashMap<u16, u16>,
}
impl PdfAliases {
    fn new(cmap: &HashMap<char, u16>) -> Self {
        let mut used = vec![None; usize::from(u16::MAX) + 1];
        let mut extra = Vec::new();
        for (&ch, &gid) in cmap {
            if gid == 0 {
                continue;
            }
            let first = &mut used[gid as usize];
            if let Some(old) = *first {
                // Keep the lower scalar for the ordinary glyph code, independently of map order.
                *first = Some(ch.min(old));
                extra.push((ch.max(old), gid));
            } else {
                *first = Some(ch);
            }
        }
        extra.sort_unstable();
        let free = (1..=u16::MAX).filter(|&i| used[i as usize].is_none());
        let mut aliases = Self::default();
        for ((ch, gid), cid) in extra.into_iter().zip(free) {
            aliases.codes.insert(ch, cid);
            aliases.gids.insert(cid, gid);
        }
        aliases
    }
    fn code(&self, ch: char, gid: u16) -> u16 {
        self.codes.get(&ch).copied().unwrap_or(gid)
    }
    fn glyph(&self, cid: u16) -> u16 {
        self.gids.get(&cid).copied().unwrap_or(cid)
    }
    fn any(&self, used: &HashSet<u16>) -> bool {
        self.gids.keys().any(|cid| used.contains(cid))
    }
    fn subset<'a>(&self, used: &'a HashSet<u16>) -> std::borrow::Cow<'a, HashSet<u16>> {
        if self.any(used) {
            std::borrow::Cow::Owned(used.iter().map(|&cid| self.glyph(cid)).collect())
        } else {
            std::borrow::Cow::Borrowed(used)
        }
    }
    fn mapping(&self, used: &HashSet<u16>) -> Vec<u8> {
        let mut out = vec![0; 2 * (usize::from(used.iter().copied().max().unwrap_or(0)) + 1)];
        for &cid in used {
            let off = 2 * usize::from(cid);
            out[off..off + 2].copy_from_slice(&self.glyph(cid).to_be_bytes());
        }
        out
    }
}

struct FontInner {
    aliases: PdfAliases,
    data: FontBytes,
    cmap: HashMap<char, u16>,
    widths: Vec<u16>,
    ascender: i16,
    descender: i16,
    bbox: [i16; 4],
}

/// 嵌入的字体（内部 `Arc` 共享，克隆为 O(1)）
#[derive(Clone)]
pub struct Font {
    inner: Arc<FontInner>,
    symbol_fallback: Option<Arc<Font>>,
    pub units_per_em: u16,
}

fn be16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}
fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn bei16(b: &[u8], off: usize) -> i16 {
    i16::from_be_bytes([b[off], b[off + 1]])
}

static STATIC_FONT_CACHE: OnceLock<Mutex<HashMap<(usize, usize), Font>>> = OnceLock::new();
static FILE_FONT_CACHE: OnceLock<Mutex<HashMap<(std::path::PathBuf, u32, u64, u128), Font>>> =
    OnceLock::new();

/// 纯 Rust TrueType Collection (`.ttc`) 无损拆包：把第 `face_index` 号字体重新打包成合法单体 TTF，
/// 供 PDF 嵌入与 `font_subset::subset` 裁剪复用。
pub fn extract_ttc_face(data: &[u8], face_index: u32) -> Result<Vec<u8>> {
    anyhow::ensure!(data.len() >= 16 && &data[0..4] == b"ttcf", "不是 TTC 字体集合");
    let num_fonts = be32(data, 8);
    anyhow::ensure!(num_fonts > 0, "TTC 集合为空");
    let idx = face_index.min(num_fonts - 1) as usize;
    let offset_pos = 12 + idx * 4;
    anyhow::ensure!(offset_pos + 4 <= data.len(), "TTC 偏移表越界");
    let font_off = be32(data, offset_pos) as usize;
    anyhow::ensure!(font_off + 12 <= data.len(), "TTC 子字体头越界");
    let sfnt_tag = &data[font_off..font_off + 4];
    anyhow::ensure!(
        sfnt_tag == b"\x00\x01\x00\x00" || sfnt_tag == b"true",
        "TTC 第 {idx} 号子字体不是 TrueType 轮廓（不支持 CFF/OTTO）"
    );
    let n_tables = be16(data, font_off + 4) as usize;
    anyhow::ensure!(font_off + 12 + n_tables * 16 <= data.len(), "TTC 表目录越界");

    let mut recs: Vec<([u8; 4], u32, usize, usize)> = Vec::with_capacity(n_tables);
    let mut total_body = 0usize;
    for i in 0..n_tables {
        let p = font_off + 12 + i * 16;
        let tag = [data[p], data[p + 1], data[p + 2], data[p + 3]];
        let csum = be32(data, p + 4);
        let toff = be32(data, p + 8) as usize;
        let tlen = be32(data, p + 12) as usize;
        anyhow::ensure!(
            toff.checked_add(tlen).is_some_and(|e| e <= data.len()),
            "TTC 子表 {:?} 越界",
            std::str::from_utf8(&tag).unwrap_or("????")
        );
        recs.push((tag, csum, toff, tlen));
        total_body += (tlen + 3) & !3;
    }

    let count = recs.len() as u16;
    let mut pow2 = 1u16;
    let mut log2 = 0u16;
    while pow2 * 2 <= count {
        pow2 *= 2;
        log2 += 1;
    }
    let search_range = pow2 * 16;
    let range_shift = count * 16 - search_range;

    let dir_end = 12 + recs.len() * 16;
    let mut out = Vec::with_capacity(dir_end + total_body);
    out.extend_from_slice(sfnt_tag);
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&log2.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut cur_off = dir_end;
    for &(tag, csum, _, tlen) in &recs {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&csum.to_be_bytes());
        out.extend_from_slice(&(cur_off as u32).to_be_bytes());
        out.extend_from_slice(&(tlen as u32).to_be_bytes());
        cur_off += (tlen + 3) & !3;
    }
    for &(_, _, toff, tlen) in &recs {
        out.extend_from_slice(&data[toff..toff + tlen]);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    Ok(out)
}

impl Font {
    /// 从 TTF 或 TTC 文件加载（若是 `.ttc` 集合自动拆出第 0 号字面）
    pub fn load(path: &Path) -> Result<Font> {
        Self::load_face(path, 0)
    }

    /// 从 TTF 或 TTC 文件加载指定索引的子字面（按路径/索引/大小/修改时间全局缓存，避免反复重读解析 15MB+ 系统字库）
    pub fn load_face(path: &Path, face_index: u32) -> Result<Font> {
        let meta_key = std::fs::metadata(path).ok().map(|m| {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_nanos());
            (path.to_path_buf(), face_index, m.len(), mtime)
        });
        if let Some(ref key) = meta_key {
            let cache = FILE_FONT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            if let Ok(guard) = cache.lock()
                && let Some(cached) = guard.get(key)
            {
                return Ok(cached.clone());
            }
        }
        let data = std::fs::read(path).with_context(|| format!("读字体失败 {}", path.display()))?;
        let parsed = Self::parse_collection(data, face_index)?;
        if let Some(key) = meta_key {
            let cache = FILE_FONT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            if let Ok(mut guard) = cache.lock() {
                if guard.len() >= 32 {
                    guard.clear();
                }
                guard.insert(key, parsed.clone());
            }
        }
        Ok(parsed)
    }

    /// 从静态内嵌 TTF 字节零拷贝解析并全局缓存，重复导出 PDF / 打印时 0 分配复用。
    pub fn parse_static(data: &'static [u8]) -> Result<Font> {
        let key = (data.as_ptr() as usize, data.len());
        let cache = STATIC_FONT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return Ok(cached.clone());
            }
        }
        let parsed = if data.len() >= 4 && &data[0..4] == b"ttcf" {
            let unpacked = extract_ttc_face(data, 0)?;
            Self::parse_bytes(FontBytes::Owned(unpacked))?
        } else {
            Self::parse_bytes(FontBytes::Static(data))?
        };
        if let Ok(mut guard) = cache.lock() {
            guard.insert(key, parsed.clone());
        }
        Ok(parsed)
    }

    /// 从内存里的 TTF/TTC 字节解析（若是 TTC 自动拆出第 0 号字面）
    pub fn parse(data: Vec<u8>) -> Result<Font> {
        Self::parse_collection(data, 0)
    }

    /// 从内存里的 TTF/TTC 字节解析指定字面
    pub fn parse_collection(data: Vec<u8>, face_index: u32) -> Result<Font> {
        if data.len() >= 4 && &data[0..4] == b"ttcf" {
            let unpacked = extract_ttc_face(&data, face_index)?;
            return Self::parse_bytes(FontBytes::Owned(unpacked));
        }
        Self::parse_bytes(FontBytes::Owned(data))
    }

    fn parse_bytes(data: FontBytes) -> Result<Font> {
        anyhow::ensure!(data.len() > 12, "字体文件太小");
        anyhow::ensure!(
            &data[0..4] == b"\x00\x01\x00\x00" || &data[0..4] == b"true",
            "不是 TrueType 字体"
        );
        let n_tables = be16(&data, 4) as usize;
        anyhow::ensure!(
            12usize
                .checked_add(n_tables * 16)
                .is_some_and(|e| e <= data.len()),
            "字体表目录被截断"
        );
        let mut tables: HashMap<[u8; 4], (usize, usize)> = HashMap::with_capacity(n_tables);
        for i in 0..n_tables {
            let off = 12 + i * 16;
            let tag = [data[off], data[off + 1], data[off + 2], data[off + 3]];
            let toff = be32(&data, off + 8) as usize;
            let tlen = be32(&data, off + 12) as usize;
            anyhow::ensure!(
                toff.checked_add(tlen).is_some_and(|e| e <= data.len()),
                "字体表范围越界"
            );
            tables.insert(tag, (toff, tlen));
        }
        let &(head, head_len) = tables.get(b"head").context("缺少 head 表")?;
        let &(hhea, hhea_len) = tables.get(b"hhea").context("缺少 hhea 表")?;
        let &(maxp, maxp_len) = tables.get(b"maxp").context("缺少 maxp 表")?;
        let &(hmtx, hmtx_len) = tables.get(b"hmtx").context("缺少 hmtx 表")?;
        let &(cmap_off, _cmap_len) = tables.get(b"cmap").context("缺少 cmap 表")?;

        anyhow::ensure!(head_len >= 44, "head 表长度不足");
        anyhow::ensure!(hhea_len >= 36, "hhea 表长度不足");
        anyhow::ensure!(maxp_len >= 6, "maxp 表长度不足");

        let units_per_em = be16(&data, head + 18);
        let ascender = bei16(&data, hhea + 4);
        let descender = bei16(&data, hhea + 6);
        let x_min = bei16(&data, head + 36);
        let y_min = bei16(&data, head + 38);
        let x_max = bei16(&data, head + 40);
        let y_max = bei16(&data, head + 42);
        let n_glyphs = be16(&data, maxp + 4) as usize;
        let n_hmetrics = be16(&data, hhea + 34) as usize;

        let hmtx_end = hmtx + hmtx_len;
        let mut widths = vec![0u16; n_glyphs];
        for gid in 0..n_glyphs {
            let idx = gid.min(n_hmetrics.saturating_sub(1));
            if let Some(end) = hmtx.checked_add(idx * 4).and_then(|o| o.checked_add(2))
                && end <= hmtx_end
            {
                let adv = be16(&data, hmtx + idx * 4);
                widths[gid] = ((adv as u32 * 1000) / units_per_em.max(1) as u32) as u16;
            }
        }

        let cmap = parse_cmap(&data, cmap_off);
        Ok(Font {
            symbol_fallback: None,
            inner: Arc::new(FontInner {
                data,
                aliases: PdfAliases::new(&cmap),
                cmap,
                widths,
                ascender,
                descender,
                bbox: [x_min, y_min, x_max, y_max],
            }),
            units_per_em,
        })
    }

    /// 用作 PDF 主字体时，为所有常规和粗体字库都没有的货币符号提供后备。
    /// 只关联当前副本，不改变缓存中的字体。
    pub fn with_symbol_fallback(mut self, fallback: Option<Font>) -> Self {
        self.symbol_fallback = fallback.map(|mut font| {
            font.symbol_fallback = None;
            Arc::new(font)
        });
        self
    }

    pub fn em_metrics(&self) -> (f32, f32) {
        let upm = self.units_per_em.max(1) as f32;
        (
            self.inner.ascender as f32 / upm,
            (-self.inner.descender as f32) / upm,
        )
    }

    pub fn gid(&self, ch: char) -> u16 {
        self.inner.cmap.get(&ch).copied().unwrap_or(0)
    }

    pub fn has_char(&self, ch: char) -> bool {
        self.gid(ch) != 0
    }

    pub fn width_of(&self, ch: char, size: f32) -> f32 {
        let g = self.gid(ch) as usize;
        let w = *self.inner.widths.get(g).unwrap_or(&500) as f32;
        w / 1000.0 * size
    }

    #[inline]
    fn gid_and_width(&self, ch: char, size: f32) -> (u16, f32) {
        let g = self.inner.cmap.get(&ch).copied().unwrap_or(0);
        let w = *self.inner.widths.get(g as usize).unwrap_or(&500) as f32;
        (self.inner.aliases.code(ch, g), w / 1000.0 * size)
    }

    pub fn text_width(&self, s: &str, size: f32) -> f32 {
        s.chars().map(|c| self.width_of(c, size)).sum()
    }

    pub fn advance(&self, ch: char) -> Option<f32> {
        let g = *self.inner.cmap.get(&ch)? as usize;
        if g == 0 {
            return None;
        }
        let w = *self.inner.widths.get(g)? as f32;
        if w <= 0.0 {
            return None;
        }
        Some(w / 1000.0)
    }

    pub fn metric(&self) -> std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync> {
        let inner = self.inner.clone();
        std::sync::Arc::new(move |ch: char, size: f32| {
            let g = *inner.cmap.get(&ch).unwrap_or(&0) as usize;
            let w = *inner.widths.get(g).unwrap_or(&500) as f32;
            w / 1000.0 * size
        })
    }
}

fn parse_cmap(data: &[u8], cmap_off: usize) -> HashMap<char, u16> {
    let mut map = HashMap::new();
    if cmap_off + 4 > data.len() {
        return map;
    }
    let n = be16(data, cmap_off + 2) as usize;
    let mut best: Option<usize> = None;
    let mut best_score = 0;
    for i in 0..n {
        let rec = cmap_off + 4 + i * 8;
        if rec + 8 > data.len() {
            break;
        }
        let platform = be16(data, rec);
        let encoding = be16(data, rec + 2);
        let Some(sub) = cmap_off.checked_add(be32(data, rec + 4) as usize) else {
            continue;
        };
        if sub.checked_add(2).is_none_or(|e| e > data.len()) {
            continue;
        }
        let format = be16(data, sub);
        let score = match (platform, encoding, format) {
            (3, 10, 12) => 5,
            (3, 1, 4) => 4,
            (0, _, 12) => 3,
            (0, _, 4) => 2,
            (_, _, 12) => 2,
            (_, _, 4) => 1,
            _ => 0,
        };
        if score > best_score {
            best_score = score;
            best = Some(sub);
        }
    }
    let Some(sub) = best else { return map };
    match be16(data, sub) {
        4 => {
            if sub + 14 > data.len() {
                return map;
            }
            let seg_x2 = be16(data, sub + 6) as usize;
            let seg = seg_x2 / 2;
            let end_base = sub + 14;
            let start_base = end_base + seg_x2 + 2;
            let delta_base = start_base + seg_x2;
            let range_base = delta_base + seg_x2;
            if range_base + seg_x2 > data.len() {
                return map;
            }
            for i in 0..seg {
                let end = be16(data, end_base + i * 2) as u32;
                let start = be16(data, start_base + i * 2) as u32;
                if start == 0xffff {
                    continue;
                }
                let delta = bei16(data, delta_base + i * 2);
                let ro = be16(data, range_base + i * 2) as usize;
                for c in start..=end.min(start + 0xffff) {
                    let gid = if ro == 0 {
                        (c as i32 + delta as i32) as u16
                    } else {
                        let addr = range_base + i * 2 + ro + (c - start) as usize * 2;
                        if addr + 2 > data.len() {
                            continue;
                        }
                        let g = be16(data, addr);
                        if g == 0 {
                            0
                        } else {
                            (g as i32 + delta as i32) as u16
                        }
                    };
                    if gid != 0
                        && let Some(ch) = char::from_u32(c)
                    {
                        map.insert(ch, gid);
                    }
                }
            }
        }
        12 => {
            if sub + 16 > data.len() {
                return map;
            }
            let n_groups = be32(data, sub + 12) as usize;
            for i in 0..n_groups {
                let g = sub + 16 + i * 12;
                if g + 12 > data.len() {
                    break;
                }
                let start = be32(data, g);
                let end = be32(data, g + 4);
                let start_gid = be32(data, g + 8);
                for c in start..=end.min(start.saturating_add(0xffff)) {
                    let gid = start_gid.saturating_add(c - start);
                    if gid <= u16::MAX as u32
                        && let Some(ch) = char::from_u32(c)
                    {
                        map.insert(ch, gid as u16);
                    }
                }
            }
        }
        _ => {}
    }
    map
}

/// 一页的内容流（单位 pt，原点在左下）
pub struct Page {
    pub width: f32,
    pub height: f32,
    pub ops: String,
    /// Pre-compressed `/Contents` stream populated by `Page::finish` / `Doc::finish_page`
    /// so `ops` can be freed immediately after each page on multi-thousand-page PDF exports.
    compressed_ops: Option<Vec<u8>>,
    // Page::finish can release the operators well before the resource dictionary is written.
    used_images: std::collections::BTreeSet<String>,
    used: HashSet<u16>,
    used_bold: HashSet<u16>,
    used_fb: HashSet<u16>,
    used_fb_bold: HashSet<u16>,
    used_symbols: HashSet<u16>,
    /// 本页使用的透明度状态（百分比 1..=99 -> 资源名 `/GSaXX`）
    alphas: BTreeMap<u8, f32>,
}

#[inline]
fn hex_nibble(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u16),
        b'A'..=b'F' => Some((b - b'A' + 10) as u16),
        b'a'..=b'f' => Some((b - b'a' + 10) as u16),
        _ => None,
    }
}

fn note_glyphs(hex: &str, set: &mut HashSet<u16>) {
    let b = hex.as_bytes();
    let mut i = 0;
    while i + 4 <= b.len() {
        if let (Some(n0), Some(n1), Some(n2), Some(n3)) = (
            hex_nibble(b[i]),
            hex_nibble(b[i + 1]),
            hex_nibble(b[i + 2]),
            hex_nibble(b[i + 3]),
        ) {
            set.insert((n0 << 12) | (n1 << 8) | (n2 << 4) | n3);
        }
        i += 4;
    }
}

fn compress_stream_level(data: &[u8], level: u32) -> (Vec<u8>, bool) {
    use std::io::Write;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(level));
    if enc.write_all(data).is_ok()
        && let Ok(v) = enc.finish()
    {
        return (v, true);
    }
    (data.to_vec(), false)
}

fn compress_stream(data: &[u8]) -> (Vec<u8>, bool) {
    compress_stream_level(data, 2)
}

struct CountingWriter<W: std::io::Write> {
    inner: W,
    pos: usize,
}

impl<W: std::io::Write> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, pos: 0 }
    }

    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.inner.write_all(buf)?;
        self.pos += buf.len();
        Ok(())
    }

    #[inline]
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
        struct Adapter<'a, W: std::io::Write>(&'a mut CountingWriter<W>);
        impl<W: std::io::Write> std::io::Write for Adapter<'_, W> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let n = self.0.inner.write(buf)?;
                self.0.pos += n;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0.inner.flush()
            }
        }
        std::io::Write::write_fmt(&mut Adapter(self), args)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn tounicode_cmap(font: &Font, used: &HashSet<u16>) -> String {
    let mut gid_to_char: Vec<(u16, char)> = if used.is_empty() {
        Vec::new()
    } else {
        font.inner
            .cmap
            .iter()
            .filter_map(|(&ch, &gid)| {
                let cid = font.inner.aliases.code(ch, gid);
                (!ch.is_control() && used.contains(&cid)).then_some((cid, ch))
            })
            .collect()
    };
    if gid_to_char.is_empty() {
        gid_to_char.push((0, ' '));
    }
    gid_to_char.sort_unstable();
    gid_to_char.dedup_by_key(|(gid, _)| *gid);
    let mut cmap = String::with_capacity(256 + gid_to_char.len() * 20);
    cmap.push_str(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    for chunk in gid_to_char.chunks(100) {
        let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
        for &(gid, ch) in chunk {
            let mut buf = [0u16; 2];
            let encoded = ch.encode_utf16(&mut buf);
            let _ = write!(cmap, "<{gid:04X}> <");
            for u in encoded {
                let _ = write!(cmap, "{u:04X}");
            }
            cmap.push_str(">\n");
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    cmap
}

fn build_widths_array(widths: &[u16], used: &HashSet<u16>, aliases: &PdfAliases) -> String {
    if used.is_empty() {
        let w0 = widths.first().copied().unwrap_or(1000);
        return format!("[ 0 [{w0}] ]");
    }
    let mut gids: Vec<u16> = used.iter().copied().collect();
    gids.sort_unstable();
    let mut out = String::with_capacity(32 + gids.len() * 10);
    out.push_str("[ ");
    let mut i = 0usize;
    while i < gids.len() {
        let start = gids[i];
        let mut end = i;
        while end + 1 < gids.len() && gids[end + 1] == gids[end].saturating_add(1) {
            end += 1;
        }
        let _ = write!(out, "{start} [");
        for &g in &gids[i..=end] {
            let w = widths.get(aliases.glyph(g) as usize).copied().unwrap_or(1000);
            let _ = write!(out, "{w} ");
        }
        out.push_str("] ");
        i = end + 1;
    }
    out.push(']');
    out
}

/// 将 UTF-8 文本编码为带 UTF-16BE BOM 的 PDF 十六进制字符串（书签与元信息支持完整中文）
fn pdf_utf16be_hex(s: &str) -> String {
    let mut out = String::with_capacity(6 + s.len() * 4);
    out.push_str("<FEFF");
    for u in s.encode_utf16() {
        let _ = write!(out, "{u:04X}");
    }
    out.push('>');
    out
}

/// 内容流里出现 NaN 或 inf，阅读器会丢掉其后的整页内容。
fn finite(coordinates: &[f32]) -> bool {
    coordinates.iter().all(|v| v.is_finite())
}

impl Page {
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            width,
            height,
            ops: String::with_capacity(4096),
            compressed_ops: None,
            used_images: Default::default(),
            used: HashSet::new(),
            used_bold: HashSet::new(),
            used_fb: HashSet::new(),
            used_fb_bold: HashSet::new(),
            used_symbols: HashSet::new(),
            alphas: BTreeMap::new(),
        }
    }

    /// Immediately compress `self.ops` (zlib level 2) when >= 2048 bytes and drop the
    /// uncompressed `String` allocation, keeping memory bounded on multi-thousand-page exports.
    pub fn finish(&mut self) {
        if self.compressed_ops.is_some() || self.ops.len() < 2048 {
            return;
        }
        let (packed, ok) = compress_stream_level(self.ops.as_bytes(), 2);
        if ok && packed.len() < self.ops.len() {
            self.used_images = self.image_operators().map(str::to_owned).collect();
            self.compressed_ops = Some(packed);
            self.ops = String::new();
        }
    }

    // The public ops buffer also accepts raw drawing operators. Collect names
    // before releasing that buffer, even if the images will be registered later.
    fn image_operators(&self) -> impl Iterator<Item = &str> {
        self.ops.split('/').skip(1).filter_map(|suffix| {
            let mut fields = suffix.split_ascii_whitespace();
            let name = fields.next()?;
            (fields.next() == Some("Do")).then_some(name)
        })
    }

    pub fn is_compressed(&self) -> bool {
        self.compressed_ops.is_some()
    }

    fn note_face(&mut self, face: &str, hex: &str) {
        let set = match face {
            "F2" => &mut self.used_bold,
            "F3" => &mut self.used_fb,
            "F4" => &mut self.used_fb_bold,
            "F5" => &mut self.used_symbols,
            _ => &mut self.used,
        };
        note_glyphs(hex, set);
    }

    fn alpha_state(&mut self, alpha: f32) -> Option<u8> {
        let a = alpha.clamp(0.01, 1.0);
        if a >= 0.995 {
            return None;
        }
        let key = (a * 100.0).round().clamp(1.0, 99.0) as u8;
        self.alphas.entry(key).or_insert(key as f32 / 100.0);
        Some(key)
    }

    pub fn push_clip(&mut self, x: f32, y: f32, w: f32, h: f32) {
        // 裁剪区必须成对出现，坐标无效时裁成空区域。
        let [x, y, w, h] = if finite(&[x, y, w, h]) { [x, y, w, h] } else { [0.0; 4] };
        let _ = writeln!(self.ops, "q {x:.2} {y:.2} {w:.2} {h:.2} re W n");
    }

    pub fn pop_clip(&mut self) {
        self.ops.push_str("Q\n");
    }

    pub fn rect_fill(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: [u8; 3]) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        let _ = writeln!(
            self.ops,
            "{:.3} {:.3} {:.3} rg {x:.2} {y:.2} {w:.2} {h:.2} re f",
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0,
        );
    }

    pub fn rect_fill_alpha(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: [u8; 3], alpha: f32) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        if let Some(k) = self.alpha_state(alpha) {
            let _ = writeln!(
                self.ops,
                "q /GSa{k} gs {:.3} {:.3} {:.3} rg {x:.2} {y:.2} {w:.2} {h:.2} re f Q",
                rgb[0] as f32 / 255.0,
                rgb[1] as f32 / 255.0,
                rgb[2] as f32 / 255.0,
            );
        } else {
            self.rect_fill(x, y, w, h, rgb);
        }
    }

    pub fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, w: f32, rgb: [u8; 3]) {
        if !finite(&[x1, y1, x2, y2, w]) {
            return;
        }
        let _ = writeln!(
            self.ops,
            "{:.3} {:.3} {:.3} RG {w:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l S",
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0
        );
    }

    /// 带虚实线型的矢量直线（`dash` 为空表示实线；支持全部 13 种 Excel 边框样式）
    pub fn line_styled(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        w: f32,
        rgb: [u8; 3],
        dash: &[f32],
    ) {
        if dash.is_empty() || !finite(&[x1, y1, x2, y2, w]) {
            self.line(x1, y1, x2, y2, w, rgb);
            return;
        }
        let _ = write!(self.ops, "q [");
        for (i, d) in dash.iter().enumerate() {
            if i > 0 {
                self.ops.push(' ');
            }
            let _ = write!(self.ops, "{d:.2}");
        }
        let _ = writeln!(
            self.ops,
            "] 0 d {:.3} {:.3} {:.3} RG {w:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l S Q",
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0
        );
    }

    pub fn text(&mut self, x: f32, baseline: f32, size: f32, hex: &str, rgb: [u8; 3]) {
        note_glyphs(hex, &mut self.used);
        let _ = writeln!(
            self.ops,
            "BT {:.3} {:.3} {:.3} rg /F1 {size:.2} Tf 1 0 0 1 {x:.2} {baseline:.2} Tm <{hex}> Tj ET",
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0
        );
    }

    pub fn text_styled_face(
        &mut self,
        face: &str,
        x: f32,
        baseline: f32,
        size: f32,
        hex: &str,
        rgb: [u8; 3],
        italic: bool,
        rotation: f32,
    ) {
        self.text_styled_face_alpha(face, x, baseline, size, hex, rgb, italic, rotation, 1.0);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_styled_face_alpha(
        &mut self,
        face: &str,
        x: f32,
        baseline: f32,
        size: f32,
        hex: &str,
        rgb: [u8; 3],
        italic: bool,
        rotation: f32,
        alpha: f32,
    ) {
        self.note_face(face, hex);
        let rad = rotation.to_radians();
        let (sin, cos) = (rad.sin(), rad.cos());
        let skew = if italic { 0.21 } else { 0.0 };
        let a = cos;
        let b = sin;
        let c = -sin + skew * cos;
        let d = cos;
        let gs = self.alpha_state(alpha);
        if let Some(k) = gs {
            let _ = write!(self.ops, "q /GSa{k} gs ");
        }
        let _ = write!(
            self.ops,
            "BT {:.3} {:.3} {:.3} rg /{face} {size:.2} Tf {a:.4} {b:.4} {c:.4} {d:.4} {x:.2} {baseline:.2} Tm <{hex}> Tj ET",
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0
        );
        if gs.is_some() {
            self.ops.push_str(" Q\n");
        } else {
            self.ops.push('\n');
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_styled(
        &mut self,
        x: f32,
        baseline: f32,
        size: f32,
        hex: &str,
        rgb: [u8; 3],
        bold: bool,
        italic: bool,
        rotation: f32,
    ) {
        self.text_styled_on("F1", x, baseline, size, hex, rgb, bold, italic, rotation, 1.0);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_styled_on(
        &mut self,
        face: &str,
        x: f32,
        baseline: f32,
        size: f32,
        hex: &str,
        rgb: [u8; 3],
        synthetic_bold: bool,
        italic: bool,
        rotation: f32,
        alpha: f32,
    ) {
        self.note_face(face, hex);
        let rad = rotation.to_radians();
        let (sin, cos) = (rad.sin(), rad.cos());
        let skew = if italic { 0.21 } else { 0.0 };
        let a = cos;
        let b = sin;
        let c = -sin + skew * cos;
        let d = cos;
        let (r0, g0, b0) = (
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0,
        );
        let gs = self.alpha_state(alpha);
        let isolated = gs.is_some() || synthetic_bold;
        if let Some(k) = gs {
            let _ = write!(self.ops, "q /GSa{k} gs ");
        } else if synthetic_bold {
            self.ops.push_str("q ");
        }
        let _ = write!(self.ops, "BT {r0:.3} {g0:.3} {b0:.3} rg ");
        if synthetic_bold {
            let _ = write!(
                self.ops,
                "{r0:.3} {g0:.3} {b0:.3} RG {:.3} w 2 Tr ",
                size * 0.035
            );
        }
        let _ = write!(
            self.ops,
            "/{face} {size:.2} Tf {a:.4} {b:.4} {c:.4} {d:.4} {x:.2} {baseline:.2} Tm <{hex}> Tj ET"
        );
        if isolated {
            self.ops.push_str(" Q\n");
        } else {
            self.ops.push('\n');
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_text_gids(
        &mut self,
        slot: u8,
        x: f32,
        baseline: f32,
        size: f32,
        gids: &[u16],
        horizontal_scale: f32,
        rgb: [u8; 3],
        synthetic_bold: bool,
        italic: bool,
        rotation: f32,
        alpha: f32,
    ) {
        if !finite(&[x, baseline, size, horizontal_scale, rotation]) {
            return;
        }
        let (face, set) = match slot {
            1 => ("F2", &mut self.used_bold),
            2 => ("F3", &mut self.used_fb),
            3 => ("F4", &mut self.used_fb_bold),
            4 => ("F5", &mut self.used_symbols),
            _ => ("F1", &mut self.used),
        };
        for &g in gids {
            set.insert(g);
        }
        let rad = rotation.to_radians();
        let (sin, cos) = (rad.sin(), rad.cos());
        let skew = if italic { 0.21 } else { 0.0 };
        let a = cos * horizontal_scale;
        let b = sin * horizontal_scale;
        let c = -sin + skew * cos;
        let d = cos;
        let (r0, g0, b0) = (
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0,
        );
        let gs = self.alpha_state(alpha);
        let isolated = gs.is_some() || synthetic_bold;
        if let Some(k) = gs {
            let _ = write!(self.ops, "q /GSa{k} gs ");
        } else if synthetic_bold {
            self.ops.push_str("q ");
        }
        let _ = write!(self.ops, "BT {r0:.3} {g0:.3} {b0:.3} rg ");
        if synthetic_bold {
            let _ = write!(
                self.ops,
                "{r0:.3} {g0:.3} {b0:.3} RG {:.3} w 2 Tr ",
                size * 0.035
            );
        }
        let _ = write!(
            self.ops,
            "/{face} {size:.2} Tf {a:.4} {b:.4} {c:.4} {d:.4} {x:.2} {baseline:.2} Tm <"
        );
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        self.ops.reserve(gids.len() * 4 + 12);
        for &gid in gids {
            let buf = [
                HEX[((gid >> 12) & 0xF) as usize],
                HEX[((gid >> 8) & 0xF) as usize],
                HEX[((gid >> 4) & 0xF) as usize],
                HEX[(gid & 0xF) as usize],
            ];
            // SAFETY: `HEX` contains only valid ASCII hex digits.
            self.ops.push_str(unsafe { std::str::from_utf8_unchecked(&buf) });
        }
        self.ops.push_str("> Tj ET");
        if isolated {
            self.ops.push_str(" Q\n");
        } else {
            self.ops.push('\n');
        }
    }

    pub fn image(&mut self, name: &str, x: f32, y: f32, w: f32, h: f32) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        let _ = writeln!(self.ops, "q {w:.2} 0 0 {h:.2} {x:.2} {y:.2} cm /{name} Do Q");
    }

    /// 绘制带可选裁剪（对未在像素层裁切的流如 JPEG）、水平/垂直翻转与顺时针旋转角度（度）的图片。
    pub fn image_transformed(
        &mut self,
        name: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        crop: Option<[f32; 4]>,
        rot_deg: f32,
        flip_h: bool,
        flip_v: bool,
    ) {
        self.image_oriented(name, x, y, w, h, crop, rot_deg, flip_h, flip_v, 1);
    }

    /// [`Self::image_transformed`] for a photo whose EXIF orientation says how to turn the stored
    /// pixels upright. PDF readers ignore that tag. The crop and flips refer to the upright photo.
    #[allow(clippy::too_many_arguments)]
    pub fn image_oriented(
        &mut self,
        name: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        crop: Option<[f32; 4]>,
        rot_deg: f32,
        flip_h: bool,
        flip_v: bool,
        orientation: u8,
    ) {
        if !finite(&[x, y, w, h, rot_deg]) {
            return;
        }
        // Maps the unit square of the stored pixels onto that of the upright photo.
        let upright = match orientation {
            2 => "-1 0 0 1 1 0 cm ",
            3 => "-1 0 0 -1 1 1 cm ",
            4 => "1 0 0 -1 0 1 cm ",
            5 => "0 -1 -1 0 1 1 cm ",
            6 => "0 -1 1 0 0 1 cm ",
            7 => "0 1 1 0 0 0 cm ",
            8 => "0 1 -1 0 1 0 cm ",
            _ => "",
        };
        let rot = rot_deg.rem_euclid(360.0);
        let has_rot = rot > 0.01 && (360.0 - rot) > 0.01;
        if crop.is_none() && !has_rot && !flip_h && !flip_v && upright.is_empty() {
            self.image(name, x, y, w, h);
            return;
        }
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        // 屏幕/OOXML 顺时针角度对应 PDF（y 向上）负角度
        let theta = -rot.to_radians();
        let (raw_s, raw_c) = theta.sin_cos();
        let clean = |v: f32| if v.abs() < 1e-5 { 0.0 } else { v };
        let s = clean(raw_s);
        let c = clean(raw_c);
        if let Some(cr) = crop {
            let u0 = cr[0].clamp(0.0, 0.9);
            let v0 = cr[1].clamp(0.0, 0.9);
            let u1 = (1.0 - cr[2]).clamp((u0 + 0.02).min(1.0), 1.0);
            let v1 = (1.0 - cr[3]).clamp((v0 + 0.02).min(1.0), 1.0);
            let full_w = w / (u1 - u0);
            let full_h = h / (v1 - v0);
            let (sx_w, ox) = if flip_h {
                (-full_w, u1 * full_w)
            } else {
                (full_w, -u0 * full_w)
            };
            let (sy_h, oy) = if flip_v {
                (-full_h, (1.0 - v0) * full_h)
            } else {
                (full_h, -(1.0 - v1) * full_h)
            };
            let tx = cx - 0.5 * w * c + 0.5 * h * s;
            let ty = cy - 0.5 * w * s - 0.5 * h * c;
            let _ = writeln!(
                self.ops,
                "q {c:.5} {s:.5} {:.5} {c:.5} {tx:.2} {ty:.2} cm 0 0 {w:.2} {h:.2} re W n {sx_w:.2} 0 0 {sy_h:.2} {ox:.2} {oy:.2} cm {upright}/{name} Do Q",
                clean(-s),
            );
        } else {
            let sx = if flip_h { -1.0 } else { 1.0 };
            let sy = if flip_v { -1.0 } else { 1.0 };
            let a = clean(sx * w * c);
            let b = clean(sx * w * s);
            let cm_c = clean(-sy * h * s);
            let d = clean(sy * h * c);
            let e = cx - 0.5 * a - 0.5 * cm_c;
            let f = cy - 0.5 * b - 0.5 * d;
            let _ = writeln!(
                self.ops,
                "q {a:.4} {b:.4} {cm_c:.4} {d:.4} {e:.2} {f:.2} cm {upright}/{name} Do Q"
            );
        }
    }

    /// 任意折线/多边形：填充时用 `rg + h f`，描边时用 `RG + S`（修复旧版描边写死黑色 bug）
    pub fn poly(&mut self, pts: &[(f32, f32)], rgb: [u8; 3], fill: bool) {
        self.poly_styled(pts, 1.2, rgb, &[], fill, 1.0);
    }

    pub fn poly_styled(
        &mut self,
        pts: &[(f32, f32)],
        lw: f32,
        rgb: [u8; 3],
        dash: &[f32],
        fill: bool,
        alpha: f32,
    ) {
        if pts.len() < 2 || !finite(&[lw]) || !pts.iter().all(|p| finite(&[p.0, p.1])) {
            return;
        }
        let gs = self.alpha_state(alpha);
        let wrap = gs.is_some() || !dash.is_empty();
        if wrap {
            self.ops.push_str("q ");
            if let Some(k) = gs {
                let _ = write!(self.ops, "/GSa{k} gs ");
            }
            if !dash.is_empty() && !fill {
                self.ops.push('[');
                for (i, d) in dash.iter().enumerate() {
                    if i > 0 {
                        self.ops.push(' ');
                    }
                    let _ = write!(self.ops, "{d:.2}");
                }
                self.ops.push_str("] 0 d ");
            }
        }
        let (r, g, b) = (
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0,
        );
        if fill {
            let _ = write!(self.ops, "{r:.3} {g:.3} {b:.3} rg {:.2} {:.2} m ", pts[0].0, pts[0].1);
        } else {
            let _ = write!(
                self.ops,
                "{r:.3} {g:.3} {b:.3} RG {lw:.2} w 1 J 1 j {:.2} {:.2} m ",
                pts[0].0, pts[0].1
            );
        }
        for p in &pts[1..] {
            let _ = write!(self.ops, "{:.2} {:.2} l ", p.0, p.1);
        }
        self.ops.push_str(if fill { "h f" } else { "S" });
        if wrap {
            self.ops.push_str(" Q\n");
        } else {
            self.ops.push('\n');
        }
    }

    pub fn glyph_hex(font: &Font, s: &str) -> String {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut out = Vec::with_capacity(s.len() * 4);
        for ch in s.chars() {
            let g = font.inner.aliases.code(ch, font.gid(ch));
            out.push(HEX[((g >> 12) & 0xF) as usize]);
            out.push(HEX[((g >> 8) & 0xF) as usize]);
            out.push(HEX[((g >> 4) & 0xF) as usize]);
            out.push(HEX[(g & 0xF) as usize]);
        }
        // SAFETY: `HEX` only contains ASCII hex digits.
        unsafe { String::from_utf8_unchecked(out) }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DocMeta {
    pub title: String,
    pub author: String,
    pub subject: String,
    pub creator: String,
}

#[derive(Clone, Debug)]
pub struct Bookmark {
    pub title: String,
    pub page_index: usize,
}

/// 一份 PDF 文档（支持常规/粗体 + 系统 CJK 回退字体链 + 书签目录 + 元信息 + 透明度）
pub struct Doc {
    pub pages: Vec<Page>,
    font: Font,
    bold: Option<Font>,
    fallback: Option<Font>,
    fallback_bold: Option<Font>,
    symbols: Option<Font>,
    pub images: Vec<PdfImage>,
    image_baked_crop: HashMap<String, bool>,
    /// EXIF orientation of the photos that are stored turned.
    image_orientations: HashMap<String, u8>,
    image_masks: HashMap<String, Vec<u8>>,
    pub meta: DocMeta,
    pub bookmarks: Vec<Bookmark>,
    /// Reusable scratch buffer for `draw_text_auto` glyph runs (avoids per-cell Vec allocations).
    run_gids: Vec<u16>,
    /// Document-wide glyph/alpha accumulators populated as pages are finalized via `finish_page`,
    /// allowing per-page HashSet/BTreeMap allocations to be released immediately.
    finished_used: HashSet<u16>,
    finished_used_bold: HashSet<u16>,
    finished_used_fb: HashSet<u16>,
    finished_used_fb_bold: HashSet<u16>,
    finished_used_symbols: HashSet<u16>,
    finished_alphas: BTreeMap<u8, f32>,
}

#[derive(Clone, Debug)]
pub struct PdfImage {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub colors: u8,
    pub dct: bool,
    pub data: Vec<u8>,
}

impl Doc {
    pub fn new(mut font: Font) -> Self {
        let symbols = font.symbol_fallback.take().map(Arc::unwrap_or_clone);
        Self {
            pages: Vec::new(),
            font,
            bold: None,
            fallback: None,
            fallback_bold: None,
            symbols,
            images: Vec::new(),
            image_baked_crop: HashMap::new(),
            image_orientations: HashMap::new(),
            image_masks: HashMap::new(),
            meta: DocMeta {
                creator: "CELLAN Spreadsheet Engine".into(),
                ..Default::default()
            },
            bookmarks: Vec::new(),
            run_gids: Vec::with_capacity(64),
            finished_used: HashSet::new(),
            finished_used_bold: HashSet::new(),
            finished_used_fb: HashSet::new(),
            finished_used_fb_bold: HashSet::new(),
            finished_used_symbols: HashSet::new(),
            finished_alphas: BTreeMap::new(),
        }
    }

    pub fn set_bold_font(&mut self, font: Font) {
        self.bold = Some(font);
    }

    pub fn set_fallback_font(&mut self, font: Font) {
        self.fallback = Some(font);
    }

    pub fn set_fallback_bold_font(&mut self, font: Font) {
        self.fallback_bold = Some(font);
    }

    /// 所有字库都画不出的货币符号对应的 ISO 代码，以它代替，纸面上的金额才不会只剩数字。
    /// 返回的函数不借用文档，排版可据此按代码的宽度计算。
    pub(crate) fn missing_currency_code(
        &self,
    ) -> impl Fn(char) -> Option<&'static str> + Send + Sync + 'static {
        let faces = [Some(self.font.clone()), self.fallback.clone(), self.symbols.clone()];
        move |ch| {
            crate::currency::unique_unicode_currency_char(ch)
                .filter(|_| !faces.iter().flatten().any(|f| f.has_char(ch)))
        }
    }

    pub fn set_metadata(
        &mut self,
        title: impl Into<String>,
        author: impl Into<String>,
        subject: impl Into<String>,
    ) {
        self.meta.title = title.into();
        self.meta.author = author.into();
        self.meta.subject = subject.into();
    }

    pub fn add_bookmark(&mut self, title: impl Into<String>, page_index: usize) {
        self.bookmarks.push(Bookmark {
            title: title.into(),
            page_index,
        });
    }

    pub fn bold_font(&self) -> Option<&Font> {
        self.bold.as_ref()
    }

    pub fn font_for(&self, bold: bool) -> &Font {
        match (bold, self.bold.as_ref()) {
            (true, Some(f)) => f,
            _ => &self.font,
        }
    }

    /// 智能多字体回退分段绘制：对主字体缺失的生僻字/繁日韩/符号自动路由至系统 CJK 回退字库，
    /// 旋转与斜体文本按精确旋转向量步进，杜绝豆腐块。
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_auto(
        &mut self,
        x: f32,
        baseline: f32,
        size: f32,
        text: &str,
        rgb: [u8; 3],
        bold: bool,
        italic: bool,
        rotation: f32,
        alpha: f32,
    ) {
        self.draw_text_with_width(x, baseline, size, text, rgb, bold, italic, rotation, alpha, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_text_with_width(
        &mut self,
        x: f32,
        baseline: f32,
        size: f32,
        text: &str,
        rgb: [u8; 3],
        bold: bool,
        italic: bool,
        rotation: f32,
        alpha: f32,
        layout_width: Option<f32>,
    ) {
        if text.is_empty() {
            return;
        }
        let mut spelled = String::new();
        let text = if text.is_ascii() {
            text
        } else {
            let missing = self.missing_currency_code();
            for ch in text.chars() {
                match missing(ch) {
                    Some(code) => spelled.push_str(code),
                    None => spelled.push(ch),
                }
            }
            &spelled
        };
        let rad = rotation.to_radians();
        let (dx_u, dy_u) = (rad.cos(), rad.sin());
        let font = &self.font;
        let bold_f = self.bold.as_ref();
        let fb_f = self.fallback.as_ref();
        let fb_bold_f = self.fallback_bold.as_ref();
        let symbols_f = self.symbols.as_ref();
        let page = self.pages.last_mut().expect("先 add_page");
        let run_gids = &mut self.run_gids;
        run_gids.clear();
        let mut cur_slot = 0u8;
        let mut cur_synth = false;
        let mut pen = 0.0f32;
        let mut run_adv = 0.0f32;

        let pick_bold_fb = |ch: char| -> Option<(u8, bool, u16, f32)> {
            if let Some(fbf) = fb_bold_f {
                let (fg, fw) = fbf.gid_and_width(ch, size);
                if fg != 0 {
                    return Some((3u8, false, fg, fw));
                }
            }
            if let Some(fb) = fb_f {
                let (fg, fw) = fb.gid_and_width(ch, size);
                if fg != 0 {
                    return Some((2u8, true, fg, fw));
                }
            }
            for (slot, face) in [(4u8, symbols_f), (0u8, Some(font))] {
                if let Some((g, w)) = face.map(|f| f.gid_and_width(ch, size)).filter(|h| h.0 != 0) {
                    return Some((slot, true, g, w));
                }
            }
            None
        };

        let glyph = |ch| {
            if bold {
                if let Some(bf) = bold_f {
                    let (g, w) = bf.gid_and_width(ch, size);
                    if g != 0 {
                        (1u8, false, g, w)
                    } else if let Some(hit) = pick_bold_fb(ch) {
                        hit
                    } else {
                        (1u8, false, g, w)
                    }
                } else {
                    let (g, w) = font.gid_and_width(ch, size);
                    if g != 0 {
                        (0u8, true, g, w)
                    } else if let Some(hit) = pick_bold_fb(ch) {
                        hit
                    } else {
                        (0u8, true, g, w)
                    }
                }
            } else {
                let (g, w) = font.gid_and_width(ch, size);
                if g != 0 {
                    (0u8, false, g, w)
                } else {
                    [(2u8, fb_f), (4u8, symbols_f)]
                        .into_iter()
                        .filter_map(|(slot, face)| {
                            let (g, w) = face?.gid_and_width(ch, size);
                            (g != 0).then_some((slot, false, g, w))
                        })
                        .next()
                        .unwrap_or((0u8, false, g, w))
                }
            }
        };

        // Measure the actual regular/bold/fallback faces selected for this run.
        // Keep all glyphs and their baseline, compressing only the horizontal
        // advance when the output font would overrun the allocated cell text.
        let horizontal_scale = layout_width.map_or(1.0, |budget| {
            let actual: f32 = text.chars().map(|ch| glyph(ch).3).sum();
            if actual > budget && budget > 0.0 { budget / actual } else { 1.0 }
        });
        for ch in text.chars() {
            let (slot, synth_bold, gid, adv) = glyph(ch);
            if run_gids.is_empty() {
                cur_slot = slot;
                cur_synth = synth_bold;
                run_gids.push(gid);
                run_adv = adv;
            } else if cur_slot == slot && cur_synth == synth_bold {
                run_gids.push(gid);
                run_adv += adv;
            } else {
                page.write_text_gids(
                    cur_slot,
                    x + pen * dx_u,
                    baseline + pen * dy_u,
                    size,
                    &run_gids,
                    horizontal_scale,
                    rgb,
                    cur_synth,
                    italic,
                    rotation,
                    alpha,
                );
                pen += run_adv * horizontal_scale;
                run_gids.clear();
                cur_slot = slot;
                cur_synth = synth_bold;
                run_gids.push(gid);
                run_adv = adv;
            }
        }
        if !run_gids.is_empty() {
            page.write_text_gids(
                cur_slot,
                x + pen * dx_u,
                baseline + pen * dy_u,
                size,
                &run_gids,
                horizontal_scale,
                rgb,
                cur_synth,
                italic,
                rotation,
                alpha,
            );
        }
    }

    pub fn has_image(&self, name: &str) -> bool {
        self.image_baked_crop.contains_key(name) || self.images.iter().any(|x| x.name == name)
    }

    pub fn image_baked_crop(&self, name: &str) -> Option<bool> {
        self.image_baked_crop.get(name).copied()
    }

    pub(crate) fn image_orientation(&self, name: &str) -> u8 {
        self.image_orientations.get(name).copied().unwrap_or(1)
    }

    pub(crate) fn set_image_orientation(&mut self, name: &str, orientation: u8) {
        if orientation != 1 {
            self.image_orientations.insert(name.to_owned(), orientation);
        }
    }

    pub(crate) fn set_image_mask(&mut self, name: &str, data: Vec<u8>) {
        self.image_masks.insert(name.to_owned(), data);
    }

    pub fn add_image_with_baked_crop(&mut self, img: PdfImage, baked_crop: bool) -> String {
        if self.has_image(&img.name) {
            self.image_baked_crop
                .entry(img.name.clone())
                .or_insert(baked_crop);
            return img.name;
        }
        let name = img.name.clone();
        self.image_baked_crop.insert(name.clone(), baked_crop);
        self.images.push(img);
        name
    }

    pub fn add_image(&mut self, img: PdfImage) -> String {
        if self.has_image(&img.name) {
            return img.name;
        }
        let name = img.name.clone();
        self.image_baked_crop.insert(name.clone(), false);
        self.images.push(img);
        name
    }

    pub fn font(&self) -> &Font {
        &self.font
    }

    pub fn add_page(&mut self, w: f32, h: f32) {
        self.pages.push(Page::new(w, h));
    }

    pub fn page_mut(&mut self) -> &mut Page {
        self.pages.last_mut().expect("先 add_page")
    }

    /// Compress the current page's `/Contents` stream immediately, drop its uncompressed
    /// `ops` buffer, and fold its per-page glyph/alpha sets into the document accumulators.
    pub fn finish_page(&mut self) {
        if let Some(p) = self.pages.last_mut() {
            p.finish();
            self.finished_used.extend(p.used.drain());
            p.used.shrink_to_fit();
            self.finished_used_bold.extend(p.used_bold.drain());
            p.used_bold.shrink_to_fit();
            self.finished_used_fb.extend(p.used_fb.drain());
            p.used_fb.shrink_to_fit();
            self.finished_used_fb_bold.extend(p.used_fb_bold.drain());
            p.used_fb_bold.shrink_to_fit();
            self.finished_used_symbols.extend(p.used_symbols.drain());
            p.used_symbols.shrink_to_fit();
            if !p.alphas.is_empty() {
                for (k, v) in std::mem::take(&mut p.alphas) {
                    self.finished_alphas.insert(k, v);
                }
            }
        }
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        const PAGE_COMPRESS_BATCH: usize = 32;
        const TOUNICODE_COMPRESS_THRESHOLD: usize = 2048;

        let mut used: HashSet<u16> = self.finished_used.clone();
        let mut used_bold: HashSet<u16> = self.finished_used_bold.clone();
        let mut used_fb: HashSet<u16> = self.finished_used_fb.clone();
        let mut used_fb_bold: HashSet<u16> = self.finished_used_fb_bold.clone();
        let mut used_symbols: HashSet<u16> = self.finished_used_symbols.clone();
        let mut all_alphas: BTreeMap<u8, f32> = self.finished_alphas.clone();
        for p in &self.pages {
            used.extend(p.used.iter().copied());
            used_bold.extend(p.used_bold.iter().copied());
            used_fb.extend(p.used_fb.iter().copied());
            used_fb_bold.extend(p.used_fb_bold.iter().copied());
            used_symbols.extend(p.used_symbols.iter().copied());
            for (&k, &v) in &p.alphas {
                all_alphas.insert(k, v);
            }
        }

        let reg_bytes: &[u8] = &self.font.inner.data;
        let regular_sub =
            crate::font_subset::subset(reg_bytes, &self.font.inner.aliases.subset(&used)).filter(|v| v.len() < reg_bytes.len());
        let regular_slice: &[u8] = regular_sub.as_deref().unwrap_or(reg_bytes);

        // Only subset and embed F2 bold font when bold runs actually appear in the document.
        let emit_bold = self.bold.is_some() && !used_bold.is_empty();
        let emit_fb = self.fallback.is_some() && !used_fb.is_empty();
        let emit_fb_bold = self.fallback_bold.is_some() && !used_fb_bold.is_empty();
        let emit_symbols = self.symbols.is_some() && !used_symbols.is_empty();

        let file = std::fs::File::create(path)?;
        let mut w = CountingWriter::new(std::io::BufWriter::with_capacity(256 * 1024, file));
        w.write_all(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n")?;
        let mut offsets: Vec<usize> =
            Vec::with_capacity(24 + self.pages.len() * 2 + self.images.len());

        let write_obj =
            |w: &mut CountingWriter<std::io::BufWriter<std::fs::File>>,
             offsets: &mut Vec<usize>,
             body: &[u8]|
             -> std::io::Result<()> {
                offsets.push(w.pos);
                w.write_fmt(format_args!("{} 0 obj\n", offsets.len()))?;
                w.write_all(body)?;
                w.write_all(b"\nendobj\n")
            };

        let write_obj_stream =
            |w: &mut CountingWriter<std::io::BufWriter<std::fs::File>>,
             offsets: &mut Vec<usize>,
             dict_header: &str,
             payload: &[u8],
             newline_before_endstream: bool|
             -> std::io::Result<()> {
                offsets.push(w.pos);
                w.write_fmt(format_args!("{} 0 obj\n", offsets.len()))?;
                w.write_all(dict_header.as_bytes())?;
                w.write_all(b"\nstream\n")?;
                w.write_all(payload)?;
                if newline_before_endstream {
                    w.write_all(b"\nendstream\nendobj\n")
                } else {
                    w.write_all(b"endstream\nendobj\n")
                }
            };

        // 对象编号规划（严格保持 1..7 兼容已有结构测试）：
        // 1 Catalog, 2 Pages, 3..7 F1 Regular,
        // 8..8+2*n_pages-1 Pages & Contents (或空页 1 个占位),
        // image_base.. images,
        // bold_base.. F2 (5 objs if emit_bold),
        // fb_base.. F3 (5 objs if emit_fb),
        // fb_bold_base.. F4 (5 objs if emit_fb_bold),
        // symbols_base.. F5 (5 objs if emit_symbols),
        // gs_base.. ExtGState (1 per alpha key),
        // outlines_base.. Outlines (1 root + N items if bookmarks non-empty),
        // info_id Info dict
        let n_pages = self.pages.len().max(1);
        let page_ids: Vec<usize> = (0..n_pages).map(|i| 8 + i * 2).collect();
        let mut kids = String::with_capacity(n_pages * 8);
        for (idx, id) in page_ids.iter().enumerate() {
            if idx > 0 {
                kids.push(' ');
            }
            let _ = write!(kids, "{id} 0 R");
        }

        let blank_page = usize::from(self.pages.is_empty());
        let image_base = 8 + self.pages.len() * 2 + blank_page;
        // Masks are indirect resources of their parent image only.
        let masks: Vec<_> = self.images.iter()
            .filter_map(|image| self.image_masks.get(&image.name).map(|data| (image, data)))
            .collect();
        let mask_base = image_base + self.images.len();
        let bold_base = mask_base + masks.len();
        let fb_base = bold_base + if emit_bold { 5 } else { 0 };
        let fb_bold_base = fb_base + if emit_fb { 5 } else { 0 };
        let symbols_base = fb_bold_base + if emit_fb_bold { 5 } else { 0 };
        let gs_base = symbols_base + if emit_symbols { 5 } else { 0 };
        let gs_keys: Vec<u8> = all_alphas.keys().copied().collect();
        let outlines_base = gs_base + gs_keys.len();
        let valid_bms: Vec<&Bookmark> = self
            .bookmarks
            .iter()
            .filter(|b| b.page_index < self.pages.len())
            .collect();
        let has_outlines = !valid_bms.is_empty();
        let info_id = outlines_base + if has_outlines { 1 + valid_bms.len() } else { 0 };

        // 1: Catalog
        let catalog = if has_outlines {
            format!(
                "<< /Type /Catalog /Pages 2 0 R /Outlines {outlines_base} 0 R /PageMode /UseOutlines >>"
            )
        } else {
            "<< /Type /Catalog /Pages 2 0 R >>".to_string()
        };
        write_obj(&mut w, &mut offsets, catalog.as_bytes())?;

        // 2: Pages
        write_obj(
            &mut w,
            &mut offsets,
            format!("<< /Type /Pages /Count {n_pages} /Kids [{kids}] >>").as_bytes(),
        )?;

        // 3..7: F1 Regular (and reusable helper for F2/F3/F4)
        let mut code_maps=Vec::<Vec<u8>>::new();
        let mut emit_font_objs =
            |w: &mut CountingWriter<std::io::BufWriter<std::fs::File>>,
             offsets: &mut Vec<usize>,
             id0: usize,
             base_name: &str,
             stem_v: u32,
             f: &Font,
             f_used: &HashSet<u16>,
             f_slice: &[u8]|
             -> std::io::Result<()> {
                let upm = f.units_per_em.max(1) as f32;
                write_obj(
                    w,
                    offsets,
                    format!(
                        "<< /Type /Font /Subtype /Type0 /BaseFont /{base_name} /Encoding /Identity-H /DescendantFonts [{} 0 R] /ToUnicode {} 0 R >>",
                        id0 + 1,
                        id0 + 4
                    )
                    .as_bytes(),
                )?;
                let widths_str=build_widths_array(&f.inner.widths, f_used,&f.inner.aliases);
                let cid_map = if f.inner.aliases.any(f_used) {
                    code_maps.push(f.inner.aliases.mapping(f_used));
                    format!("{} 0 R", info_id+code_maps.len())
                } else {"/Identity".to_owned()};
                write_obj(
                    w,
                    offsets,
                    format!(
                        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{base_name} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {} 0 R /DW 1000 /W {widths_str} /CIDToGIDMap {cid_map} >>",
                        id0 + 2
                    )
                    .as_bytes(),
                )?;
                write_obj(
                    w,
                    offsets,
                    format!(
                        "<< /Type /FontDescriptor /FontName /{base_name} /Flags 4 /FontBBox [{} {} {} {}] /ItalicAngle 0 /Ascent {:.0} /Descent {:.0} /CapHeight {:.0} /StemV {stem_v} /FontFile2 {} 0 R >>",
                        f.inner.bbox[0] as f32 * 1000.0 / upm,
                        f.inner.bbox[1] as f32 * 1000.0 / upm,
                        f.inner.bbox[2] as f32 * 1000.0 / upm,
                        f.inner.bbox[3] as f32 * 1000.0 / upm,
                        f.inner.ascender as f32 * 1000.0 / upm,
                        f.inner.descender as f32 * 1000.0 / upm,
                        f.inner.ascender as f32 * 1000.0 / upm * 0.7,
                        id0 + 3
                    )
                    .as_bytes(),
                )?;
                let (packed, _) = compress_stream(f_slice);
                let font_hdr = format!(
                    "<< /Length {} /Length1 {} /Filter /FlateDecode >>",
                    packed.len(),
                    f_slice.len()
                );
                write_obj_stream(w, offsets, &font_hdr, &packed, true)?;

                let cmap = tounicode_cmap(f, f_used);
                let cmap_bytes = cmap.as_bytes();
                if cmap_bytes.len() >= TOUNICODE_COMPRESS_THRESHOLD {
                    let (packed_cmap, ok) = compress_stream_level(cmap_bytes, 2);
                    if ok && packed_cmap.len() < cmap_bytes.len() {
                        let chdr = format!(
                            "<< /Length {} /Filter /FlateDecode >>",
                            packed_cmap.len()
                        );
                        return write_obj_stream(w, offsets, &chdr, &packed_cmap, true);
                    }
                }
                let chdr = format!("<< /Length {} >>", cmap_bytes.len());
                write_obj_stream(w, offsets, &chdr, cmap_bytes, false)
            };

        emit_font_objs(
            &mut w,
            &mut offsets,
            3,
            "Embedded",
            80,
            &self.font,
            &used,
            regular_slice,
        )?;

        // 资源字典片段
        let image_ids: HashMap<&str, _> = self
            .images
            .iter()
            .enumerate()
            .map(|(i, image)| (image.name.as_str(), image_base + i))
            .collect();
        let ext_gstates = if gs_keys.is_empty() {
            String::new()
        } else {
            let items: Vec<String> = gs_keys
                .iter()
                .enumerate()
                .map(|(i, k)| format!("/GSa{k} {} 0 R", gs_base + i))
                .collect();
            format!(" /ExtGState << {} >>", items.join(" "))
        };
        let mut fonts_res = String::from("/Font << /F1 3 0 R");
        if emit_bold {
            let _ = write!(fonts_res, " /F2 {bold_base} 0 R");
        }
        if emit_fb {
            let _ = write!(fonts_res, " /F3 {fb_base} 0 R");
        }
        if emit_fb_bold {
            let _ = write!(fonts_res, " /F4 {fb_bold_base} 0 R");
        }
        if emit_symbols {
            let _ = write!(fonts_res, " /F5 {symbols_base} 0 R");
        }
        fonts_res.push_str(" >>");

        // Pages & Contents: compress page streams in parallel batches (zlib level 2 on `formula::pool`)
        // and stream directly to `BufWriter<File>`, keeping peak RAM bounded even on 1000-page reports.
        let mut page_cursor = 0usize;
        for batch in self.pages.chunks(PAGE_COMPRESS_BATCH) {
            let compress_count = batch
                .iter()
                .filter(|p| p.compressed_ops.is_none() && p.ops.len() >= 2048)
                .count();
            let compressed_batch: Vec<Option<Vec<u8>>> = if compress_count >= 2 {
                use std::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::Mutex;
                let slots: Vec<Mutex<Option<Vec<u8>>>> =
                    (0..batch.len()).map(|_| Mutex::new(None)).collect();
                let next = AtomicUsize::new(0);
                let workers = crate::formula::pool::max_workers()
                    .min(8)
                    .min(compress_count)
                    .max(1);
                crate::formula::pool::run_parallel(workers, |_| loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= batch.len() {
                        break;
                    }
                    if batch[idx].compressed_ops.is_some() {
                        continue;
                    }
                    let stream = batch[idx].ops.as_bytes();
                    if stream.len() >= 2048 {
                        let (packed, ok) = compress_stream_level(stream, 2);
                        if ok && packed.len() < stream.len() {
                            *slots[idx].lock().unwrap() = Some(packed);
                        }
                    }
                });
                slots
                    .into_iter()
                    .map(|s| s.into_inner().unwrap())
                    .collect()
            } else {
                batch
                    .iter()
                    .map(|p| {
                        if p.compressed_ops.is_some() {
                            return None;
                        }
                        let stream = p.ops.as_bytes();
                        if stream.len() >= 2048 {
                            let (packed, ok) = compress_stream_level(stream, 2);
                            if ok && packed.len() < stream.len() {
                                return Some(packed);
                            }
                        }
                        None
                    })
                    .collect()
            };

            for (offset, (p, packed_opt)) in batch.iter().zip(compressed_batch).enumerate() {
                let i = page_cursor + offset;
                let content_id = page_ids[i] + 1;
                let mut xobjects = String::new();
                let mut names: std::collections::BTreeSet<_> =
                    p.used_images.iter().map(String::as_str).collect();
                if !image_ids.is_empty() {
                    names.extend(p.image_operators());
                }
                for name in names {
                    if let Some(id) = image_ids.get(name) {
                        if xobjects.is_empty() {
                            xobjects.push_str(" /XObject <<");
                        }
                        let _ = write!(xobjects, " /{name} {id} 0 R");
                    }
                }
                if !xobjects.is_empty() {
                    xobjects.push_str(" >>");
                }
                let body = format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.2} {:.2}] /Resources << {fonts_res}{xobjects}{ext_gstates} >> /Contents {content_id} 0 R >>",
                    p.width, p.height
                );
                write_obj(&mut w, &mut offsets, body.as_bytes())?;
                if let Some(packed) = p.compressed_ops.as_deref().or(packed_opt.as_deref()) {
                    let hdr = format!("<< /Length {} /Filter /FlateDecode >>", packed.len());
                    write_obj_stream(&mut w, &mut offsets, &hdr, packed, true)?;
                } else {
                    let stream = p.ops.as_bytes();
                    let hdr = format!("<< /Length {} >>", stream.len());
                    write_obj_stream(&mut w, &mut offsets, &hdr, stream, false)?;
                }
            }
            page_cursor += batch.len();
        }
        if self.pages.is_empty() {
            let body = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> >> >>";
            write_obj(&mut w, &mut offsets, body)?;
        }

        // Images (streamed directly to BufWriter without intermediate copy)
        let mut next_mask = mask_base;
        for im in &self.images {
            let mask = if self.image_masks.contains_key(&im.name) {
                let reference = format!(" /SMask {next_mask} 0 R");
                next_mask += 1;
                reference
            } else {
                String::new()
            };
            let filter = if im.dct {
                "/Filter /DCTDecode"
            } else {
                "/Filter /FlateDecode"
            };
            let cs = if im.colors == 1 {
                "/DeviceGray"
            } else {
                "/DeviceRGB"
            };
            let hdr = format!(
                "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {cs} /BitsPerComponent 8 {filter}{mask} /Length {} >>",
                im.width,
                im.height,
                im.data.len()
            );
            write_obj_stream(&mut w, &mut offsets, &hdr, &im.data, true)?;
        }

        for (im, data) in masks {
            let hdr = format!(
                "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
                im.width, im.height, data.len()
            );
            write_obj_stream(&mut w, &mut offsets, &hdr, data, true)?;
        }

        // F2 Bold (only when bold runs actually appeared)
        if emit_bold && let Some(bf) = &self.bold {
            let b_bytes: &[u8] = &bf.inner.data;
            let b_sub = crate::font_subset::subset(b_bytes, &bf.inner.aliases.subset(&used_bold))
                .filter(|v| v.len() < b_bytes.len());
            let b_slice: &[u8] = b_sub.as_deref().unwrap_or(b_bytes);
            emit_font_objs(
                &mut w,
                &mut offsets,
                bold_base,
                "EmbeddedBold",
                140,
                bf,
                &used_bold,
                b_slice,
            )?;
        }

        // F3 Fallback Regular
        if emit_fb && let Some(fb) = &self.fallback {
            let fb_bytes: &[u8] = &fb.inner.data;
            let fb_sub = crate::font_subset::subset(fb_bytes, &fb.inner.aliases.subset(&used_fb))
                .filter(|v| v.len() < fb_bytes.len());
            let fb_slice: &[u8] = fb_sub.as_deref().unwrap_or(fb_bytes);
            emit_font_objs(
                &mut w,
                &mut offsets,
                fb_base,
                "EmbeddedFallback",
                80,
                fb,
                &used_fb,
                fb_slice,
            )?;
        }

        // F4 Fallback Bold
        if emit_fb_bold && let Some(fbb) = &self.fallback_bold {
            let fbb_bytes: &[u8] = &fbb.inner.data;
            let fbb_sub = crate::font_subset::subset(fbb_bytes, &fbb.inner.aliases.subset(&used_fb_bold))
                .filter(|v| v.len() < fbb_bytes.len());
            let fbb_slice: &[u8] = fbb_sub.as_deref().unwrap_or(fbb_bytes);
            emit_font_objs(
                &mut w,
                &mut offsets,
                fb_bold_base,
                "EmbeddedFallbackBold",
                140,
                fbb,
                &used_fb_bold,
                fbb_slice,
            )?;
        }

        // F5 Symbols
        if emit_symbols && let Some(sym) = &self.symbols {
            let bytes: &[u8] = &sym.inner.data;
            let sub = crate::font_subset::subset(bytes, &sym.inner.aliases.subset(&used_symbols))
                .filter(|v| v.len() < bytes.len());
            emit_font_objs(
                &mut w,
                &mut offsets,
                symbols_base,
                "EmbeddedSymbols",
                80,
                sym,
                &used_symbols,
                sub.as_deref().unwrap_or(bytes),
            )?;
        }

        // ExtGState 透明度字典
        for &k in &gs_keys {
            let a = all_alphas[&k];
            let body = format!("<< /Type /ExtGState /ca {a:.2} /CA {a:.2} >>");
            write_obj(&mut w, &mut offsets, body.as_bytes())?;
        }

        // PDF 书签目录 Outlines
        if has_outlines {
            let first_item = outlines_base + 1;
            let last_item = outlines_base + valid_bms.len();
            let root = format!(
                "<< /Type /Outlines /First {first_item} 0 R /Last {last_item} 0 R /Count {} >>",
                valid_bms.len()
            );
            write_obj(&mut w, &mut offsets, root.as_bytes())?;
            for (i, bm) in valid_bms.iter().enumerate() {
                let item_id = first_item + i;
                let dest_page = page_ids[bm.page_index];
                let mut dict = format!(
                    "<< /Title {} /Parent {outlines_base} 0 R /Dest [{dest_page} 0 R /Fit]",
                    pdf_utf16be_hex(&bm.title)
                );
                if i > 0 {
                    let _ = write!(dict, " /Prev {} 0 R", item_id - 1);
                }
                if i + 1 < valid_bms.len() {
                    let _ = write!(dict, " /Next {} 0 R", item_id + 1);
                }
                dict.push_str(" >>");
                write_obj(&mut w, &mut offsets, dict.as_bytes())?;
            }
        }

        // Info 元信息字典
        let mut info = String::from("<< /Producer ");
        info.push_str(&pdf_utf16be_hex("CELLAN Vector PDF Engine"));
        if !self.meta.creator.is_empty() {
            info.push_str(" /Creator ");
            info.push_str(&pdf_utf16be_hex(&self.meta.creator));
        }
        if !self.meta.title.is_empty() {
            info.push_str(" /Title ");
            info.push_str(&pdf_utf16be_hex(&self.meta.title));
        }
        if !self.meta.author.is_empty() {
            info.push_str(" /Author ");
            info.push_str(&pdf_utf16be_hex(&self.meta.author));
        }
        if !self.meta.subject.is_empty() {
            info.push_str(" /Subject ");
            info.push_str(&pdf_utf16be_hex(&self.meta.subject));
        }
        info.push_str(" >>");
        write_obj(&mut w, &mut offsets, info.as_bytes())?;
        for map in &code_maps {
            let (packed, compressed) = compress_stream(map);
            let filter = if compressed { " /Filter /FlateDecode" } else { "" };
            let header = format!("<< /Length {}{filter} >>", packed.len());
            write_obj_stream(&mut w, &mut offsets, &header, &packed, compressed)?;
        }

        let xref_at = w.pos;
        let count = offsets.len() + 1;
        w.write_fmt(format_args!("xref\n0 {count}\n0000000000 65535 f \n"))?;
        for off in offsets.iter() {
            w.write_fmt(format_args!("{off:010} 00000 n \n"))?;
        }
        w.write_fmt(format_args!(
            "trailer\n<< /Size {count} /Root 1 0 R /Info {info_id} 0 R >>\nstartxref\n{xref_at}\n%%EOF\n"
        ))?;
        w.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_bold_isolates_text_rendering_mode_in_graphics_state() {
        let mut page = Page::new(595.0, 842.0);
        page.text_styled_on("F1", 10.0, 700.0, 12.0, "0041", [0, 0, 0], true, false, 0.0, 1.0);
        page.text_styled_on("F1", 10.0, 680.0, 12.0, "0042", [0, 0, 0], false, false, 0.0, 1.0);
        let lines: Vec<&str> = page.ops.lines().collect();
        assert_eq!(lines.len(), 2, "unexpected ops: {:?}", page.ops);
        assert!(
            lines[0].starts_with("q ") && lines[0].contains("2 Tr ") && lines[0].ends_with(" Q"),
            "synthetic bold line must isolate 2 Tr inside q ... Q: {}",
            lines[0]
        );
        assert!(
            !lines[1].contains("2 Tr"),
            "subsequent normal text must not inherit 2 Tr: {}",
            lines[1]
        );
    }

    fn verify_pdf_xref_and_structure(bytes: &[u8], expected_pages: usize) {
        assert!(bytes.starts_with(b"%PDF-1.7\n"), "missing PDF header");
        assert!(bytes.ends_with(b"%%EOF\n"), "missing %%EOF trailer");
        let text = String::from_utf8_lossy(bytes);
        let startxref_pos = text.rfind("startxref\n").expect("missing startxref");
        let after = &text[startxref_pos + "startxref\n".len()..];
        let xref_off: usize = after
            .lines()
            .next()
            .expect("missing xref offset line")
            .trim()
            .parse()
            .expect("invalid startxref offset");
        assert_eq!(&bytes[xref_off..xref_off + 5], b"xref\n", "startxref must point to xref");

        let xref_section = std::str::from_utf8(&bytes[xref_off..]).expect("xref must be UTF-8");
        let mut lines = xref_section.lines();
        assert_eq!(lines.next(), Some("xref"));
        let header = lines.next().expect("missing xref count line");
        let total_objs: usize = header
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        // Entry 0 is free head
        assert_eq!(lines.next(), Some("0000000000 65535 f "));
        for obj_id in 1..total_objs {
            let entry = lines.next().expect("missing xref entry");
            let off: usize = entry[..10].parse().expect("invalid object offset");
            let expected_prefix = format!("{obj_id} 0 obj\n");
            assert!(
                bytes[off..].starts_with(expected_prefix.as_bytes()),
                "xref offset {off} for object {obj_id} did not start with `{expected_prefix}`"
            );
        }
        assert!(
            text.contains(&format!("/Count {expected_pages} /Kids")),
            "expected /Count {expected_pages} in Pages dict"
        );
    }

    #[test]
    fn pdf_skips_unused_bold_compresses_large_tounicode_and_streams_valid_multipage_xref() {
        let fonts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fonts/subset");
        let reg = Font::load(&fonts_dir.join("NotoSansSC-Regular.subset.ttf")).unwrap();
        let bold = Font::load(&fonts_dir.join("NotoSansSC-Bold.subset.ttf")).unwrap();
        let dir = tempfile::tempdir().unwrap();

        // 1. Bold font attached, but NO bold text drawn -> F2 (/EmbeddedBold) MUST NOT be emitted!
        let mut doc_no_bold = Doc::new(reg.clone());
        doc_no_bold.set_bold_font(bold.clone());
        doc_no_bold.add_page(595.0, 842.0);
        doc_no_bold.draw_text_auto(40.0, 780.0, 12.0, "普通文本无粗体 12345", [0, 0, 0], false, false, 0.0, 1.0);
        let p1 = dir.path().join("no_bold.pdf");
        doc_no_bold.write(&p1).unwrap();
        let b1 = std::fs::read(&p1).unwrap();
        verify_pdf_xref_and_structure(&b1, 1);
        assert!(
            !b1.windows(b"/EmbeddedBold".len()).any(|w| w == b"/EmbeddedBold"),
            "unused bold font F2 must be omitted"
        );
        assert!(
            !b1.windows(b"/F2 ".len()).any(|w| w == b"/F2 "),
            "unused /F2 font resource must be omitted"
        );

        // 2. Multi-page (40 pages > PAGE_COMPRESS_BATCH=32, > 2 KiB ops/page to exercise parallel
        //    compression & BufWriter streaming) + bold text + > 180 unique chars (compressed /ToUnicode).
        use std::io::Read as _;
        let mut doc_big = Doc::new(reg);
        doc_big.set_bold_font(bold);
        let mut unique_chars = String::new();
        for cp in 0x4E00u32..0x9FFFu32 {
            if let Some(ch) = char::from_u32(cp)
                && doc_big.font().gid(ch) != 0
            {
                unique_chars.push(ch);
                if unique_chars.chars().count() >= 150 {
                    break;
                }
            }
        }
        // Also include ASCII + punctuation to guarantee >= 200 glyphs (/ToUnicode >= 2048 bytes).
        for ch in '!'..='~' {
            unique_chars.push(ch);
        }
        let line_payload = format!("报表数据行-{}", unique_chars);
        for page_i in 0..40usize {
            doc_big.add_page(595.0, 842.0);
            doc_big.draw_text_auto(
                36.0,
                800.0,
                11.0,
                &format!("第 {} 页 粗体标题", page_i + 1),
                [0, 0, 0],
                true,
                false,
                0.0,
                1.0,
            );
            for row_i in 0..30usize {
                doc_big.draw_text_auto(
                    36.0,
                    770.0 - (row_i as f32) * 14.0,
                    9.0,
                    &line_payload,
                    [20, 20, 20],
                    false,
                    false,
                    0.0,
                    1.0,
                );
            }
        }
        let p2 = dir.path().join("multipage_bold_cmap.pdf");
        doc_big.write(&p2).unwrap();
        let b2 = std::fs::read(&p2).unwrap();
        verify_pdf_xref_and_structure(&b2, 40);
        assert!(
            b2.windows(b"/EmbeddedBold".len()).any(|w| w == b"/EmbeddedBold"),
            "bold text must emit /EmbeddedBold"
        );
        assert!(
            b2.windows(b"/F2 ".len()).any(|w| w == b"/F2 "),
            "bold text must emit /F2 resource"
        );

        // Verify object 7 (F1 /ToUnicode) is FlateDecode-compressed and inflates to valid CMap!
        let obj7_marker = b"\n7 0 obj\n";
        let obj7_start = b2
            .windows(obj7_marker.len())
            .position(|w| w == obj7_marker)
            .expect("object 7 (F1 ToUnicode) must exist")
            + obj7_marker.len();
        let obj7_end = b2[obj7_start..]
            .windows(b"\nendobj\n".len())
            .position(|w| w == b"\nendobj\n")
            .expect("object 7 endobj")
            + obj7_start;
        let obj7 = &b2[obj7_start..obj7_end];
        let header_end = obj7
            .windows(b"\nstream\n".len())
            .position(|w| w == b"\nstream\n")
            .expect("object 7 stream");
        let hdr = std::str::from_utf8(&obj7[..header_end]).unwrap();
        assert!(
            hdr.contains("/Filter /FlateDecode"),
            "large /ToUnicode stream must be FlateDecode compressed, got header: {hdr}"
        );
        let stream_start = header_end + b"\nstream\n".len();
        let stream_end = obj7[stream_start..]
            .windows(b"\nendstream".len())
            .position(|w| w == b"\nendstream")
            .expect("object 7 endstream")
            + stream_start;
        let mut inflated = String::new();
        flate2::read::ZlibDecoder::new(&obj7[stream_start..stream_end])
            .read_to_string(&mut inflated)
            .expect("compressed /ToUnicode must inflate cleanly");
        assert!(inflated.contains("begincmap") && inflated.contains("beginbfchar") && inflated.contains("endcmap"));
    }

    #[test]
    fn finish_page_compresses_and_releases_ops_for_multipage_pdf() {
        let fonts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fonts/subset");
        let reg = Font::load(&fonts_dir.join("NotoSansSC-Regular.subset.ttf")).unwrap();
        let bold = Font::load(&fonts_dir.join("NotoSansSC-Bold.subset.ttf")).unwrap();
        let mut doc = Doc::new(reg);
        doc.set_bold_font(bold);
        let line = "财务明细报表数据记录-2026-Q4-ABCDEFGHIJKLMNOPQRSTUVWXYZ-1234567890";
        for p_idx in 0..20usize {
            doc.add_page(595.0, 842.0);
            doc.page_mut()
                .rect_fill_alpha(36.0, 780.0, 520.0, 20.0, [220, 235, 250], 0.5);
            doc.draw_text_auto(
                40.0,
                786.0,
                10.0,
                &format!("第 {} 页 汇总标题", p_idx + 1),
                [0, 0, 0],
                true,
                false,
                0.0,
                1.0,
            );
            for r in 0..35usize {
                doc.draw_text_auto(
                    40.0,
                    750.0 - (r as f32) * 16.0,
                    9.0,
                    line,
                    [25, 25, 25],
                    false,
                    false,
                    0.0,
                    1.0,
                );
            }
            doc.finish_page();
        }
        assert_eq!(doc.pages.len(), 20);
        for (i, p) in doc.pages.iter().enumerate() {
            assert!(
                p.ops.is_empty() && p.is_compressed(),
                "page {i} must compress and release its uncompressed ops buffer on finish_page()"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("finished_pages.pdf");
        doc.write(&out).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        verify_pdf_xref_and_structure(&bytes, 20);
    }

    fn craft_sfnt(tables: &[(&[u8; 4], Option<(u32, u32)>, &[u8])]) -> Vec<u8> {
        let count = tables.len() as u16;
        let mut out = Vec::new();
        out.extend_from_slice(b"\x00\x01\x00\x00");
        out.extend_from_slice(&count.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        let mut cur = (12 + tables.len() * 16) as u32;
        let mut bodies = Vec::new();
        for (tag, raw_span, body) in tables {
            let (off, len) = raw_span.unwrap_or((cur, body.len() as u32));
            out.extend_from_slice(*tag);
            out.extend_from_slice(&0u32.to_be_bytes());
            out.extend_from_slice(&off.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
            bodies.extend_from_slice(body);
            while bodies.len() % 4 != 0 {
                bodies.push(0);
            }
            cur = (12 + tables.len() * 16 + bodies.len()) as u32;
        }
        out.extend_from_slice(&bodies);
        out
    }

    #[test]
    fn l5_font_parse_rejects_oob_table_directory_and_truncated_required_tables() {
        let ok_head = vec![0u8; 54];
        let ok_hhea = vec![0u8; 36];
        let ok_maxp = [0, 1, 0, 0, 0, 1];
        let ok_hmtx = [0, 100, 0, 0];
        let ok_cmap = [0, 0, 0, 0];

        // Valid minimal font parses cleanly.
        let valid = craft_sfnt(&[
            (b"head", None, &ok_head),
            (b"hhea", None, &ok_hhea),
            (b"maxp", None, &ok_maxp),
            (b"hmtx", None, &ok_hmtx),
            (b"cmap", None, &ok_cmap),
        ]);
        assert!(Font::parse(valid).is_ok());

        // 1. Out-of-bounds table offset/length in directory returns Err instead of panicking.
        let oob_table = craft_sfnt(&[
            (b"head", Some((99_999, 54)), &ok_head),
            (b"hhea", None, &ok_hhea),
            (b"maxp", None, &ok_maxp),
            (b"hmtx", None, &ok_hmtx),
            (b"cmap", None, &ok_cmap),
        ]);
        assert!(Font::parse(oob_table).is_err());

        // 2. Integer overflow in toff + tlen returns Err.
        let overflow_table = craft_sfnt(&[
            (b"head", Some((u32::MAX - 4, 54)), &ok_head),
            (b"hhea", None, &ok_hhea),
            (b"maxp", None, &ok_maxp),
            (b"hmtx", None, &ok_hmtx),
            (b"cmap", None, &ok_cmap),
        ]);
        assert!(Font::parse(overflow_table).is_err());

        // 3. Truncated head (< 44), hhea (< 36), and maxp (< 6) each return Err cleanly.
        let short_head = craft_sfnt(&[
            (b"head", None, &vec![0u8; 43]),
            (b"hhea", None, &ok_hhea),
            (b"maxp", None, &ok_maxp),
            (b"hmtx", None, &ok_hmtx),
            (b"cmap", None, &ok_cmap),
        ]);
        assert!(Font::parse(short_head).is_err());

        let short_hhea = craft_sfnt(&[
            (b"head", None, &ok_head),
            (b"hhea", None, &vec![0u8; 35]),
            (b"maxp", None, &ok_maxp),
            (b"hmtx", None, &ok_hmtx),
            (b"cmap", None, &ok_cmap),
        ]);
        assert!(Font::parse(short_hhea).is_err());

        let short_maxp = craft_sfnt(&[
            (b"head", None, &ok_head),
            (b"hhea", None, &ok_hhea),
            (b"maxp", None, &[0, 1, 0, 0, 0]),
            (b"hmtx", None, &ok_hmtx),
            (b"cmap", None, &ok_cmap),
        ]);
        assert!(Font::parse(short_maxp).is_err());

        // 4. Truncated table directory header (n_tables claims 50 tables in a tiny buffer) returns Err.
        let mut trunc_dir = b"\x00\x01\x00\x00\x00\x32\x00\x00\x00\x00\x00\x00\x00\x00".to_vec();
        trunc_dir.extend_from_slice(&[0u8; 20]);
        assert!(Font::parse(trunc_dir).is_err());
    }
}

#[cfg(test)]
mod m5p2c_q;
