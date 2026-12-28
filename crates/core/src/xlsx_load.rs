//! XLSX workers share one decoded string table and lock-free style lookup.
//! Large worksheet entries stream via byte-sliced row chunks into persistent workers.
#[path = "xlsx_read_stream.rs"]
pub(crate) mod stream;
use super::LoadDiag;
use crate::model::{Cell, CellRef, Sheet, Value};
use crate::richtext::RichRun;
use anyhow::{Context, Result, ensure};
use quick_xml::{
    Reader,
    events::{BytesStart, Event},
    name::{NamespaceResolver, ResolveResult},
};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::File,
    io::{Cursor, Read, Seek},
    path::Path,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU8, AtomicU16, Ordering},
    },
};

/// Fast-path parser for `<= 15`-sig-digit ASCII numbers/decimals (exact Clinger IEEE-754 `f64`),
/// falling back to `core::num::dec2flt` (`str::parse::<f64>()`) for >15 digits or exponents.
#[inline]
pub(super) fn fast_parse_f64(s: &str) -> Result<f64, std::num::ParseFloatError> {
    if let Some(v) = stream::fast_parse_f64_bytes(s.as_bytes()) {
        return Ok(v);
    }
    s.parse::<f64>()
}

fn signature<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, part: &str) -> Option<(u32, u64)> {
    let e = zip.by_index_raw(zip.index_for_name(part)?).ok()?;
    Some((e.crc32(), e.size()))
}

#[cfg(windows)]
mod mmap_win {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    type Handle = *mut core::ffi::c_void;
    const PAGE_READONLY: u32 = 0x02;
    const FILE_MAP_READ: u32 = 0x04;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileMappingW(
            h_file: Handle,
            attrs: *const core::ffi::c_void,
            protect: u32,
            max_high: u32,
            max_low: u32,
            name: *const u16,
        ) -> Handle;
        fn MapViewOfFile(
            mapping: Handle,
            access: u32,
            off_high: u32,
            off_low: u32,
            bytes: usize,
        ) -> *const u8;
        fn UnmapViewOfFile(base: *const core::ffi::c_void) -> i32;
        fn CloseHandle(obj: Handle) -> i32;
    }

    pub(crate) struct MappedFile {
        ptr: ptr::NonNull<u8>,
        len: usize,
        _file: File,
    }

    unsafe impl Send for MappedFile {}
    unsafe impl Sync for MappedFile {}

    impl MappedFile {
        pub(super) fn try_map(file: File, len: usize) -> Option<Self> {
            if len == 0 {
                return None;
            }
            unsafe {
                let mapping = CreateFileMappingW(
                    file.as_raw_handle() as Handle,
                    ptr::null(),
                    PAGE_READONLY,
                    0,
                    0,
                    ptr::null(),
                );
                if mapping.is_null() {
                    return None;
                }
                let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len);
                let _ = CloseHandle(mapping);
                let ptr = ptr::NonNull::new(view as *mut u8)?;
                Some(Self {
                    ptr,
                    len,
                    _file: file,
                })
            }
        }

        #[inline]
        pub(super) fn as_slice(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
    }

    impl Drop for MappedFile {
        fn drop(&mut self) {
            unsafe {
                let _ = UnmapViewOfFile(self.ptr.as_ptr() as *const core::ffi::c_void);
            }
        }
    }
}

#[allow(dead_code)]
pub(crate) enum ArchiveBytes<'a> {
    #[cfg(windows)]
    Mapped(mmap_win::MappedFile),
    Owned(Vec<u8>),
    Borrowed(&'a [u8]),
}

impl<'a> ArchiveBytes<'a> {
    pub(crate) fn open(path: &Path) -> Result<ArchiveBytes<'static>> {
        let file = File::open(path)?;
        #[cfg(windows)]
        {
            if let Ok(meta) = file.metadata() {
                if let Ok(len) = usize::try_from(meta.len()) {
                    if len > 0 {
                        if let Some(mapped) = mmap_win::MappedFile::try_map(file, len) {
                            return Ok(ArchiveBytes::Mapped(mapped));
                        }
                    } else {
                        return Ok(ArchiveBytes::Owned(Vec::new()));
                    }
                }
            }
        }
        let _ = file;
        Ok(ArchiveBytes::Owned(std::fs::read(path)?))
    }

    /// Open `path` once, inspect its 4-byte ZIP magic (`PK\x03\x04` / `PK\x05\x06` /
    /// `PK\x07\x08`), and map the same file handle read-only. Returns `Ok(None)` if the
    /// file cannot be opened or does not begin with a ZIP signature (so text/TSV pseudo-`.xls`
    /// files like `PK_ID\tVal` are never mistaken for OOXML packages).
    pub(crate) fn try_open_ooxml(path: &Path) -> Result<Option<ArchiveBytes<'static>>> {
        use std::io::SeekFrom;
        let Ok(mut file) = File::open(path) else {
            return Ok(None);
        };
        let mut head = [0u8; 4];
        if file.read_exact(&mut head).is_err()
            || !matches!(&head, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08")
        {
            return Ok(None);
        }
        #[cfg(windows)]
        {
            if let Ok(meta) = file.metadata() {
                if let Ok(len) = usize::try_from(meta.len()) {
                    if len > 0 {
                        if let Some(mapped) = mmap_win::MappedFile::try_map(file, len) {
                            return Ok(Some(ArchiveBytes::Mapped(mapped)));
                        }
                        return Ok(Some(ArchiveBytes::Owned(std::fs::read(path)?)));
                    } else {
                        return Ok(Some(ArchiveBytes::Owned(Vec::new())));
                    }
                }
            }
        }
        file.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        Ok(Some(ArchiveBytes::Owned(buf)))
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            #[cfg(windows)]
            Self::Mapped(m) => m.as_slice(),
            Self::Owned(v) => v.as_slice(),
            Self::Borrowed(b) => b,
        }
    }
}

pub(super) fn bytes_package_stamp<R: Read + Seek>(
    zip: &zip::ZipArchive<R>,
    bytes: &[u8],
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let start = usize::try_from(zip.central_directory_start()).unwrap_or(bytes.len());
    let slice = bytes.get(start..).unwrap_or(&[]);
    Sha256::digest(slice).into()
}

pub(super) fn open_bytes_stamped<'a>(
    bytes: &'a [u8],
    compute_stamp: bool,
) -> Result<(zip::ZipArchive<Cursor<&'a [u8]>>, Option<[u8; 32]>)> {
    let zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let stamp = compute_stamp.then(|| bytes_package_stamp(&zip, bytes));
    Ok((zip, stamp))
}

/// The central directory includes each part name, size, CRC and offset. Comparing
/// it before and after the load covers relationship files read by side workers too.
pub(super) fn package_stamp(path: &Path) -> Result<[u8; 32]> {
    let zip = zip::ZipArchive::new(File::open(path)?)?;
    let offset = zip.central_directory_start();
    hash_directory(&mut zip.into_inner(), offset)
}

fn hash_directory(file: &mut File, offset: u64) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::SeekFrom;
    file.seek(SeekFrom::Start(offset))?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().into())
}

/// Default Office 2007 theme palette used by `calamine` when `xl/theme/theme1.xml` is absent,
/// already ordered by Excel's `theme` attribute (0=lt1, 1=dk1, 2=lt2, 3=dk2, 4..11=accent/links).
const CALAMINE_DEFAULT_THEME: [[u8; 3]; 12] = [
    [255, 255, 255],
    [0, 0, 0],
    [238, 236, 225],
    [31, 73, 125],
    [79, 129, 189],
    [192, 80, 77],
    [155, 187, 89],
    [128, 100, 162],
    [75, 172, 198],
    [247, 150, 70],
    [0, 0, 255],
    [128, 0, 128],
];

fn builtin_format_code_by_id(id: u32) -> Option<&'static str> {
    match id {
        0 => Some("General"),
        1 => Some("0"),
        2 => Some("0.00"),
        3 => Some("#,##0"),
        4 => Some("#,##0.00"),
        9 => Some("0%"),
        10 => Some("0.00%"),
        11 => Some("0.00E+00"),
        12 => Some("# ?/?"),
        13 => Some("# ??/??"),
        14 => Some("mm-dd-yy"),
        15 => Some("d-mmm-yy"),
        16 => Some("d-mmm"),
        17 => Some("mmm-yy"),
        18 => Some("h:mm AM/PM"),
        19 => Some("h:mm:ss AM/PM"),
        20 => Some("h:mm"),
        21 => Some("h:mm:ss"),
        22 => Some("m/d/yy h:mm"),
        // Simplified Chinese date/time ids: Excel stores only the number.
        27..=36 | 50..=58 => crate::xls_style::biff8_builtin_format(id as u16),
        37 => Some("#,##0 ;(#,##0)"),
        38 => Some("#,##0 ;[Red](#,##0)"),
        39 => Some("#,##0.00;(#,##0.00)"),
        40 => Some("#,##0.00;[Red](#,##0.00)"),
        41 => Some("_(* #,##0_);_(* (#,##0);_(* \"-\"_);_(@_)"),
        42 => Some("_($* #,##0_);_($* (#,##0);_($* \"-\"_);_(@_)"),
        43 => Some("_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)"),
        44 => Some("_($* #,##0.00_);_($* (#,##0.00);_($* \"-\"??_);_(@_)"),
        45 => Some("mm:ss"),
        46 => Some("[h]:mm:ss"),
        47 => Some("mmss.0"),
        48 => Some("##0.0E+0"),
        49 => Some("@"),
        _ => None,
    }
}

#[inline]
fn local_attr_name(raw: &str) -> &str {
    raw.rsplit_once(':').map_or(raw, |(_, l)| l)
}

#[inline]
fn parse_ooxml_bool(val: &str) -> bool {
    !matches!(val, "0" | "false")
}

