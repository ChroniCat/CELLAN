//! 外部数据源：导入 CSV/TSV、从另一张表取数，并且可以刷新。
//!
//! 这不是真正的 Power Query —— 没有 M 语言、没有查询折叠、没有多表连接。
//! 它解决的是最常见的两件事：把网盘上的 CSV 拉进表里、把另一张表的区间
//! 同步过来，而且改完源文件后能一键刷新。
//!
//! 数据源信息存在工作簿的自定义名称里（`_sc_src_1` …），文本是一个字符串常量，
//! Excel 打开时只会看到几个名字，不影响任何计算。

use crate::model::{Cell, DateSystem, Sheet, Value};
use crate::style::StyleTable;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    /// 本地 CSV/TSV：路径、分隔符、首行是否表头
    Csv { path: String, delim: char, header: bool },
    /// 同一工作簿里的另一张表：表名 + 区间
    Internal { sheet: String, rect: (u32, u32, u32, u32) },
    /// A structural edit destroyed the binding. Retain its definition for reimport and history.
    Unbound(Box<Kind>),
}

/// CSV 的持久化配置：编码与“按文本保留”的列（00123、18 位账号）。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CsvOpts {
    /// None = 自动（BOM → UTF-8 → GB18030）
    pub encoding: Option<crate::csv::Encoding>,
    /// 这些列一律按文本写入，不自动转数字
    pub text_cols: Vec<u32>,
    /// 引号字符；默认 `"`
    pub quote: char,
}

impl Default for CsvOpts {
    fn default() -> Self {
        CsvOpts { encoding: None, text_cols: Vec::new(), quote: '"' }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Source {
    pub name: String,
    pub kind: Kind,
    /// 落到哪张表的哪个位置
    pub at: (u32, u32),
    /// 目标工作表名（老工作簿未记录时为 `None`，兼容刷入当前表）
    pub target_sheet: Option<String>,
    /// 上次刷新写出的行列数
    pub rows: u32,
    pub cols: u32,
    /// 仅 CSV 有效；老工作簿里没有这一段时按自动处理
    pub csv_opts: Option<CsvOpts>,
}

/// Remap a binding on the edited sheet. Destination cells must still comprise
/// the same footprint: refreshing a shortened or split region would overwrite
/// neighbouring data. An internal read range can safely grow or shrink.
pub(crate) fn remap_sources(
    wb: &mut crate::Workbook, sheet_idx: usize, axis: crate::refs::Axis,
    band: Option<(u32, u32)>, map: impl Fn(u32, u32) -> Option<(u32, u32)>,
) {
    remap_source_slice(&mut wb.sources, &wb.sheets[sheet_idx].name, wb.sheets.len() == 1, axis, band, map);
}

pub(crate) fn remap_source_slice(
    sources: &mut [Source], target: &str, one_sheet: bool, axis: crate::refs::Axis,
    band: Option<(u32, u32)>, map: impl Fn(u32, u32) -> Option<(u32, u32)>,
) {
    let remap = |rect: (u32, u32, u32, u32), preserve_full_axis: bool| {
        let (a, b, cross_a, cross_b, limit) = match axis {
            crate::refs::Axis::Row => (rect.0, rect.2, rect.1, rect.3, MAX_SRC_ROWS),
            crate::refs::Axis::Col => (rect.1, rect.3, rect.0, rect.2, MAX_SRC_COLS),
        };
        if band.is_some_and(|(lo, hi)| hi < cross_a || lo > cross_b) { return Some(rect); }
        if preserve_full_axis && band.is_none() && a == 0 && b == limit - 1 { return Some(rect); }
        let (lo, hi) = map(a, b)?;
        if hi >= limit { return None; }
        if (lo, hi) != (a, b) && band.is_some_and(|(lo, hi)| lo > cross_a || hi < cross_b) {
            return None; // only part of this rectangle shifted
        }
        Some(match axis {
            crate::refs::Axis::Row => (lo, rect.1, hi, rect.3),
            crate::refs::Axis::Col => (rect.0, lo, rect.2, hi),
        })
    };
    for source in sources {
        if matches!(source.kind, Kind::Unbound(_)) { continue; }
        if source.target_sheet.as_ref().is_none_or(|name| name.eq_ignore_ascii_case(target)) {
            let (r, c) = source.at;
            let rect = source.destination_rect();
            let mapped = remap(rect, false);
            if mapped != Some(rect) {
                match mapped {
                    Some((r1, c1, r2, c2)) if r2 - r1 == rect.2 - r && c2 - c1 == rect.3 - c
                        && (source.target_sheet.is_some() || one_sheet) => {
                        source.at = (r1, c1);
                        source.target_sheet.get_or_insert_with(|| target.to_owned());
                    }
                    _ => { source.kind = Kind::Unbound(Box::new(source.kind.clone())); continue; }
                }
            }
        }
        if let Kind::Internal { sheet, rect } = &mut source.kind
            && sheet.eq_ignore_ascii_case(target) {
            if let Some(updated) = remap(*rect, true) {
                *rect = updated;
            } else {
                source.kind = Kind::Unbound(Box::new(source.kind.clone()));
            }
        }
    }
}

pub const UNBOUND_SOURCE: &str = "结构编辑已使数据源的绑定区域失效，请重新选择区域并导入";

const MAX_SRC_ROWS: u32 = crate::sync::MAX_ROWS;
const MAX_SRC_COLS: u32 = crate::sync::MAX_COLS;

fn clamp_source_bounds(at: (u32, u32), rows: u32, cols: u32) -> Option<((u32, u32), u32, u32)> {
    if at.0 >= MAX_SRC_ROWS || at.1 >= MAX_SRC_COLS {
        return None;
    }
    let max_r = MAX_SRC_ROWS - at.0;
    let max_c = MAX_SRC_COLS - at.1;
    Some((at, rows.min(max_r), cols.min(max_c)))
}

fn default_wire_quote() -> char {
    '"'
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "k")]
enum SourceWireKind {
    #[serde(rename = "unbound")]
    Unbound { source: Box<SourceWireKind> },
    #[serde(rename = "csv")]
    Csv {
        p: String,
        d: char,
        h: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        e: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tc: Vec<u32>,
        #[serde(default = "default_wire_quote")]
        q: char,
    },
    #[serde(rename = "sheet")]
    Internal {
        s: String,
        r: (u32, u32, u32, u32),
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SourceWireV2 {
    #[serde(flatten)]
    kind: SourceWireKind,
    at: (u32, u32),
    #[serde(default)]
    rows: u32,
    #[serde(default)]
    cols: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
}

fn strip_outer_excel_quotes(text: &str) -> &str {
    let trimmed = text.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
}

fn parse_source_v2(name: &str, text: &str) -> Option<Source> {
    let body = strip_outer_excel_quotes(text);
    let payload = body.strip_prefix("V2:")?;
    let json = payload.replace("\"\"", "\"");
    let wire: SourceWireV2 = serde_json::from_str(&json).ok()?;
    let (at, rows, cols) = clamp_source_bounds(wire.at, wire.rows, wire.cols)?;
    let target_sheet = wire.t.filter(|s| !s.is_empty());
    let (wire_kind, unbound) = match wire.kind {
        SourceWireKind::Unbound { source } => (*source, true),
        source => (source, false),
    };
    let (kind, csv_opts) = match wire_kind {
        SourceWireKind::Unbound { .. } => return None,
        SourceWireKind::Csv { p, d, h, e, tc, q } => {
            let enc = e.as_deref().and_then(crate::csv::Encoding::from_id);
            let opts = if enc.is_some() || !tc.is_empty() || q != '"' {
                Some(CsvOpts { encoding: enc, text_cols: tc, quote: q })
            } else {
                None
            };
            (Kind::Csv { path: p, delim: d, header: h }, opts)
        }
        SourceWireKind::Internal { s, r: (r1, c1, r2, c2) } => {
            let (r1, c1, r2, c2) = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
            if r2 >= MAX_SRC_ROWS || c2 >= MAX_SRC_COLS {
                return None;
            }
            (Kind::Internal { sheet: s, rect: (r1, c1, r2, c2) }, None)
        }
    };
    Some(Source {
        name: name.to_string(),
        kind: if unbound { Kind::Unbound(Box::new(kind)) } else { kind },
        at,
        target_sheet,
        rows,
        cols,
        csv_opts,
    })
}

impl Source {
    pub(crate) fn destination_rect(&self) -> (u32, u32, u32, u32) {
        let (r, c) = self.at;
        (r, c, r.saturating_add(self.rows.saturating_sub(1)), c.saturating_add(self.cols.saturating_sub(1)))
    }

    /// 存进名称管理器 / 自定义文档属性的文本（不带等号，外面包一层双引号当字符串常量）。
    ///
    /// 使用可逆的版本化 JSON 编码（`V2:{...}`），确保含 `|`、双引号、XML 特殊字符的工作表名、
    /// 文件路径及竖线分隔符均能无损往返，同时 `from_name_text` 保留对旧版 `CSV|...`/`SHEET|...` 的读取兼容。
    pub fn to_name_text(&self) -> String {
        fn wire_kind(kind: &Kind, options: Option<&CsvOpts>) -> SourceWireKind {
            match kind {
                Kind::Unbound(source) => SourceWireKind::Unbound { source: Box::new(wire_kind(source, options)) },
                Kind::Csv { path, delim, header } => {
                    let (e, tc, q) = match options {
                        Some(o) => (
                            o.encoding.map(|enc| enc.id().to_string()),
                            o.text_cols.clone(),
                            o.quote,
                        ),
                        None => (None, Vec::new(), '"'),
                    };
                    SourceWireKind::Csv {
                        p: path.clone(),
                        d: *delim,
                        h: *header,
                        e,
                        tc,
                        q,
                    }
                }
                Kind::Internal { sheet, rect } => SourceWireKind::Internal {
                    s: sheet.clone(),
                    r: *rect,
                },
            }
        }
        let wire = SourceWireV2 {
            kind: wire_kind(&self.kind, self.csv_opts.as_ref()),
            at: self.at,
            rows: self.rows,
            cols: self.cols,
            t: self.target_sheet.clone().filter(|s| !s.is_empty()),
        };
        let json = serde_json::to_string(&wire).expect("SourceWireV2 serialization is infallible");
        format!("\"V2:{}\"", json.replace('"', "\"\""))
    }

    /// 从名称文本还原；不认识的返回 None（别的软件写的名字一律忽略）
    pub fn from_name_text(name: &str, text: &str) -> Option<Source> {
        // 1) 优先直接解析 V2 JSON（quick_xml 读取 custom.xml 时已解码 XML 实体，避免把字面 `&quot;` 误转破坏 JSON）
        if let Some(src) = parse_source_v2(name, text) {
            return Some(src);
        }
        // 2) 兼容来自 raw XML（如 legacy definedNames / sources.xml）的实体编码
        let unescaped = text
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        if let Some(src) = parse_source_v2(name, &unescaped) {
            return Some(src);
        }
        // 3) 兼容旧版竖线分隔格式（CSV|... / SHEET|...）
        let body = strip_outer_excel_quotes(&unescaped);
        let f: Vec<&str> = body.split('|').collect();
        let num = |i: usize| -> u32 { f.get(i).and_then(|x| x.parse().ok()).unwrap_or(0) };
        let (kind, raw_at, raw_rows, raw_cols, target_sheet) = match f.first().copied()? {
            "CSV" if f.len() >= 6 => (
                Kind::Csv {
                    path: f[1].replace("\"\"", "\""),
                    delim: f[2].chars().next().unwrap_or(','),
                    header: f[3] != "0",
                },
                (num(4), num(5)),
                num(6),
                num(7),
                f.get(11)
                    .map(|s| s.replace("\"\"", "\""))
                    .filter(|s| !s.is_empty()),
            ),
            "SHEET" if f.len() >= 5 => {
                let r: Vec<u32> = f[2].split(',').filter_map(|x| x.parse().ok()).collect();
                if r.len() != 4 {
                    return None;
                }
                let (r1, c1, r2, c2) = (r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3]));
                if r2 >= MAX_SRC_ROWS || c2 >= MAX_SRC_COLS {
                    return None;
                }
                (
                    Kind::Internal {
                        sheet: f[1].replace("\"\"", "\""),
                        rect: (r1, c1, r2, c2),
                    },
                    (num(3), num(4)),
                    num(5),
                    num(6),
                    f.get(7)
                        .map(|s| s.replace("\"\"", "\""))
                        .filter(|s| !s.is_empty()),
                )
            }
            _ => return None,
        };
        let (at, rows, cols) = clamp_source_bounds(raw_at, raw_rows, raw_cols)?;
        let csv_opts = if matches!(kind, Kind::Csv { .. }) {
            let enc = f.get(8).and_then(|x| crate::csv::Encoding::from_id(x));
            let cols: Vec<u32> = f
                .get(9)
                .map(|x| x.split(',').filter_map(|c| c.trim().parse().ok()).collect())
                .unwrap_or_default();
            let quote = f
                .get(10)
                .and_then(|x| x.strip_prefix('q'))
                .and_then(|n| n.parse::<u32>().ok())
                .and_then(char::from_u32)
                .unwrap_or('"');
            if enc.is_some() || !cols.is_empty() || quote != '"' {
                Some(CsvOpts { encoding: enc, text_cols: cols, quote })
            } else {
                None
            }
        } else {
            None
        };
        Some(Source {
            name: name.to_string(),
            kind,
            at,
            target_sheet,
            rows,
            cols,
            csv_opts,
        })
    }
}

/// 把存的路径解析成真实路径：
/// - 绝对路径且存在 → 直接用
/// - 否则按工作簿所在目录解析（换机器、换盘符也能找到同一个盘上的文件）
pub fn resolve_path(wb: &crate::model::Workbook, stored: &str) -> std::path::PathBuf {
    let stored_nfc = crate::path_norm::normalize_nfc(stored);
    #[cfg(windows)]
    let normalized_sep = stored_nfc.replace('/', "\\");
    #[cfg(not(windows))]
    let normalized_sep = stored_nfc.replace('\\', "/");
    let p = std::path::Path::new(&normalized_sep);
    if p.is_absolute() && p.exists() {
        return p.to_path_buf();
    }
    if let Some(dir) = wb.path.as_ref().and_then(|x| x.parent()) {
        let joined = if p.is_absolute() {
            // 绝对路径失效了：退而求其次，按文件名在同一个目录下找
            match p.file_name() {
                Some(f) => dir.join(f),
                None => dir.join(stored_nfc.as_ref()),
            }
        } else {
            dir.join(p)
        };
        if joined.exists() {
            return joined;
        }
        if let (Some(parent), Some(fname)) = (joined.parent(), joined.file_name())
            && let Some(found) = crate::path_norm::resolve_child_in_dir_nfc(
                parent,
                &fname.to_string_lossy(),
                256,
            )
        {
            return found;
        }
        return joined;
    }
    p.to_path_buf()
}

/// 能不能存成相对路径（和文件放一起时就存相对的，换机器还能用）
pub fn store_path(wb: &crate::model::Workbook, path: &std::path::Path) -> String {
    if let Some(dir) = wb.path.as_ref().and_then(|x| x.parent()) {
        if let Ok(rel) = path.strip_prefix(dir) {
            return crate::path_norm::normalize_nfc_owned(&rel.to_string_lossy().replace('\\', "/"));
        }
        let path_nfc = crate::path_norm::normalize_path_nfc(path);
        let dir_nfc = crate::path_norm::normalize_path_nfc(dir);
        if let Ok(rel) = path_nfc.strip_prefix(dir_nfc.as_ref()) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    crate::path_norm::normalize_nfc_owned(&path.to_string_lossy())
}


fn parse_sources_xml(xml: &str) -> Vec<Source> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<source ") {
        rest = &rest[i..];
        let Some(gt) = rest.find('>') else { break };
        let head = &rest[..gt];
        let name = head
            .find("name=\"")
            .map(|p| {
                let after = &head[p + 6..];
                after.split('"').next().unwrap_or("").to_string()
            })
            .unwrap_or_default();
        let Some(close) = rest.find("</source>") else { break };
        let text = &rest[gt + 1..close];
        if let Some(src) = Source::from_name_text(&name, text) {
            out.push(src);
        }
        rest = &rest[close + 9..];
    }
    out
}

