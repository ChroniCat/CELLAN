//! UI-14.1 系统字体加载与回退。
//!
//! 只按需加载工作簿里真正出现的字体名：优先在 Windows Fonts 目录找到同名/别名文件，
//! 用 ttf-parser 在 TTC 里按 family 名选对 face；找不到就回落到内嵌的四族。
//! 不做全目录扫描，避免启动时读几百 MB 字体。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use eframe::egui;
use eframe::egui::FontData;

pub fn family_key(name: &str) -> String {
    format!("sys:{}", norm(name))
}

pub fn norm(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Excel 常见字体 → Windows 字体文件。注册表名的代码页不可靠，这里用确定映射；
/// 其余字体用英文名去 Fonts 目录找同名 .ttf/.ttc。
fn file_candidates(name: &str) -> Vec<&'static str> {
    match norm(name).as_str() {
        "宋体" | "simsun" | "新宋体" | "nsimsun" | "思源宋体" | "notoserifsc" | "sourcehanserifsc" => {
            vec!["simsun.ttc", "simsunb.ttf"]
        }
        "微软雅黑" | "microsoftyahei" | "microsoftyaheiui" => vec!["msyh.ttc"],
        "黑体" | "simhei" => vec!["simhei.ttf"],
        "楷体" | "楷体_gb2312" | "kaiti" => vec!["simkai.ttf"],
        "仿宋" | "fangsong" => vec!["simfang.ttf"],
        "等线" | "dengxian" => vec!["Deng.ttf"],
        "等线light" | "dengxianlight" => vec!["Dengl.ttf"],
        "arial" => vec!["arial.ttf"],
        "calibri" => vec!["calibri.ttf"],
        "timesnewroman" | "times" => vec!["times.ttf"],
        "cambria" => vec!["cambria.ttc"],
        "consolas" => vec!["consola.ttf"],
        "cascadiamono" | "cascadiacode" => vec!["CascadiaMono.ttf"],
        "segoeui" => vec!["segoeui.ttf"],
        "verdana" => vec!["verdana.ttf"],
        "tahoma" => vec!["tahoma.ttf"],
        "georgia" => vec!["georgia.ttf"],
        "couriernew" => vec!["cour.ttf"],
        _ => vec![],
    }
}

/// 真实粗体文件；没有粗体字面的字体（宋体/黑体）返回空，由调用方决定是否合成。
fn bold_file_candidates(name: &str) -> Vec<&'static str> {
    match norm(name).as_str() {
        "微软雅黑" | "microsoftyahei" | "microsoftyaheiui" => vec!["msyhbd.ttc"],
        "等线" | "dengxian" => vec!["Dengb.ttf"],
        "arial" => vec!["arialbd.ttf"],
        "calibri" => vec!["calibrib.ttf"],
        "timesnewroman" | "times" => vec!["timesbd.ttf"],
        "cambria" => vec!["cambriab.ttf"],
        "consolas" => vec!["consolab.ttf"],
        "segoeui" => vec!["segoeuib.ttf"],
        "verdana" => vec!["verdanab.ttf"],
        "tahoma" => vec!["tahomabd.ttf"],
        "georgia" => vec!["georgiab.ttf"],
        "couriernew" => vec!["courbd.ttf"],
        _ => vec![],
    }
}

fn fonts_dir() -> &'static std::path::Path {
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let win = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        std::path::PathBuf::from(win).join("Fonts")
    })
    .as_path()
}

/// Windows 只读零拷贝映射系统字体（`CreateFileW` + `CreateFileMappingW` + `MapViewOfFile`），
/// 避免把 39.5 MB 的 `msyh.ttc`/`msyhbd.ttc` 全量读进进程堆内存；映射视图在关闭文件与映射句柄后仍由内核保持有效。
#[cfg(windows)]
fn map_file_readonly(path: &std::path::Path) -> Option<&'static [u8]> {
    use std::os::windows::ffi::OsStrExt;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const PAGE_READONLY: u32 = 0x02;
    const FILE_MAP_READ: u32 = 0x0004;
    const INVALID_HANDLE_VALUE: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const core::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn GetFileSizeEx(h_file: *mut core::ffi::c_void, lp_file_size: *mut i64) -> i32;
        fn CreateFileMappingW(
            h_file: *mut core::ffi::c_void,
            lp_file_mapping_attributes: *const core::ffi::c_void,
            fl_protect: u32,
            dw_maximum_size_high: u32,
            dw_maximum_size_low: u32,
            lp_name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn MapViewOfFile(
            h_file_mapping_object: *mut core::ffi::c_void,
            dw_desired_access: u32,
            dw_file_offset_high: u32,
            dw_file_offset_low: u32,
            dw_number_of_bytes_to_map: usize,
        ) -> *const u8;
        fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hfile = CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_ALL,
            core::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            core::ptr::null_mut(),
        );
        if hfile.is_null() || hfile == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut size: i64 = 0;
        if GetFileSizeEx(hfile, &mut size) == 0 || size <= 0 || (size as u64) > (isize::MAX as u64)
        {
            CloseHandle(hfile);
            return None;
        }
        let hmap = CreateFileMappingW(hfile, core::ptr::null(), PAGE_READONLY, 0, 0, core::ptr::null());
        if hmap.is_null() {
            CloseHandle(hfile);
            return None;
        }
        let ptr = MapViewOfFile(hmap, FILE_MAP_READ, 0, 0, size as usize);
        // 内核对已映射视图保持引用计数，关闭句柄不影响只读视图生命周期。
        CloseHandle(hmap);
        CloseHandle(hfile);
        if ptr.is_null() {
            return None;
        }
        Some(core::slice::from_raw_parts(ptr, size as usize))
    }
}

/// 在 TTC/TTF 里按 family 名找 face；找不到返回 0 号 face。
fn face_index(data: &[u8], want: &str) -> Option<u32> {
    let n = ttf_parser::fonts_in_collection(data).unwrap_or(1);
    let want = norm(want);
    for i in 0..n {
        let Ok(face) = ttf_parser::Face::parse(data, i) else { continue };
        for name in face.names() {
            if !name.is_unicode() {
                continue;
            }
            if let Some(s) = name.to_string() {
                let s = norm(&s);
                // 注册名常带 “Regular/Bold”，family 名本身是前缀
                if s == want || s.starts_with(&want) {
                    return Some(i);
                }
            }
        }
    }
    if n > 0 { Some(0) } else { None }
}

/// 按文件名缓存的 `&'static` 字节表。每个文件名有独立的槽锁：同一文件的并发首次 miss
/// 只会有一个线程执行加载，其余线程等待并复用同一份映射，避免重复 `MapViewOfFile`
/// 或重复 `Box::leak` 出永不释放的副本；不同文件之间不互相阻塞。加载失败不写入缓存，
/// 之后仍可重试（与旧实现一致）。
#[derive(Default)]
struct StaticBytesCache {
    slots: Mutex<HashMap<&'static str, std::sync::Arc<Mutex<Option<&'static [u8]>>>>>,
}

impl StaticBytesCache {
    fn get_or_load(
        &self,
        key: &'static str,
        load: impl FnOnce() -> Option<&'static [u8]>,
    ) -> Option<&'static [u8]> {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            std::sync::Arc::clone(slots.entry(key).or_default())
        };
        let mut cached = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bytes) = *cached {
            return Some(bytes);
        }
        let bytes = load()?;
        *cached = Some(bytes);
        Some(bytes)
    }
}