#[inline]
fn parse_hex_argb(s: &str) -> Option<(u8, [u8; 3])> {
    let t = s.trim();
    let t = t.strip_prefix('#').unwrap_or(t);
    let pair = |off: usize| -> Option<u8> { u8::from_str_radix(t.get(off..off + 2)?, 16).ok() };
    match t.len() {
        6 => Some((255, [pair(0)?, pair(2)?, pair(4)?])),
        8 => Some((pair(0)?, [pair(2)?, pair(4)?, pair(6)?])),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RawColor {
    rgb: Option<(u8, [u8; 3])>,
    theme: Option<u8>,
    indexed: Option<u8>,
    tint: f64,
    has_tint: bool,
}

impl RawColor {
    fn from_elem(e: &BytesStart<'_>) -> Self {
        let mut c = Self::default();
        for a in e.attributes().flatten() {
            match local_attr_name(a.key.as_ref()) {
                "rgb" => c.rgb = parse_hex_argb(&a.value),
                "theme" => {
                    if let Ok(n) = a.value.trim().parse::<u32>() {
                        c.theme = Some(n.min(255) as u8);
                    }
                }
                "indexed" => {
                    if let Ok(n) = a.value.trim().parse::<u32>() {
                        c.indexed = Some(n.min(255) as u8);
                    }
                }
                "tint" => {
                    if let Ok(f) = a.value.trim().parse::<f64>() {
                        c.tint = f;
                        c.has_tint = true;
                    }
                }
                _ => {}
            }
        }
        c
    }

    #[inline]
    fn tint_f32(&self) -> f32 {
        if self.has_tint { self.tint as f32 } else { 0.0 }
    }

    /// Resolve color using `calamine` priority (`rgb > theme > indexed`), preserving alpha.
    fn resolve_calamine(&self, calamine_theme: &[[u8; 3]]) -> Option<(u8, [u8; 3])> {
        let (alpha, base) = if let Some((a, rgb)) = self.rgb {
            (a, rgb)
        } else if let Some(t) = self.theme {
            (255, calamine_theme.get(t as usize).copied().unwrap_or([0, 0, 0]))
        } else if let Some(idx) = self.indexed {
            let rgb = match idx {
                0..=63 => crate::style_theme::DEFAULT_INDEXED_PALETTE[idx as usize],
                64 => [0, 0, 0],
                65 => [255, 255, 255],
                _ => [0, 0, 0],
            };
            (255, rgb)
        } else {
            return None;
        };
        let rgb = if self.has_tint && self.tint != 0.0 {
            crate::style_theme::tint_rgb(base, self.tint as f32)
        } else {
            base
        };
        Some((alpha, rgb))
    }

    /// Resolve color using `style_theme` priority (`theme > rgb > custom indexed < 64`).
    fn resolve_theme(
        &self,
        palette: &[[u8; 3]],
        indexed_palette: &[[u8; 3]; 64],
    ) -> (Option<crate::style_theme::ThemeRef>, Option<[u8; 3]>) {
        let tint = self.tint_f32();
        let theme = self
            .theme
            .map(|idx| crate::style_theme::ThemeRef { idx, tint });
        let rgb = if let Some(t) = theme {
            palette
                .get(crate::style_theme::scheme_index(t.idx))
                .map(|base| crate::style_theme::tint_rgb(*base, t.tint))
        } else if let Some((_, hex)) = self.rgb {
            Some(crate::style_theme::tint_rgb(hex, tint))
        } else if let Some(idx) = self.indexed {
            if (idx as usize) < indexed_palette.len() {
                Some(crate::style_theme::tint_rgb(
                    indexed_palette[idx as usize],
                    tint,
                ))
            } else {
                None
            }
        } else {
            None
        };
        (theme, rgb)
    }
}

#[derive(Clone, Debug)]
struct ParsedFont {
    name: String,
    size: f32,
    bold: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    accounting_underline: bool,
    strikethrough: bool,
    vert_align: u8,
    color: RawColor,
    has_color: bool,
}

impl Default for ParsedFont {
    fn default() -> Self {
        Self {
            name: String::new(),
            size: 11.0,
            bold: false,
            italic: false,
            underline: false,
            double_underline: false,
            accounting_underline: false,
            strikethrough: false,
            vert_align: 0,
            color: RawColor::default(),
            has_color: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ParsedFill {
    pattern_type: String,
    fg: RawColor,
    has_fg: bool,
    bg: RawColor,
    has_bg: bool,
}

#[inline]
fn is_calamine_fill_pattern(val: &str) -> bool {
    matches!(
        val,
        "solid"
            | "darkGray"
            | "mediumGray"
            | "lightGray"
            | "gray125"
            | "gray0625"
            | "darkHorizontal"
            | "darkVertical"
            | "darkDown"
            | "darkUp"
            | "darkGrid"
            | "darkTrellis"
            | "lightHorizontal"
            | "lightVertical"
            | "lightDown"
            | "lightUp"
            | "lightGrid"
            | "lightTrellis"
    )
}

#[inline]
fn parse_border_style_code(val: &str) -> u8 {
    match val {
        "thin" => 1,
        "medium" => 2,
        "thick" => 3,
        "double" => 4,
        "dashed" => 5,
        "dotted" => 6,
        "hair" => 7,
        "dashDot" => 8,
        "dashDotDot" => 9,
        "mediumDashed" => 10,
        "mediumDashDot" => 11,
        "mediumDashDotDot" => 12,
        "slantDashDot" => 13,
        _ => 0,
    }
}

#[derive(Clone, Debug, Default)]
struct ParsedBorder {
    sides: [(u8, RawColor, bool); 4],
    diagonal: Option<crate::style_ext::DiagBorder>,
}

#[derive(Clone, Copy, Debug)]
struct ParsedRawXf {
    num_fmt_id: Option<u32>,
    font_id: Option<u32>,
    fill_id: Option<u32>,
    border_id: Option<u32>,
    quote_prefix: bool,
    has_alignment: bool,
    halign: u8,
    valign: u8,
    wrap: bool,
    shrink_to_fit: bool,
    indent: u8,
    vertical_text: bool,
    rotation: i16,
    has_protection: bool,
    locked: bool,
    hidden: bool,
}

impl Default for ParsedRawXf {
    fn default() -> Self {
        Self {
            num_fmt_id: None,
            font_id: None,
            fill_id: None,
            border_id: None,
            quote_prefix: false,
            has_alignment: false,
            halign: 0,
            valign: 0,
            wrap: false,
            shrink_to_fit: false,
            indent: 0,
            vertical_text: false,
            rotation: 0,
            has_protection: false,
            locked: true,
            hidden: false,
        }
    }
}

/// Single-pass parsed representation of `xl/styles.xml` + `xl/theme/*.xml`.
/// Replaces the 6-pass `calamine` fake-ZIP + `style_theme` + `style_ext` + `cf::dxfs` pipeline.
#[derive(Clone, Debug)]
pub(super) struct ParsedStylesBook {
    pub(super) theme_palette: Vec<[u8; 3]>,
    calamine_theme: Vec<[u8; 3]>,
    indexed_palette: [[u8; 3]; 64],
    num_fmts: HashMap<u32, String>,
    fonts: Vec<ParsedFont>,
    fills: Vec<ParsedFill>,
    borders: Vec<ParsedBorder>,
    xfs: Vec<ParsedRawXf>,
    pub dxfs: Vec<crate::cf::Dxf>,
    pub dxf_ext: bool,
}

impl Default for ParsedStylesBook {
    fn default() -> Self {
        Self {
            theme_palette: crate::style_theme::DEFAULT_THEME_PALETTE.to_vec(),
            calamine_theme: CALAMINE_DEFAULT_THEME.to_vec(),
            indexed_palette: crate::style_theme::DEFAULT_INDEXED_PALETTE,
            num_fmts: HashMap::new(),
            fonts: Vec::new(),
            fills: Vec::new(),
            borders: Vec::new(),
            xfs: Vec::new(),
            dxfs: Vec::new(),
            dxf_ext: false,
        }
    }
}

impl ParsedStylesBook {
    #[inline]
    pub(super) fn xf_count(&self) -> usize {
        self.xfs.len()
    }

    /// Intern the complete XF once. In particular, applying an external pattern
    /// after interning a plain style can otherwise mutate a previously loaded cell.
    pub(super) fn intern_xf(&self, styles: &mut crate::style::StyleTable, xf: u16) -> u16 {
        let (mut cs, theme, pattern, quote) = self.resolve_xf(xf as usize);
        if let Some(p) = &pattern {
            styles.project_pattern(&mut cs, p);
        }
        styles.intern_with_ext(cs, theme, pattern, quote)
    }

    pub(super) fn resolve_xf(
        &self,
        index: usize,
    ) -> (
        crate::style::CellStyle,
        crate::style_theme::XfTheme,
        Option<crate::style_ext::FillPattern>,
        bool,
    ) {
        let mut cs = crate::style::CellStyle {
            size: 11.0,
            color: [0, 0, 0],
            ..Default::default()
        };
        let Some(xf) = self.xfs.get(index) else {
            return (cs, crate::style_theme::XfTheme::default(), None, false);
        };

        let mut font_theme = None;
        if let Some(f) = xf.font_id.and_then(|id| self.fonts.get(id as usize)) {
            cs.bold = f.bold;
            cs.italic = f.italic;
            cs.underline = f.underline;
            cs.double_underline = f.double_underline;
            cs.accounting_underline = f.accounting_underline;
            cs.strikethrough = f.strikethrough;
            cs.vert_align = f.vert_align;
            if !f.name.is_empty() {
                cs.font.clone_from(&f.name);
            }
            cs.size = f.size;
            if f.has_color {
                if let Some((_, rgb)) = f.color.resolve_calamine(&self.calamine_theme) {
                    cs.color = rgb;
                }
                let (t, rgb) = f
                    .color
                    .resolve_theme(&self.theme_palette, &self.indexed_palette);
                font_theme = t;
                if let Some(t) = t {
                    if let Some(base) = self
                        .theme_palette
                        .get(crate::style_theme::scheme_index(t.idx))
                    {
                        cs.color = crate::style_theme::tint_rgb(*base, t.tint);
                    }
                } else if let Some(c) = rgb {
                    cs.color = c;
                }
            }
        }

        let mut fill_theme = None;
        let mut pattern = None;
        if let Some(fl) = xf.fill_id.and_then(|id| self.fills.get(id as usize)) {
            if !fl.pattern_type.is_empty() && fl.pattern_type != "none" {
                pattern = Some(crate::style_ext::FillPattern {
                    kind: fl.pattern_type.clone(),
                    fg: fl.has_fg.then(|| fl.fg.rgb.map(|(_, c)| c)).flatten(),
                    bg: fl.has_bg.then(|| fl.bg.rgb.map(|(_, c)| c)).flatten(),
                    fg_theme: fl
                        .has_fg
                        .then(|| fl.fg.theme.map(|i| (i, fl.fg.tint_f32())))
                        .flatten(),
                    bg_theme: fl
                        .has_bg
                        .then(|| fl.bg.theme.map(|i| (i, fl.bg.tint_f32())))
                        .flatten(),
                    fg_indexed: fl.has_fg.then(|| fl.fg.indexed).flatten(),
                    bg_indexed: fl.has_bg.then(|| fl.bg.indexed).flatten(),
                });
                if is_calamine_fill_pattern(&fl.pattern_type) && fl.has_fg {
                    if let Some((a, rgb)) = fl.fg.resolve_calamine(&self.calamine_theme) {
                        if !(rgb == [0, 0, 0] && a == 0) {
                            cs.fill = Some(rgb);
                        }
                    }
                }
                let (fg_t, fg_rgb) = if fl.has_fg {
                    fl.fg
                        .resolve_theme(&self.theme_palette, &self.indexed_palette)
                } else {
                    (None, None)
                };
                let (chosen_t, chosen_rgb) = if fg_t.is_some() || fg_rgb.is_some() {
                    (fg_t, fg_rgb)
                } else if fl.has_bg {
                    fl.bg
                        .resolve_theme(&self.theme_palette, &self.indexed_palette)
                } else {
                    (None, None)
                };
                fill_theme = chosen_t;
                if let Some(t) = chosen_t {
                    if let Some(base) = self
                        .theme_palette
                        .get(crate::style_theme::scheme_index(t.idx))
                    {
                        cs.fill = Some(crate::style_theme::tint_rgb(*base, t.tint));
                    }
                } else if let Some(c) = chosen_rgb {
                    cs.fill = Some(c);
                }
            }
        }

        if let Some(b) = xf.border_id.and_then(|id| self.borders.get(id as usize)) {
            for i in 0..4 {
                let (style_code, raw_col, has_col) = b.sides[i];
                let color = if has_col {
                    raw_col
                        .resolve_calamine(&self.calamine_theme)
                        .map_or([0, 0, 0], |(_, c)| c)
                } else {
                    [0, 0, 0]
                };
                cs.border[i] = crate::style::Border {
                    style: style_code,
                    color,
                };
            }
            cs.diagonal.clone_from(&b.diagonal);
        }

        if xf.has_protection {
            cs.locked = xf.locked;
            cs.hidden = xf.hidden;
        }

        if xf.has_alignment {
            cs.halign = xf.halign;
            cs.valign = xf.valign;
            cs.wrap = xf.wrap;
            cs.shrink_to_fit = xf.shrink_to_fit;
            cs.indent = xf.indent;
            cs.vertical_text = xf.vertical_text;
            cs.rotation = xf.rotation;
        }

        if let Some(id) = xf.num_fmt_id {
            let code = self
                .num_fmts
                .get(&id)
                .map(String::as_str)
                .or_else(|| builtin_format_code_by_id(id));
            if let Some(code) = code {
                if !code.is_empty() && code != "General" {
                    cs.format = code.to_owned();
                }
            }
        }

        (
            cs,
            crate::style_theme::XfTheme {
                font: font_theme,
                fill: fill_theme,
            },
            pattern,
            xf.quote_prefix,
        )
    }

    pub(super) fn parse_xml(styles_xml: &str, theme_xml: Option<&str>) -> Result<Self> {
        let mut book = Self::default();
        if let Some(txml) = theme_xml {
            let pal = crate::style_theme::parse_palette(txml);
            if !pal.is_empty() {
                book.calamine_theme = (0..pal.len())
                    .map(|i| {
                        pal.get(crate::style_theme::scheme_index(i as u8))
                            .copied()
                            .unwrap_or([0, 0, 0])
                    })
                    .collect();
                book.theme_palette = pal;
            }
        }
        if styles_xml.is_empty() {
            return Ok(book);
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Section {
            None,
            NumFmts,
            Fonts,
            Fills,
            Borders,
            CellXfs,
            Dxfs,
            Colors,
            Other,
        }

        let mut reader = Reader::from_str(styles_xml);
        let mut depth: usize = 0;
        let mut section = Section::None;

        let mut cur_font = ParsedFont::default();
        let mut in_font = false;

        let mut cur_fill = ParsedFill::default();
        let mut in_fill = false;

        let mut cur_border = ParsedBorder::default();
        let mut in_border = false;
        let mut cur_diag_up = false;
        let mut cur_diag_down = false;
        let mut cur_side: Option<usize> = None; // 0=L,1=R,2=T,3=B,4=diagonal
        let mut cur_diag_style = String::new();
        let mut cur_diag_color = RawColor::default();

        let mut cur_xf = ParsedRawXf::default();
        let mut in_xf = false;

        let mut in_indexed_colors = false;
        let mut indexed_slot: usize = 0;
        let mut saw_dxf = false;
        let mut dxfs_start: usize = 0;
        let mut dxfs_end: usize = 0;

        let parse_count = |e: &BytesStart<'_>| -> usize {
            for a in e.attributes().flatten() {
                if local_attr_name(a.key.as_ref()) == "count" {
                    if let Ok(n) = a.value.trim().parse::<usize>() {
                        return n.min(262_144);
                    }
                }
            }
            0
        };

        loop {
            let ev_start = reader.buffer_position() as usize;
            let ev = reader.read_event().context("xl/styles.xml 解析失败")?;
            match &ev {
                Event::Start(e) | Event::Empty(e) => {
                    let is_empty = matches!(ev, Event::Empty(_));
                    let raw_name = e.name();
                    if !book.dxf_ext {
                        let r = raw_name.as_ref();
                        if r.eq_ignore_ascii_case("diagonal")
                            || r.eq_ignore_ascii_case("vertical")
                            || r.eq_ignore_ascii_case("horizontal")
                            || r.eq_ignore_ascii_case("start")
                            || r.eq_ignore_ascii_case("end")
                            || r.eq_ignore_ascii_case("outline")
                        {
                            if e.attributes().flatten().any(|a| {
                                a.key.as_ref() == "style"
                                    && !a.value.is_empty()
                                    && a.value.as_ref() != "none"
                            }) {
                                book.dxf_ext = true;
                            }
                        }
                    }
                    let tag = e.local_name();
                    let lname = tag.as_ref();
                    let level = depth;
                    if !is_empty {
                        depth += 1;
                    }

                    if level == 0 {
                        continue;
                    }
                    if level == 1 {
                        if !is_empty {
                            section = match lname {
                                "numFmts" => {
                                    book.num_fmts.reserve(parse_count(e));
                                    Section::NumFmts
                                }
                                "fonts" => {
                                    book.fonts.reserve(parse_count(e));
                                    Section::Fonts
                                }
                                "fills" => {
                                    book.fills.reserve(parse_count(e));
                                    Section::Fills
                                }
                                "borders" => {
                                    book.borders.reserve(parse_count(e));
                                    Section::Borders
                                }
                                "cellXfs" => {
                                    book.xfs.reserve(parse_count(e));
                                    Section::CellXfs
                                }
                                "dxfs" => {
                                    dxfs_start = ev_start;
                                    Section::Dxfs
                                }
                                "colors" => Section::Colors,
                                _ => Section::Other,
                            };
                        }
                        continue;
                    }

                    match section {
                        Section::NumFmts if level == 2 && lname == "numFmt" => {
                            let mut id: Option<u32> = None;
                            let mut code: Option<String> = None;
                            for a in e.attributes().flatten() {
                                match local_attr_name(a.key.as_ref()) {
                                    "numFmtId" => id = a.value.trim().parse::<u32>().ok(),
                                    "formatCode" => code = Some(crate::model::xml_unescape(&a.value)),
                                    _ => {}
                                }
                            }
                            if let (Some(id), Some(code)) = (id, code) {
                                book.num_fmts.insert(id, code);
                            }
                        }
                        Section::Fonts => {
                            if level == 2 && lname == "font" {
                                cur_font = ParsedFont::default();
                                if is_empty {
                                    book.fonts.push(std::mem::take(&mut cur_font));
                                } else {
                                    in_font = true;
                                }
                            } else if in_font && level == 3 {
                                match lname {
                                    "name" => {
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                let decoded = crate::model::xml_unescape(&a.value);
                                                cur_font.name = crate::style::normalize_font(&decoded);
                                            }
                                        }
                                    }
                                    "sz" => {
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                if let Ok(sz) = a.value.trim().parse::<f64>() {
                                                    cur_font.size = sz as f32;
                                                }
                                            }
                                        }
                                    }
                                    "b" => {
                                        let mut val = None;
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                val = Some(a.value);
                                            }
                                        }
                                        cur_font.bold = match val.as_deref() {
                                            None => true,
                                            Some("bold" | "700" | "1" | "true") => true,
                                            Some("normal" | "400" | "0" | "false") => false,
                                            Some(v) => v.parse::<u16>().is_ok_and(|w| w >= 600),
                                        };
                                    }
                                    "i" => {
                                        let mut val = None;
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                val = Some(a.value);
                                            }
                                        }
                                        cur_font.italic = match val.as_deref() {
                                            None => true,
                                            Some("italic" | "oblique" | "1" | "true") => true,
                                            _ => false,
                                        };
                                    }
                                    "u" => {
                                        let mut val = None;
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                val = Some(a.value);
                                            }
                                        }
                                        let kind = val.as_deref().unwrap_or("single");
                                        cur_font.underline = matches!(kind, "single" | "double" | "singleAccounting" | "doubleAccounting");
                                        cur_font.double_underline = matches!(kind, "double" | "doubleAccounting");
                                        cur_font.accounting_underline = matches!(kind, "singleAccounting" | "doubleAccounting");
                                    }
                                    "strike" => {
                                        let mut val = None;
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                val = Some(a.value);
                                            }
                                        }
                                        cur_font.strikethrough =
                                            val.as_deref().map_or(true, parse_ooxml_bool);
                                    }
                                    "vertAlign" => {
                                        let mut val = None;
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "val" {
                                                val = Some(a.value);
                                            }
                                        }
                                        cur_font.vert_align = match val.as_deref() {
                                            Some("superscript") => 1,
                                            Some("subscript") => 2,
                                            _ => 0,
                                        };
                                    }
                                    "color" => {
                                        cur_font.color = RawColor::from_elem(e);
                                        cur_font.has_color = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Section::Fills => {
                            if level == 2 && lname == "fill" {
                                cur_fill = ParsedFill::default();
                                if is_empty {
                                    book.fills.push(std::mem::take(&mut cur_fill));
                                } else {
                                    in_fill = true;
                                }
                            } else if in_fill {
                                match lname {
                                    "patternFill" => {
                                        for a in e.attributes().flatten() {
                                            if local_attr_name(a.key.as_ref()) == "patternType" {
                                                cur_fill.pattern_type = a.value.into_owned();
                                            }
                                        }
                                    }
                                    "fgColor" => {
                                        cur_fill.fg = RawColor::from_elem(e);
                                        cur_fill.has_fg = true;
                                    }
                                    "bgColor" => {
                                        cur_fill.bg = RawColor::from_elem(e);
                                        cur_fill.has_bg = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Section::Borders => {
                            if level == 2 && lname == "border" {
                                cur_border = ParsedBorder::default();
                                cur_diag_up = false;
                                cur_diag_down = false;
                                cur_side = None;
                                for a in e.attributes().flatten() {
                                    match local_attr_name(a.key.as_ref()) {
                                        "diagonalUp" => cur_diag_up = a.value == "1" || a.value == "true",
                                        "diagonalDown" => cur_diag_down = a.value == "1" || a.value == "true",
                                        _ => {}
                                    }
                                }
                                if is_empty {
                                    book.borders.push(std::mem::take(&mut cur_border));
                                } else {
                                    in_border = true;
                                }
                            } else if in_border && level == 3 {
                                let side_idx = match lname {
                                    "left" => Some(0),
                                    "right" => Some(1),
                                    "top" => Some(2),
                                    "bottom" => Some(3),
                                    "diagonal" => Some(4),
                                    _ => None,
                                };
                                if let Some(s) = side_idx {
                                    let mut style_attr = None;
                                    for a in e.attributes().flatten() {
                                        if local_attr_name(a.key.as_ref()) == "style" {
                                            style_attr = Some(a.value);
                                        }
                                    }
                                    if s < 4 {
                                        let code = style_attr
                                            .as_deref()
                                            .map_or(0, parse_border_style_code);
                                        cur_border.sides[s] = (code, RawColor::default(), false);
                                    } else {
                                        cur_diag_style = style_attr
                                            .map(|v| v.into_owned())
                                            .unwrap_or_default();
                                        cur_diag_color = RawColor::default();
                                        if is_empty
                                            && !cur_diag_style.is_empty()
                                            && cur_diag_style != "none"
                                        {
                                            cur_border.diagonal = Some(crate::style_ext::DiagBorder {
                                                style: std::mem::take(&mut cur_diag_style),
                                                color: [0, 0, 0],
                                                color_theme: None,
                                                up: cur_diag_up,
                                                down: cur_diag_down,
                                            });
                                        }
                                    }
                                    if !is_empty {
                                        cur_side = Some(s);
                                    }
                                }
                            } else if in_border && level == 4 && lname == "color" {
                                if let Some(s) = cur_side {
                                    let col = RawColor::from_elem(e);
                                    if s < 4 {
                                        cur_border.sides[s].1 = col;
                                        cur_border.sides[s].2 = true;
                                    } else {
                                        cur_diag_color = col;
                                    }
                                }
                            }
                        }
                        Section::CellXfs => {
                            if level == 2 && lname == "xf" {
                                cur_xf = ParsedRawXf::default();
                                for a in e.attributes().flatten() {
                                    match local_attr_name(a.key.as_ref()) {
                                        "numFmtId" => {
                                            cur_xf.num_fmt_id = a.value.trim().parse::<u32>().ok();
                                        }
                                        "fontId" => {
                                            cur_xf.font_id = a.value.trim().parse::<u32>().ok();
                                        }
                                        "fillId" => {
                                            cur_xf.fill_id = a.value.trim().parse::<u32>().ok();
                                        }
                                        "borderId" => {
                                            cur_xf.border_id = a.value.trim().parse::<u32>().ok();
                                        }
                                        "quotePrefix" => {
                                            cur_xf.quote_prefix =
                                                a.value == "1" || a.value == "true";
                                        }
                                        _ => {}
                                    }
                                }
                                if is_empty {
                                    book.xfs.push(cur_xf);
                                } else {
                                    in_xf = true;
                                }
                            } else if in_xf && level == 3 {
                                match lname {
                                    "alignment" => {
                                        cur_xf.has_alignment = true;
                                        // Matches calamine::Alignment::default() -> VerticalAlignment::Bottom.
                                        cur_xf.halign = 0;
                                        cur_xf.valign = 3;
                                        cur_xf.wrap = false;
                                        cur_xf.shrink_to_fit = false;
                                        cur_xf.indent = 0;
                                        cur_xf.vertical_text = false;
                                        cur_xf.rotation = 0;
                                        for a in e.attributes().flatten() {
                                            match local_attr_name(a.key.as_ref()) {
                                                "horizontal" => {
                                                    cur_xf.halign = match a.value.as_ref() {
                                                        "left" => 1,
                                                        "center" => 2,
                                                        "right" => 3,
                                                        "centerContinuous" => 4,
                                                        "distributed" => 5,
                                                        _ => 0,
                                                    };
                                                }
                                                "vertical" => {
                                                    cur_xf.valign = match a.value.as_ref() {
                                                        "top" => 1,
                                                        "center" => 2,
                                                        "bottom" => 3,
                                                        "justify" | "distributed" => 0,
                                                        _ => 3,
                                                    };
                                                }
                                                "wrapText" => {
                                                    cur_xf.wrap = parse_ooxml_bool(&a.value);
                                                }
                                                "shrinkToFit" => {
                                                    cur_xf.shrink_to_fit =
                                                        parse_ooxml_bool(&a.value);
                                                }
                                                "indent" => {
                                                    if let Ok(ind) = a.value.trim().parse::<u8>() {
                                                        cur_xf.indent = ind.min(15);
                                                    }
                                                }
                                                "textRotation" => {
                                                    if let Ok(d) = a.value.trim().parse::<u16>() {
                                                        if d == 255 {
                                                            cur_xf.vertical_text = true;
                                                            cur_xf.rotation = 0;
                                                        } else {
                                                            cur_xf.vertical_text = false;
                                                            cur_xf.rotation = if d <= 90 {
                                                                d as i16
                                                            } else {
                                                                90 - d as i16
                                                            };
                                                        }
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    "protection" => {
                                        cur_xf.has_protection = true;
                                        cur_xf.locked = true;
                                        cur_xf.hidden = false;
                                        for a in e.attributes().flatten() {
                                            match local_attr_name(a.key.as_ref()) {
                                                "locked" => {
                                                    cur_xf.locked = parse_ooxml_bool(&a.value);
                                                }
                                                "hidden" => {
                                                    cur_xf.hidden = parse_ooxml_bool(&a.value);
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Section::Dxfs => {
                            if level == 2 && lname == "dxf" {
                                saw_dxf = true;
                            }
                        }
                        Section::Colors => {
                            if level == 2 && lname == "indexedColors" {
                                if !is_empty {
                                    in_indexed_colors = true;
                                    indexed_slot = 0;
                                }
                            } else if in_indexed_colors && level == 3 && lname == "rgbColor" {
                                for a in e.attributes().flatten() {
                                    if local_attr_name(a.key.as_ref()) == "rgb" {
                                        if let Some((_, c)) = parse_hex_argb(&a.value) {
                                            if indexed_slot < book.indexed_palette.len() {
                                                book.indexed_palette[indexed_slot] = c;
                                            }
                                        }
                                    }
                                }
                                indexed_slot += 1;
                            }
                        }
                        Section::NumFmts | Section::None | Section::Other => {}
                    }
                }
                Event::End(e) => {
                    depth = depth.checked_sub(1).context("xl/styles.xml 标签不匹配")?;
                    let tag = e.local_name();
                    let lname = tag.as_ref();
                    if depth == 1 {
                        if section == Section::Dxfs {
                            dxfs_end = reader.buffer_position() as usize;
                        }
                        section = Section::None;
                    } else if depth == 2 {
                        match section {
                            Section::Fonts if in_font && lname == "font" => {
                                book.fonts.push(std::mem::take(&mut cur_font));
                                in_font = false;
                            }
                            Section::Fills if in_fill && lname == "fill" => {
                                book.fills.push(std::mem::take(&mut cur_fill));
                                in_fill = false;
                            }
                            Section::Borders if in_border && lname == "border" => {
                                book.borders.push(std::mem::take(&mut cur_border));
                                in_border = false;
                                cur_side = None;
                            }
                            Section::CellXfs if in_xf && lname == "xf" => {
                                book.xfs.push(cur_xf);
                                in_xf = false;
                            }
                            Section::Colors if in_indexed_colors && lname == "indexedColors" => {
                                in_indexed_colors = false;
                            }
                            _ => {}
                        }
                    } else if depth == 3 && section == Section::Borders && in_border {
                        if cur_side == Some(4) && lname == "diagonal" {
                            if !cur_diag_style.is_empty() && cur_diag_style != "none" {
                                cur_border.diagonal = Some(crate::style_ext::DiagBorder {
                                    style: std::mem::take(&mut cur_diag_style),
                                    color: cur_diag_color.rgb.map_or([0, 0, 0], |(_, c)| c),
                                    color_theme: cur_diag_color
                                        .theme
                                        .map(|i| (i, cur_diag_color.tint_f32())),
                                    up: cur_diag_up,
                                    down: cur_diag_down,
                                });
                            }
                        }
                        cur_side = None;
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        ensure!(depth == 0, "xl/styles.xml 未正常闭合");
        if saw_dxf && dxfs_end > dxfs_start {
            book.dxfs = crate::cf::parse_dxfs_with_palettes(
                &styles_xml[dxfs_start..dxfs_end],
                &book.theme_palette,
                &book.indexed_palette,
            );
        }
        Ok(book)
    }
}

pub(super) fn read_theme_xml_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Option<String> {
    crate::style_theme::read_theme_xml_from_zip(zip, None)
}

pub(super) fn parse_styles_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<ParsedStylesBook> {
    parse_styles_from_zip_with_parts(zip, None, None)
}

fn parse_styles_from_zip_with_parts<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    styles_part: Option<&str>,
    theme_part: Option<&str>,
) -> Result<ParsedStylesBook> {
    let theme_xml = crate::style_theme::read_theme_xml_from_zip(zip, theme_part);
    let resolved_styles = styles_part
        .and_then(|part| {
            if zip.index_for_name(part).is_some() {
                Some(part.to_owned())
            } else {
                zip.file_names()
                    .flatten()
                    .find(|n| n.eq_ignore_ascii_case(part))
                    .map(|n| n.into_owned())
            }
        })
        .or_else(|| {
            if zip.index_for_name("xl/styles.xml").is_some() {
                Some("xl/styles.xml".to_owned())
            } else {
                zip.file_names()
                    .flatten()
                    .find(|n| n.eq_ignore_ascii_case("xl/styles.xml"))
                    .map(|n| n.into_owned())
            }
        });
    let styles_xml = match resolved_styles.as_deref() {
        Some(part) => xml_part(zip, part)?,
        None => String::new(),
    };
    ParsedStylesBook::parse_xml(&styles_xml, theme_xml.as_deref())
}

pub(super) struct Header {
    date_system: crate::DateSystem,
    rich_errors: HashMap<u32, crate::formula::ErrKind>,
    dynamic: std::collections::HashSet<u32>,
    pub names: Vec<String>,
    types: Vec<calamine::SheetType>,
    pub parsed_styles: ParsedStylesBook,
}

#[derive(Default)]
pub(super) struct WorkbookMetadata {
    pub xml: String,
    pub targets: HashMap<String, String>,
    pub header: Option<Header>,
}

pub(super) fn workbook_metadata<R: Read + Seek>(
    src: &mut zip::ZipArchive<R>,
) -> Result<WorkbookMetadata> {
    let read = |zip: &mut zip::ZipArchive<R>, name: &str| -> Result<Option<Vec<u8>>> {
        let Some(index) = zip.index_for_name(name) else { return Ok(None) };
        let mut entry = zip.by_index(index)?;
        let bytes = crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_META_PART_BYTES)?;
        Ok(Some(bytes))
    };
    let Some(bytes) = read(src, "xl/workbook.xml")? else {
        return Ok(WorkbookMetadata::default());
    };
    let xml = decode_xml_part(bytes, "xl/workbook.xml").unwrap_or_default();
    let rels = read(src, "xl/_rels/workbook.xml.rels")?;
    let rels_text = rels
        .as_deref()
        .map(|b| decode_xml_part(b.to_vec(), "xl/_rels/workbook.xml.rels").unwrap_or_default());
    let targets = crate::patch::sheet_targets_xml(Some(&xml), rels_text.as_deref());
    let header = header(src, &targets, &xml, rels_text.as_deref())?;
    Ok(WorkbookMetadata { xml, targets, header })
}

fn dynamic_indices_generic<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    rels: &str,
) -> Result<std::collections::HashSet<u32>> {
    const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const XDA: &str = "http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray";
    const REL: &str =
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata";
    const RELS: &str = "xl/_rels/workbook.xml.rels";

    let mut result = std::collections::HashSet::new();
    let relationships = roxmltree::Document::parse(rels)?;
    let Some(target) = relationships
        .root_element()
        .children()
        .find(|r| r.attribute("Type") == Some(REL) && r.attribute("TargetMode") != Some("External"))
        .and_then(|r| r.attribute("Target"))
    else {
        return Ok(result);
    };
    let body = super::read_zip_text(zip, &crate::fixups::resolve_target(RELS, target))?;
    let doc = roxmltree::Document::parse(&body)?;
    let root = doc.root_element();
    let child = |n| root.children().find(|e| e.has_tag_name((NS, n)));
    let (Some(types), Some(cells)) = (child("metadataTypes"), child("cellMetadata")) else {
        return Ok(result);
    };
    let Some(t) = types
        .children()
        .filter(|n| n.has_tag_name((NS, "metadataType")))
        .position(|n| n.attribute("name") == Some("XLDAPR"))
    else {
        return Ok(result);
    };
    let dynamic: std::collections::HashSet<_> = root
        .children()
        .filter(|n| n.has_tag_name((NS, "futureMetadata")) && n.attribute("name") == Some("XLDAPR"))
        .flat_map(|n| n.children().filter(|n| n.has_tag_name((NS, "bk"))))
        .enumerate()
        .filter(|(_, n)| {
            n.descendants().any(|p| {
                p.has_tag_name((XDA, "dynamicArrayProperties"))
                    && matches!(p.attribute("fDynamic"), Some("1" | "true"))
            })
        })
        .map(|(i, _)| i)
        .collect();
    for (i, block) in cells
        .children()
        .filter(|n| n.has_tag_name((NS, "bk")))
        .enumerate()
    {
        if block.children().any(|r| {
            r.has_tag_name((NS, "rc"))
                && r.attribute("t").and_then(|a| a.parse().ok()) == Some(t + 1)
                && r.attribute("v")
                    .and_then(|a| a.parse::<usize>().ok())
                    .is_some_and(|v| dynamic.contains(&v))
        }) {
            result.insert(u32::try_from(i + 1)?);
        }
    }
    Ok(result)
}

/// Direct single-pass OOXML header & style loader: parses `xl/workbook.xml`,
/// `xl/_rels/workbook.xml.rels`, `xl/theme/*.xml` and `xl/styles.xml` directly from
/// the opened ZIP archive without constructing a synthetic in-memory ZIP for `calamine`.
pub(super) fn header<R: Read + Seek>(
    src: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
    workbook: &str,
    rels_text: Option<&str>,
) -> Result<Option<Header>> {
    if targets.is_empty() || !targets.values().any(|p| src.index_for_name(p).is_some()) {
        return Ok(None);
    }
    let Some(rels_str) = rels_text else {
        return Ok(None);
    };

    // Parse workbook.xml.rels -> relationship Id -> Type, plus styles/theme targets
    let mut rel_types: HashMap<String, String> = HashMap::new();
    let mut styles_part: Option<String> = None;
    let mut theme_part: Option<String> = None;
    {
        let mut r = Reader::from_str(rels_str);
        loop {
            match r.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e))
                    if e.local_name().as_ref() == "Relationship" =>
                {
                    let mut id = None;
                    let mut typ = None;
                    let mut target = None;
                    let mut external = false;
                    for a in e.attributes().flatten() {
                        match local_attr_name(a.key.as_ref()) {
                            "Id" => id = Some(a.value.into_owned()),
                            "Type" => typ = Some(a.value.into_owned()),
                            "Target" => target = Some(crate::model::xml_unescape(&a.value)),
                            "TargetMode" => external = a.value.eq_ignore_ascii_case("External"),
                            _ => {}
                        }
                    }
                    if !external {
                        if let (Some(typ_ref), Some(target)) = (typ.as_deref(), target.as_deref()) {
                            if styles_part.is_none() && typ_ref.ends_with("/styles") {
                                styles_part = Some(crate::fixups::resolve_target(
                                    "xl/_rels/workbook.xml.rels",
                                    target,
                                ));
                            } else if theme_part.is_none() && typ_ref.ends_with("/theme") {
                                theme_part = Some(crate::fixups::resolve_target(
                                    "xl/_rels/workbook.xml.rels",
                                    target,
                                ));
                            }
                        }
                        if let (Some(id), Some(typ)) = (id, typ) {
                            rel_types.insert(id, typ);
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => return Ok(None),
                _ => {}
            }
        }
    }

    // Parse workbook.xml -> sheet names + SheetType in document order
    let mut names = Vec::new();
    let mut types = Vec::new();
    {
        let mut r = Reader::from_str(workbook);
        loop {
            match r.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e))
                    if e.local_name().as_ref() == "sheet" =>
                {
                    let mut name: Option<String> = None;
                    let mut rel_id: Option<String> = None;
                    let mut valid_state = true;
                    for a in e.attributes().flatten() {
                        match local_attr_name(a.key.as_ref()) {
                            "name" => name = Some(crate::model::xml_unescape(&a.value)),
                            "id" => rel_id = Some(a.value.into_owned()),
                            "state" => {
                                valid_state =
                                    matches!(a.value.as_ref(), "visible" | "hidden" | "veryHidden");
                            }
                            _ => {}
                        }
                    }
                    if !valid_state {
                        return Ok(None);
                    }
                    let (Some(name), Some(rid)) = (name, rel_id) else {
                        return Ok(None);
                    };
                    let Some(rel_type) = rel_types.get(&rid) else {
                        return Ok(None);
                    };
                    let typ = match rel_type.rsplit('/').next() {
                        Some("worksheet") => calamine::SheetType::WorkSheet,
                        Some("chartsheet") => calamine::SheetType::ChartSheet,
                        Some("dialogsheet") => calamine::SheetType::DialogSheet,
                        _ => return Ok(None),
                    };
                    names.push(name);
                    types.push(typ);
                }
                Ok(Event::Eof) => break,
                Err(_) => return Ok(None),
                _ => {}
            }
        }
    }

    if names.is_empty() || names.iter().any(|n| !targets.contains_key(n)) {
        return Ok(None);
    }

    let parsed_styles =
        parse_styles_from_zip_with_parts(src, styles_part.as_deref(), theme_part.as_deref())?;
    let dynamic = if rels_str.contains("sheetMetadata") {
        dynamic_indices_generic(src, rels_str)?
    } else {
        Default::default()
    };
    let rich_errors = super::rich_errors::read_indices(src, rels_str)?;
    Ok(Some(Header {
        rich_errors,
        date_system: if crate::patch::date1904_xml(workbook) { crate::DateSystem::D1904 } else { crate::DateSystem::D1900 },
        dynamic,
        names,
        types,
        parsed_styles,
    }))
}

/// Concurrent lock-free XF -> StyleTable ID resolver.
/// Only interns XFs actually referenced by worksheet cells/rows/cols, preserving
/// exact `StyleTable` and `StyleMap` uniqueness semantics while eliminating `Loaded::xfs`.
pub(super) struct StyleLookup<'a> {
    cache: Vec<AtomicU16>,
    /// 0 = unset, 1 = canonical raw XF for its modeled style ID, 2 = non-canonical duplicate XF.
    canonical_cache: Vec<AtomicU8>,
    inner: Mutex<(crate::style::StyleTable, HashMap<u16, u16>, HashMap<u16, u16>)>,
    parsed: &'a ParsedStylesBook,
}

impl<'a> StyleLookup<'a> {
    pub(super) fn new(
        mut styles: crate::style::StyleTable,
        ids: HashMap<u16, u16>,
        parsed: &'a ParsedStylesBook,
    ) -> Self {
        styles.set_fill_palette(&parsed.theme_palette, parsed.indexed_palette);
        styles.set_implicit_display_font(&parsed.resolve_xf(0).0);
        let cap = parsed.xf_count().saturating_add(16).max(64);
        let cache: Vec<AtomicU16> = (0..cap).map(|_| AtomicU16::new(u16::MAX)).collect();
        let canonical_cache: Vec<AtomicU8> = (0..cap).map(|_| AtomicU8::new(0)).collect();
        let mut canonical_xf: HashMap<u16, u16> = HashMap::new();
        let mut sorted_ids: Vec<(u16, u16)> = ids.iter().map(|(&xf, &id)| (xf, id)).collect();
        sorted_ids.sort_unstable_by_key(|&(xf, _)| xf);
        for (xf, id) in sorted_ids {
            let canon = *canonical_xf.entry(id).or_insert(xf);
            let is_non_canon = canon != xf;
            if let Some(cslot) = canonical_cache.get(xf as usize) {
                cslot.store(if is_non_canon { 2 } else { 1 }, Ordering::Relaxed);
            }
            if let Some(slot) = cache.get(xf as usize) {
                slot.store(id, Ordering::Relaxed);
            }
        }
        Self {
            cache,
            canonical_cache,
            inner: Mutex::new((styles, ids, canonical_xf)),
            parsed,
        }
    }

    /// Resolve `raw_xf -> (modeled_style_id, is_non_canonical_raw_xf)`.
    #[inline]
    pub(super) fn resolve_with_flag(&self, xf: u16) -> (u16, bool) {
        if let Some(slot) = self.cache.get(xf as usize) {
            let id = slot.load(Ordering::Acquire);
            if id != u16::MAX {
                let flag = self.canonical_cache[xf as usize].load(Ordering::Relaxed);
                if flag != 0 {
                    return (id, flag == 2);
                }
            }
        }
        self.resolve_slow(xf)
    }

    #[cold]
    fn resolve_slow(&self, xf: u16) -> (u16, bool) {
        let mut guard = self.inner.lock().unwrap();
        let (styles, ids, canonical_xf) = &mut *guard;
        let id = *ids.entry(xf).or_insert_with(|| self.parsed.intern_xf(styles, xf));
        let canon = *canonical_xf.entry(id).or_insert(xf);
        let is_non_canon = canon != xf;
        if let Some(cslot) = self.canonical_cache.get(xf as usize) {
            cslot.store(if is_non_canon { 2 } else { 1 }, Ordering::Relaxed);
        }
        if let Some(slot) = self.cache.get(xf as usize) {
            slot.store(id, Ordering::Release);
        }
        (id, is_non_canon)
    }

    pub(super) fn into_inner(self) -> (crate::style::StyleTable, HashMap<u16, u16>, HashMap<u16, u16>) {
        self.inner.into_inner().unwrap()
    }
}

#[derive(Default)]
struct Strings {
    date_system: crate::DateSystem,
    rich_errors: HashMap<u32, crate::formula::ErrKind>,
    dynamic: std::collections::HashSet<u32>,
    text: TextPool,
    rich: HashMap<usize, Vec<RichRun>>,
}

// Values are decoded directly into `Arc<str>` entries so concurrent worksheet
// workers share string handles in O(1) with zero slab copies and zero atomics.
#[derive(Default)]
struct TextPool {
    items: Vec<Arc<str>>,
    unpaired: HashMap<usize, crate::model::CellText>,
}

impl TextPool {
    fn reserve(&mut self, additional: usize) {
        self.items.reserve(additional);
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    fn push(&mut self, text: String) {
        self.items.push(Arc::from(text));
    }

    fn push_text(&mut self, text: crate::model::CellText) {
        self.items.push(Arc::clone(&text));
        if text.unpaired_units().is_some() {
            self.unpaired.insert(self.items.len() - 1, text);
        }
    }

    fn value(&self, id: usize) -> Option<Value> {
        if !self.unpaired.is_empty() && let Some(text) = self.unpaired.get(&id) {
            return Some(Value::Text(text.clone()));
        }
        self.items.get(id).map(|s| Value::text(Arc::clone(s)))
    }

    fn prepare_shared(&mut self) {}

    #[cfg(test)]
    fn get(&self, id: usize) -> Option<&str> {
        self.items.get(id).map(AsRef::as_ref)
    }
}

fn attr<'a>(e: &'a BytesStart<'a>, name: &str) -> Option<Cow<'a, str>> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == name)
        .map(|a| a.value)
}

// _x005F_x0041_ is the literal text "_x0041_". Decode escapes exactly once.
fn office_cell_text(s: &str) -> crate::model::CellText {
    if !s.contains("_x") { return s.into(); }
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("_x") {
        out.extend(rest[..pos].encode_utf16());
        rest = &rest[pos..];
        let escaped = rest.as_bytes().get(..7).filter(|b| b[6] == b'_')
            .and_then(|b| std::str::from_utf8(&b[2..6]).ok())
            .filter(|s| s.bytes().all(|c| c.is_ascii_hexdigit()))
            .and_then(|s| u16::from_str_radix(s, 16).ok());
        if let Some(unit) = escaped {
            out.push(unit);
            rest = &rest[7..];
        } else {
            out.push(u16::from(b'_'));
            rest = &rest[1..];
        }
    }
    out.extend(rest.encode_utf16());
    crate::model::CellText::from_utf16_uninterned(out)
}

fn content<'a>(r: &mut Reader<&'a [u8]>) -> Result<Cow<'a, str>> {
    crate::xml_scope::simple_text(|| r.read_event())
}

/// Keep the part root's bindings when an element is decoded out of its original
/// byte stream. Unqualified legacy parts keep their unbound default namespace.
#[derive(Clone, Default)]
pub(crate) struct PartNamespace {
    bindings: NamespaceResolver,
    root_uri: String,
}

impl PartNamespace {
    fn uri(&self, tag: &BytesStart<'_>) -> Result<Cow<'_, str>> {
        match self.bindings.resolve_element(tag.name()).0 {
            ResolveResult::Bound(ns) => Ok(quick_xml::escape::unescape(ns.into_inner())?),
            ResolveResult::Unbound => Ok(Cow::Borrowed("")),
            ResolveResult::Unknown(p) => anyhow::bail!("未声明的 XML 前缀 {p}"),
        }
    }

    pub(crate) fn set_root(&mut self, tag: &BytesStart<'_>) -> Result<()> {
        self.bindings.push(tag)?;
        self.root_uri = self.uri(tag)?.into_owned();
        Ok(())
    }

    pub(crate) fn includes(&mut self, tag: &BytesStart<'_>) -> Result<bool> {
        self.enter(tag, false)
    }

    /// A native start with keep set holds this binding until its matching end.
    pub(crate) fn enter(&mut self, tag: &BytesStart<'_>, keep: bool) -> Result<bool> {
        self.bindings.push(tag)?;
        let native = self.uri(tag)? == self.root_uri.as_str();
        if !native || !keep {
            self.bindings.pop();
        }
        Ok(native)
    }

    pub(crate) fn leave(&mut self) {
        self.bindings.pop();
    }
}

#[derive(Default)]
pub(super) struct WorksheetGrid {
    part: PartNamespace,
    row_name: String,
}

impl WorksheetGrid {
    pub(super) fn set_root(&mut self, root: &BytesStart<'_>) -> Result<()> {
        self.part.set_root(root)
    }

    pub(super) fn open(&mut self, tag: &BytesStart<'_>, empty: bool) -> Result<bool> {
        if !self.part.enter(tag, !empty)? {
            return Ok(false);
        }
        let name = tag.name();
        let prefix = name.as_ref().strip_suffix("sheetData").context("工作表网格标签无效")?;
        self.row_name = format!("{prefix}row");
        Ok(true)
    }

    pub(super) fn close(&mut self) {
        self.part.leave();
    }

    // The scanner already found the exact opening tag. The ordinary row uses
    // the grid's prefix with no rebinding: no UTF-8 conversion or attribute pass.
    pub(super) fn native_row(&mut self, raw: &[u8], name_len: usize) -> Result<bool> {
        let start = &raw[1..raw.len() - 1];
        if name_len == self.row_name.len() && start.starts_with(self.row_name.as_bytes()) {
            let attrs = &start[name_len..];
            if !attrs.contains(&b'x') || !attrs.windows(5).any(|w| w == b"xmlns") {
                return Ok(true);
            }
        }
        let body = start.strip_suffix(b"/").unwrap_or(start);
        self.part.includes(&BytesStart::from_content(std::str::from_utf8(body)?, name_len))
    }
}

fn string_item(
    r: &mut Reader<&[u8]>,
    item: &BytesStart<'_>,
    scope: &mut PartNamespace,
) -> Result<(crate::model::CellText, Vec<RichRun>)> {
    // The record scanner already checked this item's URI. Its local bindings
    // remain in effect through the matching </si> consumed in string_item_with.
    scope.bindings.push(item)?;
    string_item_with(r, None, Some(scope))
}

fn string_item_with(
    r: &mut Reader<&[u8]>,
    mut text_interner: Option<&mut stream::FastTextInterner<'_>>,
    mut scope: Option<&mut PartNamespace>,
) -> Result<(crate::model::CellText, Vec<RichRun>)> {
    let mut first: Option<crate::model::CellText> = None;
    let mut text: Option<crate::cell_text::CellTextBuffer> = None;
    let mut runs = Vec::new();
    let mut run: Option<RichRun> = None;
    let mut in_props = false;
    loop {
        let event = r.read_event()?;
        if matches!(event, Event::End(_)) && let Some(ns) = scope.as_deref_mut() {
            ns.leave();
        }
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let tag = e.local_name();
                let empty = matches!(event, Event::Empty(_));
                if let Some(ns) = scope.as_deref_mut() {
                    // t and rPh consume their own end tags below. Neither an
                    // extension nor a nested item can finish the outer string.
                    let keep = !empty && !matches!(tag.as_ref(), "t" | "rPh");
                    if matches!(tag.as_ref(), "si" | "is") || !ns.enter(e, keep)? {
                        if !empty {
                            r.read_to_end(e.name())?;
                        }
                        continue;
                    }
                }
                match tag.as_ref() {
                    "r" if !empty => run = Some(RichRun::plain("")),
                    "rPr" if !empty => in_props = true,
                    "rPh" if !empty => {
                        r.read_to_end(e.name())?;
                    }
                    "t" if !empty => {
                        let value = content(r)?;
                        let preserve = attr(e, "xml:space").as_deref() == Some("preserve");
                        let slice = if preserve {
                            &value
                        } else {
                            value.trim_matches([' ', '\t', '\r', '\n'])
                        };
                        let value = if text.is_none() && first.is_none() {
                            match text_interner.as_deref_mut() {
                                Some(ti) => ti.intern_office(slice),
                                None => office_cell_text(slice),
                            }
                        } else {
                            office_cell_text(slice)
                        };
                        if let Some(run) = &mut run {
                            run.text.push_str(&value);
                        }
                        if let Some(buf) = &mut text {
                            buf.push(&value);
                        } else if let Some(prev) = first.take() {
                            let mut buf = crate::cell_text::CellTextBuffer::default();
                            buf.push(&prev);
                            buf.push(&value);
                            text = Some(buf);
                        } else {
                            first = Some(value);
                        }
                    }
                    prop if in_props => {
                        if let Some(run) = &mut run {
                            let val = attr(e, "val");
                            let on = !matches!(val.as_deref(), Some("0" | "false"));
                            match prop {
                                "b" => run.bold = on,
                                "i" => run.italic = on,
                                "u" => {
                                    run.underline =
                                        !matches!(val.as_deref(), Some("none" | "0" | "false"));
                                }
                                "strike" => run.strikethrough = on,
                                "vertAlign" => {
                                    run.vert_align = match val.as_deref() {
                                        Some("superscript") => 1,
                                        Some("subscript") => 2,
                                        _ => 0,
                                    };
                                }
                                "rFont" => run.font = val.map(|v| crate::model::xml_unescape(&v)),
                                "sz" => run.size = val.and_then(|v| v.parse().ok()),
                                "color" => {
                                    run.color = attr(e, "rgb").and_then(|v| {
                                        let rgb = v.get(v.len().checked_sub(6)?..)?;
                                        let v = u32::from_str_radix(rgb, 16).ok()?;
                                        Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
                                    })
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                "si" | "is" => {
                    if runs.iter().all(RichRun::is_plain) {
                        runs.clear();
                    }
                    let out = if let Some(buf) = text {
                        let combined = buf.finish_uninterned();
                        match text_interner {
                            Some(ti) => ti.intern_cell_text(combined),
                            None => combined,
                        }
                    } else if let Some(one) = first {
                        one
                    } else {
                        crate::model::CellText::default()
                    };
                    return Ok((out, runs));
                }
                "r" => {
                    if let Some(run) = run.take() {
                        runs.push(run);
                    }
                }
                "rPr" => in_props = false,
                _ => {}
            },
            Event::Eof => anyhow::bail!("字符串元素未正常结束"),
            _ => {}
        }
    }
}

pub(super) fn xml_part<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    part: &str,
) -> Result<String> {
    let mut entry = zip
        .by_name(part)
        .with_context(|| format!("缺少部件 {part}"))?;
    let cap = if part.starts_with("xl/worksheets/") || part == "xl/sharedStrings.xml" {
        crate::fixups::MAX_SHEET_PART_BYTES
    } else {
        crate::fixups::MAX_META_PART_BYTES
    };
    let bytes = crate::fixups::read_zip_entry_limited(&mut entry, cap)?;
    decode_xml_part(bytes, part)
}

pub(super) fn utf16_encoding(bytes: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(b"<\0") {
        Some(encoding_rs::UTF_16LE)
    } else if bytes.starts_with(&[0xfe, 0xff]) || bytes.starts_with(b"\0<") {
        Some(encoding_rs::UTF_16BE)
    } else {
        None
    }
}

pub(super) fn decode_xml_part(bytes: Vec<u8>, part: &str) -> Result<String> {
    if let Some(encoding) = utf16_encoding(&bytes) {
        let (s, _, invalid) = encoding.decode(&bytes);
        ensure!(!invalid, "{part}: UTF-16 编码错误");
        let mut xml = s.into_owned();
        // Saving a modified part emits UTF-8 bytes. Its declaration must describe
        // those bytes even when the original XML was UTF-16LE/BE.
        if xml.starts_with("<?xml") {
            let mut reader = Reader::from_str(&xml);
            if let Event::Decl(decl) = reader.read_event()? {
                let version = decl.version()?;
                let standalone = decl.standalone().transpose()?;
                let decl = quick_xml::events::BytesDecl::new(
                    &version,
                    Some("UTF-8"),
                    standalone.as_deref(),
                );
                let mut writer = quick_xml::Writer::new(Vec::new());
                writer.write_event(Event::Decl(decl))?;
                let end = reader.buffer_position() as usize;
                xml.replace_range(..end, std::str::from_utf8(&writer.into_inner())?);
            }
        }
        return match crate::xml_legal::clean(xml.as_bytes()) {
            std::borrow::Cow::Owned(legal) => Ok(String::from_utf8(legal)?),
            std::borrow::Cow::Borrowed(_) => Ok(xml),
        };
    }
    let bytes = match crate::xml_legal::clean(&bytes) {
        std::borrow::Cow::Owned(legal) => legal,
        std::borrow::Cow::Borrowed(_) => bytes,
    };
    Ok(String::from_utf8(bytes).with_context(|| format!("{part}: 工作表 XML 编码无效"))?)
}

fn strings<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Result<Strings> {
    let mut table = Strings::default();
    if zip.index_for_name("xl/sharedStrings.xml").is_none() {
        return Ok(table);
    }
    let part = "xl/sharedStrings.xml";
    super::delta::stream::xml_input(zip.by_name(part)?, part, |input| {
        stream::string_table(input, &mut table)
    })?;
    table.text.prepare_shared();
    Ok(table)
}

#[derive(Default)]
pub(super) struct RowLayout {
    pub row_heights: Vec<(u32, f32)>,
    pub auto_row_heights: Vec<u32>,
    pub hidden_rows: Vec<u32>,
    pub row_levels: Vec<(u32, u8)>,
    pub row_xfs: Vec<(u32, u32)>,
}

impl RowLayout {
    pub(super) fn extend(&mut self, other: Self) {
        self.row_heights.extend(other.row_heights);
        self.auto_row_heights.extend(other.auto_row_heights);
        self.hidden_rows.extend(other.hidden_rows);
        self.row_levels.extend(other.row_levels);
        self.row_xfs.extend(other.row_xfs);
    }

    fn apply_to(&mut self, layout: &mut crate::merges::SheetLayout) {
        layout.row_heights.append(&mut self.row_heights);
        layout.auto_row_heights.append(&mut self.auto_row_heights);
        layout.hidden_rows.append(&mut self.hidden_rows);
        layout.row_levels.append(&mut self.row_levels);
        layout.row_xfs.append(&mut self.row_xfs);
    }
}

pub(super) struct Loaded {
    pub sheet: Sheet,
    pub dirty_formulas: Vec<(u32, u32)>,
    pub full_calc_on_load: bool,
    pub xfs: Vec<(u32, u32, u16)>,
    pub row_layout: RowLayout,
    pub layout: Option<crate::merges::SheetLayout>,
    pub diag: LoadDiag,
    pub all_rows_clean: bool,
    pub clean_shell: Option<Arc<str>>,
    pub sst_arcs: Option<Arc<[Arc<str>]>>,
    pub non_canonical_xfs: crate::store::CellStyles,
}

pub(super) enum ParsedCell {
    Plain(Cell),
    Shared {
        value: Value,
        template: Arc<crate::refs::SharedFormulaTemplate>,
        dr: i32,
        dc: i32,
    },
}

#[derive(Clone)]
pub(super) struct MasterSpec {
    pub(super) pos: (u32, u32),
    pub(super) rect: (u32, u32, u32, u32),
    pub(super) template: Arc<crate::refs::SharedFormulaTemplate>,
}

impl MasterSpec {
    pub(super) fn new(pos: (u32, u32), rect: (u32, u32, u32, u32), master_ooxml: &str) -> Self {
        Self {
            pos,
            rect,
            template: Arc::new(crate::refs::SharedFormulaTemplate::compile(master_ooxml)),
        }
    }
}

#[derive(Default)]
pub(super) struct SharedMasters {
    pub(super) map: HashMap<u32, MasterSpec>,
}

#[derive(Default)]
struct Formulas {
    masters: HashMap<u32, MasterSpec>,
    cached_masters: HashMap<u32, MasterSpec>,
    children: Vec<((u32, u32), u32)>,
}

fn formula_range(s: &str) -> Result<(u32, u32, u32, u32)> {
    let (a, b) = s.split_once(':').unwrap_or((s, s));
    let coord = |s: &str| {
        if s.contains('$') {
            crate::sparse::parse_ref(&s.replace('$', ""))
        } else {
            crate::sparse::parse_ref(s)
        }
        .filter(|&(r, c)| r < crate::sync::MAX_ROWS && c < crate::sync::MAX_COLS)
    };
    let (r, c) = coord(a).context("公式区域起点无效")?;
    let (rr, cc) = coord(b).context("公式区域终点无效")?;
    Ok((r.min(rr), c.min(cc), r.max(rr), c.max(cc)))
}

#[inline]
fn translate_shared_child_with_buf(
    master_entry: &MasterSpec,
    pos: (u32, u32),
    buf: &mut String,
) -> Result<Arc<str>> {
    let rect = master_entry.rect;
    ensure!(
        (rect.0..=rect.2).contains(&pos.0) && (rect.1..=rect.3).contains(&pos.1),
        "共享公式子单元格在声明范围外"
    );
    Ok(master_entry.template.render_arc(
        i64::from(pos.0) - i64::from(master_entry.pos.0),
        i64::from(pos.1) - i64::from(master_entry.pos.1),
        buf,
    ))
}

#[inline]
fn translate_shared_child(
    master_entry: &MasterSpec,
    pos: (u32, u32),
    _sheet_name: &str,
) -> Result<Arc<str>> {
    thread_local! {
        static SCRATCH: std::cell::RefCell<String> = std::cell::RefCell::new(String::with_capacity(128));
    }
    SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        translate_shared_child_with_buf(master_entry, pos, &mut buf)
    })
}

fn typed_scalar(
    typ: &str,
    raw: &str,
    table: &Strings,
    sheet: &mut Sheet,
    pos: (u32, u32),
    text_interner: Option<&mut stream::FastTextInterner<'_>>,
) -> Result<Value> {
    match typ {
        "n" => Ok(Value::Number(fast_parse_f64(raw)?)),
        "d" => Ok(match super::iso_date_value(raw, table.date_system) {
            Value::Text(ct) => Value::Text(match text_interner {
                Some(ti) => ti.intern_cell_text(ct),
                None => ct,
            }),
            other => other,
        }),
        "s" => {
            let id = raw.trim().parse().context("无效共享字符串序号")?;
            let value = table.text.value(id).context("缺少共享字符串")?;
            if let Some(runs) = table.rich.get(&id) {
                sheet.rich.insert(pos, runs.clone());
            }
            Ok(value)
        }
        "b" => match raw.trim() {
            "" => Ok(Value::Empty),
            v if v == "1" || v.eq_ignore_ascii_case("true") => Ok(Value::Bool(true)),
            v if v == "0" || v.eq_ignore_ascii_case("false") => Ok(Value::Bool(false)),
            _ => anyhow::bail!("无效布尔值 {raw}"),
        },
        "e" if let Some(kind) = crate::formula::ErrKind::from_text(raw) => Ok(Value::Error(kind)),
        "e" => {
            let error = raw.parse().map_err(|_| anyhow::anyhow!("无效错误值 {raw}"))?;
            Ok(super::data_to_value(&calamine::Data::Error(error), table.date_system))
        }
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
fn cell(
    r: &mut Reader<&[u8]>,
    dst: &mut Loaded,
    table: &Strings,
    formulas: &mut Formulas,
    shared_masters: Option<&RwLock<SharedMasters>>,
    pos: (u32, u32),
    typ: &str,
    dynamic: bool,
    mut text_interner: Option<&mut stream::FastTextInterner<'_>>,
) -> Result<ParsedCell> {
    let mut value = Value::Empty;
    let mut formula = None;
    let mut shared_tpl: Option<(Arc<crate::refs::SharedFormulaTemplate>, i32, i32)> = None;
    let mut saw_formula = false;
    let mut saw_cached_value = false;
    let mut invalid_scalar = None;
    loop {
        let ev = r.read_event()?;
        match &ev {
            Event::Start(e) | Event::Empty(e) => {
                let empty = matches!(ev, Event::Empty(_));
                match e.local_name().as_ref() {
                    "v" => {
                        let v = if empty {
                            Cow::Borrowed("")
                        } else {
                            content(r)?
                        };
                        // An explicitly cached empty string is a real result.
                        // A missing <v>, or an empty numeric/boolean/error value, is not.
                        saw_cached_value = typ == "str" || !v.trim().is_empty();
                        value = match typ {
                            "inlineStr" | "is" => continue,
                            "str" => Value::Text(match text_interner.as_deref_mut() {
                                Some(ti) => ti.intern_office(&v),
                                None => office_cell_text(&v),
                            }),
                            _ if v.is_empty() => Value::Empty,
                            "b" | "d" | "e" | "n" | "s" => {
                                typed_scalar(typ, &v, table, &mut dst.sheet, pos, text_interner.as_deref_mut())
                                    .unwrap_or_else(|error| {
                                        invalid_scalar = Some(error);
                                        Value::Empty
                                    })
                            }
                            "" => fast_parse_f64(&v)
                                .map(Value::Number)
                                .unwrap_or_else(|_| {
                                    if saw_formula {
                                        Value::Text(crate::model::CellText::default())
                                    } else {
                                        Value::Text(match text_interner.as_deref_mut() {
                                            Some(ti) => ti.intern_raw(&v),
                                            None => v.as_ref().into(),
                                        })
                                    }
                                }),
                            _ => anyhow::bail!("无法识别的单元格类型 {typ}"),
                        };
                    }
                    "is" => {
                        let (text, runs) = if empty {
                            Default::default()
                        } else {
                            string_item_with(r, text_interner.as_deref_mut(), None)?
                        };
                        value = Value::Text(text);
                        if !runs.is_empty() {
                            dst.sheet.rich.insert(pos, runs);
                        }
                    }
                    "f" => {
                        saw_formula = true;
                        let f = if empty {
                            Cow::Borrowed("")
                        } else {
                            content(r)?
                        };
                        let formula_type = attr(e, "t");
                        let flag = |name| attr(e, name)
                            .is_some_and(|v| !matches!(v.trim(), "0" | "false"));
                        if flag("ca") || (formula_type.as_deref() == Some("array") && flag("aca")) {
                            // Shared formulas still represent individual cells. Array and
                            // data-table results can have dependents on a cached tail cell.
                            match formula_type.as_deref() {
                                Some("shared") => dst.dirty_formulas.push(pos),
                                Some("normal") | None if !f.is_empty() => dst.dirty_formulas.push(pos),
                                _ => dst.full_calc_on_load = true,
                            }
                        }
                        match formula_type.as_deref() {
                            Some("shared") => {
                                let si = attr(e, "si").context("共享公式没有 si")?.parse()?;
                                if let Some(range) = attr(e, "ref") {
                                    let rect = formula_range(&range)?;
                                    ensure!(
                                        !f.is_empty()
                                            && (rect.0..=rect.2).contains(&pos.0)
                                            && (rect.1..=rect.3).contains(&pos.1),
                                        "共享公式主单元格无效"
                                    );
                                    let spec = MasterSpec::new(pos, rect, &f);
                                    let tpl = Arc::clone(&spec.template);
                                    if let Some(global) = shared_masters {
                                        global.write().unwrap().map.entry(si).or_insert_with(|| spec.clone());
                                    }
                                    ensure!(
                                        formulas.masters.insert(si, spec).is_none(),
                                        "共享公式序号重复"
                                    );
                                    shared_tpl = Some((tpl, 0, 0));
                                    continue;
                                } else {
                                    if let Some(master_entry) = formulas
                                        .masters
                                        .get(&si)
                                        .or_else(|| formulas.cached_masters.get(&si))
                                    {
                                        let rect = master_entry.rect;
                                        ensure!(
                                            (rect.0..=rect.2).contains(&pos.0)
                                                && (rect.1..=rect.3).contains(&pos.1),
                                            "共享公式子单元格在声明范围外"
                                        );
                                        shared_tpl = Some((
                                            Arc::clone(&master_entry.template),
                                            pos.0 as i32 - master_entry.pos.0 as i32,
                                            pos.1 as i32 - master_entry.pos.1 as i32,
                                        ));
                                        continue;
                                    }
                                    if let Some(global) = shared_masters {
                                        let found = global.read().unwrap().map.get(&si).cloned();
                                        if let Some(master_entry) = found {
                                            let rect = master_entry.rect;
                                            ensure!(
                                                (rect.0..=rect.2).contains(&pos.0)
                                                    && (rect.1..=rect.3).contains(&pos.1),
                                                "共享公式子单元格在声明范围外"
                                            );
                                            shared_tpl = Some((
                                                Arc::clone(&master_entry.template),
                                                pos.0 as i32 - master_entry.pos.0 as i32,
                                                pos.1 as i32 - master_entry.pos.1 as i32,
                                            ));
                                            formulas.cached_masters.insert(si, master_entry);
                                            continue;
                                        }
                                    }
                                    formulas.children.push((pos, si));
                                    continue;
                                }
                            }
                            Some("array") => {
                                let range = attr(e, "ref").context("数组公式缺少区域")?;
                                let rect = formula_range(&range)?;
                                let anchor = CellRef::new(pos.0, pos.1);
                                if dynamic {
                                    ensure!((rect.0, rect.1) == pos, "动态数组锚点与范围不一致");
                                    dst.sheet.declared_dynamic_formulas.insert(anchor);
                                    dst.sheet
                                        .spill_shapes
                                        .insert(anchor, (rect.2 - rect.0 + 1, rect.3 - rect.1 + 1));
                                } else {
                                    dst.sheet.arrays.push((anchor, rect));
                                }
                            }
                            Some("dataTable") => {
                                let rect = attr(e, "ref").and_then(|v| crate::arr::parse_a1_range(&v));
                                let flag = |key| attr(e, key).is_some_and(|v| matches!(v.as_ref(), "1" | "true"));
                                let input = |key| attr(e, key).and_then(|v| {
                                    let clean: String = v.chars().filter(|&ch| ch != '$').collect();
                                    crate::sparse::parse_ref(&clean)
                                }).map(|(r,c)| crate::model::cell_name(r,c));
                                if let Some(rect) = rect && (rect.0,rect.1) == pos && rect.0 > 0 && rect.1 > 0
                                    && (rect.2 - rect.0 + 1) as u64 * (rect.3 - rect.1 + 1) as u64 <= 1_000_000
                                    && !flag("del1") && !flag("del2") && let Some(first) = input("r1")
                                    && (!flag("dt2D") || input("r2").is_some())
                                {
                                    let (row,col) = if flag("dt2D") { (first,input("r2").unwrap()) }
                                        else if flag("dtr") { (first,String::new()) } else { (String::new(),first) };
                                    formula = Some(format!("=TABLE({row},{col})").into());
                                    dst.sheet.arrays.push((CellRef::new(pos.0,pos.1),rect));
                                } else if !dst.diag.problems.iter().any(|p| p.what == "模拟运算表公式") {
                                    dst.diag.push(Some(&dst.sheet.name),
                                        dst.sheet.source_part.as_deref().unwrap_or("xl/worksheets"), "模拟运算表公式",
                                        format!("{} 的模拟运算表参数无效，保留缓存值",crate::model::cell_name(pos.0,pos.1)), true);
                                }
                            }
                            Some("normal") | None => {}
                            Some(typ) => anyhow::bail!("未知公式类型 {typ}"),
                        }
                        if !f.is_empty() {
                            let body = f.trim_start_matches('=');
                            let mut with_eq = String::with_capacity(body.len() + 1);
                            with_eq.push('=');
                            with_eq.push_str(body);
                            formula = Some(crate::formula_from_ooxml(&with_eq).into());
                        }
                    }
                    _ if !empty => {
                        r.read_to_end(e.name())?;
                    }
                    _ => {}
                }
            }
            Event::End(e) if e.local_name().as_ref() == "c" => break,
            Event::Eof => anyhow::bail!("单元格未正常结束"),
            _ => {}
        }
    }
    if let Some(error) = invalid_scalar {
        if !saw_formula {
            return Err(error);
        }
        // The formula can recover this result; keep parsing the rest of the sheet.
        value = Value::Empty;
        saw_cached_value = false;
    }
    if saw_formula {
        // Untyped numeric and ISO-date literals can fall back to text on import.
        // In these two result types the fallback signals an invalid formula cache.
        if matches!(typ, "" | "d") && matches!(value, Value::Text(_)) {
            value = Value::Empty;
        }
        dst.full_calc_on_load |= !saw_cached_value || value.is_empty();
    }
    if let Some((template, dr, dc)) = shared_tpl {
        Ok(ParsedCell::Shared {
            value,
            template,
            dr,
            dc,
        })
    } else {
        Ok(ParsedCell::Plain(Cell { value, formula }))
    }
}

#[cfg(test)]
fn parse(
    xml: &str,
    table: &Strings,
    style_lookup: Option<&StyleLookup<'_>>,
    dst: &mut Loaded,
    typ: calamine::SheetType,
) -> Result<String> {
    parse_with_interner(xml, table, style_lookup, dst, typ, None)
}

fn parse_with_interner(
    xml: &str,
    table: &Strings,
    style_lookup: Option<&StyleLookup<'_>>,
    dst: &mut Loaded,
    typ: calamine::SheetType,
    text_interner: Option<&mut stream::FastTextInterner<'_>>,
) -> Result<String> {
    let mut f = Formulas::default();
    let shell = parse_section(
        xml,
        table,
        style_lookup,
        &[],
        None,
        dst,
        typ,
        &mut f,
        None,
        0,
        None,
        text_interner,
    )?;
    expand_shared(dst, f)?;
    Ok(shell)
}

type RowCells = Vec<((u32, u32), ParsedCell)>;
type RowStyles = Vec<(CellRef, u16)>;

#[allow(clippy::too_many_arguments)]
fn parse_section(
    xml: &str,
    table: &Strings,
    style_lookup: Option<&StyleLookup<'_>>,
    col_has_xf_hint: &[bool],
    shared_masters: Option<&RwLock<SharedMasters>>,
    dst: &mut Loaded,
    typ: calamine::SheetType,
    f: &mut Formulas,
    mut batch_out: Option<(&mut RowCells, &mut RowStyles)>,
    first_row: u32,
    default_row_ht_hint: Option<f32>,
    mut text_interner: Option<&mut stream::FastTextInterner<'_>>,
) -> Result<String> {
    let mut r = Reader::from_str(xml);
    let mut pos = (first_row, 0u32);
    let fragment = batch_out.is_some();
    let mut in_data = fragment;
    let mut local_col_has_xf: Vec<bool> = Vec::new();
    let mut row_has_xf = false;
    let mut default_row_ht = default_row_ht_hint.unwrap_or(15.0f32);
    let mut default_row_px: Option<f32> = default_row_ht_hint.map(|ht| {
        if ht <= 0.0 {
            0.0
        } else {
            crate::layout::pt_to_px(ht)
        }
    });
    let expected_root = match typ {
        calamine::SheetType::WorkSheet => "worksheet",
        calamine::SheetType::ChartSheet => "chartsheet",
        calamine::SheetType::DialogSheet => "dialogsheet",
        calamine::SheetType::MacroSheet => "macrosheet",
        calamine::SheetType::Vba => "module",
    };
    let initial_depth: usize = if fragment { 2 } else { 0 };
    let mut depth = initial_depth;
    let mut saw_data = fragment;
    let mut grid = WorksheetGrid::default();
    let mut closed = false;
    let mut shell = String::new();
    let mut copied = 0;
    loop {
        let start = r.buffer_position() as usize;
        let event = r.read_event()?;
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let empty = matches!(event, Event::Empty(_));
                let tag = e.local_name();
                let level = depth;
                if fragment && level == initial_depth {
                    ensure!(tag.as_ref() == "row", "行块含其他元素");
                }
                if level == 0 {
                    ensure!(
                        !closed && tag.as_ref() == expected_root,
                        "部件根元素应为 {expected_root}"
                    );
                    closed = empty;
                    grid.set_root(e)?;
                }
                // Row chunks have already passed this check in scan_worksheet_stream.
                if !fragment && ((level == 1 && tag.as_ref() == "sheetData" && !grid.open(e, empty)?)
                    || (in_data && level == 2 && tag.as_ref() == "row"
                        && !grid.native_row(&xml.as_bytes()[start..r.buffer_position() as usize], e.name().as_ref().len())?))
                {
                    // Keep the entire foreign subtree in the shell, including nested grid-like names.
                    if !empty {
                        r.read_to_end(e.name())?;
                    }
                    continue;
                }
                if !empty {
                    depth += 1;
                }
                match tag.as_ref() {
                    "sheetFormatPr" if !in_data => {
                        let mut zero_height = false;
                        for a in e.attributes().flatten() {
                            let key = a.key.as_ref();
                            if key == "zeroHeight" || key.ends_with(":zeroHeight") {
                                if a.value.as_ref() == "1" || a.value.eq_ignore_ascii_case("true") {
                                    zero_height = true;
                                }
                            } else if key == "defaultRowHeight" || key.ends_with(":defaultRowHeight") {
                                if let Ok(pt) = a.value.parse::<f32>()
                                    && pt.is_finite()
                                    && pt > 0.0
                                {
                                    default_row_ht = pt;
                                    default_row_px = Some(crate::layout::pt_to_px(pt));
                                }
                            }
                        }
                        if zero_height {
                            default_row_ht = 0.0;
                            default_row_px = Some(0.0);
                        }
                    }
                    "col" if !in_data => {
                        let mut min = 0u32;
                        let mut max = 0u32;
                        let mut style_xf = 0u32;
                        for a in e.attributes().flatten() {
                            match a.key.as_ref() {
                                k if k.ends_with("min") => min = a.value.parse().unwrap_or(0),
                                k if k.ends_with("max") => max = a.value.parse().unwrap_or(0),
                                "style" => style_xf = a.value.parse().unwrap_or(0),
                                _ => {}
                            }
                        }
                        if style_xf > 0 && min >= 1 && max >= min {
                            let end = max.min(16_384) as usize;
                            if local_col_has_xf.len() < end {
                                local_col_has_xf.resize(end, false);
                            }
                            for c in (min as usize - 1)..end {
                                local_col_has_xf[c] = true;
                            }
                        }
                    }
                    "sheetData" if level == 1 => {
                        ensure!(!saw_data, "重复的 sheetData");
                        saw_data = true;
                        in_data = !empty;
                    }
                    "row" if in_data && level == 2 => {
                        let mut explicit_row = false;
                        let mut ht = 0f32;
                        let mut custom_ht = false;
                        let mut hidden = false;
                        let mut row_s = 0u32;
                        let mut row_lv = 0u8;
                        for a in e.attributes() {
                            let a = a?;
                            match a.key.as_ref() {
                                "r" => {
                                    pos.0 = a
                                        .value
                                        .parse::<u32>()?
                                        .checked_sub(1)
                                        .context("行号为零")?;
                                    explicit_row = true;
                                }
                                "ht" => ht = a.value.parse().unwrap_or(0.0),
                                "customHeight" => {
                                    custom_ht = a.value == "1" || a.value == "true";
                                }
                                "hidden" => {
                                    hidden = a.value == "1" || a.value == "true";
                                }
                                "s" => row_s = a.value.parse().unwrap_or(0),
                                "outlineLevel" => row_lv = a.value.parse::<u8>().unwrap_or(0),
                                _ => {}
                            }
                        }
                        row_has_xf = row_s > 0;
                        if row_lv > 0 {
                            dst.row_layout.row_levels.push((pos.0, row_lv));
                        }
                        if row_s > 0 {
                            dst.row_layout.row_xfs.push((pos.0, row_s));
                        }
                        if hidden {
                            dst.row_layout.hidden_rows.push(pos.0);
                        }
                        if ht.is_finite() && ht > 0.0 {
                            let px = crate::layout::pt_to_px(ht);
                            let def_px = default_row_px.unwrap_or(crate::layout::DEFAULT_ROW_H);
                            if custom_ht {
                                if (px - def_px).abs() > 0.5
                                    || (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5
                                {
                                    dst.row_layout.row_heights.push((pos.0, px));
                                }
                            } else if (default_row_ht == 0.0 || (ht - default_row_ht).abs() > 0.05)
                                && (px - def_px).abs() > 0.5
                            {
                                dst.row_layout.row_heights.push((pos.0, px));
                                dst.row_layout.auto_row_heights.push(pos.0);
                            }
                        }
                        dst.sheet.source_needs_dom_repair |= !explicit_row;
                        // Extract row metadata in-flight and omit `<row>` tags from `shell`
                        // so downstream layout/CF/DV/page scanners never re-parse millions of rows.
                        shell.push_str(&xml[copied..start]);
                        copied = r.buffer_position() as usize;
                        pos.1 = 0;
                        if empty {
                            pos.0 = pos.0.saturating_add(1);
                        }
                    }
                    "c" if in_data && level == 3 => {
                        let mut typ = Cow::Borrowed("");
                        let mut xf = None;
                        let mut dynamic = false;
                        let mut vm = None;
                        let mut here = pos;
                        let mut explicit_cell = false;
                        for a in e.attributes() {
                            let a = a?;
                            match a.key.as_ref() {
                                "r" => {
                                    explicit_cell = true;
                                    here = crate::sparse::parse_ref(&a.value)
                                        .context("无效单元格坐标")?
                                }
                                "s" => xf = Some(a.value.parse::<u16>()?),
                                "cm" => dynamic = table.dynamic.contains(&a.value.parse::<u32>()?),
                                "vm" => vm = a.value.parse::<u32>().ok(),
                                "t" => typ = a.value,
                                _ => {}
                            }
                        }
                        dst.sheet.source_needs_dom_repair |= !explicit_cell;
                        ensure!(
                            here.0 < crate::sync::MAX_ROWS && here.1 < crate::sync::MAX_COLS,
                            "单元格坐标越界"
                        );
                        if let Some(v) = vm {
                            dst.sheet.rich_vm.insert(CellRef::new(here.0, here.1), v);
                        }
                        if let Some(raw_xf) = xf {
                            if let Some(lookup) = style_lookup {
                                let (id, is_non_canon) = lookup.resolve_with_flag(raw_xf);
                                let col_styled = col_has_xf_hint
                                    .get(here.1 as usize)
                                    .copied()
                                    .unwrap_or(false)
                                    || local_col_has_xf
                                        .get(here.1 as usize)
                                        .copied()
                                        .unwrap_or(false);
                                let key = CellRef::new(here.0, here.1);
                                if raw_xf != 0 || id != 0 || row_has_xf || col_styled {
                                    if let Some((_, ref mut styles)) = batch_out {
                                        styles.push((key, id));
                                    } else {
                                        dst.sheet.styles.insert(key, id);
                                    }
                                }
                                if is_non_canon {
                                    dst.non_canonical_xfs.insert(key, raw_xf);
                                }
                            } else {
                                dst.xfs.push((here.0, here.1, raw_xf));
                            }
                        }
                        if !empty {
                            let mut parsed = cell(
                                &mut r,
                                dst,
                                table,
                                f,
                                shared_masters,
                                here,
                                &typ,
                                dynamic,
                                text_interner.as_deref_mut(),
                            )?;
                            if typ == "e" && let Some(kind) = vm.and_then(|v| table.rich_errors.get(&v)) {
                                match &mut parsed {
                                    ParsedCell::Plain(c) => c.value = Value::Error(*kind),
                                    ParsedCell::Shared { value, .. } => *value = Value::Error(*kind),
                                }
                            }
                            match parsed {
                                ParsedCell::Plain(cell) => {
                                    if !cell.is_blank() {
                                        if let Some((ref mut cells, _)) = batch_out {
                                            cells.push((here, ParsedCell::Plain(cell)));
                                        } else {
                                            dst.sheet.set(here.0, here.1, cell);
                                        }
                                    }
                                }
                                ParsedCell::Shared {
                                    value,
                                    template,
                                    dr,
                                    dc,
                                } => {
                                    if let Some((ref mut cells, _)) = batch_out {
                                        cells.push((
                                            here,
                                            ParsedCell::Shared {
                                                value,
                                                template,
                                                dr,
                                                dc,
                                            },
                                        ));
                                    } else {
                                        dst.sheet.set_loaded_shared_formula(
                                            here.0, here.1, value, template, dr, dc,
                                        );
                                    }
                                }
                            }
                            depth -= 1;
                        }
                        pos.1 = here.1 + 1;
                        shell.push_str(&xml[copied..start]);
                        copied = r.buffer_position() as usize;
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                let tag = e.local_name();
                depth = depth.checked_sub(1).context("工作表 XML 标签不匹配")?;
                if depth == 0 {
                    closed = true;
                }
                if depth == 1 && in_data && tag.as_ref() == "sheetData" {
                    grid.close();
                    in_data = false;
                }
                if depth == 2 && in_data && tag.as_ref() == "row" {
                    shell.push_str(&xml[copied..start]);
                    copied = r.buffer_position() as usize;
                    pos.0 = pos.0.saturating_add(1);
                    pos.1 = 0;
                    row_has_xf = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!((fragment || closed) && depth == initial_depth, "工作表 XML 未正常结束");
    ensure!(
        saw_data || typ != calamine::SheetType::WorkSheet,
        "工作表缺少 sheetData"
    );
    shell.push_str(&xml[copied..]);
    Ok(shell)
}

fn expand_shared(dst: &mut Loaded, f: Formulas) -> Result<()> {
    if f.children.is_empty() {
        return Ok(());
    }
    for ((r, c), si) in f.children {
        let master_entry = f.masters.get(&si).context("共享公式缺少主单元格")?;
        let rect = master_entry.rect;
        ensure!(
            (rect.0..=rect.2).contains(&r) && (rect.1..=rect.3).contains(&c),
            "共享公式子单元格在声明范围外"
        );
        dst.sheet.load_shared_formula_template(
            r,
            c,
            Arc::clone(&master_entry.template),
            r as i32 - master_entry.pos.0 as i32,
            c as i32 - master_entry.pos.1 as i32,
        );
    }
    Ok(())
}

impl Loaded {
    fn empty(name: &str, part: &str) -> Self {
        let mut sheet = Sheet::new(name);
        sheet.source_part = Some(part.to_owned());
        sheet.loading = true;
        Self {
            sheet,
            dirty_formulas: Vec::new(),
            full_calc_on_load: false,
            xfs: Vec::new(),
            row_layout: RowLayout::default(),
            layout: None,
            diag: Default::default(),
            all_rows_clean: true,
            clean_shell: None,
            sst_arcs: None,
            non_canonical_xfs: crate::store::CellStyles::default(),
        }
    }
}

struct ProgressCancelReader<'a, R> {
    inner: R,
    ctrl: &'a super::LoadControl,
}

impl<R: std::io::Read> std::io::Read for ProgressCancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ctrl.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                super::LOAD_CANCELLED_ERR,
            ));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.ctrl
                .done
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(n)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn worksheets<'a>(
    drawing_cache: Option<&super::DrawingXmlCache>,
    zip: &mut zip::ZipArchive<Cursor<&'a [u8]>>,
    header: &Header,
    targets: &HashMap<String, String>,
    style_lookup: &StyleLookup<'_>,
    dxfs: &[crate::cf::Dxf],
    dxf_ext: bool,
    has_drawing: bool,
    ctrl: Option<&super::LoadControl>,
) -> Result<Vec<Loaded>> {
    if ctrl.is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(super::LOAD_CANCELLED_ERR);
    }
    let names = &header.names;
    let mut shared = strings(zip).context("读取 xl/sharedStrings.xml 失败")?;
    shared.dynamic.clone_from(&header.dynamic);
    shared.rich_errors.clone_from(&header.rich_errors);
    shared.date_system = header.date_system;
    let signatures: Vec<_> = names
        .iter()
        .map(|n| targets.get(n).and_then(|p| signature(zip, p)))
        .collect();
    if let Some(c) = ctrl {
        let total_bytes: u64 = signatures.iter().filter_map(|s| s.map(|(_, sz)| sz)).sum();
        c.total.store(total_bytes.max(1), Ordering::Relaxed);
    }
    // Streaming worksheets (>= 1 MiB) use bounded row chunks rather than whole-sheet buffers,
    // so only buffered sheets (< 1 MiB) count toward the uncompressed memory cap.
    let largest_buffered = signatures
        .iter()
        .enumerate()
        .filter_map(|(idx, sig)| {
            let (_, size) = (*sig)?;
            let streamed = header.types.get(idx) == Some(&calamine::SheetType::WorkSheet)
                && size >= 1024 * 1024;
            (!streamed).then_some(size)
        })
        .max()
        .unwrap_or(1)
        .max(1);
    let avail_cores = std::thread::available_parallelism()
        .map_or(1, usize::from);
    let cores = avail_cores.min(16);
    let workers = cores
        .min(names.len())
        .min((128_000_000 / largest_buffered).max(1) as usize)
        .max(1);
    // Dispatch largest worksheets first so a lone huge sheet (e.g. 100 MiB sheet in a
    // 25-sheet workbook) begins immediately at t=0 rather than tailing behind small sheets.
    let mut dispatch_order: Vec<usize> = (0..names.len()).collect();
    dispatch_order.sort_unstable_by(|&a, &b| {
        let sa = signatures[a].map_or(0, |(_, sz)| sz);
        let sb = signatures[b].map_or(0, |(_, sz)| sz);
        sb.cmp(&sa).then_with(|| a.cmp(&b))
    });
    let large_count = signatures
        .iter()
        .enumerate()
        .filter(|(idx, sig)| {
            header.types.get(*idx) == Some(&calamine::SheetType::WorkSheet)
                && sig.is_some_and(|(_, sz)| sz >= 4 * 1024 * 1024)
        })
        .count();
    let remaining_large = std::sync::atomic::AtomicUsize::new(large_count);
    struct LargeGuard<'a>(&'a std::sync::atomic::AtomicUsize, bool);
    impl Drop for LargeGuard<'_> {
        fn drop(&mut self) {
            if self.1 {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let dispatch_ref = dispatch_order.as_slice();
    let remaining_large_ref = &remaining_large;
    let shared_text = stream::SharedTextInterner::new();
    let shared_text_ref = &shared_text;
    let run = |zip: &mut zip::ZipArchive<Cursor<&'a [u8]>>| -> Result<Vec<(usize, Loaded)>> {
        let mut sheets = Vec::new();
        let mut buffered_text_interner = stream::FastTextInterner::new(Some(shared_text_ref));
        loop {
            if ctrl.is_some_and(|c| c.is_cancelled()) {
                anyhow::bail!(super::LOAD_CANCELLED_ERR);
            }
            let slot = next.fetch_add(1, Ordering::Relaxed);
            let Some(&index) = dispatch_ref.get(slot) else { break };
            let Some(name) = names.get(index) else { break };
            let part = targets.get(name).context("工作表缺少部件路径")?;
            ensure!(
                signature(zip, part) == signatures[index],
                "读取期间工作表 {name} 已被替换，请重新打开"
            );
            let mut loaded = Loaded::empty(name, part);
            let typ = header.types[index];
            let sheet_size = signatures[index].map_or(0, |(_, sz)| sz);
            let _large_guard = LargeGuard(
                remaining_large_ref,
                typ == calamine::SheetType::WorkSheet && sheet_size >= 4 * 1024 * 1024,
            );
            let parsed = if typ == calamine::SheetType::WorkSheet && sheet_size >= 1024 * 1024 {
                let entry = zip.by_name(part)?;
                let mut stream_workers = (cores / workers).max(1);
                let rem_large = remaining_large_ref.load(Ordering::Relaxed).max(1);
                if sheet_size >= 32 * 1024 * 1024 && avail_cores >= 4 {
                    stream_workers = (cores / rem_large).clamp(2, 10);
                } else if stream_workers == 1 && cores >= 2 && sheet_size >= 4 * 1024 * 1024 {
                    stream_workers = if rem_large <= 2 && avail_cores >= 4 {
                        (cores / rem_large).clamp(2, 6)
                    } else {
                        2
                    };
                }
                if let Some(c) = ctrl {
                    let tracked = ProgressCancelReader {
                        inner: entry,
                        ctrl: c,
                    };
                    super::delta::stream::xml_input(tracked, part, |input| {
                        stream::worksheet_with_styles_shared(
                            input,
                            &shared,
                            Some(style_lookup),
                            &mut loaded,
                            stream_workers,
                            128 * 1024,
                            Some(shared_text_ref),
                        )
                    })
                } else {
                    super::delta::stream::xml_input(entry, part, |input| {
                        stream::worksheet_with_styles_shared(
                            input,
                            &shared,
                            Some(style_lookup),
                            &mut loaded,
                            stream_workers,
                            128 * 1024,
                            Some(shared_text_ref),
                        )
                    })
                }
            } else {
                let res = xml_part(zip, part).and_then(|xml| {
                    parse_with_interner(
                        &xml,
                        &shared,
                        Some(style_lookup),
                        &mut loaded,
                        typ,
                        Some(&mut buffered_text_interner),
                    )
                });
                if let Some(c) = ctrl {
                    c.done.fetch_add(sheet_size, Ordering::Relaxed);
                }
                res
            };
            match parsed {
                Ok(shell) => {
                    if shell.contains("sheetCalcPr") {
                        // Both the buffered and streaming reader retain worksheet-level
                        // properties in the shell, independent of the sheetData row chunks.
                        loaded.full_calc_on_load |= roxmltree::Document::parse(&shell).map_or(true, |doc| {
                            let root = doc.root_element();
                            root.children().any(|n| {
                                n.is_element() && n.tag_name().name() == "sheetCalcPr"
                                    && n.tag_name().namespace() == root.tag_name().namespace()
                                    && n.attribute("fullCalcOnLoad")
                                        .is_some_and(|v| !matches!(v.trim(), "0" | "false"))
                            })
                        });
                    }
                    // Only the anchor carries a fixed array's formula. Its ordinary tail
                    // cells also need persisted values before the rectangle can be reused.
                    for (anchor, rect) in loaded.sheet.arrays.clone() {
                        let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
                        if !loaded.full_calc_on_load && area > 1 {
                            loaded.full_calc_on_load = (anchor.row, anchor.col) != (rect.0, rect.1)
                                || area > loaded.sheet.len() as u64
                                || loaded.sheet.iter_rect_views(rect)
                                    .filter(|(_, cell)| !cell.value().is_empty()).count() as u64 != area;
                        }
                        // OOXML stores the TABLE formula on the master only.
                        let Some(f) = loaded.sheet.formula_arc_of(anchor.row,anchor.col)
                            .filter(|f|crate::formula::is_table_formula(f)).cloned() else {continue};
                        for row in rect.0..=rect.2 {for col in rect.1..=rect.3 {
                            let value = loaded.sheet.value(row,col);
                            loaded.sheet.set(row,col,Cell {value,formula:Some(f.clone())});
                        }}
                    }
                    for (anchor, (h, w)) in loaded.sheet.spill_shapes.clone() {
                        if loaded.sheet.value(anchor.row, anchor.col)
                            == Value::Error(crate::formula::ErrKind::Spill)
                        {
                            loaded.sheet.spill_shapes.insert(anchor, (0, 0));
                        } else if h == 0 || w == 0 {
                            loaded.full_calc_on_load = true;
                        } else {
                            let tails: Vec<_> = loaded
                                .sheet
                                .iter_rect_views((
                                    anchor.row,
                                    anchor.col,
                                    anchor.row + h - 1,
                                    anchor.col + w - 1,
                                ))
                                .filter_map(|(k, c)| {
                                    (k != anchor && !c.has_formula() && !c.value().is_empty()).then_some(k)
                                })
                                .collect();
                            loaded.full_calc_on_load |=
                                tails.len() as u64 + 1 != u64::from(h) * u64::from(w);
                            loaded.sheet.spilled.extend(tails);
                        }
                    }
                    let mut layout = crate::merges::sheet_layout_with_palettes(
                        &shell,
                        dxfs,
                        dxf_ext,
                        &style_lookup.parsed.theme_palette,
                        &style_lookup.parsed.indexed_palette,
                    );
                    loaded.row_layout.apply_to(&mut layout);
                    loaded.layout = Some(layout);
                    loaded.sheet.page = crate::page::parse_page_setup(&shell);
                    if has_drawing && shell.contains("drawing") {
                        let loaded_draw = crate::textbox::load_from_sheet_with_theme_from_zip(
                            zip,
                            drawing_cache,
                            part,
                            &shell,
                            &style_lookup.parsed.theme_palette,
                        );
                        loaded.sheet.textboxes = loaded_draw.textboxes;
                        loaded.sheet.display_shapes = loaded_draw.display_shapes;
                        loaded.sheet.foreign_anchors = loaded_draw.foreign_anchors;
                    }
                    if shell.contains("hyperlink") {
                        loaded.sheet.hyperlinks =
                            crate::hyperlinks::load_sheet_from_zip(zip, part, &shell).into();
                    }
                    if shell.contains("sparkline") {
                        loaded.sheet.sparklines = crate::sparkline::parse_sheet(&shell);
                        loaded.sheet.sparklines.sort_by_key(|s| (s.c, s.r));
                    }
                }
                // Preserve the existing diagnostic/salvage path for unsupported
                // OOXML. A ZIP read or inflate failure is a broken source stream:
                // the apparent last row can be anywhere in the middle of the file.
                Err(e) if e.downcast_ref::<std::io::Error>().is_some() => {
                    return Err(e).with_context(|| format!("工作表「{name}」的文件数据损坏或无法完整读取（{part}）"));
                }
                Err(e) => loaded.diag.push(
                    Some(name),
                    part,
                    "稀疏单元格数据、公式和样式",
                    format!("{e:#}"),
                    true,
                ),
            }
            sheets.push((index, loaded));
        }
        Ok(sheets)
    };
    let worker_zips = std::sync::Mutex::new((1..workers).map(|_| (*zip).clone()).collect::<Vec<_>>());
    let caller_zip = std::sync::Mutex::new(Some(zip));
    let collected: std::sync::Mutex<Vec<Result<Vec<(usize, Loaded)>>>> =
        std::sync::Mutex::new(Vec::with_capacity(workers));
    crate::formula::pool::run_parallel(workers, |tid| {
        let res = if tid == 0 {
            let mut guard = caller_zip.lock().unwrap();
            let z = guard.as_mut().unwrap();
            run(z)
        } else {
            let mut wz = {
                let mut guard = worker_zips.lock().unwrap();
                let Some(z) = guard.pop() else { return };
                z
            };
            run(&mut wz)
        };
        collected.lock().unwrap().push(res);
    });
    let mut sheets = Vec::with_capacity(names.len());
    for res in collected.into_inner().unwrap() {
        sheets.extend(res?);
    }
    sheets.sort_unstable_by_key(|(i, _)| *i);
    let mut out_sheets: Vec<Loaded> = sheets.into_iter().map(|(_, s)| s).collect();
    if shared.rich.is_empty()
        && shared.text.unpaired.is_empty()
        && !shared.text.items.is_empty()
    {
        let sst_arcs: Arc<[Arc<str>]> = Arc::from(shared.text.items);
        for s in &mut out_sheets {
            s.sst_arcs = Some(Arc::clone(&sst_arcs));
        }
    }
    Ok(out_sheets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DateSystem, Workbook};

    #[test]
    fn implicit_cells_use_workbook_font_without_materializing_styles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fonts.xlsx");
        super::super::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let styles = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <fonts count="2">
            <font><sz val="10"/><name val="Arial"/></font>
            <font><sz val="12"/><name val="Calibri"/></font>
          </fonts>
          <cellXfs count="3">
            <xf numFmtId="0" fontId="1" fillId="0" borderId="0"/>
            <xf numFmtId="4" fontId="1" fillId="0" borderId="0"/>
            <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
          </cellXfs></styleSheet>"#;
        let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <sheetData><row r="1"><c r="A1"><v>1234</v></c>
            <c r="B1" s="1"><v>1234</v></c><c r="C1" s="2"><v>1234</v></c>
          </row></sheetData></worksheet>"#;
        crate::fixups::write_parts(&path, &[
            ("xl/styles.xml".into(), styles.as_bytes().to_vec()),
            ("xl/worksheets/sheet1.xml".into(), sheet.as_bytes().to_vec()),
        ]).unwrap();
        let wb = super::super::load(&path).unwrap();
        let sh = &wb.sheets[0];
        assert_eq!(sh.explicit_style_of(0, 0), None);
        assert!(wb.styles.get(0).font.is_empty());
        let face = |col| {
            let style = wb.styles.for_display(sh.style_of(0, col));
            (style.font.as_str(), style.size)
        };
        assert_eq!(face(0), ("Calibri", 12.0));
        assert_eq!(face(0), face(1));
        assert_eq!(face(2), ("Arial", 10.0));
        assert!(wb.styles.font_names().any(|f| f == "Calibri"));
        assert!(!wb.dirty);
    }

    #[test]
    fn malformed_typed_literals_keep_the_sheet_read_error() {
        for typ in ["n", "b", "e", "s"] {
            let xml = format!(
                "<worksheet><sheetData><row r='1'><c r='A1' t='{typ}'><v>oops</v></c></row></sheetData></worksheet>"
            );
            assert!(parse(&xml, &Strings::default(), None, &mut Loaded::empty("Sheet1", "sheet"),
                calamine::SheetType::WorkSheet).is_err(), "{typ}");
        }
        let mut loaded = Loaded::empty("Sheet1", "sheet");
        let xml = "<worksheet><sheetData><row r='1'><c r='A1' t='d'><v>oops</v></c></row></sheetData></worksheet>";
        parse(xml, &Strings::default(), None, &mut loaded, calamine::SheetType::WorkSheet).unwrap();
        assert_eq!(loaded.sheet.value(0, 0), Value::Text("oops".into()));
    }

    #[test]
    fn parallel_row_chunks_match_serial_layout_shared_formulas_rich_text_and_caches() {
        let mut xml = String::from("<worksheet><sheetPr/><sheetData>");
        for row in 1..=80 {
            let f = if row == 1 {
                r#"<f t="shared" si="1" ref="B1:B80" ca="1">A1+2</f>"#
            } else if row == 79 {
                r#"<f t="shared" si="1" ca="true"/>"#
            } else {
                r#"<f t="shared" si="1"/>"#
            };
            xml.push_str(&format!(
                r#"<row r="{row}" ht="24" customHeight="1"><c r="A{row}" s="2"><v>{row}</v></c><c r="B{row}">{f}<v>9</v></c><c t="inlineStr"><is><r><rPr><b/></rPr><t>字</t></r></is></c></row>"#
            ));
        }
        xml.push_str("</sheetData><extLst/></worksheet>");
        let table = Strings::default();
        let typ = calamine::SheetType::WorkSheet;
        let mut serial = Loaded::empty("Data", "sheet");
        let shell = parse(&xml, &table, None, &mut serial, typ).unwrap();
        let mut parallel = Loaded::empty("Data", "sheet");
        let row_shell = stream::worksheet(xml.as_bytes(), &table, &mut parallel, 3, 1100).unwrap();
        assert_eq!(row_shell, shell);
        assert_eq!(parallel.dirty_formulas, [(0, 1), (78, 1)]);
        assert_eq!(serial.dirty_formulas, parallel.dirty_formulas);
        assert_eq!(parallel.xfs, serial.xfs);
        assert_eq!(parallel.row_layout.row_heights, serial.row_layout.row_heights);
        assert_eq!(parallel.row_layout.row_heights.len(), 80);
        assert_eq!(parallel.sheet.rich, serial.sheet.rich);
        assert_eq!(
            parallel.sheet.iter().collect::<Vec<_>>(),
            serial.sheet.iter().collect::<Vec<_>>()
        );
        assert_eq!(parallel.sheet.get(79, 1).unwrap().formula.as_deref(), Some("=A80+2"));
        let commented = xml.replace("<sheetData>", "<sheetData><!-- <row r='200'> -->");
        let mut comments = Loaded::empty("Data", "sheet");
        let kept = stream::worksheet(commented.as_bytes(), &table, &mut comments, 3, 1100).unwrap();
        assert!(kept.contains("<!-- <row r='200'> -->"));
        let broken = xml.replace("ref=\"B1:B80\"", "ref=\"B1:B3\"");
        assert!(stream::worksheet(broken.as_bytes(), &table, &mut Loaded::empty("Data", "sheet"), 3, 1100).is_err());
        assert!(parse(&broken, &table, None, &mut Loaded::empty("Data", "sheet"), typ).is_err());
    }

    #[test]
    fn opened_utf16_sheet_streams_implicit_rows_across_batches_and_resolves_late_masters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.xlsx");
        super::super::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-16"?><s:worksheet xmlns:s="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><s:sheetData>"#);
        let filler = "文".repeat(1100);
        for row in 1..=550 {
            let f = if row == 550 {
                r#"<s:f t="shared" si="3" ref="B1:B550">A550+1</s:f>"#
            } else {
                r#"<s:f t="shared" si="3"/>"#
            };
            xml.push_str(&format!(
                r#"<s:row ht="23"><s:c><s:v>{row}</s:v></s:c><s:c>{f}<s:v>1</s:v></s:c><s:c t="inlineStr"><s:is><s:t>{filler}</s:t></s:is></s:c></s:row>"#
            ));
        }
        xml.push_str("</s:sheetData></s:worksheet>");
        let bytes: Vec<_> = [0xfe, 0xff]
            .into_iter()
            .chain(xml.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        crate::fixups::write_parts(&path, &[("xl/worksheets/sheet1.xml".into(), bytes)]).unwrap();
        let (wb, diag) = super::super::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        let sheet = wb.sheet(0);
        for row in [0, 202, 549] {
            assert_eq!(sheet.value(row, 0), Value::Number((row + 1) as f64));
            assert_eq!(
                sheet.get(row, 1).unwrap().formula.as_deref().unwrap(),
                format!("=A{}+1", row + 1)
            );
            assert_eq!(sheet.value(row, 2), Value::Text(filler.as_str().into()));
        }
    }

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("months.xlsx");
        let mut wb = Workbook::new_blank();
        wb.date_system = DateSystem::D1904;
        wb.sheets.clear();
        let mut date = wb.styles.get(0).clone();
        date.format = "yyyy-mm-dd".into();
        let id = wb.styles.intern(date);
        for i in 1..=12 {
            let mut sh = Sheet::new(format!("Month {i:02}"));
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Text("Amount".into()),
                    formula: None,
                },
            );
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Number(1.),
                    formula: None,
                },
            );
            sh.set_style(1, 0, id);
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Number(i as f64),
                    formula: None,
                },
            );
            wb.sheets.push(sh);
        }
        super::super::save(&path, &wb).unwrap();
        (dir, path)
    }

    #[test]
    fn indexed_strings_runs_forward_shared_formulas_implicit_cells_and_utf16() {
        let (_dir, path) = fixture();
        let parts = crate::patch::sheet_targets(&path).unwrap();
        let sst = r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si/><si><r><rPr><b/></rPr><t>同文</t></r><rPh><t>phonetic</t></rPh></si><si><t>同文</t></si><si><r><rPr><i/></rPr><t>同文</t></r></si></sst>"#;
        let sheet = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData><x:row r="4"><x:c t="s"><x:v>1</x:v></x:c><x:c t="s"><x:v>2</x:v></x:c><x:c t="s"><x:v>3</x:v></x:c><x:c t="inlineStr"><x:is><x:r><x:rPr><x:b/></x:rPr><x:t xml:space="preserve"> A&amp;B&#x20;_xD83D__xDE00_ </x:t></x:r></x:is></x:c><x:c t="d"><x:v>2026-06-01</x:v></x:c></x:row><x:row/><x:row hidden="1"><x:c/><x:c><x:f t="shared" si="0"/><x:v>12</x:v></x:c></x:row><x:row><x:c r="B7"><x:f t="shared" si="0" ref="B6:B7">A7+$D$2</x:f><x:v>13</x:v></x:c><x:c t="e"><x:v>#REF!</x:v></x:c><x:c t="b"><x:v> True </x:v></x:c><x:c><x:f t="array" ref="E7:E8">A7*2</x:f><x:v>4</x:v></x:c></x:row></x:sheetData></x:worksheet>"#;
        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(sheet.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        crate::fixups::write_parts(
            &path,
            &[
                ("xl/sharedStrings.xml".into(), sst.as_bytes().to_vec()),
                (parts["Month 10"].clone(), utf16),
            ],
        )
        .unwrap();
        let (wb, diag) = super::super::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        let sh = &wb.sheets[9];
        assert_eq!(wb.date_system, DateSystem::D1904);
        assert_eq!(sh.value(3, 0), Value::Text("同文".into()));
        assert!(sh.rich[&(3, 0)][0].bold);
        assert!(!sh.rich.contains_key(&(3, 1)));
        assert!(sh.rich[&(3, 2)][0].italic);
        assert_eq!(sh.rich[&(3, 3)][0].text, " A&B 😀 ");
        assert_eq!(sh.value(3, 4), Value::Number(44_712.));
        assert_eq!(sh.get(5, 1).unwrap().formula.as_deref(), Some("=A6+$D$2"));
        assert_eq!(sh.value(5, 1), Value::Number(12.));
        assert_eq!(sh.value(6, 2), Value::Error(crate::formula::ErrKind::Ref));
        assert_eq!(sh.value(6, 3), Value::Bool(true));
        assert!(sh.arrays.contains(&(CellRef::new(6, 4), (6, 4, 7, 4))));
        assert!(sh.hidden_rows_user.contains(&5));
    }

    #[test]
    fn rejects_mismatched_parts_and_guards_unsupported_what_if_metadata() {
        let (_dir, path) = fixture();
        let targets = crate::patch::sheet_targets(&path).unwrap();
        let cases = [
            ("Month 01", "<other/>"),
            ("Month 02", "<worksheet/>"),
            (
                "Month 03",
                "<worksheet><sheetData/></worksheet><worksheet><sheetData/></worksheet>",
            ),
            (
                "Month 04",
                r#"<worksheet><sheetData><row><c><f t="dataTable" ref="A1:B2" r1="B3"/><v>22</v></c><c t="str"><v/></c><c t="str"><v></v></c></row></sheetData></worksheet>"#,
            ),
            (
                "Month 05",
                r#"<worksheet><sheetData><row><c><f t="shared" si="1" ref="A1:A1">A2</f></c><c><f t="shared" si="1"/></c></row></sheetData></worksheet>"#,
            ),
        ];
        let parts: Vec<_> = cases
            .iter()
            .map(|(name, xml)| (targets[*name].clone(), xml.as_bytes().to_vec()))
            .collect();
        crate::fixups::write_parts(&path, &parts).unwrap();
        let (wb, diag) = super::super::load_diag(&path).unwrap();
        for (name, _) in cases {
            assert!(
                diag.problems
                    .iter()
                    .any(|p| p.fatal && p.sheet.as_deref() == Some(name)),
                "{name} {:?}",
                diag.problems
            );
        }
        let sh = &wb.sheets[3];
        assert_eq!(sh.value(0, 0), Value::Number(22.));
        assert_eq!(sh.value(0, 1), Value::Text("".into()));
        assert_eq!(sh.value(0, 2), Value::Text("".into()));
        assert!(wb.load_incomplete);
    }

    #[test]
    fn editing_utf16_sheet_and_shared_strings_transcodes_both_declarations_in_place() {
        let (_dir, path) = fixture();
        let target = crate::patch::sheet_targets(&path).unwrap()["Month 10"].clone();
        let sst = r#"<?xml version="1.0" encoding="UTF-16" standalone="no"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="1"><si><t>原值</t></si></sst>"#;
        let sheet = r#"<?xml version="1.0" encoding="UTF-16LE" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>0</v></c></row></sheetData></worksheet>"#;
        let source_le: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(sheet.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let shared_be: Vec<u8> = [0xfe, 0xff]
            .into_iter()
            .chain(sst.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        crate::fixups::write_parts(
            &path,
            &[
                (target.clone(), source_le),
                ("xl/sharedStrings.xml".into(), shared_be),
            ],
        )
        .unwrap();
        let (mut book, diag) = super::super::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        assert_eq!(book.sheets[9].value(0, 1), Value::Text("原值".into()));
        book.sheets[9].set(
            0,
            0,
            Cell {
                value: Value::Text("改值 & 中".into()),
                formula: None,
            },
        );
        book.dirty = true;
        super::super::save(&path, &book).unwrap();
        for (part, standalone) in [(target.as_str(), "yes"), ("xl/sharedStrings.xml", "no")] {
            let raw = crate::fixups::read_part_file(&path, part).unwrap();
            let xml = String::from_utf8(raw).unwrap();
            let decl = xml.split_once("?>").unwrap().0;
            assert!(decl.contains(r#"encoding="UTF-8""#), "{part} {decl}");
            assert!(
                decl.contains(&format!(r#"standalone="{standalone}""#)),
                "{part} {decl}"
            );
        }
        let (again, diag) = super::super::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        assert_eq!(again.sheets[9].value(0, 0), Value::Text("改值 & 中".into()));
        assert_eq!(again.sheets[9].value(0, 1), Value::Text("原值".into()));
    }

    #[test]
    fn twelfth_sheet_chart_uses_its_own_values_and_workbook_calendar_without_cached_series() {
        let (_dir, path) = fixture();
        let wb = super::super::load(&path).unwrap();
        let sh = &wb.sheets[11];
        let mut chart = crate::chart_write::chart_from_selection(
            sh,
            &sh.name,
            (0, 0, 1, 1),
            "December",
            crate::charts::ChartKind::Column,
        );
        chart.series[0].cats.clear();
        chart.series[0].vals.clear();
        crate::chart_write::insert_chart(&path, &sh.name, &chart).unwrap();
        let (wb, diag) = super::super::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        assert!(wb.sheets[..11].iter().all(|s| s.charts.is_empty()));
        let series = &wb.sheets[11].charts[0].series[0];
        assert_eq!(series.vals, vec![12.]);
        assert_eq!(series.cats, vec!["1904-01-02"]);
    }

    #[test]
    fn single_pass_styles_matches_calamine_theme_and_ext() {
        use calamine::Reader as _;
        use std::io::{Cursor, Write};
        let theme_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Office">
  <a:themeElements>
    <a:clrScheme name="Office">
      <a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
      <a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="44546A"/></a:dk2>
      <a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>
      <a:accent1><a:srgbClr val="4472C4"/></a:accent1>
      <a:accent2><a:srgbClr val="ED7D31"/></a:accent2>
      <a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
      <a:accent4><a:srgbClr val="FFC000"/></a:accent4>
      <a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>
      <a:accent6><a:srgbClr val="70AD47"/></a:accent6>
      <a:hlink><a:srgbClr val="0563C1"/></a:hlink>
      <a:folHlink><a:srgbClr val="954F72"/></a:folHlink>
    </a:clrScheme>
  </a:themeElements>
</a:theme>"#;
        let styles_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="2">
    <numFmt numFmtId="164" formatCode="&quot;¥&quot;#,##0.00"/>
    <numFmt numFmtId="165" formatCode="yyyy/mm/dd"/>
  </numFmts>
  <fonts count="4">
    <font><sz val="11"/><name val="Calibri"/><color theme="1"/></font>
    <font><b/><i/><u val="double"/><strike/><sz val="14.5"/><name val="SimSun"/><color rgb="FF9C0006"/></font>
    <font><b val="700"/><u/><sz val="9"/><name val="Microsoft YaHei"/><color theme="4" tint="0.4"/></font>
    <font><sz val="12"/><color indexed="10"/></font>
  </fonts>
  <fills count="4">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"><fgColor rgb="FF808080"/><bgColor rgb="FFFFFFFF"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor theme="5" tint="-0.25"/><bgColor indexed="64"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor indexed="43"/></patternFill></fill>
  </fills>
  <borders count="2">
    <border><left/><right/><top/><bottom/><diagonal/></border>
    <border diagonalUp="1" diagonalDown="0">
      <left style="thin"><color rgb="FF112233"/></left>
      <right style="mediumDashed"><color theme="4"/></right>
      <top style="double"><color indexed="2"/></top>
      <bottom style="thick"/>
      <diagonal style="thin"><color rgb="FF9C0006"/></diagonal>
    </border>
  </borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="5">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
    <xf numFmtId="164" fontId="1" fillId="1" borderId="1" quotePrefix="1">
      <alignment horizontal="center" wrapText="1" indent="2" textRotation="45"/>
      <protection locked="0" hidden="1"/>
    </xf>
    <xf numFmtId="14" fontId="2" fillId="2" borderId="0">
      <alignment horizontal="right" vertical="top" shrinkToFit="1" textRotation="255"/>
    </xf>
    <xf numFmtId="165" fontId="3" fillId="3" borderId="1">
      <alignment vertical="center" textRotation="135"/>
    </xf>
    <xf numFmtId="49" fontId="0" fillId="0" borderId="0">
      <alignment horizontal="distributed" vertical="justify"/>
    </xf>
  </cellXfs>
  <dxfs count="1">
    <dxf><font><b/><color rgb="FF006100"/></font><fill><patternFill><bgColor rgb="FFC6EFCE"/></patternFill></fill></dxf>
  </dxfs>
  <colors>
    <indexedColors>
      <rgbColor rgb="FF000000"/><rgbColor rgb="FFFFFFFF"/><rgbColor rgb="FFFF0000"/><rgbColor rgb="FF00FF00"/>
      <rgbColor rgb="FF0000FF"/><rgbColor rgb="FFFFFF00"/><rgbColor rgb="FFFF00FF"/><rgbColor rgb="FF00FFFF"/>
      <rgbColor rgb="FF000000"/><rgbColor rgb="FFFFFFFF"/><rgbColor rgb="FFAA1122"/>
    </indexedColors>
  </colors>
</styleSheet>"#;

        // Build minimal in-memory XLSX for calamine ground truth
        let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let rels_root = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
        let wb_xml = r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let wb_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
        for (name, body) in [
            ("_rels/.rels", rels_root),
            ("xl/workbook.xml", wb_xml),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/theme/theme1.xml", theme_xml),
            ("xl/styles.xml", styles_xml),
            ("xl/worksheets/sheet1.xml", "<worksheet><sheetData/></worksheet>"),
        ] {
            out.start_file(name, opts).unwrap();
            out.write_all(body.as_bytes()).unwrap();
        }
        let mut book = calamine::Xlsx::new(out.finish().unwrap()).unwrap();
        let cal_styles = book.worksheet_cells_reader("S1").unwrap().styles().to_vec();
        let palette = crate::style_theme::parse_palette(theme_xml);
        let (xfs_theme, xfs_res) = crate::style_theme::parse_styles_with_palette(styles_xml, &palette);
        let ext = crate::style_ext::parse(styles_xml);

        let parsed = ParsedStylesBook::parse_xml(styles_xml, Some(theme_xml)).unwrap();
        assert_eq!(parsed.xf_count(), cal_styles.len());
        assert_eq!(parsed.dxfs, crate::cf::parse_dxfs(styles_xml));
        assert_eq!(parsed.dxf_ext, crate::cf::dxfs_unsupported(styles_xml));
        for i in 0..cal_styles.len() {
            let mut expected_cs = super::super::convert_style(&cal_styles[i]);
            crate::style_theme::apply_resolved(
                &mut expected_cs,
                xfs_theme.get(i),
                xfs_res.get(i),
                &palette,
            );
            expected_cs.diagonal = ext
                .xf_border
                .get(i)
                .and_then(|&id| ext.diags.get(id as usize))
                .cloned()
                .flatten();
            let expected_pat = ext
                .xf_fill
                .get(i)
                .and_then(|&id| ext.patterns.get(id as usize))
                .cloned()
                .flatten();
            let expected_quote = ext.xf_quote.get(i).copied().unwrap_or(false);

            let (got_cs, got_theme, got_pat, got_quote) = parsed.resolve_xf(i);
            assert_eq!(got_cs, expected_cs, "xf {i} CellStyle mismatch");
            assert_eq!(got_theme, xfs_theme[i], "xf {i} XfTheme mismatch");
            assert_eq!(got_pat, expected_pat, "xf {i} FillPattern mismatch");
            assert_eq!(got_quote, expected_quote, "xf {i} quotePrefix mismatch");
        }
    }

    #[test]
    fn multi_sheet_workbook_load_shares_non_sst_text_arcs_across_streamed_and_buffered_sheets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi_sheet_intern.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets.clear();
        wb.sheets.push(Sheet::new("Stream1"));
        wb.sheets.push(Sheet::new("SmallBuf"));
        wb.sheets.push(Sheet::new("Stream2"));
        super::super::save(&path, &wb).unwrap();
        let targets = crate::patch::sheet_targets(&path).unwrap();

        // Build >= 1 MiB worksheet XML so `worksheets()` routes Stream1 & Stream2 through
        // `xlsx_read_stream::worksheet_with_styles_shared`, while SmallBuf (< 1 MiB) goes through `parse_section`.
        let build_large = |rows: u32| -> Vec<u8> {
            let mut xml = String::with_capacity(1_300_000);
            xml.push_str(
                r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
            );
            for r in 1..=rows {
                let tag = if r % 2 == 1 { "Shared-Tag-Alpha" } else { "Shared-Tag-Beta" };
                xml.push_str(&format!(
                    r#"<row r="{r}"><c r="A{r}" t="str"><f>"x"</f><v>{tag}</v></c><c r="B{r}" t="inlineStr"><is><t>{tag}</t></is></c><c r="C{r}"><v>{tag}</v></c></row>"#,
                ));
            }
            xml.push_str("</sheetData></worksheet>");
            xml.into_bytes()
        };
        let stream1 = build_large(7_500);
        let stream2 = build_large(7_500);
        assert!(stream1.len() >= 1024 * 1024, "Stream1 must exceed 1 MiB streaming threshold");
        let small_buf = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
            r#"<row r="1"><c r="A1" t="str"><f>"x"</f><v>Shared-Tag-Alpha</v></c><c r="B1" t="inlineStr"><is><t>Shared-Tag-Alpha</t></is></c><c r="C1"><v>Shared-Tag-Alpha</v></c></row>"#,
            r#"<row r="2"><c r="A2" t="str"><f>"x"</f><v>Shared-Tag-Beta</v></c><c r="B2" t="inlineStr"><is><r><rPr><b/></rPr><t>Shared-Tag-Beta</t></r></is></c><c r="C2"><v>Shared-Tag-Beta</v></c></row>"#,
            r#"</sheetData></worksheet>"#,
        )
        .as_bytes()
        .to_vec();

        crate::fixups::write_parts(
            &path,
            &[
                (targets["Stream1"].clone(), stream1),
                (targets["SmallBuf"].clone(), small_buf),
                (targets["Stream2"].clone(), stream2),
            ],
        )
        .unwrap();

        let (loaded, diag) = super::super::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        let arc_of = |si: usize, r: u32, c: u32| -> Arc<str> {
            match loaded.sheet(si).value(r, c) {
                Value::Text(ct) => Arc::clone(&ct),
                other => panic!("expected Text at ({si},{r},{c}), got {other:?}"),
            }
        };

        // Alpha: shared across early/late rows in Stream1, buffered SmallBuf, and Stream2
        let alpha = arc_of(0, 0, 0);
        assert_eq!(alpha.as_ref(), "Shared-Tag-Alpha");
        for &(si, r, c) in &[
            (0, 0, 1),
            (0, 0, 2),
            (0, 7_498, 0),
            (0, 7_498, 1),
            (0, 7_498, 2),
            (1, 0, 0),
            (1, 0, 1),
            (1, 0, 2),
            (2, 0, 0),
            (2, 7_498, 1),
        ] {
            assert!(
                Arc::ptr_eq(&alpha, &arc_of(si, r, c)),
                "cell ({si},{r},{c}) must share Alpha Arc<str> across all sheets and workers"
            );
        }

        // Beta: shared across Stream1, rich-inlineStr SmallBuf, and Stream2
        let beta = arc_of(0, 1, 0);
        assert_eq!(beta.as_ref(), "Shared-Tag-Beta");
        for &(si, r, c) in &[
            (0, 7_499, 0),
            (1, 1, 0),
            (1, 1, 1),
            (1, 1, 2),
            (2, 7_499, 2),
        ] {
            assert!(
                Arc::ptr_eq(&beta, &arc_of(si, r, c)),
                "cell ({si},{r},{c}) must share Beta Arc<str> across all sheets and workers"
            );
        }
    }
}