fn parse_sources_from_props_xml(xml: &str) -> Vec<Source> {
    let mut out = Vec::new();
    for (name, text) in read_all_props(xml) {
        if name.starts_with("_sc_src_") {
            if let Some(src) = Source::from_name_text(&name, &text) {
                out.push(src);
            }
        }
    }
    out
}

fn parse_sources_from_defined_names(names: &[(String, Option<usize>, String)]) -> Vec<Source> {
    let mut out = Vec::new();
    for (n, _, t) in names {
        if n.starts_with("_sc_src_") {
            if let Some(src) = Source::from_name_text(n, t) {
                out.push(src);
            }
        }
    }
    out
}

/// 从已打开的 ZIP 与已解析的名称表读取数据源（零额外 `File::open` / `ZipArchive::new`）。
pub(crate) fn read_sources_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    defined_names: &[(String, Option<usize>, String)],
) -> Vec<Source> {
    if let Some(idx) = zip.index_for_name("docProps/custom.xml") {
        if let Ok(mut entry) = zip.by_index(idx) {
            if let Ok(xml) = crate::fixups::read_zip_entry_string_limited(
                &mut entry,
                crate::fixups::MAX_META_PART_BYTES,
            ) {
                let props = parse_sources_from_props_xml(&xml);
                if !props.is_empty() {
                    return props;
                }
            }
        }
    }
    if let Some(idx) = zip.index_for_name("xl/sheetcore/sources.xml") {
        if let Ok(mut entry) = zip.by_index(idx) {
            if let Ok(xml) = crate::fixups::read_zip_entry_string_limited(
                &mut entry,
                crate::fixups::MAX_META_PART_BYTES,
            ) {
                let out = parse_sources_xml(&xml);
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }
    parse_sources_from_defined_names(defined_names)
}

/// 从包里读数据源：优先新部件 `xl/sheetcore/sources.xml`，
/// 老文件里存在 definedNames 的 `_sc_src_*` 也认。
pub fn read_sources(path: &std::path::Path) -> Vec<Source> {
    let props = read_sources_from_props(path);
    if !props.is_empty() {
        return props;
    }
    let out = crate::fixups::read_part_file(path, "xl/sheetcore/sources.xml")
        .and_then(|b| String::from_utf8(b).ok())
        .map(|xml| parse_sources_xml(&xml))
        .unwrap_or_default();
    if out.is_empty() {
        return parse_sources_from_defined_names(&crate::patch::read_defined_names(path));
    }
    out
}


/// 把数据源写进 `docProps/custom.xml`（Excel 的自定义文档属性）。
///
/// 这是**合并**而不是重写：第三方属性（Customer 之类）的类型、fmtid、pid、值都要原样保留，
/// 只替换本应用自己拥有的 `_sc_src_*`。旧实现每次新造整份 XML，用户原有属性全被删掉。
pub fn write_sources(path: &std::path::Path, sources: &[Source]) -> anyhow::Result<()> {
    write_sources_from(path, sources, None)
}

const CP_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";
const VT_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes";

/// 解析后的 `docProps/custom.xml` 结构：保留原有根标签与第三方属性的原始片段，
/// 只标记出应用自己的属性范围。
struct CustomPropsDoc {
    /// 根标签原文（`<Properties ...>` 或 `<cp:Properties ...>`）
    root_raw: String,
    /// 根结束标签原文（`</Properties>` / `</cp:Properties>`）
    root_close: String,
    /// 文档声明（含 `<?xml ...?>` 与其后空白）
    decl: String,
    /// 第三方属性原始片段
    kept: Vec<String>,
    /// 保留属性的最大 pid
    max_pid: u32,
    /// 本应用属性现有的 (name, pid)，替换时按名字复用 pid，连续保存不漂移
    owned: Vec<(String, u32)>,
    /// 属性元素用的前缀（"" 或 "cp:"）；同命名空间的元素前缀应当一致
    prop_prefix: String,
    /// VT 命名空间已绑定的前缀（"vt:" 或别的）；None 表示根上没声明
    vt_prefix: Option<String>,
}

/// 用 quick-xml 按**命名空间 + local name** 解析，而不是字符串找 `<property`：
/// 合法文件里可能是 `<cp:property>`、`<property pid='2'>`（单引号）、
/// 类型元素也可能写成 `<v:lpwstr>`。
fn parse_custom_props(xml: &str) -> Option<CustomPropsDoc> {
    use quick_xml::events::Event;
    use quick_xml::name::{Namespace, ResolveResult};

    let mut reader = quick_xml::NsReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut decl_end = 0usize;
    let mut root_raw: Option<String> = None;
    let mut root_close: Option<String> = None;
    let mut kept: Vec<String> = Vec::new();
    let mut max_pid = 1u32;
    let mut owned: Vec<(String, u32)> = Vec::new();
    let mut prop_prefix = String::new();
    let mut vt_prefix: Option<String> = None;
    let mut depth = 0usize;
    let mut prop_start: Option<(usize, String, bool)> = None; // (pos, raw head, owned)

    loop {
        let pos = reader.buffer_position() as usize;
        let (ns, ev) = reader.read_resolved_event_into(&mut buf).ok()?;
        match ev {
            Event::Decl(_) => decl_end = reader.buffer_position() as usize,
            Event::Start(ref e) => {
                let local = e.local_name();
                let name = local.as_ref();
                if depth == 0 {
                    if name != "Properties" || ns != ResolveResult::Bound(Namespace(CP_NS)) {
                        return None; // 根不是自定义属性文档
                    }
                    let end = reader.buffer_position() as usize;
                    let raw = &xml[pos..end];
                    // 记录命名空间声明
                    for a in e.attributes().with_checks(false).flatten() {
                        let key = a.key.as_ref();
                        if key.starts_with("xmlns:") {
                            let prefix = &key[6..];
                            if a.value.as_ref() == VT_NS {
                                vt_prefix = Some(format!("{prefix}:"));
                            }
                        }
                    }
                    root_raw = Some(raw.to_string());
                } else if depth == 1 && name == "property" && ns == ResolveResult::Bound(Namespace(CP_NS)) {
                    let mut pname = String::new();
                    let mut pid = 0u32;
                    for a in e.attributes().with_checks(false).flatten() {
                        let key = a.key.local_name();
                        let val = quick_xml::escape::unescape(a.value.as_ref()).map(|v| v.into_owned()).unwrap_or_default();
                        match key.as_ref() {
                            "name" => pname = val,
                            "pid" => pid = val.trim().parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                    // 前缀沿用文件里的写法（`cp:` 或空），新建属性时保持一致
                    let qname = e.name().as_ref().to_string();
                    if let Some((pre, _)) = qname.split_once(':') {
                        if prop_prefix.is_empty() {
                            prop_prefix = format!("{pre}:");
                        }
                    }
                    max_pid = max_pid.max(pid);
                    let is_owned = pname.starts_with("_sc_src_");
                    if is_owned {
                        owned.push((pname.clone(), pid));
                    }
                    prop_start = Some((pos, qname, is_owned));
                }
                depth += 1;
            }
            Event::End(ref e) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let close_start = pos;
                    root_close = Some(xml[close_start..reader.buffer_position() as usize].to_string());
                    break;
                }
                if depth == 1 {
                    if let Some((start_pos, qname, owned)) = prop_start.take() {
                        let expect = format!("</{qname}>");
                        let end_pos = reader.buffer_position() as usize;
                        let raw = xml[start_pos..end_pos].to_string();
                        if !own_starts_with_close(&raw, &expect) {
                            return None;
                        }
                        if !owned {
                            kept.push(raw);
                        }
                    }
                }
                let _ = e;
            }
            Event::Empty(ref e) => {
                if depth == 1 && e.local_name().as_ref() == "property"
                    && ns == ResolveResult::Bound(Namespace(CP_NS))
                {
                    let mut pname = String::new();
                    let mut pid = 0u32;
                    for a in e.attributes().with_checks(false).flatten() {
                        let val = quick_xml::escape::unescape(a.value.as_ref()).map(|v| v.into_owned()).unwrap_or_default();
                        match a.key.local_name().as_ref() {
                            "name" => pname = val,
                            "pid" => pid = val.trim().parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                    max_pid = max_pid.max(pid);
                    if pname.starts_with("_sc_src_") {
                        owned.push((pname, pid));
                    } else {
                        kept.push(xml[pos..reader.buffer_position() as usize].to_string());
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    let decl = xml[..decl_end].to_string();
    Some(CustomPropsDoc {
        root_raw: root_raw?,
        root_close: root_close.unwrap_or_else(|| "</Properties>".into()),
        decl,
        kept,
        max_pid,
        owned,
        prop_prefix,
        vt_prefix,
    })
}

fn own_starts_with_close(raw: &str, expect: &str) -> bool {
    raw.trim_end().ends_with(expect)
}

/// 把数据源写进 `docProps/custom.xml`（Excel 的自定义文档属性）。
///
/// 合并而不是重写：第三方属性连同它们用的前缀、类型元素、fmtid、pid 原样保留；
/// 只替换本应用拥有的 `_sc_src_*`。
pub fn write_sources_from(
    path: &std::path::Path,
    sources: &[Source],
    base: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let existing = base
        .and_then(|b| crate::fixups::read_part(b, "docProps/custom.xml"))
        .or_else(|| crate::fixups::read_part(path, "docProps/custom.xml"))
        .and_then(|b| String::from_utf8(b).ok());

    let parsed = existing.as_deref().and_then(parse_custom_props);
    let kept = parsed.as_ref().map(|d| d.kept.len()).unwrap_or(0);
    if kept == 0 && sources.is_empty() {
        remove_custom_part(path)?;
        return Ok(());
    }

    // 属性名前缀与 VT 前缀
    let prop_prefix = parsed.as_ref().map(|d| d.prop_prefix.clone()).unwrap_or_default();
    let vt_prefix = parsed
        .as_ref()
        .and_then(|d| d.vt_prefix.clone())
        .unwrap_or_else(|| "vt:".into());
    let mut root_raw = parsed
        .as_ref()
        .map(|d| d.root_raw.clone())
        .unwrap_or_else(|| format!("<Properties xmlns=\"{CP_NS}\" xmlns:vt=\"{VT_NS}\">"));
    let root_close = parsed
        .as_ref()
        .map(|d| d.root_close.clone())
        .unwrap_or_else(|| "</Properties>".into());
    let decl = parsed
        .as_ref()
        .map(|d| d.decl.clone())
        .filter(|d| d.contains("<?xml"))
        .unwrap_or_else(|| "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n".into());

    // 根上没声明 VT 命名空间时补一条。判断必须用**解析出来的声明集合**：
    // 合法文件可能写成 xmlns:v='URI'（单引号），按字符串找双引号会误判成"没声明"，
    // 再补一条同名的 xmlns:v 就是重复属性，XML 直接非法。
    let vt_declared = match parsed.as_ref() {
        Some(d) => d.vt_prefix.is_some(),
        None => true, // 新建的根已经带 xmlns:vt
    };
    if !vt_declared
    {
        if let Some(i) = root_raw.rfind('>') {
            let ins = format!(" xmlns:{}=\"{}\"", vt_prefix.trim_end_matches(':'), VT_NS);
            root_raw.insert_str(i, &ins);
        }
    }

    let mut next_pid = parsed.as_ref().map(|d| d.max_pid).unwrap_or(1) + 1;
    let mut existing: Vec<(String, u32)> = parsed.as_ref().map(|d| d.owned.clone()).unwrap_or_default();
    let mut body = String::new();
    // 第三方属性原样搬过来（含它们自己的前缀）
    if let Some(d) = parsed.as_ref() {
        for raw in &d.kept {
            body.push_str(raw);
        }
    }
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, src) in sources.iter().enumerate() {
        // 归属只认 `_sc_src_` 前缀：名字必须落在这个命名空间里，否则下次保存会被当成第三方属性。
        let mut name = if src.name.starts_with("_sc_src_") {
            src.name.clone()
        } else {
            format!("_sc_src_{}", i + 1)
        };
        while !used.insert(name.clone()) {
            name = format!("_sc_src_{}_{}", i + 1, used.len() + 1);
        }
        let pid = match existing.iter().position(|(n, _)| *n == name) {
            Some(i) => existing.remove(i).1,
            None => {
                let p = next_pid;
                next_pid += 1;
                p
            }
        };
        let text = src.to_name_text().trim_matches('"').to_string();
        body.push_str(&format!(
            "<{p}property fmtid=\"{{D5CDD505-2E9C-101B-9397-08002B2CF9AE}}\" pid=\"{pid}\" name=\"{name}\"><{v}lpwstr>{text}</{v}lpwstr></{p}property>",
            p = prop_prefix,
            v = vt_prefix,
            pid = pid,
            name = xml_escape_attr(&name),
            text = xml_escape_text(&text)
        ));
    }
    let xml = format!("{decl}{root_raw}{body}{root_close}");

    let mut parts: Vec<(String, Vec<u8>)> = vec![("docProps/custom.xml".into(), xml.into_bytes())];
    // 关系与内容类型（已有就不重复加）
    let rels = crate::fixups::read_part(path, "_rels/.rels")
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    if !rels.contains("custom-properties") && !rels.is_empty() {
        let max_id = rels
            .match_indices("Id=\"rId")
            .filter_map(|(i, _)| {
                let after = &rels[i + 7..];
                after.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()
            })
            .max()
            .unwrap_or(0);
        let rel = format!(
            "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties\" Target=\"docProps/custom.xml\"/>",
            max_id + 1
        );
        if let Some(i) = rels.rfind("</Relationships>") {
            parts.push(("_rels/.rels".into(), format!("{}{}{}", &rels[..i], rel, &rels[i..]).into_bytes()));
        }
    }
    if let Some(ct) = crate::fixups::read_part(path, "[Content_Types].xml").and_then(|b| String::from_utf8(b).ok()) {
        if !ct.contains("/docProps/custom.xml") {
            if let Some(i) = ct.rfind("</Types>") {
                let mut out = ct.clone();
                out.insert_str(
                    i,
                    "<Override PartName=\"/docProps/custom.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.custom-properties+xml\"/>",
                );
                parts.push(("[Content_Types].xml".into(), out.into_bytes()));
            }
        }
    }
    crate::fixups::write_parts(path, &parts)?;
    Ok(())
}

fn xml_escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(ch),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

fn xml_escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(ch),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// 清掉本应用写的自定义属性部件，以及只为它存在的关系/内容类型
fn remove_custom_part(path: &std::path::Path) -> anyhow::Result<()> {
    const PART: &str = "docProps/custom.xml";
    if crate::fixups::read_part(path, PART).is_none() {
        return Ok(());
    }
    crate::patch::remove_entry(path, PART)?;
    if let Some(rels) = crate::fixups::read_part(path, "_rels/.rels").and_then(|b| String::from_utf8(b).ok()) {
        let mut out = String::with_capacity(rels.len());
        let mut rest = rels.as_str();
        while let Some(i) = crate::patch::find_exact_open_tag(rest, "<Relationship") {
            out.push_str(&rest[..i]);
            let Some(end) = crate::patch::xml_element_end(rest, i, "</Relationship>") else { break };
            let rel = &rest[i..end];
            if !(rel.contains("custom-properties") && rel.contains(PART)) {
                out.push_str(rel);
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        if out != rels {
            crate::fixups::write_parts(path, &[("_rels/.rels".into(), out.into_bytes())])?;
        }
    }
    if let Some(ct) = crate::fixups::read_part(path, "[Content_Types].xml").and_then(|b| String::from_utf8(b).ok()) {
        let needle = "<Override PartName=\"/docProps/custom.xml\"";
        if let Some(i) = ct.find(needle) {
            if let Some(end) = crate::patch::xml_element_end(&ct, i, "</Override>") {
                let mut out = ct[..i].to_string();
                out.push_str(&ct[end..]);
                crate::fixups::write_parts(path, &[("[Content_Types].xml".into(), out.into_bytes())])?;
            }
        }
    }
    Ok(())
}

/// 从 `docProps/custom.xml` 里读数据源
fn read_sources_from_props(path: &std::path::Path) -> Vec<Source> {
    let Some(xml) = crate::fixups::read_part_file(path, "docProps/custom.xml")
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return Vec::new();
    };
    parse_sources_from_props_xml(&xml)
}

/// 按命名空间解析所有自定义属性 → (name, 文本值)。
/// 只认 CP 命名空间里的 `property`：前缀可以是 `cp:`，属性引号可以是单引号。
fn read_all_props(xml: &str) -> Vec<(String, String)> {
    use quick_xml::events::Event;
    use quick_xml::name::{Namespace, ResolveResult};

    let mut reader = quick_xml::NsReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut cur: Option<(String, String)> = None;
    let mut in_value = false;
    loop {
        let (ns, ev) = match reader.read_resolved_event_into(&mut buf) {
            Ok(x) => x,
            Err(_) => break,
        };
        match ev {
            Event::Start(e) => {
                let local = e.local_name();
                if local.as_ref() == "property" && ns == ResolveResult::Bound(Namespace(CP_NS)) {
                    let mut name = String::new();
                    for a in e.attributes().with_checks(false).flatten() {
                        if a.key.local_name().as_ref() == "name" {
                            name = quick_xml::escape::unescape(a.value.as_ref()).map(|v| v.into_owned()).unwrap_or_default();
                        }
                    }
                    cur = Some((name, String::new()));
                } else if cur.is_some() {
                    in_value = true;
                }
            }
            Event::Text(t) if in_value => {
                if let Some((_, v)) = cur.as_mut() {
                    v.push_str(&t.xml10_content());
                }
            }
            Event::CData(c) if in_value => {
                if let Some((_, v)) = cur.as_mut() {
                    v.push_str(c.as_ref());
                }
            }
            Event::GeneralRef(g) if in_value => {
                if let Some((_, v)) = cur.as_mut() {
                    let gname = String::from_utf8_lossy(g.as_ref().as_ref());
                    let resolved = crate::model::resolve_entity(&gname);
                    if !resolved.is_empty() {
                        v.push_str(&resolved);
                    } else {
                        v.push('&');
                        v.push_str(&gname);
                        v.push(';');
                    }
                }
            }
            Event::End(e) => {
                let local = e.local_name();
                if local.as_ref() == "property" && ns == ResolveResult::Bound(Namespace(CP_NS)) {
                    if let Some(p) = cur.take() {
                        out.push(p);
                    }
                }
                in_value = false;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    out
}

/// 每行按分隔符切分，支持双引号包裹（`""` 是转义的双引号）
pub fn split_line(line: &str, delim: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            quoted = true;
        } else if c == delim {
            out.push(std::mem::take(&mut cur));
        } else if c != '\r' {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

/// 读 CSV：返回 (行, 列) 数量。写进 sheet 的 at 起点，超出部分不写。
pub fn import_csv(
    sheet: &mut Sheet,
    path: &str,
    delim: char,
    header: bool,
    at: (u32, u32),
) -> std::io::Result<(u32, u32)> {
    import_csv_with(sheet, path, delim, header, None, &[], (0, 0), at)
}

/// 与首次导入共用的实现：解码（BOM/UTF-16/GB18030）→ 记录解析（引号内换行不拆行）
/// → 按列类型转值 → 一次性写目标区域。
///
/// `old` 是上次刷新的行列数：新数据更小时要把多出来的旧格清掉，
/// 但只清"上一次自己写的区域"，不碰旁边的用户数据。
pub fn import_csv_with(
    sheet: &mut Sheet,
    path: &str,
    delim: char,
    header: bool,
    encoding: Option<crate::csv::Encoding>,
    text_cols: &[u32],
    old: (u32, u32),
    at: (u32, u32),
) -> std::io::Result<(u32, u32)> {
    let (rows, cols, _enc) = import_csv_opts(
        sheet,
        path,
        delim,
        header,
        encoding,
        text_cols,
        '"',
        old,
        at,
    )?;
    Ok((rows, cols))
}

/// 同 `import_csv_with`，另外返回实际使用的编码（首次导入要把它存进配置）。
pub fn import_csv_opts(
    sheet: &mut Sheet,
    path: &str,
    delim: char,
    header: bool,
    encoding: Option<crate::csv::Encoding>,
    text_cols: &[u32],
    quote: char,
    old: (u32, u32),
    at: (u32, u32),
) -> std::io::Result<(u32, u32, crate::csv::Encoding)> {
    let (imported, used) =
        read_csv_file(sheet, path, delim, header, encoding, text_cols, quote, old, at, None)?;
    Ok((imported.rows, imported.cols, used))
}

#[allow(clippy::too_many_arguments)]
fn read_csv_file(
    sheet: &mut Sheet,
    path: &str,
    delim: char,
    header: bool,
    encoding: Option<crate::csv::Encoding>,
    text_cols: &[u32],
    quote: char,
    old: (u32, u32),
    at: (u32, u32),
    date_system: Option<DateSystem>,
) -> std::io::Result<(CsvParallelImport, crate::csv::Encoding)> {
    let bytes = std::fs::read(path)?;
    let (text, used, had_errors) = crate::csv::decode_cow(&bytes, encoding);
    if had_errors {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "CSV 编码无法完整解码（文件可能不是声明的编码）",
        ));
    }
    let imported = import_csv_str_parallel_with_key_limit(
        sheet, &text, delim, quote, header, text_cols, old, at, Some(0), date_system, &|| true,
    )
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok((imported, used))
}

/// 没有前导零、不超过 15 位的纯整数。大文件里最常见，先走这条快路。
#[inline]
fn fast_parse_csv_integer(t: &str) -> Option<f64> {
    let bytes = t.as_bytes();
    let (neg, digits) = match bytes.first()? {
        b'-' => (true, &bytes[1..]),
        b'+' => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty()
        || digits.len() > 15
        || (digits.len() > 1 && digits[0] == b'0')
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let acc = digits.iter().fold(0u64, |acc, b| acc * 10 + u64::from(b - b'0'));
    let val = acc as f64;
    Some(if neg { -val } else { val })
}

/// 一个字段里认出的数字格式。日期另存原文：格式写不进去时日期只能保留原文。
struct FieldFormat {
    format: String,
    date_text: String,
}

/// 导入时从文字里认出的数字格式（日期、百分比、金额）。相同格式只存一份。
#[derive(Clone, Debug, Default)]
pub struct CellFormats {
    names: Vec<String>,
    /// (行, 列, `names` 下标, 日期原文在 `dates` 里的结尾)
    cells: Vec<(u32, u32, u32, usize)>,
    dates: String,
}

impl CellFormats {
    fn push(&mut self, r: u32, c: u32, format: &str, date_text: &str) {
        let id = self.names.iter().position(|n| n == format).unwrap_or_else(|| {
            self.names.push(format.to_owned());
            self.names.len() - 1
        });
        self.dates.push_str(date_text);
        self.cells.push((r, c, id as u32, self.dates.len()));
    }

    fn append(&mut self, other: Self) {
        if self.cells.is_empty() {
            *self = other;
            return;
        }
        for (r, c, name, date_text) in other.iter() {
            self.push(r, c, &other.names[name as usize], date_text);
        }
    }

    fn iter(&self) -> impl Iterator<Item = (u32, u32, u32, &str)> {
        let mut start = 0;
        self.cells.iter().map(move |&(r, c, name, end)| {
            let date_text = &self.dates[start..end];
            start = end;
            (r, c, name, date_text)
        })
    }

    /// 把格式写进工作表：用户设过的格式保持不变，只有日期会换掉非日期格式。
    /// 样式先在副本里登记，样式表已满时返回错误，工作表不变。
    /// 返回新登记的 `(原样式, 格式, 新样式)`，后台准备的结果据此和现场样式表核对。
    ///
    /// `can_format` 为假（没有格式权限、协作房间里）时不改格式：金额和百分比照样是数字，
    /// 目标格不是日期格式的日期改回原文，免得显示成五位数字。
    pub fn apply(
        &self,
        sheet: &mut Sheet,
        styles: &mut StyleTable,
        can_format: bool,
    ) -> Result<Vec<(u16, String, u16)>, String> {
        if !can_format {
            self.keep_date_texts(sheet, styles);
            return Ok(Vec::new());
        }
        let mut palette = styles.clone();
        let mut ids: HashMap<(u16, u32), Option<u16>> = HashMap::new();
        let mut derived = Vec::new();
        let mut writes = Vec::with_capacity(self.cells.len());
        for (r, c, name, _) in self.iter() {
            let base = sheet.style_of(r, c);
            let id = match ids.entry((base, name)) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let format = &self.names[name as usize];
                    let current = &palette.get(base).format;
                    let id = if crate::input_parse::applies_external_format(current, format) {
                        let id = palette.derive_format(base, format)?;
                        derived.push((base, format.clone(), id));
                        Some(id)
                    } else {
                        None
                    };
                    *e.insert(id)
                }
            };
            if let Some(id) = id {
                writes.push((r, c, id));
            }
        }
        for (r, c, id) in writes {
            sheet.set_style(r, c, id);
        }
        *styles = palette;
        Ok(derived)
    }

    fn keep_date_texts(&self, sheet: &mut Sheet, styles: &StyleTable) {
        for (r, c, _, date_text) in self.iter().filter(|(.., date_text)| !date_text.is_empty()) {
            if !crate::style::is_date_format(&styles.get(sheet.style_of(r, c)).format) {
                sheet.set(r, c, Cell { value: Value::Text(date_text.into()), formula: None });
            }
        }
    }
}

/// Output of [`import_csv_str_parallel_with_key_limit`].
/// When `key_limit` is exceeded, `keys` is omitted (`None`) so large CoW imports
/// never allocate tens/hundreds of MB of throwaway `(row, col)` tuples while still
/// reporting the exact `total_cells` count.
pub struct CsvParallelImport {
    pub rows: u32,
    pub cols: u32,
    pub total_cells: usize,
    pub keys: Option<Vec<(u32, u32)>>,
    /// 日期、百分比、金额的显示格式，由调用方用 [`CellFormats::apply`] 写进工作表
    pub formats: CellFormats,
}

struct CsvChunk {
    rows: usize,
    cols: u32,
    cells: usize,
    columns: Vec<Vec<(u32, Cell)>>,
    keys: Option<Vec<(u32, u32)>>,
    formats: CellFormats,
}

#[allow(clippy::too_many_arguments)]
fn parse_csv_slice_chunk<'a>(
    slice: &'a str,
    start_row: usize,
    delim: char,
    quote: char,
    header: bool,
    text_cols_mask: &[bool],
    text_cols_extra: &[u32],
    at: (u32, u32),
    key_limit: Option<usize>,
    date_system: Option<DateSystem>,
    keep_going: &(dyn Fn() -> bool + Sync),
) -> Result<CsvChunk, String> {
    let bytes = slice.as_bytes();
    let db = delim as u8;
    let qb = quote as u8;
    let mut pool = crate::model::StringPool::with_capacity(1024);
    let mut text_value = |s: &str| -> Value {
        if s.len() <= 64 && pool.len() < 16_384 {
            Value::text(pool.intern(s))
        } else {
            Value::Text(s.into())
        }
    };

    let is_text_col = |ci: usize| -> bool {
        if ci < text_cols_mask.len() {
            text_cols_mask[ci]
        } else {
            text_cols_extra.contains(&(ci as u32))
        }
    };

    let mut col_batches: Vec<Vec<(u32, Cell)>> = Vec::new();
    let mut keys: Vec<(u32, u32)> = Vec::new();
    let mut collect_keys = key_limit != Some(0);
    let mut cell_count: usize = 0;
    let mut row_cells: Vec<Cell> = Vec::with_capacity(16);
    let mut unescaped = String::new();

    let mut ri = start_row;
    let mut max_cols = 0u32;
    let mut in_quotes = false;
    let mut quoted_field = false;
    let mut had_escaped_quote = false;
    let mut closed = false;
    let mut line = 1usize;
    let mut i = 0usize;
    let mut field_start = 0usize;
    let mut field_end = 0usize;

    let mut formats = CellFormats::default();
    // 空行不占行号，格式先按本行暂存，写出这一行时再定坐标。
    let mut row_formats: Vec<(u32, FieldFormat)> = Vec::new();

    let mut finish_field = |raw: &str,
                            ci: usize,
                            ri: usize,
                            row_cells: &mut Vec<Cell>,
                            row_formats: &mut Vec<(u32, FieldFormat)>| {
        let cell = if header && ri == 0 {
            Cell {
                value: text_value(raw),
                formula: None,
            }
        } else if is_text_col(ci) && !raw.is_empty() {
            Cell {
                value: text_value(raw),
                formula: None,
            }
        } else {
            let t = raw.trim();
            if t.is_empty() {
                Cell::default()
            } else {
                let (value, format) = parse_csv_field(t, date_system, &mut text_value);
                if let Some(format) = format {
                    row_formats.push((ci as u32, format));
                }
                Cell { value, formula: None }
            }
        };
        row_cells.push(cell);
    };

    let mut flush_row = |ri: &mut usize,
                         first_was_quoted: bool,
                         first_raw_ws_only: bool,
                         row_cells: &mut Vec<Cell>,
                         row_formats: &mut Vec<(u32, FieldFormat)>|
     -> Result<(), String> {
        let skip = row_cells.len() == 1 && !first_was_quoted && first_raw_ws_only;
        if skip {
            row_cells.clear();
            return Ok(());
        }
        let r_abs = at
            .0
            .checked_add(*ri as u32)
            .filter(|&r| r < crate::sync::MAX_ROWS)
            .ok_or_else(|| String::from("数据超出工作表边界"))?;
        let row_len = row_cells.len() as u32;
        if at.1.saturating_add(row_len) > crate::sync::MAX_COLS {
            return Err("数据超出工作表边界".into());
        }
        max_cols = max_cols.max(row_len);
        if col_batches.len() < row_cells.len() {
            col_batches.resize_with(row_cells.len(), Vec::new);
        }
        let row_cells_count = row_cells.len();
        cell_count = cell_count.saturating_add(row_cells_count);
        if collect_keys
            && let Some(lim) = key_limit
            && cell_count > lim
        {
            keys = Vec::new();
            collect_keys = false;
        }
        for (ci, cell) in row_cells.drain(..).enumerate() {
            if collect_keys {
                let c_abs = at.1 + ci as u32;
                keys.push((r_abs, c_abs));
            }
            col_batches[ci].push((r_abs, cell));
        }
        for (ci, format) in row_formats.drain(..) {
            formats.push(r_abs, at.1 + ci, &format.format, &format.date_text);
        }
        *ri += 1;
        Ok(())
    };

    let mut first_was_quoted = false;
    let mut first_raw_ws_only = true;

    while i < bytes.len() {
        if (i & 8191) == 0 && !keep_going() {
            return Err("CSV 读取已取消".into());
        }
        let b = bytes[i];
        if in_quotes {
            if b == qb {
                if bytes.get(i + 1) == Some(&qb) {
                    if !had_escaped_quote {
                        unescaped.clear();
                        unescaped.push_str(&slice[field_start..i]);
                        had_escaped_quote = true;
                    } else {
                        unescaped.push_str(&slice[field_end..i]);
                    }
                    unescaped.push(quote);
                    i += 2;
                    field_end = i;
                    continue;
                }
                if had_escaped_quote {
                    unescaped.push_str(&slice[field_end..i]);
                } else {
                    field_end = i;
                }
                in_quotes = false;
                closed = true;
                i += 1;
                continue;
            }
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        if closed && b != db && b != b'\r' && b != b'\n' {
            return Err(format!("第 {line} 行：引号字段结束后还有多余字符"));
        }
        if b == qb && i == field_start && !quoted_field {
            in_quotes = true;
            quoted_field = true;
            had_escaped_quote = false;
            i += 1;
            field_start = i;
            field_end = i;
            continue;
        }
        if b == qb && quoted_field {
            return Err(format!("第 {line} 行：引号字段结束后还有多余字符"));
        }
        if b == db {
            let raw = if quoted_field {
                if had_escaped_quote {
                    unescaped.as_str()
                } else {
                    &slice[field_start..field_end]
                }
            } else {
                let s = &slice[field_start..i];
                s.strip_suffix('\r').unwrap_or(s)
            };
            let ci = row_cells.len();
            if ci == 0 {
                first_was_quoted = quoted_field;
                first_raw_ws_only = !quoted_field && raw.trim().is_empty();
            }
            finish_field(raw, ci, ri, &mut row_cells, &mut row_formats);
            quoted_field = false;
            had_escaped_quote = false;
            closed = false;
            i += 1;
            field_start = i;
            field_end = i;
            continue;
        }
        if b == b'\r' {
            if !quoted_field && bytes.get(i + 1) != Some(&b'\n') {
                if !had_escaped_quote {
                    unescaped.clear();
                    unescaped.push_str(&slice[field_start..i]);
                    had_escaped_quote = true;
                } else {
                    unescaped.push_str(&slice[field_end..i]);
                }
                i += 1;
                field_end = i;
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'\n' {
            let end_unquoted = if i > field_start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            let raw = if quoted_field {
                if had_escaped_quote {
                    unescaped.as_str()
                } else {
                    &slice[field_start..field_end]
                }
            } else if had_escaped_quote {
                unescaped.push_str(&slice[field_end..end_unquoted]);
                unescaped.as_str()
            } else {
                &slice[field_start..end_unquoted]
            };
            let ci = row_cells.len();
            if ci == 0 {
                first_was_quoted = quoted_field;
                first_raw_ws_only = !quoted_field && raw.trim().is_empty();
            }
            finish_field(raw, ci, ri, &mut row_cells, &mut row_formats);
            flush_row(&mut ri, first_was_quoted, first_raw_ws_only, &mut row_cells, &mut row_formats)?;
            quoted_field = false;
            had_escaped_quote = false;
            closed = false;
            first_was_quoted = false;
            first_raw_ws_only = true;
            line += 1;
            i += 1;
            field_start = i;
            field_end = i;
            continue;
        }
        i += 1;
    }
    if in_quotes {
        return Err(format!("第 {line} 行：引号没有闭合"));
    }
    if field_start < bytes.len() || quoted_field || !row_cells.is_empty() {
        let end_unquoted = if bytes.ends_with(b"\r") {
            bytes.len() - 1
        } else {
            bytes.len()
        };
        let raw = if quoted_field {
            if had_escaped_quote {
                unescaped.as_str()
            } else {
                &slice[field_start..field_end]
            }
        } else if had_escaped_quote {
            unescaped.push_str(&slice[field_end..end_unquoted]);
            unescaped.as_str()
        } else {
            &slice[field_start..end_unquoted]
        };
        let ci = row_cells.len();
        if ci == 0 {
            first_was_quoted = quoted_field;
            first_raw_ws_only = !quoted_field && raw.trim().is_empty();
        }
        finish_field(raw, ci, ri, &mut row_cells, &mut row_formats);
        flush_row(&mut ri, first_was_quoted, first_raw_ws_only, &mut row_cells, &mut row_formats)?;
    }

    Ok(CsvChunk {
        rows: ri - start_row,
        cols: max_cols,
        cells: cell_count,
        columns: col_batches,
        keys: collect_keys.then_some(keys),
        formats,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn import_csv_str_parallel(
    sheet: &mut Sheet,
    text: &str,
    delim: char,
    quote: char,
    header: bool,
    text_cols: &[u32],
    old: (u32, u32),
    at: (u32, u32),
    keep_going: &(dyn Fn() -> bool + Sync),
) -> Result<(u32, u32, Vec<(u32, u32)>), String> {
    let imported = import_csv_str_parallel_with_key_limit(
        sheet, text, delim, quote, header, text_cols, old, at, None, None, keep_going,
    )?;
    Ok((imported.rows, imported.cols, imported.keys.unwrap_or_default()))
}

/// `date_system` 为 `None` 表示调用方只有工作表、没有地方登记格式，这时日期、百分比和金额
/// 保持文本，不会变成看不懂的数字。
#[allow(clippy::too_many_arguments)]
pub fn import_csv_str_parallel_with_key_limit(
    sheet: &mut Sheet,
    text: &str,
    delim: char,
    quote: char,
    header: bool,
    text_cols: &[u32],
    old: (u32, u32),
    at: (u32, u32),
    key_limit: Option<usize>,
    date_system: Option<DateSystem>,
    keep_going: &(dyn Fn() -> bool + Sync),
) -> Result<CsvParallelImport, String> {
    if !delim.is_ascii()
        || !quote.is_ascii()
        || delim == '\r'
        || delim == '\n'
        || quote == '\r'
        || quote == '\n'
    {
        let records = crate::csv::records_strict_while(text, delim, quote, || keep_going())?;
        let mut keys = Vec::new();
        let mut collect_keys = key_limit != Some(0);
        let mut total_cells: usize = 0;
        let mut formats = CellFormats::default();
        let write = |r, c, cell, format: Option<FieldFormat>| {
            if total_cells % 1024 == 0 && !keep_going() {
                return Err(String::from("已取消"));
            }
            total_cells = total_cells.saturating_add(1);
            if collect_keys {
                if let Some(lim) = key_limit
                    && total_cells > lim
                {
                    keys = Vec::new();
                    collect_keys = false;
                } else {
                    keys.push((r, c));
                }
            }
            sheet.set(r, c, cell);
            if let Some(format) = format {
                formats.push(r, c, &format.format, &format.date_text);
            }
            Ok(())
        };
        let (rows, cols) =
            visit_csv_records(records, header, text_cols, old, at, date_system, write)?;
        return Ok(CsvParallelImport {
            rows,
            cols,
            total_cells,
            keys: collect_keys.then_some(keys),
            formats,
        });
    }

    let mut mask = vec![false; 256];
    let mut extra = Vec::new();
    for &c in text_cols {
        if (c as usize) < mask.len() {
            mask[c as usize] = true;
        } else {
            extra.push(c);
        }
    }

    let workers = if text.len() >= 512 * 1024 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .min(8)
    } else {
        1
    };

    let chunks = if workers > 1 {
        crate::csv::partition_csv_chunks(text, delim, quote, workers)
            .unwrap_or_else(|| vec![(0, text.len(), 0)])
    } else if text.is_empty() {
        Vec::new()
    } else {
        vec![(0, text.len(), 0)]
    };

    let chunk_results: Vec<Result<CsvChunk, String>> = if chunks.len() <= 1 {
        chunks
            .into_iter()
            .map(|(s, e, r0)| {
                parse_csv_slice_chunk(
                    &text[s..e],
                    r0,
                    delim,
                    quote,
                    header,
                    &mask,
                    &extra,
                    at,
                    key_limit,
                    date_system,
                    keep_going,
                )
            })
            .collect()
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .iter()
                .map(|&(s, e, r0)| {
                    let mask_ref = &mask;
                    let extra_ref = &extra;
                    scope.spawn(move || {
                        parse_csv_slice_chunk(
                            &text[s..e],
                            r0,
                            delim,
                            quote,
                            header,
                            mask_ref,
                            extra_ref,
                            at,
                            key_limit,
                            date_system,
                            keep_going,
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    };

    let mut total_rows = 0u32;
    let mut max_cols = 0u32;
    let mut total_cells = 0usize;
    let mut all_chunks_kept_keys = key_limit != Some(0);
    let mut unpacked = Vec::with_capacity(chunk_results.len());
    let mut formats = CellFormats::default();
    for res in chunk_results {
        let chunk = res?;
        total_rows = total_rows.saturating_add(chunk.rows as u32);
        max_cols = max_cols.max(chunk.cols);
        total_cells = total_cells.saturating_add(chunk.cells);
        if chunk.keys.is_none() {
            all_chunks_kept_keys = false;
        }
        formats.append(chunk.formats);
        unpacked.push((chunk.columns, chunk.keys));
    }

    let Some((at, old_rows, old_cols)) = clamp_source_bounds(at, old.0, old.1) else {
        return Err("目标起始坐标超出工作表边界".into());
    };
    let old = (old_rows, old_cols);
    let mut collect_keys = all_chunks_kept_keys && key_limit.is_none_or(|lim| total_cells <= lim);
    if !collect_keys {
        for (_, k) in &mut unpacked {
            *k = None;
        }
    }
    let mut all_keys = if collect_keys {
        Vec::with_capacity(total_cells)
    } else {
        Vec::new()
    };
    let mut record_cleared = |r_abs: u32, c_abs: u32, all_keys: &mut Vec<(u32, u32)>| {
        total_cells = total_cells.saturating_add(1);
        if collect_keys {
            if let Some(lim) = key_limit
                && total_cells > lim
            {
                *all_keys = Vec::new();
                collect_keys = false;
            } else {
                all_keys.push((r_abs, c_abs));
            }
        }
    };
    for r in 0..old.0 {
        if (r & 1023) == 0 && !keep_going() {
            return Err("已取消".into());
        }
        let Some(r_abs) = at.0.checked_add(r).filter(|&v| v < MAX_SRC_ROWS) else {
            break;
        };
        for c in (if r >= total_rows { 0 } else { max_cols.min(old.1) })..old.1 {
            let Some(c_abs) = at.1.checked_add(c).filter(|&v| v < MAX_SRC_COLS) else {
                break;
            };
            sheet.set(r_abs, c_abs, Cell::default());
            record_cleared(r_abs, c_abs, &mut all_keys);
        }
    }

    if old.0 > 0 {
        let mut row_lens = vec![0u32; (total_rows.min(old.0)) as usize];
        for (batches, _) in &unpacked {
            for (ci, col_vec) in batches.iter().enumerate() {
                for &(r_abs, _) in col_vec {
                    let rel_r = (r_abs.saturating_sub(at.0)) as usize;
                    if rel_r < row_lens.len() {
                        row_lens[rel_r] = row_lens[rel_r].max((ci + 1) as u32);
                    }
                }
            }
        }
        for (ri, &rlen) in row_lens.iter().enumerate() {
            let Some(r_abs) = at.0.checked_add(ri as u32).filter(|&v| v < MAX_SRC_ROWS) else {
                break;
            };
            for ci in rlen..max_cols.min(old.1) {
                let Some(c_abs) = at.1.checked_add(ci).filter(|&v| v < MAX_SRC_COLS) else {
                    break;
                };
                sheet.set(r_abs, c_abs, Cell::default());
                record_cleared(r_abs, c_abs, &mut all_keys);
            }
        }
    }

    for ci in 0..(max_cols as usize) {
        if !keep_going() {
            return Err("已取消".into());
        }
        let Some(c_abs) = at.1.checked_add(ci as u32).filter(|&v| v < MAX_SRC_COLS) else {
            break;
        };
        for (batches, _) in &mut unpacked {
            if let Some(col_vec) = batches.get_mut(ci) {
                for (r_abs, cell) in col_vec.drain(..) {
                    if r_abs < MAX_SRC_ROWS {
                        sheet.set(r_abs, c_abs, cell);
                    }
                }
            }
        }
    }

    if collect_keys {
        for (_, k) in unpacked {
            if let Some(mut chunk_keys) = k {
                all_keys.append(&mut chunk_keys);
            }
        }
    }

    Ok(CsvParallelImport {
        rows: total_rows,
        cols: max_cols,
        total_cells,
        keys: collect_keys.then_some(all_keys),
        formats,
    })
}

/// Apply fully validated CSV records, including the shorter rows of a refreshed source.
/// `write` may stop a detached preparation; its last argument is the number format to add.
fn visit_csv_records<E>(
    records: Vec<Vec<String>>,
    header: bool,
    text_cols: &[u32],
    old: (u32, u32),
    at: (u32, u32),
    date_system: Option<DateSystem>,
    mut write: impl FnMut(u32, u32, Cell, Option<FieldFormat>) -> Result<(), E>,
) -> Result<(u32, u32), E> {
    let Some((at, old_rows, old_cols)) = clamp_source_bounds(at, old.0, old.1) else {
        return Ok((0, 0));
    };
    let old = (old_rows, old_cols);
    let max_r = (MAX_SRC_ROWS - at.0) as usize;
    let max_c = (MAX_SRC_COLS - at.1) as usize;
    let rows = records.len().min(max_r) as u32;
    let cols = records.iter().take(max_r).map(|r| r.len().min(max_c) as u32).max().unwrap_or(0);
    // 旧区域里超出新数据的部分要清掉（只清自己上次写的那块）
    for r in 0..old.0 {
        for c in (if r >= rows { 0 } else { cols.min(old.1) })..old.1 {
            write(at.0 + r, at.1 + c, Cell::default(), None)?;
        }
    }
    for (ri, row) in records.into_iter().take(max_r).enumerate() {
        let r_abs = at.0 + ri as u32;
        if (ri as u32) < old.0 {
            // 短行补齐：新矩形里这一行没有的列要清空，才能和首次导入一致
            for ci in row.len()..cols as usize {
                if (ci as u32) < old.1 {
                    write(r_abs, at.1 + ci as u32, Cell::default(), None)?;
                }
            }
        }
        for (ci, field) in row.into_iter().take(max_c).enumerate() {
            let as_text = (header && ri == 0)
                || (text_cols.contains(&(ci as u32)) && !field.is_empty());
            let (value, format) = if as_text {
                (Value::Text(field.into()), None)
            } else if field.trim().is_empty() {
                (Value::Empty, None)
            } else {
                parse_csv_field(field.trim(), date_system, &mut |t| Value::Text(t.into()))
            };
            write(r_abs, at.1 + ci as u32, Cell { value, formula: None }, format)?;
        }
    }
    Ok((rows, cols))
}

/// 一个已去掉首尾空格的非空字段，按外来文字的公共规则转换。返回值和建议的数字格式。
fn parse_csv_field(
    t: &str,
    date_system: Option<DateSystem>,
    text_value: &mut impl FnMut(&str) -> Value,
) -> (Value, Option<FieldFormat>) {
    if let Some(n) = fast_parse_csv_integer(t) {
        return (Value::Number(n), None);
    }
    match crate::input_parse::parse_external_value(t, date_system.unwrap_or_default()) {
        Some(parsed) if parsed.auto_format.is_none() || date_system.is_some() => {
            let format = parsed.auto_format.map(|format| {
                let is_date = crate::style::is_date_format(&format);
                FieldFormat { date_text: if is_date { t.to_owned() } else { String::new() }, format }
            });
            (parsed.value, format)
        }
        _ => (text_value(t), None),
    }
}

/// 从另一张表取一段，原样贴到目标位置
pub fn copy_from_sheet(
    src: &Sheet,
    rect: (u32, u32, u32, u32),
    dst: &mut Sheet,
    at: (u32, u32),
) -> (u32, u32) {
    visit_source_sheet(src, rect, at, |r, c, cell| {
        dst.set(r, c, cell);
        Ok::<_, std::convert::Infallible>(())
    }).unwrap()
}

pub fn visit_source_sheet<E>(
    src: &Sheet, rect: (u32, u32, u32, u32), at: (u32, u32),
    mut write: impl FnMut(u32, u32, Cell) -> Result<(), E>,
) -> Result<(u32, u32), E> {
    let (r1, c1, r2, c2) = rect;
    if r1 > r2 || c1 > c2 || r2 >= MAX_SRC_ROWS || c2 >= MAX_SRC_COLS
        || at.0 >= MAX_SRC_ROWS || at.1 >= MAX_SRC_COLS
    {
        return Ok((0, 0));
    }
    let max_dr = (MAX_SRC_ROWS - at.0).saturating_sub(1);
    let max_dc = (MAX_SRC_COLS - at.1).saturating_sub(1);
    let r2 = r2.min(r1.saturating_add(max_dr));
    let c2 = c2.min(c1.saturating_add(max_dc));
    let mut rows = 0;
    let mut cols = 0;
    // 表名含空格、特殊字符、数字开头、类单元格名或布尔关键字时按 Excel 规则加单引号
    let quoted = if crate::charts::needs_sheet_quotes(&src.name) {
        format!("'{}'", src.name.replace('\'', "''"))
    } else {
        src.name.clone()
    };
    for r in r1..=r2 {
        let Some(dst_r) = at.0.checked_add(r - r1) else { break };
        for c in c1..=c2 {
            let Some(dst_c) = at.1.checked_add(c - c1) else { break };
            let formula = Some(format!("={quoted}!{}", crate::model::cell_name(r, c)).into());
            let value = src.get(r, c).map(|x| x.value.clone()).unwrap_or_default();
            write(dst_r, dst_c, Cell { value, formula })?;
            cols = cols.max(c - c1 + 1);
        }
        rows = rows.max(r - r1 + 1);
    }
    Ok((rows, cols))
}

/// 刷新一个数据源；返回写出的 (行, 列)
pub fn refresh(wb: &mut crate::model::Workbook, sheet_idx: usize, src: &Source) -> std::io::Result<(u32, u32)> {
    if wb.sources.iter().any(|registered| registered.name == src.name && registered != src) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "数据源绑定已更改，请重新刷新"));
    }
    if wb.sheets.get(sheet_idx).is_none_or(|sheet| src.target_sheet.as_ref().is_some_and(|name| !name.eq_ignore_ascii_case(&sheet.name))) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "目标工作表与数据源不符"));
    }
    match &src.kind {
        Kind::Unbound(_) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, UNBOUND_SOURCE)),
        Kind::Csv { path, delim, header } => {
            let real = resolve_path(wb, path);
            let (enc, cols, quote) = match &src.csv_opts {
                Some(o) => (o.encoding, o.text_cols.as_slice(), o.quote),
                None => (None, &[][..], '"'),
            };
            let date_system = wb.date_system;
            let sheet = &mut wb.sheets[sheet_idx];
            let (imported, _enc) = read_csv_file(
                sheet,
                &real.to_string_lossy(),
                *delim,
                *header,
                enc,
                cols,
                quote,
                (src.rows, src.cols),
                src.at,
                Some(date_system),
            )?;
            imported
                .formats
                .apply(sheet, &mut wb.styles, true)
                .map_err(std::io::Error::other)?;
            Ok((imported.rows, imported.cols))
        }
        Kind::Internal { sheet, rect } => {
            let Some(si) = wb.sheets.iter().position(|s| &s.name == sheet) else {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "找不到来源表"));
            };
            if si == sheet_idx {
                let mut staged = Vec::new();
                let copied = visit_source_sheet(&wb.sheets[si], *rect, src.at, |r, c, cell| {
                    staged.push((r, c, cell));
                    Ok::<_, std::convert::Infallible>(())
                })
                .unwrap();
                let dst = &mut wb.sheets[sheet_idx];
                for (r, c, cell) in staged {
                    dst.set(r, c, cell);
                }
                return Ok(copied);
            }
            let (lo, hi) = (si.min(sheet_idx), si.max(sheet_idx));
            let (left, right) = wb.sheets.split_at_mut(hi);
            let copied = if si == lo {
                copy_from_sheet(&left[lo], *rect, &mut right[0], src.at)
            } else {
                copy_from_sheet(&right[0], *rect, &mut left[lo], src.at)
            };
            Ok(copied)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_parallel_import_key_limit_skips_keys_and_preserves_exact_data() {
        // 1. Multi-chunk parallel ASCII CSV (>= 512 KiB, 20,000 rows x 4 cols = 80,000 cells > 16,384)
        let mut csv = String::with_capacity(800 * 1024);
        for r in 0..20_000u32 {
            csv.push_str(&format!("{r},item_{r:06},{},tail_{r:06}\n", (r as f64) * 1.5));
        }
        assert!(csv.len() >= 512 * 1024, "must exercise multi-chunk parallel CSV parsing");

        let mut sh_full = Sheet::new("Full");
        let (rows_f, cols_f, keys_f) = import_csv_str_parallel(
            &mut sh_full,
            &csv,
            ',',
            '"',
            false,
            &[],
            (0, 0),
            (0, 0),
            &|| true,
        )
        .unwrap();
        assert_eq!((rows_f, cols_f), (20_000, 4));
        assert_eq!(keys_f.len(), 80_000);

        for lim in [16_384usize, 0usize] {
            let mut sh_lim = Sheet::new("Limited");
            let imp = import_csv_str_parallel_with_key_limit(
                &mut sh_lim,
                &csv,
                ',',
                '"',
                false,
                &[],
                (0, 0),
                (0, 0),
                Some(lim),
                None,
                &|| true,
            )
            .unwrap();
            assert_eq!((imp.rows, imp.cols), (20_000, 4));
            assert_eq!(imp.total_cells, 80_000);
            assert!(
                imp.keys.is_none(),
                "limit={lim} must omit throwaway keys Vec when total_cells > limit"
            );
            assert_eq!(sh_lim.len(), sh_full.len());
            for r in [0u32, 1, 255, 256, 9_999, 19_999] {
                for c in 0..4u32 {
                    assert_eq!(sh_lim.value(r, c), sh_full.value(r, c));
                }
            }
        }

        // 2. Small CSV below key_limit retains exact keys Vec.
        let small = "1,2\n3,4\n";
        let mut sh_small = Sheet::new("Small");
        let imp_small = import_csv_str_parallel_with_key_limit(
            &mut sh_small,
            small,
            ',',
            '"',
            false,
            &[],
            (0, 0),
            (1, 2),
            Some(16_384),
            None,
            &|| true,
        )
        .unwrap();
        assert_eq!((imp_small.rows, imp_small.cols, imp_small.total_cells), (2, 2, 4));
        assert_eq!(
            imp_small.keys.unwrap(),
            vec![(1, 2), (1, 3), (2, 2), (2, 3)]
        );

        // 3. Non-ASCII delimiter path respects key_limit cleanly (both above and below).
        let mut wide_delim = String::new();
        for r in 0..40u32 {
            wide_delim.push_str(&format!("{r}；v{r}\n"));
        }
        let mut sh_u_skip = Sheet::new("UniSkip");
        let imp_u_skip = import_csv_str_parallel_with_key_limit(
            &mut sh_u_skip,
            &wide_delim,
            '；',
            '"',
            false,
            &[],
            (0, 0),
            (0, 0),
            Some(10),
            None,
            &|| true,
        )
        .unwrap();
        assert_eq!((imp_u_skip.rows, imp_u_skip.cols, imp_u_skip.total_cells), (40, 2, 80));
        assert!(imp_u_skip.keys.is_none());
        assert_eq!(sh_u_skip.value(39, 0), Value::Number(39.0));
        assert_eq!(sh_u_skip.value(39, 1), Value::Text("v39".into()));

        // 4. Refresh clearing old bounds updates total_cells and clears stale tail cells.
        let mut sh_ref = Sheet::new("Refresh");
        sh_ref.set(5, 0, Cell { value: Value::Number(99.0), formula: None });
        let imp_ref = import_csv_str_parallel_with_key_limit(
            &mut sh_ref,
            "7,8\n",
            ',',
            '"',
            false,
            &[],
            (6, 2),
            (0, 0),
            Some(4),
            None,
            &|| true,
        )
        .unwrap();
        assert_eq!((imp_ref.rows, imp_ref.cols), (1, 2));
        assert_eq!(imp_ref.total_cells, 12); // 2 written + 10 cleared
        assert!(imp_ref.keys.is_none());
        assert_eq!(sh_ref.value(0, 0), Value::Number(7.0));
        assert_eq!(sh_ref.value(5, 0), Value::Empty);
    }

    #[test]
    fn m7_visit_source_sheet_quotes_digit_and_cell_like_sheet_names() {
        let cases = [
            ("2025年报", "='2025年报'!A1"),
            ("1月明细", "='1月明细'!A1"),
            ("A1", "='A1'!A1"),
            ("RC", "='RC'!A1"),
            ("TRUE", "='TRUE'!A1"),
            ("Bob's Sheet", "='Bob''s Sheet'!A1"),
            ("Sheet1", "=Sheet1!A1"),
            ("明细", "=明细!A1"),
        ];
        for (name, expected_formula) in cases {
            let mut src = Sheet::new(name);
            src.set(0, 0, Cell { value: Value::Number(42.0), formula: None });
            let mut dst = Sheet::new("目标");
            copy_from_sheet(&src, (0, 0, 0, 0), &mut dst, (0, 0));
            let cell = dst.get(0, 0).expect("copied cell");
            assert_eq!(
                cell.formula.as_deref(),
                Some(expected_formula),
                "sheet_name={name}"
            );
            assert_eq!(cell.value, Value::Number(42.0));
        }
    }
}