// epaint retains borrowed bytes for the lifetime of its font faces. Cache by
// filename so aliases, TTC faces and the UI fallback all share one mapping/allocation.
pub(super) fn file_bytes(file: &'static str) -> Option<&'static [u8]> {
    static FILES: OnceLock<StaticBytesCache> = OnceLock::new();
    FILES
        .get_or_init(Default::default)
        .get_or_load(file, || load_font_file(file))
}

fn load_font_file(file: &'static str) -> Option<&'static [u8]> {
    let path = fonts_dir().join(file);
    #[cfg(windows)]
    let mapped = map_file_readonly(&path);
    #[cfg(not(windows))]
    let mapped: Option<&'static [u8]> = None;

    match mapped {
        Some(s) => Some(s),
        None => {
            let raw = std::fs::read(&path).ok()?;
            Some(Box::leak(raw.into_boxed_slice()))
        }
    }
}

/// Windows 原生中文字体（`msyh.ttc` / `msyhbd.ttc`）与系统衬线字体（`simsun.ttc` / `simsunb.ttf` / `georgia.ttf` / `georgiab.ttf`）
/// 的只读零拷贝 `MapViewOfFile` 映射与 face 校验结果，供首帧后由后台线程异步准备，
/// 避免冷启动阻塞大体积 CJK 字体加载与解析。
pub(crate) struct UiCjkFonts {
    pub msyh_ui: Option<std::sync::Arc<FontData>>,
    pub msyh_ui_b: Option<std::sync::Arc<FontData>>,
    pub serif_cjk: Option<std::sync::Arc<FontData>>,
    pub serif_latin: Option<std::sync::Arc<FontData>>,
    pub serif_latin_b: Option<std::sync::Arc<FontData>>,
}

impl UiCjkFonts {
    pub(crate) fn has_any(&self) -> bool {
        self.msyh_ui.is_some()
            || self.msyh_ui_b.is_some()
            || self.serif_cjk.is_some()
            || self.serif_latin.is_some()
            || self.serif_latin_b.is_some()
    }

    fn prewarm_faces(&self) -> Vec<(String, std::sync::Arc<FontData>)> {
        let mut out = Vec::with_capacity(5);
        for (name, face) in [
            ("sys-ui-msyh", &self.msyh_ui),
            ("sys-ui-msyh-b", &self.msyh_ui_b),
            ("sys-serif-cjk", &self.serif_cjk),
            ("sys-serif-latin", &self.serif_latin),
            ("sys-serif-latin-b", &self.serif_latin_b),
        ] {
            if let Some(f) = face {
                out.push((name.to_owned(), f.clone()));
            }
        }
        out
    }
}

static UI_CJK_FONTS: OnceLock<UiCjkFonts> = OnceLock::new();
static UI_CJK_PUBLISHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static LOADED_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DEFAULT_PRELOAD_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static WARMED_FACES: OnceLock<Mutex<HashSet<(usize, usize, u32)>>> = OnceLock::new();

fn load_ttf_face(file: &'static str, idx: u32) -> Option<std::sync::Arc<FontData>> {
    let bytes = file_bytes(file)?;
    let n = ttf_parser::fonts_in_collection(bytes).unwrap_or(1);
    let index = if idx < n { idx } else { 0 };
    ttf_parser::Face::parse(bytes, index).ok()?;
    Some(std::sync::Arc::new(FontData {
        synthetic_bold: false,
        font: std::borrow::Cow::Borrowed(bytes),
        index,
        tweak: Default::default(),
    }))
}

pub(crate) fn ui_cjk_cached() -> Option<&'static UiCjkFonts> {
    UI_CJK_FONTS.get()
}

fn build_ui_cjk_fonts() -> UiCjkFonts {
    UiCjkFonts {
        // msyh.ttc / msyhbd.ttc 的 1 号 face 是专门优化过 UI 行高与字面的 Microsoft YaHei UI / Bold
        msyh_ui: load_ttf_face("msyh.ttc", 1),
        msyh_ui_b: load_ttf_face("msyhbd.ttc", 1),
        // 系统宋体优先 simsun.ttc（0 号 face 为 SimSun），缺失时降级 simsunb.ttf
        serif_cjk: load_ttf_face("simsun.ttc", 0).or_else(|| load_ttf_face("simsunb.ttf", 0)),
        // 西文衬线与真粗体（无宋体环境及粗体衬线拉丁字形用）
        serif_latin: load_ttf_face("georgia.ttf", 0),
        serif_latin_b: load_ttf_face("georgiab.ttf", 0),
    }
}

pub(crate) fn load_ui_cjk_sync() -> &'static UiCjkFonts {
    UI_CJK_FONTS.get_or_init(build_ui_cjk_fonts)
}

pub(crate) fn request_ui_cjk_async(ctx: &egui::Context) {
    if UI_CJK_FONTS.get().is_some() {
        return;
    }
    let req_id = egui::Id::new("cellan_ui_cjk_requested");
    if ctx.data(|d| d.get_temp::<bool>(req_id).unwrap_or(false)) {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(req_id, true));
    let _ = async_loader().send(LoaderMsg::LoadUiCjk(ctx.clone()));
}

pub fn load(name: &str) -> Option<(&'static [u8], u32)> {
    load_from(&file_candidates(name), name)
}

pub fn load_bold(name: &str) -> Option<(&'static [u8], u32)> {
    load_from(&bold_file_candidates(name), name)
}

fn load_from(files: &[&'static str], name: &str) -> Option<(&'static [u8], u32)> {
    for &file in files {
        if let Some(data) = file_bytes(file) {
            let idx = face_index(data, name).unwrap_or(0);
            return Some((data, idx));
        }
    }
    None
}

struct WorkbookFaces {
    regular_arc: std::sync::Arc<FontData>,
    bold_arc: std::sync::Arc<FontData>,
}

pub(super) enum LoaderMsg {
    PrewarmFaces(Vec<(String, std::sync::Arc<FontData>)>),
    LoadUiCjk(egui::Context),
    LoadWorkbookFonts(Vec<String>, egui::Context),
}

/// 未命中（无可用系统字体文件）的字体名有界负缓存上限，防止进程生命周期内无上限累积未知字体名。
const MAX_TRIED_NEGATIVE_CACHE: usize = 256;

#[derive(Default)]
struct BoundedTriedCache {
    set: HashSet<String>,
    order: std::collections::VecDeque<String>,
}

impl BoundedTriedCache {
    fn insert(&mut self, key: String) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_TRIED_NEGATIVE_CACHE {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        true
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &String> {
        self.set.iter()
    }
}

static LOADED: OnceLock<Mutex<HashMap<String, WorkbookFaces>>> = OnceLock::new();
static READY_TO_INSTALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TRIED: OnceLock<Mutex<BoundedTriedCache>> = OnceLock::new();
static ASYNC_LOADER: OnceLock<std::sync::mpsc::Sender<LoaderMsg>> = OnceLock::new();

fn tried_cache() -> &'static Mutex<BoundedTriedCache> {
    TRIED.get_or_init(|| Mutex::new(BoundedTriedCache::default()))
}

fn loaded() -> &'static Mutex<HashMap<String, WorkbookFaces>> {
    LOADED.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Default)]
struct ActiveFonts {
    revision: u64,
    pixels_per_point: u32,
    generation: u64,
    regular: HashSet<String>,
    bold: HashSet<String>,
    has_tabular: bool,
    has_tabular_bold: bool,
}

thread_local! {
    static ACTIVE: std::cell::RefCell<ActiveFonts> = Default::default();
}

/// 财务等宽数字常规字族名称（由 `enrich_ui_families` 自动注册，支持零回退 panic 降级）。
pub const CELL_TABULAR_FAMILY: &str = "cell-tabular";
/// 财务等宽数字粗体字族名称（与常规字族保持相同字宽以对齐小数点与千分位）。
pub const CELL_TABULAR_BOLD_FAMILY: &str = "cell-tabular-bold";

pub fn tabular_family() -> egui::FontFamily {
    egui::FontFamily::Name(CELL_TABULAR_FAMILY.into())
}

pub fn tabular_bold_family() -> egui::FontFamily {
    egui::FontFamily::Name(CELL_TABULAR_BOLD_FAMILY.into())
}

#[allow(dead_code)]
pub fn is_tabular_loaded(bold: bool) -> bool {
    ACTIVE.with(|state| {
        let st = state.borrow();
        if bold {
            st.has_tabular_bold
        } else {
            st.has_tabular
        }
    })
}

/// 在给定 `egui::Context` 中安全解析财务等宽数字字族；若当前上下文尚未注册 `cell-tabular`
/// （例如裸 `egui::Context::default()` 单元测试），则无痛回退到 `fallback`，杜绝 `FontFamily not bound` panic。
pub fn tabular_family_in(
    ctx: &egui::Context,
    bold: bool,
    fallback: egui::FontFamily,
) -> egui::FontFamily {
    let target = if bold {
        tabular_bold_family()
    } else {
        tabular_family()
    };
    let ctx_rev = ctx.data(|d| d.get_temp::<u64>(revision_id()));
    let cached_hit = ctx_rev.is_some_and(|rev| {
        ACTIVE.with(|slot| {
            let st = slot.borrow();
            st.revision == rev && if bold { st.has_tabular_bold } else { st.has_tabular }
        })
    });
    if cached_hit || ctx.fonts(|f| f.families().contains(&target)) {
        target
    } else {
        fallback
    }
}

/// 判断已格式化的单元格显示文本是否适合采用财务等宽数字排版：
/// - 匹配纯数值、货币（`¥ 1,284,500.00`、`USD 1,234.50`、`HK$ 8,800.00`）、会计括号负数（`(12,345.67)`）、
///   百分比/千分比（`+18.4%`、`12.5‰`）、科学计数法（`1.23E+08`）以及纯数字日期/时间（`2026-12-11`、`09:30:00`）；
/// - 严格排除中英文文本、含中文单位/日期（`2026年12月`、`1,000 元`）、编号（`SKU-001`、`Q1 2026`）与公式错误（`#DIV/0!`）。
pub fn is_tabular_numeric_display(s: &str) -> bool {
    const CURRENCY_CODES: &[&str] = &[
        "USD", "CNY", "RMB", "EUR", "GBP", "JPY", "HKD", "TWD", "AUD", "CAD", "CHF", "SGD",
        "KRW", "INR", "MYR", "THB", "US$", "HK$", "NT$", "CA$", "AU$", "NZ$", "CN¥", "JP¥",
    ];

    fn trim_ws(t: &str) -> &str {
        t.trim_matches(|c: char| c.is_whitespace() || c == '\u{00A0}')
    }
    let mut body = trim_ws(s);
    if body.is_empty() {
        return false;
    }

    // Strip optional trailing ISO currency code separated by whitespace (e.g. "1,284.50 USD").
    if let Some((head, tail)) = body.rsplit_once(|c: char| c.is_whitespace() || c == '\u{00A0}') {
        if CURRENCY_CODES.contains(&tail) {
            body = trim_ws(head);
        }
    }

    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut has_digit = false;
    let mut prev_was_digit = false;

    while i < bytes.len() {
        // Optional currency code at start or after whitespace / '(' / sign.
        let at_code_boundary = i == 0
            || matches!(
                body[..i].chars().next_back(),
                Some(' ' | '\u{00A0}' | '(' | '+' | '-' | '−')
            );
        if at_code_boundary {
            let rest = &body[i..];
            if let Some(&code) = CURRENCY_CODES.iter().find(|&&code| {
                rest.starts_with(code)
                    && match rest[code.len()..].chars().next() {
                        None => false,
                        Some(next) => {
                            code.ends_with('$')
                                || code.ends_with('¥')
                                || next.is_whitespace()
                                || next == '\u{00A0}'
                                || next.is_ascii_digit()
                                || matches!(next, '+' | '-' | '−' | '(' | '.')
                        }
                    }
            }) {
                i += code.len();
                prev_was_digit = false;
                continue;
            }
        }

        let ch = body[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch.is_ascii_digit() {
            has_digit = true;
            prev_was_digit = true;
            i += ch_len;
            continue;
        }
        if matches!(
            ch,
            ',' | '.'
                | '+'
                | '-'
                | '−'
                | '('
                | ')'
                | '%'
                | '‰'
                | '/'
                | ':'
                | ' '
                | '\u{00A0}'
                | '$'
                | '¥'
                | '￥'
                | '€'
                | '£'
                | '₩'
                | '₹'
                | '₽'
                | '฿'
        ) {
            prev_was_digit = false;
            i += ch_len;
            continue;
        }
        if matches!(ch, 'e' | 'E') && prev_was_digit {
            let after = &bytes[i + 1..];
            let exp_digit_ok = match after.first() {
                Some(b'+' | b'-') => after.get(1).is_some_and(u8::is_ascii_digit),
                Some(b) => b.is_ascii_digit(),
                None => false,
            };
            if exp_digit_ok {
                prev_was_digit = false;
                i += 1;
                continue;
            }
        }
        return false;
    }

    has_digit
}

pub fn is_bold_loaded(name: &str) -> bool {
    ACTIVE.with(|state| state.borrow().bold.contains(&norm(name)))
}

pub fn bold_family_key(name: &str) -> String {
    format!("sysbold:{}", norm(name))
}

pub fn is_loaded(name: &str) -> bool {
    ACTIVE.with(|state| state.borrow().regular.contains(&norm(name)))
}

pub fn generation() -> u64 {
    ACTIVE.with(|state| state.borrow().generation)
}

fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn revision_id() -> egui::Id {
    egui::Id::new("cellan_system_font_definitions")
}

/// 真 500 Medium 中文字面（SIL OFL 1.1，由 Google Fonts `NotoSansSC-VF.ttf` 实例化 wght=500 后按 GB2312 + UI 字符裁子集）。
/// 用于 16px 及以下标签、按钮、分区标题的 `ui-medium` 字族，让中文与西文一样具备清晰克制的 500 字重层次。
pub(crate) const FONT_SANS_MEDIUM: &[u8] =
    include_bytes!("../../../assets/fonts/subset/NotoSansSC-Medium.subset.ttf");

fn embedded_cjk_medium() -> std::sync::Arc<FontData> {
    static DATA: OnceLock<std::sync::Arc<FontData>> = OnceLock::new();
    DATA.get_or_init(|| std::sync::Arc::new(FontData::from_static(FONT_SANS_MEDIUM)))
        .clone()
}

fn ui_segoe_semibold() -> Option<std::sync::Arc<FontData>> {
    static DATA: OnceLock<Option<std::sync::Arc<FontData>>> = OnceLock::new();
    DATA.get_or_init(|| load_ttf_face("seguisb.ttf", 0)).clone()
}

fn ui_segoe_italic() -> Option<std::sync::Arc<FontData>> {
    static DATA: OnceLock<Option<std::sync::Arc<FontData>>> = OnceLock::new();
    DATA.get_or_init(|| load_ttf_face("segoeuii.ttf", 0)).clone()
}

struct TabularSystemFonts {
    regular: Option<std::sync::Arc<FontData>>,
    bold: Option<std::sync::Arc<FontData>>,
}

fn load_ttf_face_synthetic_bold(file: &'static str, idx: u32) -> Option<std::sync::Arc<FontData>> {
    let bytes = file_bytes(file)?;
    let n = ttf_parser::fonts_in_collection(bytes).unwrap_or(1);
    let index = if idx < n { idx } else { 0 };
    ttf_parser::Face::parse(bytes, index).ok()?;
    Some(std::sync::Arc::new(FontData {
        synthetic_bold: true,
        font: std::borrow::Cow::Borrowed(bytes),
        index,
        tweak: Default::default(),
    }))
}

/// 按匹配对加载 Windows 清晰等宽数字系统字体（`CascadiaMono.ttf` → `consola.ttf`/`consolab.ttf` → `cour.ttf`/`courbd.ttf`），
/// 保持常规与粗体同行字宽一致，且跨帧复用同一 `Arc<FontData>` 指针避免 `update_definitions_in_place` 重复比对。
fn sys_tabular_fonts() -> &'static TabularSystemFonts {
    static DATA: OnceLock<TabularSystemFonts> = OnceLock::new();
    DATA.get_or_init(|| {
        if let Some(reg) = load_ttf_face("CascadiaMono.ttf", 0) {
            let bold = load_ttf_face_synthetic_bold("CascadiaMono.ttf", 0);
            return TabularSystemFonts {
                regular: Some(reg),
                bold,
            };
        }
        if let Some(reg) = load_ttf_face("consola.ttf", 0) {
            let bold = load_ttf_face("consolab.ttf", 0)
                .or_else(|| load_ttf_face_synthetic_bold("consola.ttf", 0));
            return TabularSystemFonts {
                regular: Some(reg),
                bold,
            };
        }
        if let Some(reg) = load_ttf_face("cour.ttf", 0) {
            let bold = load_ttf_face("courbd.ttf", 0)
                .or_else(|| load_ttf_face_synthetic_bold("cour.ttf", 0));
            return TabularSystemFonts {
                regular: Some(reg),
                bold,
            };
        }
        TabularSystemFonts {
            regular: None,
            bold: None,
        }
    })
}

/// 在 `install` 挂载字体前丰富 `ui-medium` 与 `ui-italic` 两个 UI 字族（零侵入 `main.rs`）：
/// - `ui-medium`：拉丁走系统 `sys-ui-segoe-sb`（Segoe UI Semibold 600），中文走内嵌真 500 `noto-sans-medium`，
///   末尾保留 `sys-ui-msyh` / `inter` / `noto-sans` 回退以覆盖生僻与繁体字；
/// - `ui-italic`：拉丁零拷贝挂载 Windows 原生 `segoeuii.ttf`（`sys-ui-segoe-i`）并串接 `Proportional` 回退链，
///   供 `I` 斜体按钮与斜体标签渲染真实斜体字形。
pub(crate) fn enrich_ui_families(definitions: &mut egui::FontDefinitions) {
    definitions
        .font_data
        .entry("noto-sans-medium".to_owned())
        .or_insert_with(embedded_cjk_medium);

    if !definitions.font_data.contains_key("sys-ui-segoe-sb") {
        if let Some(sb) = ui_segoe_semibold() {
            definitions
                .font_data
                .insert("sys-ui-segoe-sb".to_owned(), sb);
        }
    }
    if !definitions.font_data.contains_key("sys-ui-segoe-i") {
        if let Some(it) = ui_segoe_italic() {
            definitions
                .font_data
                .insert("sys-ui-segoe-i".to_owned(), it);
        }
    }

    let prop_chain: Vec<String> = definitions
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let push_if_present = |chain: &mut Vec<String>, key: &str, defs: &egui::FontDefinitions| {
        if defs.font_data.contains_key(key) && !chain.iter().any(|k| k == key) {
            chain.push(key.to_owned());
        }
    };

    let ui_medium_key = egui::FontFamily::Name("ui-medium".into());
    let existing_med = definitions
        .families
        .get(&ui_medium_key)
        .cloned()
        .unwrap_or_default();
    let mut med = Vec::with_capacity(existing_med.len() + 4);
    push_if_present(&mut med, "sys-ui-segoe-sb", definitions);
    push_if_present(&mut med, "noto-sans-medium", definitions);
    for k in &existing_med {
        push_if_present(&mut med, k, definitions);
    }
    for fb in ["sys-ui-msyh", "inter", "noto-sans"] {
        push_if_present(&mut med, fb, definitions);
    }
    for k in &prop_chain {
        push_if_present(&mut med, k, definitions);
    }
    definitions.families.insert(ui_medium_key, med);

    // 100%–125% 低 DPI 小物理像素（<16px，如 12px/14px 按钮与弹窗标题）中文优先走带完整 TrueType
    // 字节码提示的 `sys-ui-msyh`（微软雅黑 UI），拉丁保持 `sys-ui-segoe-sb`（Segoe UI Semibold），
    // 避免无 hinting 的 500 字重思源黑体在 11–13px 物理像素下与相邻雅黑正文混骨、闭合腔体发糊。
    if definitions.font_data.contains_key("sys-ui-msyh") {
        let ui_medium_hinted_key = egui::FontFamily::Name("ui-medium-hinted".into());
        let mut med_hinted = Vec::with_capacity(existing_med.len() + 4);
        push_if_present(&mut med_hinted, "sys-ui-segoe-sb", definitions);
        push_if_present(&mut med_hinted, "sys-ui-msyh", definitions);
        push_if_present(&mut med_hinted, "noto-sans-medium", definitions);
        for k in &existing_med {
            push_if_present(&mut med_hinted, k, definitions);
        }
        for fb in ["inter", "noto-sans"] {
            push_if_present(&mut med_hinted, fb, definitions);
        }
        for k in &prop_chain {
            push_if_present(&mut med_hinted, k, definitions);
        }
        definitions.families.insert(ui_medium_hinted_key, med_hinted);
    }

    let ui_italic_key = egui::FontFamily::Name("ui-italic".into());
    let mut italic = Vec::with_capacity(prop_chain.len() + 4);
    push_if_present(&mut italic, "sys-ui-segoe-i", definitions);
    for k in &prop_chain {
        push_if_present(&mut italic, k, definitions);
    }
    for fb in ["sys-ui-segoe", "sys-ui-msyh", "inter", "noto-sans"] {
        push_if_present(&mut italic, fb, definitions);
    }
    definitions.families.insert(ui_italic_key, italic);

    // 财务等宽数字字族：`cell-tabular` / `cell-tabular-bold`
    // 优先系统清晰等宽数字字体（Cascadia Mono / Consolas / Courier New），其次内嵌 JetBrains Mono，
    // 末尾串接 Segoe UI / Inter / 微软雅黑 / 思源黑体与默认回退链，确保货币符号与零回退 panic。
    let tab_sys = sys_tabular_fonts();
    if let Some(reg) = &tab_sys.regular {
        definitions
            .font_data
            .entry("sys-tabular-regular".to_owned())
            .or_insert_with(|| reg.clone());
    }
    if let Some(bold) = &tab_sys.bold {
        definitions
            .font_data
            .entry("sys-tabular-bold".to_owned())
            .or_insert_with(|| bold.clone());
    }
    let mono_chain: Vec<String> = definitions
        .families
        .get(&egui::FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();

    let mut tab_reg = Vec::with_capacity(mono_chain.len() + prop_chain.len() + 6);
    push_if_present(&mut tab_reg, "sys-tabular-regular", definitions);
    for fb in ["mono", "sys-ui-segoe", "inter", "sys-ui-msyh", "noto-sans"] {
        push_if_present(&mut tab_reg, fb, definitions);
    }
    for k in &mono_chain {
        push_if_present(&mut tab_reg, k, definitions);
    }
    for k in &prop_chain {
        push_if_present(&mut tab_reg, k, definitions);
    }
    definitions.families.insert(tabular_family(), tab_reg);

    let mut tab_bold = Vec::with_capacity(mono_chain.len() + prop_chain.len() + 8);
    push_if_present(&mut tab_bold, "sys-tabular-bold", definitions);
    push_if_present(&mut tab_bold, "sys-tabular-regular", definitions);
    for fb in [
        "mono-bold",
        "mono",
        "sys-ui-segoe-b",
        "inter-bold",
        "sys-ui-msyh-b",
        "noto-sans-bold",
        "sys-ui-msyh",
        "noto-sans",
    ] {
        push_if_present(&mut tab_bold, fb, definitions);
    }
    for k in &mono_chain {
        push_if_present(&mut tab_bold, k, definitions);
    }
    for k in &prop_chain {
        push_if_present(&mut tab_bold, k, definitions);
    }
    definitions.families.insert(tabular_bold_family(), tab_bold);
}

fn active_ctx_id() -> egui::Id {
    egui::Id::new("cellan_system_font_ctx_active")
}

fn applied_loaded_version_id() -> egui::Id {
    egui::Id::new("cellan_system_font_loaded_version")
}

fn definitions_equivalent(a: &egui::FontDefinitions, b: &egui::FontDefinitions) -> bool {
    if a.font_data.len() != b.font_data.len() || a.families != b.families {
        return false;
    }
    a.font_data.iter().all(|(name, old_data)| {
        b.font_data
            .get(name)
            .is_some_and(|new_data| std::sync::Arc::ptr_eq(old_data, new_data) || old_data == new_data)
    })
}

/// Populate `epaint`'s process-global `parse_or_get_cached_font` (`ab_glyph::FontArc` +
/// `DWriteFace` + `DWriteSystem`) off the UI thread for unseen `Cow::Borrowed` font faces.
fn prewarm_font_faces(faces: &[(String, std::sync::Arc<FontData>)]) {
    let mut scratch = egui::FontDefinitions::empty();
    let mut chain = Vec::new();
    {
        let Ok(mut warmed) = WARMED_FACES.get_or_init(Default::default).lock() else {
            return;
        };
        for (name, data) in faces {
            let std::borrow::Cow::Borrowed(bytes) = &data.font else {
                continue;
            };
            let key = (bytes.as_ptr() as usize, bytes.len(), data.index);
            if warmed.insert(key) {
                scratch.font_data.insert(name.clone(), data.clone());
                chain.push(name.clone());
            }
        }
    }
    if chain.is_empty() {
        return;
    }
    let fam = egui::FontFamily::Name("__cellan_prewarm".into());
    scratch.families.insert(fam.clone(), chain);
    let fonts = egui::epaint::Fonts::new(1.0, 1024, scratch);
    let _ = fonts.row_height(&egui::FontId::new(14.0, fam));
}

pub fn loaded_version() -> u64 {
    LOADED_VERSION.load(std::sync::atomic::Ordering::Acquire)
}

pub fn install(ctx: &egui::Context, definitions: egui::FontDefinitions) {
    let _ = install_if_changed_at_version(ctx, definitions, None);
}

/// Install or incrementally merge `definitions` into `ctx`, recording a `loaded_version()`
/// snapshot taken *before* `system_fonts::apply` so concurrent background font loads can never
/// be missed, and returning `true` only when the effective `FontDefinitions` actually changed
/// (avoiding redundant `galley_cache` wipes and `generation()` churn).
pub(crate) fn install_if_changed_at_version(
    ctx: &egui::Context,
    mut definitions: egui::FontDefinitions,
    applied_ver: Option<u64>,
) -> bool {
    enrich_ui_families(&mut definitions);
    let in_place_ready = ctx.data(|data| data.get_temp::<bool>(active_ctx_id()).unwrap_or(false))
        || ctx.cumulative_pass_nr() > 0;
    if in_place_ready {
        let already_same = ctx.fonts(|fonts| {
            definitions_equivalent(fonts.lock().fonts.definitions(), &definitions)
        });
        if let Some(ver) = applied_ver {
            ctx.data_mut(|data| data.insert_temp(applied_loaded_version_id(), ver));
        }
        if already_same {
            begin_frame(ctx);
            return false;
        }
        // Mid-session font registration: update epaint::Fonts in-place so existing
        // parsed FontImpls and rasterized glyph atlas entries are preserved (no 35ms+ freeze).
        ctx.fonts(|fonts| fonts.update_definitions_in_place(definitions));
        ctx.data_mut(|data| data.insert_temp(revision_id(), next_generation()));
        begin_frame(ctx);
        true
    } else {
        let faces: Vec<(String, std::sync::Arc<FontData>)> = definitions
            .font_data
            .iter()
            .filter(|(_, d)| matches!(d.font, std::borrow::Cow::Borrowed(_)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !faces.is_empty() {
            let _ = async_loader().send(LoaderMsg::PrewarmFaces(faces));
        }
        ctx.set_fonts(definitions);
        ctx.data_mut(|data| {
            if let Some(ver) = applied_ver {
                data.insert_temp(applied_loaded_version_id(), ver);
            }
            data.insert_temp(revision_id(), next_generation());
        });
        true
    }
}

/// set_fonts 在下一次绘制才生效。以当前 Context 实际接受的字体族为准，
/// 后台只负责缓存字节，不能使其他窗口或正在绘制的帧提前使用新字体。
pub fn begin_frame(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(active_ctx_id(), true));
    let revision = ctx.data_mut(|data| {
        *data.get_temp_mut_or_insert_with(revision_id(), next_generation)
    });
    let pixels_per_point = ctx.pixels_per_point().to_bits();
    ACTIVE.with(|slot| {
        let mut active = slot.borrow_mut();
        if active.revision == revision && active.pixels_per_point == pixels_per_point {
            return;
        }
        active.regular.clear();
        active.bold.clear();
        active.has_tabular = false;
        active.has_tabular_bold = false;
        for family in ctx.fonts(|fonts| fonts.families()) {
            if let egui::FontFamily::Name(name) = family {
                if let Some(font) = name.strip_prefix("sys:") {
                    active.regular.insert(font.to_owned());
                } else if let Some(font) = name.strip_prefix("sysbold:") {
                    active.bold.insert(font.to_owned());
                } else if name.as_ref() == CELL_TABULAR_FAMILY {
                    active.has_tabular = true;
                } else if name.as_ref() == CELL_TABULAR_BOLD_FAMILY {
                    active.has_tabular_bold = true;
                }
            }
        }
        active.revision = revision;
        active.pixels_per_point = pixels_per_point;
        active.generation = next_generation();
    });
}

/// 后台异步加载工作簿引用的系统字体（避免在 UI 主线程同步读盘 20MB+ `.ttc`/`.ttf`）。
/// 已尝试过的未命中字体记入有界负缓存 `TRIED`，避免每 30 帧重复触发文件 I/O 且不随进程长期增长。
pub fn request_async(names: &[String], ctx: &egui::Context) {
    let mut to_load = Vec::new();
    {
        let Ok(mut tried) = tried_cache().lock() else {
            return;
        };
        let already = loaded().lock().ok();
        for n in names {
            let key = norm(n);
            if key.is_empty() {
                continue;
            }
            if already.as_ref().is_some_and(|m| m.contains_key(&key)) {
                continue;
            }
            if file_candidates(n).is_empty() {
                tried.insert(key);
                continue;
            }
            if tried.insert(key) {
                to_load.push(n.clone());
            }
        }
    }
    if to_load.is_empty() {
        return;
    }
    let _ = async_loader().send(LoaderMsg::LoadWorkbookFonts(to_load, ctx.clone()));
}

/// Queue a one-time background preload of the standard Office workbook fonts so opening
/// common Excel workbooks avoids F1->F2 fallback-to-system double rasterization churn.
pub(crate) fn request_default_workbook_fonts_async(ctx: &egui::Context) {
    if DEFAULT_PRELOAD_STARTED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let defaults: Vec<String> = ["宋体", "微软雅黑", "Arial", "Calibri", "Times New Roman"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    request_async(&defaults, ctx);
}

pub(super) fn async_loader() -> &'static std::sync::mpsc::Sender<LoaderMsg> {
    ASYNC_LOADER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<LoaderMsg>();
        crate::bg_gate::spawn_named("cellan-system-fonts", move || {
            while let Ok(msg) = rx.recv() {
                let mut prewarm_queue: Vec<(String, std::sync::Arc<FontData>)> = Vec::new();
                let mut ui_cjk_wakes: Vec<egui::Context> = Vec::new();
                let mut load_batch: Vec<String> = Vec::new();
                let mut wakes: Vec<egui::Context> = Vec::new();
                let push_msg = |m: LoaderMsg,
                                pw: &mut Vec<(String, std::sync::Arc<FontData>)>,
                                cw: &mut Vec<egui::Context>,
                                lb: &mut Vec<String>,
                                wk: &mut Vec<egui::Context>| match m {
                    LoaderMsg::PrewarmFaces(faces) => pw.extend(faces),
                    LoaderMsg::LoadUiCjk(ctx) => cw.push(ctx),
                    LoaderMsg::LoadWorkbookFonts(names, ctx) => {
                        lb.extend(names);
                        wk.push(ctx);
                    }
                };
                push_msg(msg, &mut prewarm_queue, &mut ui_cjk_wakes, &mut load_batch, &mut wakes);
                // Coalesce back-to-back startup prewarm + UI CJK + workbook font requests into one pass.
                while let Ok(extra) = rx.try_recv() {
                    push_msg(extra, &mut prewarm_queue, &mut ui_cjk_wakes, &mut load_batch, &mut wakes);
                }
                if !prewarm_queue.is_empty() {
                    prewarm_font_faces(&prewarm_queue);
                }
                if !ui_cjk_wakes.is_empty() {
                    let loaded = UI_CJK_FONTS.get_or_init(|| {
                        let built = build_ui_cjk_fonts();
                        if built.has_any() {
                            let cjk_faces = built.prewarm_faces();
                            if !cjk_faces.is_empty() {
                                prewarm_font_faces(&cjk_faces);
                            }
                        }
                        built
                    });
                    if loaded.has_any() {
                        // 必须在 `UI_CJK_FONTS.get_or_init` 返回（`OnceLock` 对全线程发布可见）
                        // 之后再递增 `LOADED_VERSION` 与置 `READY_TO_INSTALL`，防止 UI 线程
                        // 抢先读到新版本号却看到 `ui_cjk_cached() == None` 导致永久丢失热切换；
                        // 同时以一次性 `UI_CJK_PUBLISHED` 覆盖并发 `load_ui_cjk_sync()` 抢先初始化场景。
                        if UI_CJK_PUBLISHED
                            .compare_exchange(
                                false,
                                true,
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            let cjk_faces = loaded.prewarm_faces();
                            if !cjk_faces.is_empty() {
                                prewarm_font_faces(&cjk_faces);
                            }
                            LOADED_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            READY_TO_INSTALL.store(true, std::sync::atomic::Ordering::Release);
                        }
                        for wake in ui_cjk_wakes {
                            wake.request_repaint();
                        }
                    }
                }
                if !load_batch.is_empty() && ensure_inner(&load_batch, false) {
                    let newly_loaded: Vec<(String, std::sync::Arc<FontData>)> = loaded()
                        .lock()
                        .ok()
                        .map(|map| {
                            let mut out = Vec::with_capacity(map.len() * 2);
                            for (name, faces) in map.iter() {
                                out.push((family_key(name), faces.regular_arc.clone()));
                                out.push((bold_family_key(name), faces.bold_arc.clone()));
                            }
                            out
                        })
                        .unwrap_or_default();
                    if !newly_loaded.is_empty() {
                        prewarm_font_faces(&newly_loaded);
                    }
                    LOADED_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    READY_TO_INSTALL.store(true, std::sync::atomic::Ordering::Release);
                    for wake in wakes {
                        wake.request_repaint();
                    }
                }
            }
        });
        tx
    })
}

/// 检查后台线程是否已完成新字体字节加载并等待挂载到 `egui::Context`。
pub fn take_ready() -> bool {
    READY_TO_INSTALL.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// Per-`Context` readiness check that stays accurate across multiple contexts / tests without
/// cross-context flag theft, and clears the legacy global flag once observed.
pub fn take_ready_for(ctx: &egui::Context) -> bool {
    let cur = LOADED_VERSION.load(std::sync::atomic::Ordering::Acquire);
    let applied = ctx.data(|d| d.get_temp::<u64>(applied_loaded_version_id()));
    let flag = take_ready();
    flag || applied.is_some_and(|v| v != cur)
}

/// 返回是否新增了字体（调用方需要重设 FontDefinitions）。
pub fn ensure(names: &[String]) -> bool {
    ensure_inner(names, true)
}

fn ensure_inner(names: &[String], publish_version: bool) -> bool {
    let log = crate::debug_flags::font_log();
    if log {
        eprintln!("[fonts] ensure enter {} names", names.len());
    }
    // 先在锁外完成磁盘读取与 TTC face 解析，缩短全局字体表持锁时间
    let mut newly_loaded = Vec::new();
    for n in names {
        let key = norm(n);
        if key.is_empty() {
            continue;
        }
        let already = loaded()
            .lock()
            .ok()
            .is_some_and(|m| m.contains_key(&key));
        if already {
            continue;
        }
        if let Some((data, index)) = load(n) {
            if log {
                eprintln!("[fonts] insert {} face {}", n, index);
            }
            let mut reg_data = FontData::from_static(data);
            reg_data.index = index;
            reg_data.synthetic_bold = false;
            let regular_arc = std::sync::Arc::new(reg_data);
            let bold_arc = match load_bold(n) {
                Some((bd, bi)) => {
                    let mut b_data = FontData::from_static(bd);
                    b_data.index = bi;
                    b_data.synthetic_bold = false;
                    std::sync::Arc::new(b_data)
                }
                None => {
                    let mut b_data = FontData::from_static(data);
                    b_data.index = index;
                    b_data.synthetic_bold = true;
                    std::sync::Arc::new(b_data)
                }
            };
            newly_loaded.push((key, WorkbookFaces { regular_arc, bold_arc }));
        } else if let Ok(mut t) = tried_cache().lock() {
            t.insert(key);
        }
    }
    if newly_loaded.is_empty() {
        return false;
    }
    let mut map = match loaded().lock() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let mut changed = false;
    for (key, faces) in newly_loaded {
        if let std::collections::hash_map::Entry::Vacant(entry) = map.entry(key) {
            entry.insert(faces);
            changed = true;
        }
    }
    if changed && publish_version {
        LOADED_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    if log {
        eprintln!("[fonts] ensure changed={} size={}", changed, map.len());
    }
    changed
}

pub fn apply(fonts: &mut egui::FontDefinitions) {
    let log = crate::debug_flags::font_log();
    let map = match loaded().lock() {
        Ok(m) => m,
        Err(e) => {
            if log {
                eprintln!("[fonts] lock poisoned: {e}");
            }
            return;
        }
    };
    for (name, faces) in map.iter() {
        for (key, data_arc, fallbacks) in [
            (
                family_key(name),
                &faces.regular_arc,
                &["sys-ui-msyh", "noto-sans"][..],
            ),
            (
                bold_family_key(name),
                &faces.bold_arc,
                &["sys-ui-msyh-b", "noto-sans-bold", "sys-ui-msyh", "noto-sans"][..],
            ),
        ] {
            fonts.font_data.insert(key.clone(), data_arc.clone());
            if log {
                eprintln!(
                    "[fonts] apply {:?} index={} synthetic_bold={}",
                    key, data_arc.index, data_arc.synthetic_bold
                );
            }
            let mut chain = vec![key.clone()];
            for &fb in fallbacks {
                if fonts.font_data.contains_key(fb) {
                    chain.push(fb.to_owned());
                }
            }
            fonts
                .families
                .insert(egui::FontFamily::Name(key.into()), chain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_bytes_cache_concurrent_first_miss_loads_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        static LOADS: AtomicUsize = AtomicUsize::new(0);
        static BYTES: [u8; 4] = [1, 2, 3, 4];
        let cache = Arc::new(StaticBytesCache::default());
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    cache
                        .get_or_load("same.ttc", || {
                            LOADS.fetch_add(1, Ordering::SeqCst);
                            // 拉宽旧实现的 TOCTOU 窗口；断言只看加载次数，不看耗时。
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            Some(&BYTES[..])
                        })
                        .map(|b| b.as_ptr() as usize)
                })
            })
            .collect();
        let ptrs: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(LOADS.load(Ordering::SeqCst), 1, "同一文件并发首次 miss 只能加载一次");
        assert!(ptrs.iter().all(|p| *p == Some(BYTES.as_ptr() as usize)));
    }

    #[test]
    fn static_bytes_cache_does_not_cache_failed_load() {
        static BYTES: [u8; 2] = [9, 9];
        let cache = StaticBytesCache::default();
        assert_eq!(cache.get_or_load("missing.ttf", || None), None);
        let mut loaded = 0;
        let got = cache.get_or_load("missing.ttf", || {
            loaded += 1;
            Some(&BYTES[..])
        });
        assert_eq!(got.map(<[u8]>::as_ptr), Some(BYTES.as_ptr()));
        assert_eq!(loaded, 1, "加载失败不应被缓存，后续调用须重试");
        assert_eq!(
            cache.get_or_load("missing.ttf", || panic!("命中缓存后不应再加载")),
            Some(&BYTES[..])
        );
    }

    #[test]
    fn resolves_common_chinese_and_latin_fonts() {
        let (data, idx) = load("宋体").expect("本机应有 simsun.ttc");
        assert!(!data.is_empty());
        assert_eq!(face_index(&data, "宋体"), Some(idx));
        let (data, idx) = load("微软雅黑").expect("本机应有 msyh.ttc");
        assert_eq!(face_index(&data, "微软雅黑"), Some(idx));
        let (data, idx) = load("Arial").expect("本机应有 arial.ttf");
        assert_eq!(face_index(&data, "Arial"), Some(idx));
    }

    #[test]
    fn loads_real_bold_face_when_present() {
        let (data, idx) = load_bold("微软雅黑").expect("本机应有 msyhbd.ttc");
        assert_eq!(face_index(&data, "微软雅黑"), Some(idx));
        assert!(load_bold("宋体").is_none(), "宋体没有粗体字面");
    }

    #[test]
    fn workbook_simsun_bold_preserves_metrics_and_adds_ink() {
        let _env = crate::test_env::TestEnv::new("simsun-bold");
        ensure(&["宋体".into(), "Arial".into()]);
        let mut defs = egui::FontDefinitions::default();
        apply(&mut defs);
        let regular = &defs.font_data["sys:宋体"];
        let bold = &defs.font_data["sysbold:宋体"];
        assert!(std::ptr::eq(regular.font.as_ref(), bold.font.as_ref()));
        assert_eq!(regular.index, bold.index);
        assert!(!regular.synthetic_bold && bold.synthetic_bold);
        assert!(!defs.font_data["sysbold:arial"].synthetic_bold);

        let ctx = egui::Context::default();
        install(&ctx, defs);
        let _ = ctx.run(Default::default(), |ctx| {
            begin_frame(ctx);
            let (bold_family, _, _) = super::super::bold_font("宋体", 18.0);
            assert_eq!(bold_family, egui::FontFamily::Name("sysbold:宋体".into()));
            ctx.fonts(|fonts| {
                let layout = |family| {
                    fonts.layout_no_wrap(
                        "K1234 #CONTAINER 提单号".into(),
                        egui::FontId::new(18.0, family),
                        egui::Color32::BLACK,
                    )
                };
                let regular = layout(super::super::cell_family("宋体"));
                let bold = layout(bold_family);
                assert_eq!(regular.size(), bold.size());
                let atlas = fonts.texture_atlas();
                let atlas = atlas.lock();
                let ink = |glyph: &egui::epaint::text::Glyph| -> f32 {
                    let uv = glyph.uv_rect;
                    let mut sum = 0.0;
                    for y in uv.min[1]..uv.max[1] {
                        for x in uv.min[0]..uv.max[0] {
                            sum += atlas.image()[(usize::from(x), usize::from(y))];
                        }
                    }
                    sum
                };
                for (a, b) in regular.rows[0].glyphs.iter().zip(&bold.rows[0].glyphs) {
                    assert_eq!((a.pos, a.advance_width), (b.pos, b.advance_width));
                    if !a.chr.is_whitespace() {
                        assert!(ink(b) > ink(a), "{}", a.chr);
                    }
                }
            });
        });
    }

    #[test]
    fn unknown_font_falls_back() {
        assert!(load("绝对不存在的字体 XYZ").is_none());
        assert!(!is_loaded("绝对不存在的字体 XYZ"));
    }

    #[test]
    fn ensure_is_idempotent() {
        let _ = ensure(&["宋体".to_string()]);
        let mut defs = egui::FontDefinitions::default();
        apply(&mut defs);
        assert!(defs.families.contains_key(&egui::FontFamily::Name("sys:宋体".into())));
        assert!(!ensure(&["宋体".to_string()]));
    }

    #[test]
    fn workbook_font_becomes_available_only_in_the_context_that_installed_it() {
        let _ = ensure(&["微软雅黑".into()]);
        let mut defs = egui::FontDefinitions::default();
        apply(&mut defs);
        let ctx = egui::Context::default();
        install(&ctx, defs);
        let _ = ctx.run(Default::default(), |ctx| {
            begin_frame(ctx);
            assert!(is_bold_loaded("微软雅黑"));
        });
        let bare = egui::Context::default();
        let _ = bare.run(Default::default(), |ctx| {
            begin_frame(ctx);
            assert!(!is_bold_loaded("微软雅黑"));
        });
        let _ = ctx.run(Default::default(), |ctx| {
            begin_frame(ctx);
            assert!(is_bold_loaded("微软雅黑"));
        });
    }

    #[test]
    fn latin_system_font_chains_cjk_fallback() {
        let _ = ensure(&["Arial".to_string()]);
        let mut d = egui::FontDefinitions::default();
        d.font_data
            .insert("noto-sans".to_owned(), egui::FontData::from_static(&[]).into());
        apply(&mut d);
        let fam = d
            .families
            .get(&egui::FontFamily::Name("sys:arial".into()))
            .expect("sys:arial 必须存在");
        assert_eq!(fam.first().map(String::as_str), Some("sys:arial"));
        assert!(
            fam.iter().any(|k| k == "noto-sans"),
            "西文系统字体族必须串接中文回退字库以防保存重开后汉字变成问号，实际: {fam:?}"
        );
    }

    #[test]
    fn ui_cjk_sync_maps_system_serif_fonts() {
        let cjk = load_ui_cjk_sync();
        assert!(cjk.has_any());
        #[cfg(windows)]
        {
            assert!(
                cjk.serif_cjk.is_some() || cjk.serif_latin.is_some(),
                "Windows 环境应能零拷贝映射系统宋体或 Georgia 衬线字体"
            );
        }
    }

    #[test]
    fn embedded_medium_cjk_is_true_500_weight() {
        let face = ttf_parser::Face::parse(FONT_SANS_MEDIUM, 0)
            .expect("内嵌 NotoSansSC-Medium.subset.ttf 必须可解析");
        assert_eq!(
            face.weight(),
            ttf_parser::Weight::Medium,
            "内嵌 Medium 中文字体必须是真 500 字重"
        );
        for ch in ['开', '始', '文', '件', '表', '格', '设', '置', '助', '手', '审', '计'] {
            assert!(
                face.glyph_index(ch).is_some(),
                "Medium CJK 子集应包含常用 UI 汉字 '{ch}'"
            );
        }
    }

    #[test]
    fn install_enriches_ui_medium_and_registers_ui_italic() {
        let mut defs = egui::FontDefinitions::default();
        defs.font_data.insert(
            "sys-ui-segoe-sb".to_owned(),
            FontData::from_static(FONT_SANS_MEDIUM).into(),
        );
        defs.font_data.insert(
            "sys-ui-msyh".to_owned(),
            FontData::from_static(FONT_SANS_MEDIUM).into(),
        );
        defs.font_data.insert(
            "noto-sans".to_owned(),
            FontData::from_static(FONT_SANS_MEDIUM).into(),
        );
        defs.families.insert(
            egui::FontFamily::Name("ui-medium".into()),
            vec![
                "sys-ui-segoe-sb".to_owned(),
                "sys-ui-msyh".to_owned(),
                "noto-sans".to_owned(),
            ],
        );

        enrich_ui_families(&mut defs);

        let med = defs
            .families
            .get(&egui::FontFamily::Name("ui-medium".into()))
            .expect("ui-medium 必须存在");
        assert!(defs.font_data.contains_key("noto-sans-medium"));
        let pos_sb = med.iter().position(|k| k == "sys-ui-segoe-sb").unwrap();
        let pos_med = med.iter().position(|k| k == "noto-sans-medium").unwrap();
        let pos_msyh = med.iter().position(|k| k == "sys-ui-msyh").unwrap();
        let pos_noto = med.iter().position(|k| k == "noto-sans").unwrap();
        assert!(
            pos_sb < pos_med && pos_med < pos_msyh && pos_msyh < pos_noto,
            "ui-medium 回退链顺序错误: {med:?}"
        );

        let med_hinted = defs
            .families
            .get(&egui::FontFamily::Name("ui-medium-hinted".into()))
            .expect("ui-medium-hinted 必须在存在 sys-ui-msyh 时注册");
        let h_sb = med_hinted
            .iter()
            .position(|k| k == "sys-ui-segoe-sb")
            .unwrap();
        let h_msyh = med_hinted.iter().position(|k| k == "sys-ui-msyh").unwrap();
        let h_med = med_hinted
            .iter()
            .position(|k| k == "noto-sans-medium")
            .unwrap();
        assert!(
            h_sb < h_msyh && h_msyh < h_med,
            "ui-medium-hinted 回退链顺序错误: {med_hinted:?}"
        );

        let italic = defs
            .families
            .get(&egui::FontFamily::Name("ui-italic".into()))
            .expect("ui-italic 必须已注册");
        assert!(!italic.is_empty(), "ui-italic 不能为空");
        #[cfg(windows)]
        {
            assert_eq!(
                italic.first().map(String::as_str),
                Some("sys-ui-segoe-i"),
                "Windows 环境下 ui-italic 首位应为 segoeuii.ttf 映射"
            );
            let italic_bytes = file_bytes("segoeuii.ttf").expect("Windows 应存在 segoeuii.ttf");
            let face = ttf_parser::Face::parse(italic_bytes, 0).expect("segoeuii.ttf 可解析");
            assert!(face.is_italic(), "segoeuii.ttf 必须为真实斜体字面");
        }

        let ctx = egui::Context::default();
        install(&ctx, egui::FontDefinitions::default());
        let _ = ctx.run(Default::default(), |ctx| {
            let fams = ctx.fonts(|f| f.families());
            assert!(fams.contains(&egui::FontFamily::Name("ui-medium".into())));
            assert!(fams.contains(&egui::FontFamily::Name("ui-italic".into())));
        });
    }

    #[test]
    fn install_if_changed_reuses_arc_ptrs_and_skips_noop_generation_bump() {
        let _env = crate::test_env::TestEnv::new("font-arc-reuse-noop");
        let _ = ensure(&["宋体".into(), "Arial".into()]);

        // 1. Repeated `font_defs()` + `apply()` calls must reuse identical `Arc<FontData>` pointers
        //    so `update_definitions_in_place` hits O(1) `Arc::ptr_eq` instead of megabyte `memcmp`.
        let defs_a = crate::font_defs();
        let defs_b = crate::font_defs();
        for key in ["noto-sans", "inter", "sys:宋体", "sysbold:宋体", "sys:arial", "sysbold:arial"] {
            let a = defs_a.font_data.get(key).expect("expected font key in defs_a");
            let b = defs_b.font_data.get(key).expect("expected font key in defs_b");
            assert!(
                std::sync::Arc::ptr_eq(a, b),
                "font_data[{key}] must reuse identical Arc<FontData> pointer across font_defs() calls"
            );
        }

        // 2. Mid-session no-op `install_if_changed` must return `false`, preserve TextureAtlas,
        //    and NOT bump `generation()`.
        let ctx = egui::Context::default();
        let ver0 = loaded_version();
        assert!(install_if_changed_at_version(&ctx, defs_a.clone(), Some(ver0)));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            begin_frame(ctx);
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label("warmup");
            });
        });
        let atlas_before = crate::grid_render_cache::FontAtlasId::current(&ctx);
        let gen_before = generation();
        assert!(
            !install_if_changed_at_version(&ctx, defs_b, Some(loaded_version())),
            "identical FontDefinitions mid-session must be a no-op"
        );
        assert_eq!(
            generation(),
            gen_before,
            "no-op install_if_changed must not bump system_fonts::generation()"
        );
        assert!(
            crate::grid_render_cache::FontAtlasId::current(&ctx) == atlas_before,
            "no-op install_if_changed must preserve FontAtlasId"
        );

        // 3. Adding a new family must return `true`, preserve TextureAtlas, activate immediately,
        //    and advance `generation()`.
        let mut defs_c = defs_a;
        defs_c.families.insert(
            egui::FontFamily::Name("sys:custom-test-fam".into()),
            defs_c
                .families
                .get(&egui::FontFamily::Proportional)
                .cloned()
                .unwrap_or_default(),
        );
        assert!(install_if_changed_at_version(&ctx, defs_c, Some(loaded_version())));
        assert!(
            generation() > gen_before,
            "effective font change must advance system_fonts::generation()"
        );
        assert!(
            crate::grid_render_cache::FontAtlasId::current(&ctx) == atlas_before,
            "in-place merge must preserve TextureAtlas"
        );
        let has_new = ctx.fonts(|f| {
            f.families()
                .into_iter()
                .any(|fam| fam == egui::FontFamily::Name("sys:custom-test-fam".into()))
        });
        assert!(has_new, "newly merged family must be active immediately");

        // 4. Per-context `take_ready_for(ctx)` must independently notify multiple contexts
        //    even after one context clears the legacy global flag.
        let ctx2 = egui::Context::default();
        let stale_ver = loaded_version().saturating_sub(1);
        let _ = install_if_changed_at_version(&ctx, crate::font_defs(), Some(stale_ver));
        let _ = install_if_changed_at_version(&ctx2, crate::font_defs(), Some(stale_ver));
        LOADED_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        READY_TO_INSTALL.store(true, std::sync::atomic::Ordering::Release);
        assert!(take_ready_for(&ctx), "first context observes ready update");
        assert!(
            take_ready_for(&ctx2),
            "second context must still observe version advance after first context cleared global flag"
        );
        let latest = loaded_version();
        let _ = install_if_changed_at_version(&ctx2, crate::font_defs(), Some(latest));
        assert!(!take_ready_for(&ctx2), "synced context must not spuriously re-trigger");
    }

    #[test]
    fn is_tabular_numeric_display_matches_financial_figures_and_excludes_cjk_and_labels() {
        for expected_true in [
            "0",
            "42",
            "-123.45",
            "1,284,500.00",
            "¥ 1,284,500.00",
            "¥1,284,500.00",
            "￥ 98,765.43",
            "$1,234.56",
            "-$98.50",
            "€ 45,200.00",
            "£120.00",
            "USD 1,284,500.00",
            "CNY 50,000.00",
            "HK$ 8,800.00",
            "1,284,500.00 USD",
            "(12,345.67)",
            "(¥ 12,345.67)",
            "(USD 12,345.67)",
            "¥ (12,345.67)",
            "+18.4%",
            "-3.25%",
            "100.0%",
            "12.5‰",
            "2026-12-11",
            "2026/12/11 09:30:00",
            "14:30:00",
            "1.23E+08",
            "-4.56e-03",
            "3/4",
            "1 1/2",
        ] {
            assert!(
                is_tabular_numeric_display(expected_true),
                "expected tabular numeric match for `{expected_true}`"
            );
        }

        for expected_false in [
            "",
            "   ",
            "-",
            "()",
            "USD",
            "¥",
            "资产负债表",
            "2026年12月11日",
            "第1季度",
            "人民币 1,000 元",
            "合计 12,345",
            "SKU-001",
            "E001",
            "Q1 2026",
            "Item 123",
            "Sheet1",
            "#DIV/0!",
            "#REF!",
            "#N/A",
            "TRUE",
            "FALSE",
            "100px",
            "v2.3.0",
            "123abc",
            "12E",
        ] {
            assert!(
                !is_tabular_numeric_display(expected_false),
                "expected non-tabular text for `{expected_false}`"
            );
        }
    }

    #[test]
    fn tabular_families_register_with_zero_fallback_panic_and_equal_digit_widths() {
        // 1. Bare uninitialized Context falls back safely without panicking.
        let bare = egui::Context::default();
        let _ = bare.run(Default::default(), |ctx| {
            let fam = tabular_family_in(ctx, false, egui::FontFamily::Proportional);
            assert_eq!(fam, egui::FontFamily::Proportional);
            let bold_fam = tabular_family_in(ctx, true, egui::FontFamily::Proportional);
            assert_eq!(bold_fam, egui::FontFamily::Proportional);
            ctx.fonts(|f| {
                let g = f.layout_no_wrap(
                    "¥ 1,284,500.00".into(),
                    egui::FontId::new(13.0, fam),
                    egui::Color32::BLACK,
                );
                assert!(g.size().x > 0.0);
            });
        });

        // 2. Installed Context registers both `cell-tabular` and `cell-tabular-bold` with
        //    identical digit advance widths between digits '1'/'8' and between regular & bold.
        let ctx = egui::Context::default();
        install(&ctx, crate::font_defs());
        let _ = ctx.run(Default::default(), |ctx| {
            begin_frame(ctx);
            assert!(is_tabular_loaded(false));
            assert!(is_tabular_loaded(true));
            let reg_fam = tabular_family_in(ctx, false, egui::FontFamily::Proportional);
            let bold_fam = tabular_family_in(ctx, true, egui::FontFamily::Proportional);
            assert_eq!(reg_fam, tabular_family());
            assert_eq!(bold_fam, tabular_bold_family());

            ctx.fonts(|f| {
                let layout = |text: &str, fam: egui::FontFamily| {
                    f.layout_no_wrap(
                        text.to_owned(),
                        egui::FontId::new(14.0, fam),
                        egui::Color32::BLACK,
                    )
                };
                let ones = layout("1,111,111.11", reg_fam.clone());
                let eights = layout("8,888,888.88", reg_fam.clone());
                assert!(
                    (ones.size().x - eights.size().x).abs() < 0.5,
                    "tabular digits must share identical advance width: ones={} vs eights={}",
                    ones.size().x,
                    eights.size().x
                );
                let bold_eights = layout("8,888,888.88", bold_fam.clone());
                assert!(
                    (bold_eights.size().x - eights.size().x).abs() < 0.5,
                    "bold total rows must align vertically with regular tabular rows: bold={} vs reg={}",
                    bold_eights.size().x,
                    eights.size().x
                );
                // Currency + CJK fallback in tabular family must also layout cleanly without panic.
                let mixed = layout("¥ (12,345.67) +18.4%", reg_fam);
                assert!(mixed.size().x > 0.0);
            });
        });

        // 3. Minimal FontDefinitions::default() (without embedded mono/noto) still enriches non-empty chains.
        let mut minimal = egui::FontDefinitions::default();
        enrich_ui_families(&mut minimal);
        assert!(
            !minimal.families[&tabular_family()].is_empty(),
            "cell-tabular must never have an empty fallback chain"
        );
        assert!(
            !minimal.families[&tabular_bold_family()].is_empty(),
            "cell-tabular-bold must never have an empty fallback chain"
        );
    }

    #[test]
    fn ui_cjk_sync_override_only_for_dump_or_shot() {
        let env = crate::test_env::TestEnv::new("ui-cjk-sync-override");
        assert!(
            !crate::should_load_ui_cjk_sync(),
            "常规冷启动不应同步阻塞加载 50+ MiB UI CJK 字体"
        );
        env.sc("SC_DUMP", "1");
        assert!(crate::should_load_ui_cjk_sync(), "SC_DUMP 模式下应同步等待 UI CJK 字体");

        let env2 = {
            drop(env);
            crate::test_env::TestEnv::new("ui-cjk-shot-override")
        };
        assert!(!crate::should_load_ui_cjk_sync());
        env2.sc("SC_SHOT", "1");
        assert!(crate::should_load_ui_cjk_sync(), "SC_SHOT 模式下应同步等待 UI CJK 字体");
    }

    #[test]
    fn async_ui_cjk_request_populates_cache_and_notifies_waiters() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let _env = crate::test_env::TestEnv::new("ui-cjk-async-state");
        let ctx = egui::Context::default();
        let initial_ver = loaded_version();
        let was_cached_before = ui_cjk_cached().is_some();
        let mut defs = crate::font_defs();
        crate::install_ui_system_fonts_with_cjk(&mut defs, None);
        let _ = install_if_changed_at_version(&ctx, defs, Some(initial_ver));

        let repainted = Arc::new(AtomicBool::new(false));
        let saw_cached_on_wake = Arc::new(AtomicBool::new(false));
        {
            let repainted = repainted.clone();
            let saw_cached_on_wake = saw_cached_on_wake.clone();
            ctx.set_request_repaint_callback(move |_info| {
                if ui_cjk_cached().is_some() {
                    saw_cached_on_wake.store(true, Ordering::Release);
                }
                repainted.store(true, Ordering::Release);
            });
        }

        // 无论本进程前序测试是否已加载过 UI CJK，request_ui_cjk_async 均应幂等且最终就绪。
        request_ui_cjk_async(&ctx);
        request_ui_cjk_async(&ctx);

        if !was_cached_before {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while (!UI_CJK_PUBLISHED.load(Ordering::Acquire) || !repainted.load(Ordering::Acquire))
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                UI_CJK_PUBLISHED.load(Ordering::Acquire),
                "后台线程应在超时前完成 UI CJK 发布"
            );
            assert!(
                repainted.load(Ordering::Acquire),
                "后台加载 UI CJK 完成后必须触发 ctx.request_repaint() 回调"
            );
            assert!(
                saw_cached_on_wake.load(Ordering::Acquire),
                "触发 request_repaint 回调时 ui_cjk_cached() 必须已可见（防止发布顺序竞态）"
            );
            assert!(
                loaded_version() > initial_ver,
                "首次发布 UI CJK 后 LOADED_VERSION 必须递增"
            );
            assert!(
                take_ready_for(&ctx),
                "后台加载 UI CJK 完成后，当前 Context 的 take_ready_for 必须返回 true"
            );
        }

        // 无论前序并行测试是否已初始化 OnceLock，独立 waiter 经 LoadUiCjk 均必触发发布与重绘唤醒。
        let waiter_ctx = egui::Context::default();
        let waiter_repainted = Arc::new(AtomicBool::new(false));
        let waiter_saw_cached = Arc::new(AtomicBool::new(false));
        {
            let waiter_repainted = waiter_repainted.clone();
            let waiter_saw_cached = waiter_saw_cached.clone();
            waiter_ctx.set_request_repaint_callback(move |_info| {
                if ui_cjk_cached().is_some() {
                    waiter_saw_cached.store(true, Ordering::Release);
                }
                waiter_repainted.store(true, Ordering::Release);
            });
        }
        let _ = async_loader().send(LoaderMsg::LoadUiCjk(waiter_ctx.clone()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (!UI_CJK_PUBLISHED.load(Ordering::Acquire)
            || !waiter_repainted.load(Ordering::Acquire))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let cached = ui_cjk_cached().expect("后台线程应在超时前完成 UI CJK 字体映射");
        assert!(cached.has_any(), "Windows 环境应至少映射成功一种 UI CJK/衬线系统字体");
        assert!(UI_CJK_PUBLISHED.load(Ordering::Acquire));
        assert!(
            waiter_repainted.load(Ordering::Acquire),
            "LoadUiCjk 完成后必须通过 request_repaint 回调唤醒等待 Context"
        );
        assert!(
            waiter_saw_cached.load(Ordering::Acquire),
            "waiter 收到 request_repaint 回调时 ui_cjk_cached() 必须已发布可见"
        );

        // 同步热更新到最新定义后，在无其他并发后台字体完成的前提下 take_ready_for 不应再误报。
        let synced_ver = loaded_version();
        assert!(synced_ver > 0, "UI CJK 发布后 LOADED_VERSION 必须大于 0");
        let mut defs2 = crate::font_defs();
        crate::install_ui_system_fonts_with_cjk(&mut defs2, Some(cached));
        let _ = install_if_changed_at_version(&ctx, defs2, Some(synced_ver));
        let _ = take_ready();
        if loaded_version() == synced_ver {
            assert!(
                !take_ready_for(&ctx),
                "完成热更新并记录版本后，take_ready_for 不应重复触发"
            );
        }
    }

    #[test]
    fn async_ui_cjk_two_stage_hotswap_preserves_atlas_and_updates_families() {
        let _env = crate::test_env::TestEnv::new("ui-cjk-hotswap");
        let ctx = egui::Context::default();

        // 阶段 1：模拟冷启动首帧（cjk = None），仅挂轻量西文字体 + 内嵌 noto-sans / noto-sans-medium。
        let mut defs_frame1 = crate::font_defs();
        crate::install_ui_system_fonts_with_cjk(&mut defs_frame1, None);
        assert!(
            !defs_frame1.font_data.contains_key("sys-ui-msyh")
                && !defs_frame1.font_data.contains_key("sys-ui-msyh-b")
                && !defs_frame1.font_data.contains_key("sys-serif-cjk"),
            "首帧离线态不应包含同步映射的大体积 CJK/宋体系统字体"
        );
        assert!(install_if_changed_at_version(&ctx, defs_frame1, Some(0)));
        crate::ui_kit::notify_fonts_changed();

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            begin_frame(ctx);
            let med_font = crate::ui_kit::medium_in(ctx, 12.0);
            ctx.fonts(|f| {
                let fams = f.families();
                assert!(
                    !fams.contains(&egui::FontFamily::Name("ui-medium-hinted".into())),
                    "首帧未加载 sys-ui-msyh 前不应注册 ui-medium-hinted"
                );
                let g_prop = f.layout_no_wrap(
                    "最近打开 · 资产负债表".into(),
                    egui::FontId::proportional(13.0),
                    egui::Color32::BLACK,
                );
                assert!(g_prop.size().x > 0.0, "首帧中文正文应通过内嵌 noto-sans 正常排版");
                let g_med = f.layout_no_wrap(
                    "开始使用".into(),
                    med_font,
                    egui::Color32::BLACK,
                );
                assert!(g_med.size().x > 0.0, "首帧中文中黑应通过内嵌 noto-sans-medium 正常排版");
                let g_serif = f.layout_no_wrap(
                    "宋体回退测试".into(),
                    egui::FontId::new(13.0, egui::FontFamily::Name("cjk-serif".into())),
                    egui::Color32::BLACK,
                );
                assert!(g_serif.size().x > 0.0, "首帧衬线字族应安全回退内嵌字体且不 panic");
            });
        });

        let atlas_before = crate::grid_render_cache::FontAtlasId::current(&ctx);
        let gen_before = generation();

        // 阶段 2：后台 CJK 映射就绪后热切换到次帧，必须原位更新而不重建 TextureAtlas。
        let cjk = load_ui_cjk_sync();
        let mut defs_frame2 = crate::font_defs();
        crate::install_ui_system_fonts_with_cjk(&mut defs_frame2, Some(cjk));
        assert!(
            install_if_changed_at_version(&ctx, defs_frame2, Some(1)),
            "加载 UI CJK 后的 FontDefinitions 变化必须被识别并触发热更新"
        );
        crate::ui_kit::notify_fonts_changed();

        assert!(
            crate::grid_render_cache::FontAtlasId::current(&ctx) == atlas_before,
            "异步 UI CJK 热切换必须走 update_definitions_in_place，不得清空重造 TextureAtlas"
        );
        assert!(
            generation() > gen_before,
            "热切换 UI CJK 后必须递增 system_fonts::generation() 以刷新下游缓存"
        );

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            begin_frame(ctx);
            #[cfg(windows)]
            {
                if cjk.msyh_ui.is_some() {
                    assert!(
                        ctx.fonts(|f| f
                            .families()
                            .contains(&egui::FontFamily::Name("ui-medium-hinted".into()))),
                        "热切换后应自动注册 ui-medium-hinted"
                    );
                    assert_eq!(
                        crate::ui_kit::medium_in(ctx, 12.0).family,
                        egui::FontFamily::Name("ui-medium-hinted".into()),
                        "notify_fonts_changed 后 100% DPI 12pt medium_in 应切至 ui-medium-hinted"
                    );
                }
                if cjk.serif_cjk.is_some() {
                    let has_serif = ctx.fonts(|f| {
                        f.lock()
                            .fonts
                            .definitions()
                            .font_data
                            .contains_key("sys-serif-cjk")
                    });
                    assert!(has_serif, "热切换后应挂载 sys-serif-cjk");
                }
            }
        });
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::*;

    #[test]
    fn m5p3b_1024_unknown_font_negative_cache_is_bounded() {
        let _env = crate::test_env::TestEnv::new("m5p3b-1024-font-neg-cache");
        let ctx = egui::Context::default();
        let prefix = "m5p3bunknownfont";

        for batch in 0..6u32 {
            let names: Vec<String> = (0..100u32)
                .map(|i| format!("{prefix}{batch:02}x{i:03}"))
                .collect();
            assert!(
                names.iter().all(|n| file_candidates(n).is_empty()),
                "synthetic font names must have no file candidates"
            );
            request_async(&names, &ctx);
        }

        let sync_names: Vec<String> = (0..200u32)
            .map(|i| format!("{prefix}sync{i:03}"))
            .collect();
        assert!(!ensure(&sync_names));

        let retained = TRIED
            .get()
            .and_then(|m| m.lock().ok())
            .map_or(0, |guard| {
                guard.iter().filter(|k| k.starts_with(prefix)).count()
            });
        assert!(
            retained <= 256,
            "unknown font negative cache must stay bounded across repeated batches, retained={retained} of 800"
        );

        let _ = ensure(&["宋体".to_string()]);
        assert!(!ensure(&["宋体".to_string()]));
    }
}
