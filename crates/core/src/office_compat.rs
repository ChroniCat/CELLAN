//! Optional desktop conversion of passive workbooks with an isolated Office instance.
use crate::{Workbook, xlsx::LoadControl};
use anyhow::{Context, Result, ensure};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[path = "office_records.rs"]
mod records;
#[path = "office_attachments.rs"]
pub(crate) mod attachments;
#[cfg(windows)]
#[path = "office_com_win.rs"]
pub(crate) mod com_win;

static ENABLED: AtomicBool = AtomicBool::new(false);
pub fn enable() {
    ENABLED.store(cfg!(windows), Ordering::Release);
}
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}
pub(crate) fn format(path: &Path) -> Option<i32> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "xls" => Some(56),
        "xlsb" => Some(50),
        "et" => Some(65521),
        "ett" => Some(65522),
        _ => None,
    }
}
#[derive(Clone, Debug)]
pub struct Source {
    pub(crate) original_digest: [u8; 32],
    pub(crate) normalized: PathBuf,
    pub(crate) has_normalized: bool,
    pub(crate) attachments: Option<Arc<attachments::Original>>,
    /// A passive CFB carrying only Workbook and document properties, captured
    /// when a fully modeled validation workbook is opened without desktop Office.
    pub(crate) native_properties: Option<Arc<attachments::Original>>,
    pub(crate) simple_biff_source: bool,
    pub(crate) wps_origin: bool,
    pub(crate) password_mode: Option<crate::crypto::biff::PasswordMode>,
    pub(crate) delegated_full_rewrite: bool,
    pub(crate) _directory: Option<Arc<tempfile::TempDir>>,
}

pub(crate) fn has_wps_extension(path: &Path) -> bool {
    format(path) == Some(56) && cfb::open(path).is_ok_and(|cf| cf.is_stream("ETExtData"))
}

/// Internal/test-only bridge exposing `biff8_cfb` validators and extender to integration tests.
#[doc(hidden)]
pub mod biff8_cfb_inspect {
    use anyhow::Result;
    use std::path::Path;

    pub fn is_relocatable_cfb_path(path: &Path) -> bool {
        crate::biff8_cfb::is_relocatable_cfb_path(path)
    }

    pub fn validate_empty_revision_log(bytes: &[u8]) -> Result<()> {
        crate::biff8_cfb::validate_empty_revision_log(bytes)
    }

    pub fn validate_wps_etextdata(
        bytes: &[u8],
        expected_xf_count: Option<usize>,
        expected_sheet_count: Option<usize>,
    ) -> Result<(usize, usize)> {
        let info = crate::biff8_cfb::validate_wps_etextdata(
            bytes,
            expected_xf_count,
            expected_sheet_count,
        )?;
        Ok((info.xf_count, info.sheet_count))
    }

    pub fn compute_wps_style_checksum(workbook_stream: &[u8]) -> Result<u32> {
        crate::biff8_cfb::compute_wps_style_checksum(workbook_stream)
    }

    pub fn extend_wps_etextdata_xfs(
        bytes: &[u8],
        old_xf_count: usize,
        new_xf_count: usize,
    ) -> Result<Vec<u8>> {
        crate::biff8_cfb::extend_wps_etextdata_xfs(bytes, old_xf_count, new_xf_count)
    }

    pub fn extend_wps_etextdata_xfs_with_checksum(
        bytes: &[u8],
        old_xf_count: usize,
        new_xf_count: usize,
        new_checksum: Option<u32>,
    ) -> Result<Vec<u8>> {
        crate::biff8_cfb::extend_wps_etextdata_xfs_with_checksum(
            bytes,
            old_xf_count,
            new_xf_count,
            new_checksum,
        )
    }

    pub fn check_relocatable_cfb_file(
        path: &Path,
        expected_xf_count: Option<usize>,
        expected_sheet_count: Option<usize>,
    ) -> Result<()> {
        let mut cf = cfb::open(path)?;
        crate::biff8_cfb::check_relocatable_cfb(&mut cf, expected_xf_count, expected_sheet_count, None)
    }
}

impl Source {
    /// The original container carries private attachments or an unchanged VBA project.
    pub fn has_private_parts(&self) -> bool {
        self.attachments.is_some()
    }

    /// O(1) hint for app-layer autosave/UI: true when this `.xls` was opened on
    /// the fast native BIFF8 path and clean saves use fast native `xls_write`
    /// rather than invoking Office COM.
    pub fn is_fast_native(&self) -> bool {
        self.simple_biff_source && self.attachments.is_none()
    }

    pub(crate) fn normalized_path(&self) -> Option<&Path> {
        self.has_normalized.then_some(self.normalized.as_path())
    }

    pub(crate) fn lazy_simple_biff(original_digest: [u8; 32], source_path: PathBuf) -> Self {
        Self {
            original_digest,
            normalized: source_path,
            has_normalized: false,
            attachments: None,
            native_properties: None,
            simple_biff_source: true,
            wps_origin: false,
            password_mode: None,
            delegated_full_rewrite: false,
            _directory: None,
        }
    }
}

fn passive_formula(s: &str) -> bool {
    let folded = s.to_ascii_uppercase();
    !folded.contains('|')
        && ![
            "CALL(",
            "REGISTER(",
            "REGISTER.ID(",
            "EXEC(",
            "WEBSERVICE(",
            "RTD(",
            "SQL.REQUEST(",
            "RUN(",
            "EVALUATE(",
        ]
        .iter()
        .any(|k| folded.contains(k))
}
pub(crate) fn check_model(wb: &Workbook) -> Result<()> {
    check_project_model(wb, wb.office_source.as_ref().and_then(|s| s.attachments.as_ref()).is_some_and(|a| a.project))
}
pub(crate) fn check_project_model(wb: &Workbook, project: bool) -> Result<()> {
    ensure!(
        wb.has_vba == project
            && wb.links.is_empty()
            && wb.sources.is_empty()
            && wb.external_pivots.is_empty(),
        "含宏、外部链接或数据连接，请保留原件并另存 XLSX"
    );
    ensure!(
        wb.audit.log.is_none() && !wb.audit.has_anomaly(),
        "原生格式不能保存 CELLAN 审计记录，请另存 XLSX"
    );
    ensure!(
        wb.file_sharing.is_none() && wb.sheets.iter().all(|s| s.protected_ranges.is_empty()),
        "转换不能核验修改密码或允许编辑区域，请保留原件"
    );
    ensure!(
        wb.names.iter().all(|n| passive_formula(&n.2))
            && wb.sheets.iter().all(|s| s.formula_cells().all(|(_, c)| {
                c.formula_ref().is_none_or(|fr| {
                    let probe: &str = match fr {
                        crate::store::FormulaRef::Arc(a) => a.as_ref(),
                        crate::store::FormulaRef::Shared { template, .. } => {
                            template.master_arc().as_ref()
                        }
                    };
                    passive_formula(probe)
                })
            })),
        "工作簿包含外部调用公式"
    );
    Ok(())
}

/// Detect an OPC document signature even when its origin part is not in the usual directory.
/// A VBA-project signature covers the project, not the workbook or worksheet bytes.
pub fn ensure_unsigned_package(path: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    ensure!(!crate::document_sign::signed_opc(&mut zip)?,
        "工作簿含整份文档数字签名，请打开原件并使用「保存并重新签名」选择本人的证书");
    Ok(())
}

pub(super) fn known_package_member(name: &str) -> bool {
    [
                "[content_types].xml",
                "_rels/.rels",
                "xl/workbook.",
                "xl/styles.",
                "xl/sharedstrings.",
                "xl/theme/",
                "xl/_rels/",
                "xl/worksheets/",
                "xl/drawings/",
                "xl/charts/",
                "xl/tables/",
                "xl/comments",
                "xl/media/",
                "xl/printersettings/",
                "xl/calcchain.",
                "docprops/",
                "xl/metadata.",
    ].iter().any(|prefix| name.starts_with(prefix))
}

pub(crate) fn inspect(path: &Path) -> Result<()> {
    inspect_project(path, false)
}

fn is_future_function_name(body: &[u8]) -> bool {
    // MS-XLS §2.4.150 Lbl (0x0018): Excel and WPS record Excel 2007+ future
    // functions (_xlfn.*) as workbook-global, non-command NAME stubs whose
    // formula is empty or the 2-byte PtgErr(#NAME?) token [0x1C, 0x1D].
    if body.len() < 15 {
        return false;
    }
    let flags = u16::from_le_bytes([body[0], body[1]]);
    if flags & 0x0004 != 0 {
        return false;
    }
    let cch = usize::from(body[3]);
    let cce = usize::from(u16::from_le_bytes([body[4], body[5]]));
    let itab = u16::from_le_bytes([body[8], body[9]]);
    if itab != 0 {
        return false;
    }
    let wide = body[14] & 1 != 0;
    let name_bytes = cch.saturating_mul(if wide { 2 } else { 1 });
    let Some(name_slice) = body.get(15..15 + name_bytes) else {
        return false;
    };
    let Some(rgce) = body.get(15 + name_bytes..15 + name_bytes + cce) else {
        return false;
    };
    if !(rgce.is_empty() || rgce == [0x1c, 0x1d]) {
        return false;
    }
    let name = if wide {
        String::from_utf16_lossy(
            &name_slice
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
    } else {
        name_slice.iter().map(|&b| char::from(b)).collect()
    };
    let upper = name.to_ascii_uppercase();
    upper.starts_with("_XLFN.") && passive_formula(&format!("{upper}("))
}

/// WPS writes boilerplate empty `<allowEditUser>` customXml parts when exporting
/// `.et`/`.ett` to `.xlsx`. Allow only strictly verified empty default parts.
fn inspect_empty_wps_custom_xml(
    zip: &mut zip::ZipArchive<std::fs::File>,
) -> Result<std::collections::HashSet<String>> {
    const WPS_NS: &str = "https://web.wps.cn/et/2018/main";
    const MAIN_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let mut safe = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let mut member = zip.by_index(i)?;
        if member.is_dir() {
            continue;
        }
        let name = member.name()?.to_ascii_lowercase();
        if !name.starts_with("customxml/") || member.size() > 256 * 1024 {
            continue;
        }
        // F04：条目头可伪造，按实际解压量封顶
        let Ok(data) = crate::fixups::read_zip_entry_string_limited(&mut member, 256 * 1024) else {
            continue;
        };
        let Ok(doc) = roxmltree::Document::parse(&data) else {
            continue;
        };
        let root = doc.root_element();
        let valid = if name.starts_with("customxml/itemprops") && name.ends_with(".xml") {
            root.has_tag_name("datastoreItem")
                && root
                    .descendants()
                    .filter(|n| n.has_tag_name("schemaRef"))
                    .all(|n| matches!(n.attribute("uri"), Some(WPS_NS | MAIN_NS)))
        } else if name.starts_with("customxml/_rels/item") && name.ends_with(".xml.rels") {
            root.has_tag_name("Relationships")
                && root
                    .descendants()
                    .filter(|n| n.has_tag_name("Relationship"))
                    .all(|n| {
                        n.attribute("TargetMode") != Some("External")
                            && n.attribute("Type")
                                .and_then(|t| t.rsplit('/').next())
                                == Some("customXmlProps")
                    })
        } else if name.starts_with("customxml/item") && name.ends_with(".xml") {
            root.has_tag_name((WPS_NS, "allowEditUser"))
                && matches!(root.attribute("hasInvisiblePropRange"), None | Some("0"))
                && root.children().filter(|n| n.is_element()).all(|n| {
                    n.has_tag_name((WPS_NS, "rangeList"))
                        && n.children().all(|c| !c.is_element())
                        && matches!(n.attribute("master"), None | Some(""))
                        && matches!(n.attribute("otherUserPermission"), None | Some("visible"))
                })
        } else {
            false
        };
        if valid {
            safe.insert(name);
        }
    }
    Ok(safe)
}

fn resolve_rel_target(rels_part: &str, target: &str) -> String {
    let target = target.replace('\\', "/");
    if let Some(stripped) = target.strip_prefix('/') {
        return stripped.to_ascii_lowercase();
    }
    let base_dir = rels_part
        .rsplit_once("/_rels/")
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let mut parts: Vec<&str> = base_dir.split('/').filter(|s| !s.is_empty()).collect();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/").to_ascii_lowercase()
}

pub(crate) fn inspect_project(path: &Path, project: bool) -> Result<()> {
    let file = std::fs::File::open(path)?;
    if crate::crypto::has_magic(path, b"PK") {
        ensure_unsigned_package(path)?;
        let mut zip = zip::ZipArchive::new(file)?;
        let safe_custom_xml = inspect_empty_wps_custom_xml(&mut zip)?;
        for i in 0..zip.len() {
            let mut member = zip.by_index(i)?;
            let original = member.name()?.into_owned();
            let name = original.to_ascii_lowercase();
            if member.is_dir() {
                continue;
            }
            ensure!(
                known_package_member(&name)
                    || safe_custom_xml.contains(&name)
                    || (project && attachments::vba_member(&name)),
                "该工作簿含无法核验的部件 {original}"
            );
            if name.ends_with(".bin") && (name == "xl/workbook.bin" || name.starts_with("xl/worksheets/") ||
                    name.starts_with("xl/charts/") || name.starts_with("xl/tables/") || name.starts_with("xl/comments")
                    || matches!(name.as_str(),"xl/styles.bin"|"xl/sharedstrings.bin"|"xl/metadata.bin"|"xl/calcchain.bin")) {
                records::inspect_biff12(&mut member, &name)?;
            }
            if name.ends_with(".rels") {
                ensure!(member.size() < 16 * 1024 * 1024, "关系文件过大");
                let data = crate::fixups::read_zip_entry_string_limited(&mut member, 16 * 1024 * 1024 - 1)
                    .context("关系文件过大或无法读取")?;
                let doc = roxmltree::Document::parse(&data)?;
                for n in doc.descendants().filter(|n| n.has_tag_name("Relationship")) {
                    let ty = n.attribute("Type").unwrap_or_default();
                    let kind = ty.rsplit('/').next().unwrap_or_default();
                    if n.attribute("TargetMode") == Some("External") {
                        ensure!(kind == "hyperlink", "工作簿含外部关系 {kind}（{name}）");
                    }
                    let passive = [
                        "officeDocument",
                        "core-properties",
                        "extended-properties",
                        "custom-properties",
                        "thumbnail",
                        "worksheet",
                        "styles",
                        "theme",
                        "sharedStrings",
                        "calcChain",
                        "drawing",
                        "vmlDrawing",
                        "chart",
                        "image",
                        "comments",
                        "table",
                        "hyperlink",
                        "printerSettings",
                        "sheetMetadata",
                        "chartStyle",
                        "chartColorStyle",
                        "xlBinaryIndex",
                    ];
                    let safe_wps_rel = (kind == "customXmlProps"
                        && safe_custom_xml.contains(&name)
                        && n.attribute("Target").is_some_and(|t| {
                            safe_custom_xml.contains(&resolve_rel_target(&name, t))
                        }))
                        || (kind == "customXml"
                            && n.attribute("Target").is_some_and(|t| {
                                safe_custom_xml.contains(&resolve_rel_target(&name, t))
                            }));
                    ensure!(
                        passive.contains(&kind)
                            || safe_wps_rel
                            || (project && (kind == "vbaProject" || kind.starts_with("vbaProjectSignature"))),
                        "工作簿含未核验关系 {kind}"
                    );
                }
            }
        }
    } else {
        let mut cf = cfb::CompoundFile::open(file)?;
        crate::xlsx::ensure_unsigned_biff(&cf)?;
        let mut et_ext_path: Option<PathBuf> = None;
        let mut rev_log_path: Option<PathBuf> = None;
        for e in cf.walk() {
            if e.path() == Path::new("/") {
                continue;
            }
            let name = e.name().to_ascii_lowercase();
            let is_root = e.path().parent() == Some(Path::new("/"));
            if e.is_stream() {
                let is_known_root = is_root
                    && matches!(
                        name.as_str(),
                        "workbook"
                            | "book"
                            | "\u{1}compobj"
                            | "etextdata"
                            | "revision log"
                            | "\u{5}summaryinformation"
                            | "\u{5}documentsummaryinformation"
                    );
                ensure!(
                    is_known_root || (project && attachments::project_path(e.path())),
                    "文件含额外嵌入流，无法核验转换"
                );
                if is_root && name == "etextdata" {
                    et_ext_path = Some(e.path().to_path_buf());
                } else if is_root && name == "revision log" {
                    rev_log_path = Some(e.path().to_path_buf());
                }
            } else if is_root && matches!(name.as_str(), "etextdata" | "revision log") {
                anyhow::bail!("文件含额外嵌入流，无法核验转换");
            }
        }
        if let Some(rev_path) = rev_log_path {
            let rev_bytes = crate::biff8_cfb::read_bounded_stream(
                cf.open_stream(&rev_path)?,
                crate::biff8_cfb::MAX_REVISION_LOG_BYTES,
                "Revision Log",
            )?;
            crate::biff8_cfb::validate_empty_revision_log(&rev_bytes)?;
        }
        let et_ext_bytes = if let Some(et_path) = et_ext_path {
            let raw = crate::biff8_cfb::read_bounded_stream(
                cf.open_stream(&et_path)?,
                crate::biff8_cfb::MAX_ETEXTDATA_BYTES,
                "WPS 扩展流",
            )?;
            let _ = records::inspect_wps_extension(&mut raw.as_slice())?;
            Some(raw)
        } else {
            None
        };
        let part = if cf.exists("Workbook") {
            "Workbook"
        } else {
            "Book"
        };
        let mut input = cf.open_stream(part)?;
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes)?;
        crate::crypto::biff::decrypt_workbook_stream_if_default(&mut bytes)?;
        let mut offset = 0;
        let mut in_globals = true;
        let mut xf_count = 0usize;
        let mut sheet_count = 0usize;
        while let Some(head) = bytes.get(offset..offset + 4) {
            let tag = u16::from_le_bytes([head[0], head[1]]);
            let size = usize::from(u16::from_le_bytes([head[2], head[3]]));
            if tag == 0 && bytes[offset..].iter().all(|b|*b==0) {break}
            ensure!(records::biff8(tag), "工作簿数据流含未识别的 BIFF8 记录 0x{tag:04X}，无法迁移其中的位置引用");
            let end = offset + 4 + size;
            let body = bytes.get(offset + 4..end).context("BIFF 记录不完整")?;
            if in_globals {
                match tag {
                    0x00e0 => xf_count += 1,
                    0x0085 => sheet_count += 1,
                    0x000a => in_globals = false,
                    _ => {}
                }
            }
            match tag {
                0x85 => ensure!(body.get(5) == Some(&0), "只支持普通工作表"),
                0x1ae => ensure!(
                    (body.len() == 4 && body[2..] == [1, 4])
                        || crate::xls_formula::is_same_sheet_supbook(body),
                    "文件含外部或加载项引用"
                ),
                0x18 if body.len() >= 2 => {
                    ensure!(
                        body[0] & 0x0e == 0 || is_future_function_name(body),
                        "文件含宏定义名称"
                    )
                }
                0x1b8 | 0x1b6 | 0x5d | 0x1af => {} // Hyperlink, drawing text, shape object and drawing groups.
                0xd3 if project && body.is_empty() => {} // ObProj marks an embedded VBA project, disabled throughout conversion.
                0x50 | 0x51 | 0x52 | 0xd3 | 0x1ad | 0x1b5 | 0x876 | 0x801 => {
                    anyhow::bail!("文件含外部查询、链接或宏")
                }
                _ => {}
            }
            offset = end;
        }
        if let Some(et_bytes) = et_ext_bytes {
            crate::biff8_cfb::validate_wps_etextdata(&et_bytes, Some(xf_count), Some(sheet_count))
                .map_err(|_| {
                    anyhow::anyhow!("WPS 扩展流与工作簿样式或工作表数量不匹配，无法验证其中的位置引用")
                })?;
        }
    }
    Ok(())
}

// Excel opens a style-only <col> as zero-width when converting to XLS/XLSB.
// Locate the visible inherited-width ranges before native import so the private
// conversion instance can use its actual Normal font and sheet StandardWidth.
#[cfg(windows)]
fn inherited_width_ranges(source: &Path) -> Result<Vec<(String, String)>> {
    use quick_xml::events::Event;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(source)?)?;
    let mut ranges = Vec::new();
    for (sheet, part) in crate::patch::sheet_targets(source)? {
        let mut xml = quick_xml::Reader::from_reader(std::io::BufReader::new(zip.by_name(&part)?));
        let mut buf = Vec::new();
        let mut columns = false;
        loop {
            match xml.read_event_into(&mut buf)? {
                Event::Start(e) if e.local_name().as_ref() == "cols" => columns = true,
                Event::End(e) if e.local_name().as_ref() == "cols" => columns = false,
                Event::Empty(e) | Event::Start(e) => {
                    if e.local_name().as_ref() == "sheetData" {
                        break;
                    }
                    if columns
                        && e.local_name().as_ref() == "col"
                        && e.try_get_attribute("width")?.is_none()
                        && !e
                            .try_get_attribute("hidden")?
                            .is_some_and(|v| matches!(v.value.as_ref(), "1" | "true"))
                    {
                        let index = |key| -> Result<u32> {
                            let n = e
                                .try_get_attribute(key)?
                                .context("缺少列区间")?
                                .value
                                .parse()?;
                            ensure!((1..=16384).contains(&n), "列区间越界");
                            Ok(n)
                        };
                        let (first, last) = (index("min")?, index("max")?);
                        ensure!(first <= last, "无效的列区间");
                        ranges.push((
                            sheet.clone(),
                            format!(
                                "{}:{}",
                                crate::model::col_label(first - 1),
                                crate::model::col_label(last - 1)
                            ),
                        ));
                    }
                }
                Event::Eof => break,
                _ => {}
            }
            buf.clear();
        }
    }
    Ok(ranges)
}

#[cfg(windows)]
pub(crate) use com_win::ConvertReport;

/// Result of a single-read CFB + BIFF8 preflight for `.xls`/`.et`/`.ett` files.
/// Replaces up to 16 redundant file opens, 3 SHA-256 digests, and 3 full-stream
/// `office_compat::inspect` passes with one linear pass in memory.
pub(crate) struct BiffPreflight {
    pub(crate) format: i32,
    pub(crate) digest: [u8; 32],
    /// Raw container bytes cached when `<= 64 MiB` so `office::load` can write
    /// its private scratch copy without re-reading the source file from disk.
    pub(crate) raw_bytes: Option<Vec<u8>>,
    /// Decrypted (VelvetSweatshop if applicable) `Workbook`/`Book` stream bytes.
    pub(crate) wb_stream: Vec<u8>,
    pub(crate) is_biff8: bool,
    pub(crate) is_password_encrypted: bool,
    pub(crate) uses_default_password: bool,
    pub(crate) has_vba: bool,
    pub(crate) has_wps_ext: bool,
    pub(crate) has_extra_streams: bool,
    pub(crate) native_validation_properties: bool,
    pub(crate) calc_manual: bool,
    pub(crate) has_file_sharing: bool,
    /// True iff BIFF8 globals contain a single valid non-zero RECALCID (0x01C1)
    /// and no UNCALCED (0x005E) record was encountered.
    pub(crate) biff_cache_current: bool,
    pub(crate) has_uncalced: bool,
    /// True if the workbook contains BIFF8 `SHRFMLA` (`0x04BC`) shared-formula records.
    #[allow(dead_code)]
    pub(crate) has_shared_formulas: bool,
    /// True if the workbook stream contains features (CF/DV/charts/drawings/notes/
    /// pivots/filters/arrays/user-defined names/complex links/tab colors/outlines)
    /// that require Office COM conversion for full fidelity.
    pub(crate) needs_office: bool,
    pub(crate) has_saved_views: bool,
    /// Presentation only. References still prohibit Office conversion.
    pub(crate) preserved_references_only: bool,
    /// If another feature routes this workbook through Office, import its BIFF
    /// character resources alongside the normalized worksheet data.
    pub(crate) has_character_resources: bool,
    /// True if pre-Office BIFF8 token scan detected a forbidden external-call
    /// function (`CALL`, `REGISTER`, `EXEC`, `RTD`, `RUN`, `EVALUATE`, `|`).
    pub(crate) has_unsafe_formula: bool,
    /// True if any BIFF8 formula contained an unrecognized Ptg token so we must
    /// fall back to `load_rust` + `check_project_model` before invoking Office.
    pub(crate) formula_scan_incomplete: bool,
    /// True when the BIFF8 source CFB container passed `biff8_cfb::check_relocatable_cfb`
    /// (verified sibling allowlist, empty `/Revision Log` if present, valid `/ETExtData` if present,
    /// unsigned and unencrypted).
    pub(crate) biff8_relocatable: bool,
    /// Equivalent to `office_compat::inspect(path)` (before stripping extra streams / VBA).
    pub(crate) inspect_raw: Result<()>,
    /// Equivalent to `office_compat::inspect_project(projected, has_vba)` on the workbook stream.
    pub(crate) inspect_stream: Result<()>,
}

impl BiffPreflight {
    /// True when the file is eligible for direct preflighted `office::load` without
    /// running a throwaway `load_rust` first.
    pub(crate) fn can_use_office_directly(&self) -> bool {
        !self.is_password_encrypted
            && self.inspect_stream.is_ok()
            && !self.has_file_sharing
            && !self.has_unsafe_formula
            && !self.formula_scan_incomplete
    }

    /// True when this `.xls` is a clean plain BIFF8 workbook that should take
    /// the Fast Native Path and skip Office COM completely on open.
    /// `load_biff_fast_stream` decodes `SHRFMLA` (`0x04BC`) completely and reports
    /// `formulas_complete`, so clean `.xls` files with shared formulas take the Fast Native Path.
    pub(crate) fn is_clean_native_xls(&self) -> bool {
        self.format == 56
            && self.is_biff8
            && !self.is_password_encrypted
            && !self.has_vba
            && !self.has_extra_streams
            && !self.has_wps_ext
            && !self.needs_office
            && self.inspect_raw.is_ok()
    }
}

fn forbidden_biff_func(iftab: u16) -> bool {
    matches!(
        iftab,
        110   // EXEC
        | 149 // REGISTER
        | 150 // CALL
        | 257 // EVALUATE
        | 267 // REGISTER.ID
        | 379 // RTD
    )
}

/// BIFF8 Obj subrecords that can be left in the original while opening offline.
/// The image may be embedded or linked; neither case needs Office or an image fetch.
fn preserved_drawing_object(body: &[u8]) -> bool {
    if body.len() < 22 || body[..4] != [0x15, 0, 18, 0] { // FtCmo
        return false;
    }
    match u16::from_le_bytes([body[4], body[5]]) {
        0..=6 | 9 | 30 => body[22..] == [0; 4], // Plain shape with FtEnd.
        8 => {
            // Plain Excel picture: FtCf (unspecified), FtPioGrbit (no OLE/DDE/control
            // flags), FtEnd. Assigned macros and picture formulas need extra subrecords.
            body[8..10] == [0x11, 0x60]
                && body[10..22] == [0; 12]
                && body[22..] == [7, 0, 2, 0, 0xff, 0xff, 8, 0, 2, 0, 0, 0, 0, 0, 0, 0]
        }
        _ => false,
    }
}

fn decode_biff_chars(slice: &[u8], wide: bool) -> String {
    if wide {
        String::from_utf16_lossy(
            &slice
                .chunks_exact(2)
                .map(|u| u16::from_le_bytes([u[0], u[1]]))
                .collect::<Vec<_>>(),
        )
    } else {
        slice.iter().map(|&b| char::from(b)).collect()
    }
}

/// Walk a BIFF8 `rgce` formula token stream to verify it contains no forbidden
/// external-call functions or DDE `|` characters before passing the file to Office.
/// Returns `Some(true)` if 100% scanned & passive, `Some(false)` if an unsafe
/// construct was found, or `None` if an unrecognized/truncated Ptg was encountered.
pub(crate) fn rgce_is_passive(rgce: &[u8]) -> Option<bool> {
    let mut i = 0usize;
    while i < rgce.len() {
        let ptg = rgce[i];
        i += 1;
        let skip = match ptg {
            0x01 | 0x02 => 4,       // PtgExp, PtgTbl
            0x03..=0x16 => 0,       // operators, PtgParen, PtgMissArg
            0x17 => {
                // PtgStr: cch (1) + flags (1) + chars
                let cch = usize::from(*rgce.get(i)?);
                let flags = *rgce.get(i + 1)?;
                let wide = (flags & 1) != 0;
                let char_bytes = cch.checked_mul(if wide { 2 } else { 1 })?;
                let slice = rgce.get(i + 2..i + 2 + char_bytes)?;
                if wide {
                    if slice
                        .chunks_exact(2)
                        .any(|u| u16::from_le_bytes([u[0], u[1]]) == u16::from(b'|'))
                    {
                        return Some(false);
                    }
                } else if slice.contains(&b'|') {
                    return Some(false);
                }
                2 + char_bytes
            }
            0x18 => {
                // PtgExtend
                let etpg = *rgce.get(i)?;
                match etpg {
                    0x19 => 13, // PtgList (1 + 12)
                    _ => return None,
                }
            }
            0x19 => {
                // PtgAttr: grbit (1) + wAttr (2) + optional jump table for bitFAttrChoose (0x04)
                let grbit = *rgce.get(i)?;
                let w_attr = u16::from_le_bytes([*rgce.get(i + 1)?, *rgce.get(i + 2)?]);
                if (grbit & 0x04) != 0 {
                    3 + (usize::from(w_attr) + 1) * 2
                } else {
                    3
                }
            }
            0x1C | 0x1D => 1, // PtgErr, PtgBool
            0x1E => 2,        // PtgInt
            0x1F => 8,        // PtgNum
            0x20..=0x7F => {
                let base = (ptg & 0x1F) | 0x20;
                match base {
                    0x20 => 7, // PtgArray
                    0x21 => {
                        // PtgFunc: iftab (u16)
                        let iftab = u16::from_le_bytes([*rgce.get(i)?, *rgce.get(i + 1)?]);
                        if forbidden_biff_func(iftab) {
                            return Some(false);
                        }
                        2
                    }
                    0x22 => {
                        // PtgFuncVar: cargs (u8) + tab (u16).
                        // Bit 0x4000 (`fCE`) selects XLM command-equivalent `Cetab` functions
                        // (such as `RUN` = `0x4000 | 17`), distinct from `Ftab[17]` (`TAN`).
                        let raw_tab =
                            u16::from_le_bytes([*rgce.get(i + 1)?, *rgce.get(i + 2)?]);
                        if (raw_tab & 0x4000) != 0 || forbidden_biff_func(raw_tab & 0x3FFF) {
                            return Some(false);
                        }
                        3
                    }
                    0x23 => 4, // PtgName
                    0x24 => 4, // PtgRef
                    0x25 => 8, // PtgArea
                    0x26 | 0x27 | 0x28 => 6, // PtgMemArea, PtgMemErr, PtgMemNoMem
                    0x29 => 2, // PtgMemFunc
                    0x2A => 4, // PtgRefErr
                    0x2B => 8, // PtgAreaErr
                    0x2C => 4, // PtgRefN
                    0x2D => 8, // PtgAreaN
                    0x2E | 0x2F => 2, // PtgMemAreaN, PtgMemNoMemN
                    0x39 => 6, // PtgNameX
                    0x3A | 0x3C => 6, // PtgRef3d, PtgRefErr3d
                    0x3B | 0x3D => 10, // PtgArea3d, PtgAreaErr3d
                    _ => return None,
                }
            }
            _ => return None,
        };
        i = i.checked_add(skip)?;
        if i > rgce.len() {
            return None;
        }
    }
    Some(true)
}

/// Zero-allocation scan over a BIFF8 `SST` (0x00FC) + trailing `CONTINUE` (0x003C)
/// records to detect whether any shared string carries rich-text formatting runs.
/// Single-read preflight for BIFF8 CFB containers (`.xls`, `.et`, `.ett`).
pub(crate) fn preflight_biff(path: &Path) -> Result<Option<BiffPreflight>> {
    use sha2::{Digest, Sha256};

    let Some(fmt) = format(path) else {
        return Ok(None);
    };
    if !matches!(fmt, 56 | 65521 | 65522) {
        return Ok(None);
    }
    let meta = std::fs::metadata(path)?;
    if meta.len() < 8 {
        return Ok(None);
    }
    const MAX_INMEM_BYTES: u64 = 64 * 1024 * 1024;
    let (raw_bytes, digest) = if meta.len() <= MAX_INMEM_BYTES {
        let bytes = std::fs::read(path)?;
        if !bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
            return Ok(None);
        }
        let d: [u8; 32] = Sha256::digest(&bytes).into();
        (Some(bytes), d)
    } else {
        if !crate::crypto::has_magic(path, &[0xD0, 0xCF, 0x11, 0xE0]) {
            return Ok(None);
        }
        let mut f = std::fs::File::open(path)?;
        let mut h = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        (None, h.finalize().into())
    };

    fn run_on_cf<F: Read + std::io::Seek>(
        cf: &mut cfb::CompoundFile<F>,
        fmt: i32,
        digest: [u8; 32],
    ) -> Result<BiffPreflight> {
        let unsigned_res = crate::xlsx::ensure_unsigned_biff(cf);
        let has_encrypted_pkg = cf.exists("/EncryptedPackage") || cf.exists("/\u{6}DataSpaces");

        let mut has_vba = false;
        let mut has_extra_streams = false;
        let mut has_document_properties = false;
        let mut property_container_only = true;
        let mut workbook_stream_count = 0;
        let mut unknown_stream_err: Option<anyhow::Error> = None;
        let mut et_ext_path: Option<PathBuf> = None;
        let mut rev_log_path: Option<PathBuf> = None;

        for e in cf.walk() {
            if e.path() == Path::new("/") {
                continue;
            }
            let is_workbook_stream = e.is_stream() && e.path().parent() == Some(Path::new("/"))
                && (e.name().eq_ignore_ascii_case("Workbook") || e.name().eq_ignore_ascii_case("Book"));
            workbook_stream_count += usize::from(is_workbook_stream);
            property_container_only &= is_workbook_stream || (e.is_stream()
                && e.path().parent() == Some(Path::new("/"))
                && (e.name().eq_ignore_ascii_case("\u{5}SummaryInformation")
                    || e.name().eq_ignore_ascii_case("\u{5}DocumentSummaryInformation")));
            if attachments::project_path(e.path()) {
                has_vba = true;
            }
            if e.path().parent() == Some(Path::new("/"))
                && !attachments::core_stream(e.path())
                && !attachments::project_path(e.path())
            {
                has_extra_streams = true;
            }
            let is_root = e.path().parent() == Some(Path::new("/"));
            let name = e.name().to_ascii_lowercase();
            if e.is_stream() {
                has_document_properties |= e.len() > 0 && attachments::document_property_stream(e.path());
                let is_core = matches!(
                    name.as_str(),
                    "workbook"
                        | "book"
                        | "\u{1}compobj"
                        | "etextdata"
                        | "revision log"
                        | "\u{5}summaryinformation"
                        | "\u{5}documentsummaryinformation"
                ) && is_root;
                if is_root && name == "etextdata" {
                    et_ext_path = Some(e.path().to_path_buf());
                } else if is_root && name == "revision log" {
                    rev_log_path = Some(e.path().to_path_buf());
                }
                if !is_core && unknown_stream_err.is_none() {
                    unknown_stream_err = Some(anyhow::anyhow!("文件含额外嵌入流，无法核验转换"));
                }
            } else if is_root && matches!(name.as_str(), "etextdata" | "revision log") {
                if unknown_stream_err.is_none() {
                    unknown_stream_err = Some(anyhow::anyhow!("文件含额外嵌入流，无法核验转换"));
                }
            }
        }

        if let Some(rev_path) = rev_log_path {
            let rev_res = cf
                .open_stream(&rev_path)
                .map_err(anyhow::Error::from)
                .and_then(|s| {
                    let buf = crate::biff8_cfb::read_bounded_stream(
                        s,
                        crate::biff8_cfb::MAX_REVISION_LOG_BYTES,
                        "Revision Log",
                    )?;
                    crate::biff8_cfb::validate_empty_revision_log(&buf)
                });
            if let Err(e) = rev_res {
                if unknown_stream_err.is_none() {
                    unknown_stream_err = Some(e);
                }
            }
        }

        let has_wps_ext = et_ext_path.is_some();
        let mut et_ext_bytes: Option<Vec<u8>> = None;
        let wps_ext_res = if let Some(et_path) = et_ext_path {
            match cf.open_stream(&et_path) {
                Ok(s) => match crate::biff8_cfb::read_bounded_stream(
                    s,
                    crate::biff8_cfb::MAX_ETEXTDATA_BYTES,
                    "WPS 扩展流",
                ) {
                    Ok(raw) => {
                        let res = records::inspect_wps_extension(&mut raw.as_slice());
                        et_ext_bytes = Some(raw);
                        Some(res)
                    }
                    Err(e) => Some(Err(e)),
                },
                Err(e) => Some(Err(e.into())),
            }
        } else {
            None
        };

        if has_encrypted_pkg {
            return Ok(BiffPreflight {
                format: fmt,
                digest,
                raw_bytes: None,
                wb_stream: Vec::new(),
                is_biff8: false,
                is_password_encrypted: true,
                uses_default_password: false,
                has_vba,
                has_wps_ext,
                has_extra_streams,
                calc_manual: false,
                has_file_sharing: false,
                biff_cache_current: false,
                has_uncalced: false,
                has_shared_formulas: false,
                needs_office: false,
                has_saved_views: false,
                preserved_references_only: false,
                has_character_resources: false,
                native_validation_properties: false,
                has_unsafe_formula: false,
                formula_scan_incomplete: false,
                biff8_relocatable: false,
                inspect_raw: Err(anyhow::anyhow!("工作簿已加密")),
                inspect_stream: Err(anyhow::anyhow!("工作簿已加密")),
            });
        }

        let part = if cf.exists("Workbook") {
            "Workbook"
        } else if cf.exists("Book") {
            "Book"
        } else {
            return Ok(BiffPreflight {
                format: fmt,
                digest,
                raw_bytes: None,
                wb_stream: Vec::new(),
                is_biff8: false,
                is_password_encrypted: false,
                uses_default_password: false,
                has_vba,
                has_wps_ext,
                has_extra_streams,
                calc_manual: false,
                has_file_sharing: false,
                biff_cache_current: false,
                has_uncalced: false,
                has_shared_formulas: false,
                needs_office: false,
                has_saved_views: false,
                preserved_references_only: false,
                has_character_resources: false,
                native_validation_properties: false,
                has_unsafe_formula: false,
                formula_scan_incomplete: false,
                biff8_relocatable: false,
                inspect_raw: Err(anyhow::anyhow!("缺少 Workbook 流")),
                inspect_stream: Err(anyhow::anyhow!("缺少 Workbook 流")),
            });
        };

        let mut wb_stream = Vec::new();
        cf.open_stream(part)?.read_to_end(&mut wb_stream)?;

        // Check FILEPASS (0x002F) in globals and handle MS-XLS default VelvetSweatshop decryption.
        let mut is_password_encrypted = false;
        let mut uses_default_password = false;
        let has_filepass = {
            let mut off = 0usize;
            let mut found = false;
            while let Some(head) = wb_stream.get(off..off + 4) {
                let tag = u16::from_le_bytes([head[0], head[1]]);
                let sz = usize::from(u16::from_le_bytes([head[2], head[3]]));
                if tag == 0x000A {
                    break;
                }
                if tag == 0x002F {
                    found = true;
                    break;
                }
                off = off.saturating_add(4 + sz);
            }
            found
        };
        if has_filepass {
            match crate::crypto::biff::decrypt_workbook_stream_if_default(&mut wb_stream) {
                Ok(true) => uses_default_password = true,
                Ok(false) | Err(_) => is_password_encrypted = true,
            }
        }

        let is_biff8 = wb_stream.len() >= 10
            && u16::from_le_bytes([wb_stream[0], wb_stream[1]]) == 0x0809
            && u16::from_le_bytes([wb_stream[4], wb_stream[5]]) == 0x0600
            && u16::from_le_bytes([wb_stream[6], wb_stream[7]]) == 5;

        let mut stream_err: Option<anyhow::Error> = unsigned_res.err();
        let mut wps_ext_info = None;
        if let Some(res) = wps_ext_res {
            match res {
                Ok(info) => wps_ext_info = Some(info),
                Err(e) => {
                    if stream_err.is_none() {
                        stream_err = Some(e);
                    }
                }
            }
        }

        let mut offset = 0usize;
        let mut bof_depth = 0u32;
        let mut in_globals = false;
        let mut seen_globals = false;
        let mut xf_count = 0usize;
        let mut sheet_count = 0usize;
        let mut saw_calcmode = false;
        let mut calc_manual = false;
        let mut has_file_sharing = false;
        let mut recalc_id_count = 0u32;
        let mut has_valid_recalc_id = false;
        let mut has_uncalced = false;
        let mut has_shared_formulas = false;
        let mut needs_office = false;
        let mut has_saved_views = false;
        let mut has_preservable_reference = false;
        let mut has_names_or_drawings = false;
        let mut reference_records_complete = true;
        let mut addin_supbook = false;
        let mut has_character_resources = false;
        let mut has_validation_records = false;
        let mut has_unsafe_formula = false;
        let mut formula_scan_incomplete = false;

        if !is_password_encrypted {
            while let Some(head) = wb_stream.get(offset..offset + 4) {
                let tag = u16::from_le_bytes([head[0], head[1]]);
                let size = usize::from(u16::from_le_bytes([head[2], head[3]]));
                if tag == 0 && wb_stream[offset..].iter().all(|b| *b == 0) {
                    break;
                }
                if !records::biff8(tag) && stream_err.is_none() {
                    stream_err = Some(anyhow::anyhow!(
                        "工作簿数据流含未识别的 BIFF8 记录 0x{tag:04X}，无法迁移其中的位置引用"
                    ));
                }
                let end = offset + 4 + size;
                let Some(body) = wb_stream.get(offset + 4..end) else {
                    if stream_err.is_none() {
                        stream_err = Some(anyhow::anyhow!("BIFF 记录不完整"));
                    }
                    break;
                };

                if tag == 0x0809 {
                    bof_depth += 1;
                    if bof_depth == 1 && !seen_globals {
                        in_globals = true;
                        seen_globals = true;
                    }
                } else if tag == 0x000A {
                    if bof_depth == 1 && in_globals {
                        in_globals = false;
                    }
                    bof_depth = bof_depth.saturating_sub(1);
                }

                if in_globals && bof_depth == 1 {
                    match tag {
                        0x00E0 => xf_count += 1,
                        0x00fc if !has_character_resources => {
                            has_character_resources = crate::xls_read::sst_has_character_resources(
                                &wb_stream, offset + 4, body.len(),
                            ).0;
                        }
                        0x0085 => sheet_count += 1,
                        0x005B => has_file_sharing = true,
                        0x01C1 => {
                            recalc_id_count += 1;
                            if body.len() == 8
                                && body[..4] == [0xC1, 1, 0, 0]
                                && u32::from_le_bytes([body[4], body[5], body[6], body[7]]) != 0
                            {
                                has_valid_recalc_id = true;
                            }
                        }
                        _ => {}
                    }
                }

                if tag == 0x000D && !saw_calcmode && body.len() >= 2 {
                    saw_calcmode = true;
                    calc_manual = u16::from_le_bytes([body[0], body[1]]) == 0;
                } else if tag == 0x005E {
                    has_uncalced = true;
                }

                has_validation_records |= matches!(tag, crate::xls_validation::DV | crate::xls_validation::DVAL);
                // Security & structural validation matching `inspect_project`.
                if tag == 0x01AE {
                    addin_supbook = in_globals && bof_depth == 1 && body == [1, 0, 1, 0x3a];
                }
                match tag {
                    0x00d6 => has_character_resources = true,
                    0x0085 if body.get(5) != Some(&0) => {
                        if stream_err.is_none() {
                            stream_err = Some(anyhow::anyhow!("只支持普通工作表"));
                        }
                    }
                    0x01AE if !(body.len() == 4 && body[2..] == [1, 4])
                        && !crate::xls_formula::is_same_sheet_supbook(body) => {
                        if in_globals && bof_depth == 1 && crate::xls_formula::is_preservable_supbook(body) {
                            // Report this after all records have been checked. A subsequent
                            // unknown record or macro must still take priority.
                            has_preservable_reference = true;
                        } else if stream_err.is_none() {
                            stream_err = Some(anyhow::anyhow!("文件含外部或加载项引用"));
                        }
                    }
                    0x0018 if body.len() >= 2 => {
                        let is_xlfn = is_future_function_name(body);
                        if body[0] & 0x0E != 0 && !is_xlfn {
                            if stream_err.is_none() {
                                stream_err = Some(anyhow::anyhow!("文件含宏定义名称"));
                            }
                        }
                        if body.len() >= 15 {
                            let cch = usize::from(body[3]);
                            let cce = usize::from(u16::from_le_bytes([body[4], body[5]]));
                            let wide = (body[14] & 1) != 0;
                            let nb = cch.saturating_mul(if wide { 2 } else { 1 });
                            if let Some(name_slice) = body.get(15..15 + nb) {
                                let name = decode_biff_chars(name_slice, wide);
                                if !passive_formula(&format!("{name}(")) {
                                    has_unsafe_formula = true;
                                }
                            } else {
                                formula_scan_incomplete = true;
                            }
                            if !is_xlfn {
                                let modeled_builtin_name =
                                    crate::xls_print_names::is_modeled_print_name(body)
                                        || crate::xls_autofilter::is_modeled_filter_database_name(
                                            body,
                                        );
                                if !modeled_builtin_name {
                                    has_names_or_drawings = true;
                                }
                                if let Some(rgce) = body.get(15 + nb..15 + nb + cce) {
                                    match rgce_is_passive(rgce) {
                                        Some(true) => {}
                                        Some(false) => has_unsafe_formula = true,
                                        None => formula_scan_incomplete = true,
                                    }
                                } else {
                                    formula_scan_incomplete = true;
                                }
                            }
                        } else if !is_xlfn {
                            needs_office = true;
                            formula_scan_incomplete = true;
                        }
                    }
                    0x0018 => reference_records_complete = false,
                    0x0023 => {
                        // EXTERNNAME (MS-XLS §2.4.105): flags(2) + body(4) + ShortXLUnicodeString(cch(1) + flags(1) + rgb)
                        let mut passive_addin_name = false;
                        if body.len() >= 8 {
                            let cch = usize::from(body[6]);
                            let wide = (body[7] & 1) != 0;
                            let nb = cch.saturating_mul(if wide { 2 } else { 1 });
                            if let Some(name_slice) = body.get(8..8 + nb) {
                                let name = decode_biff_chars(name_slice, wide);
                                if !passive_formula(&format!("{name}(")) {
                                    has_unsafe_formula = true;
                                } else if addin_supbook && in_globals && bof_depth == 1
                                    && body[..6] == [0; 6] && cch > 0 && body[7] <= 1
                                    && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
                                {
                                    // AddinUdf.cb is the exact size of the trailing unused field.
                                    let end = 8 + nb;
                                    if let Some(cb) = body.get(end..end + 2) {
                                        passive_addin_name = end + 2 + usize::from(u16::from_le_bytes([cb[0], cb[1]])) == body.len();
                                    }
                                }
                            } else {
                                formula_scan_incomplete = true;
                            }
                        } else {
                            formula_scan_incomplete = true;
                        }
                        if passive_addin_name {
                            has_names_or_drawings = true;
                        } else {
                            needs_office = true;
                        }
                    }
                    0x00D3 if has_vba && body.is_empty() => {}
                    0x0050 | 0x0051 | 0x0052 | 0x00D3 | 0x01AD | 0x01B5 | 0x0876 | 0x0801 => {
                        if stream_err.is_none() {
                            stream_err = Some(anyhow::anyhow!("文件含外部查询、链接或宏"));
                        }
                    }
                    // Pre-Office passive formula scan for FORMULA / SHRFMLA / ARRAY.
                    0x0006 if body.len() >= 22 => {
                        let cce = usize::from(u16::from_le_bytes([body[20], body[21]]));
                        if let Some(rgce) = body.get(22..22 + cce) {
                            match rgce_is_passive(rgce) {
                                Some(true) => {}
                                Some(false) => has_unsafe_formula = true,
                                None => formula_scan_incomplete = true,
                            }
                        } else {
                            formula_scan_incomplete = true;
                            reference_records_complete = false;
                        }
                    }
                    0x04BC if body.len() >= 10 => {
                        has_shared_formulas = true;
                        let cce = usize::from(u16::from_le_bytes([body[8], body[9]]));
                        if let Some(rgce) = body.get(10..10 + cce) {
                            match rgce_is_passive(rgce) {
                                Some(true) => {}
                                Some(false) => has_unsafe_formula = true,
                                None => formula_scan_incomplete = true,
                            }
                        } else {
                            formula_scan_incomplete = true;
                            reference_records_complete = false;
                        }
                    }
                    0x0221 if body.len() >= 14 => {
                        let cce = usize::from(u16::from_le_bytes([body[12], body[13]]));
                        if let Some(rgce) = body.get(14..14 + cce) {
                            match rgce_is_passive(rgce) {
                                Some(true) => {}
                                Some(false) => has_unsafe_formula = true,
                                None => formula_scan_incomplete = true,
                            }
                        } else {
                            formula_scan_incomplete = true;
                            reference_records_complete = false;
                        }
                    }
                    0x0006 | 0x04BC | 0x0221 => {
                        formula_scan_incomplete = true;
                        reference_records_complete = false;
                    }
                    0x005D if preserved_drawing_object(body) => has_names_or_drawings = true,
                    0x00EC => has_names_or_drawings = true, // MSODRAWING
                    0x01B2 | 0x01BE => {
                        needs_office |= !crate::xls_validation::modeled_record(tag, body);
                        if tag == 0x01BE {
                            if let Some(formulas) = crate::xls_validation::formula_tokens(body) {
                                for tokens in formulas.into_iter().filter(|v| !v.is_empty()) {
                                    match rgce_is_passive(tokens) {
                                        Some(true) => {}
                                        Some(false) => has_unsafe_formula = true,
                                        None => formula_scan_incomplete = true,
                                    }
                                }
                            } else {
                                formula_scan_incomplete = true;
                            }
                        }
                    }
                    0x009B | 0x009D | 0x009E | 0x087E => {
                        needs_office |= !crate::xls_autofilter::is_modeled_filter_record(tag, body);
                    }
                    0x01B0 | 0x01B1 | 0x0879 | 0x087A | 0x087B => {
                        needs_office |= !crate::xls_cf::is_modeled_cf_record(tag, body);
                        if tag == 0x01B1 {
                            if let Some(formulas) = crate::xls_cf::formula_tokens(tag, body) {
                                for tokens in formulas.into_iter().filter(|v| !v.is_empty()) {
                                    match rgce_is_passive(tokens) {
                                        Some(true) => {}
                                        Some(false) => has_unsafe_formula = true,
                                        None => formula_scan_incomplete = true,
                                    }
                                }
                            } else {
                                formula_scan_incomplete = true;
                            }
                        }
                    }
                    0x0871 | 0x0872 | 0x0877 | 0x0878 => {
                        needs_office |= !crate::xls_table::is_modeled_table_record(tag, body);
                    }
                    0x01A9 | crate::xls_layout::USERSVIEWBEGIN => {
                        has_saved_views = true;
                        needs_office = true;
                    }
                    // Unmodeled BIFF8 feature records requiring Office conversion.
                    0x005D // Other OBJ
                    | 0x001C                          // NOTE (comments)
                    | 0x00B0                          // SXVIEW (pivot tables)
                    | 0x0800                          // HLINKTOOLTIP
                    | 0x0236                          // TABLE (data table)
                    => {
                        needs_office = true;
                    }
                    0x01B8 if !crate::xls_hyperlink::is_losslessly_encodable(body) => {
                        needs_office = true;
                    }
                    0x0080 if body.len() >= 8 && body[..8].iter().any(|&b| b != 0) => {
                        // GUTS with non-zero outline grouping levels.
                        needs_office = true;
                    }
                    crate::xls_layout::SHEETEXT if body.len() >= 20 => {
                        if crate::xls_layout::sheetext_has_tab_color(body) {
                            needs_office = true;
                        }
                    }
                    crate::xls_layout::HEADERFOOTER
                        if crate::xls_layout::has_unmodeled_header_footer(body) =>
                    {
                        needs_office = true;
                    }
                    _ => {}
                }

                offset = end;
            }

            if wps_ext_info.is_some()
                && let Some(raw) = et_ext_bytes.as_deref()
            {
                if crate::biff8_cfb::validate_wps_etextdata(raw, Some(xf_count), Some(sheet_count))
                    .is_err()
                {
                    if stream_err.is_none() {
                        stream_err = Some(anyhow::anyhow!(
                            "WPS 扩展流与工作簿样式或工作表数量不匹配，无法验证其中的位置引用"
                        ));
                    }
                }
            }
        }

        let biff8_relocatable = is_biff8
            && !is_password_encrypted
            && !uses_default_password
            && crate::biff8_cfb::check_relocatable_cfb(
                cf, Some(xf_count), Some(sheet_count), Some(&wb_stream),
            ).is_ok();

        let preserved_references_only = has_preservable_reference
            && is_biff8
            && !has_vba
            && !has_extra_streams
            && !has_file_sharing
            && !uses_default_password
            && !has_unsafe_formula
            && !formula_scan_incomplete
            && reference_records_complete
            && !needs_office
            && unknown_stream_err.is_none()
            && stream_err.is_none()
            && bof_depth == 0
            && wb_stream[offset..].iter().all(|&b| b == 0);
        let inspect_stream = match stream_err {
            Some(e) => Err(anyhow::anyhow!("{e}")),
            None if has_preservable_reference => Err(anyhow::anyhow!("文件含外部或加载项引用")),
            None => Ok(()),
        };
        // Native BIFF reconstruction writes a Workbook-only CFB. A workbook which
        // formerly needed Office for its validation must retain its other streams.
        // The original-container Office and offline patch paths both preserve them.
        let validation_properties = fmt == 56 && has_validation_records && has_document_properties;
        let native_validation_properties = validation_properties && property_container_only
            && workbook_stream_count == 1 && is_biff8 && !is_password_encrypted && !uses_default_password
            && !has_file_sharing && !needs_office && !has_names_or_drawings
            && !has_unsafe_formula && !formula_scan_incomplete
            && inspect_stream.is_ok() && unknown_stream_err.is_none();
        if validation_properties {
            has_extra_streams = true;
            unknown_stream_err.get_or_insert_with(|| anyhow::anyhow!("原件含须随数据验证工作簿保留的 OLE 文档属性流"));
        }
        let inspect_raw = match unknown_stream_err {
            Some(e) => Err(e),
            None => match &inspect_stream {
                Ok(()) => Ok(()),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            },
        };

        Ok(BiffPreflight {
            format: fmt,
            digest,
            raw_bytes: None,
            wb_stream,
            is_biff8,
            is_password_encrypted,
            uses_default_password,
            has_vba,
            has_wps_ext,
            has_extra_streams,
            calc_manual,
            has_file_sharing,
            biff_cache_current: recalc_id_count == 1 && has_valid_recalc_id && !has_uncalced,
            has_uncalced,
            has_shared_formulas,
            needs_office: needs_office || has_names_or_drawings,
            has_saved_views,
            preserved_references_only,
            native_validation_properties,
            has_character_resources,
            has_unsafe_formula,
            formula_scan_incomplete,
            biff8_relocatable,
            inspect_raw,
            inspect_stream,
        })
    }

    let mut pf = match raw_bytes.as_deref() {
        Some(b) => match cfb::CompoundFile::open(std::io::Cursor::new(b)) {
            Ok(mut cf) => run_on_cf(&mut cf, fmt, digest)?,
            Err(_) => return Ok(None),
        },
        None => match cfb::CompoundFile::open(std::fs::File::open(path)?) {
            Ok(mut cf) => run_on_cf(&mut cf, fmt, digest)?,
            Err(_) => return Ok(None),
        },
    };
    pf.raw_bytes = raw_bytes;
    Ok(Some(pf))
}

#[cfg(windows)]
pub(crate) fn convert(
    source: &Path,
    target: &Path,
    echo: Option<&Path>,
    native: i32,
    output: i32,
    password: &str,
    manual: bool,
    project: bool,
    wps_origin: bool,
    control: Option<&LoadControl>,
) -> Result<()> {
    convert_with_report(
        source,
        target,
        echo,
        native,
        output,
        password,
        manual,
        project,
        wps_origin,
        control,
    )
    .map(|_| ())
}

#[cfg(windows)]
pub(crate) fn convert_with_report(
    source: &Path,
    target: &Path,
    echo: Option<&Path>,
    native: i32,
    output: i32,
    password: &str,
    manual: bool,
    project: bool,
    wps_origin: bool,
    control: Option<&LoadControl>,
) -> Result<ConvertReport> {
    let widths = if echo.is_some() {
        inherited_width_ranges(source)?
    } else {
        Vec::new()
    };
    let (provider, fallback_provider) = if native > 65000 {
        ("Ket.Application", None)
    } else if native == 56 && wps_origin {
        ("Ket.Application", Some("Excel.Application"))
    } else if native == 56 {
        ("Excel.Application", Some("Ket.Application"))
    } else {
        ("Excel.Application", None)
    };
    com_win::convert(
        com_win::ConvertRequest {
            source: source.to_path_buf(),
            target: target.to_path_buf(),
            echo: echo.map(Path::to_path_buf),
            inherited_widths: widths,
            output_format: output,
            password: password.to_owned(),
            manual,
            project,
            provider: provider.to_owned(),
            fallback_provider: fallback_provider.map(str::to_owned),
        },
        control,
    )
}
#[cfg(not(windows))]
pub(crate) struct ConvertReport;

#[cfg(not(windows))]
pub(crate) fn convert(
    _: &Path,
    _: &Path,
    _: Option<&Path>,
    _: i32,
    _: i32,
    _: &str,
    _: bool,
    _: bool,
    _: bool,
    _: Option<&LoadControl>,
) -> Result<()> {
    anyhow::bail!("此系统无本机 Office 转换器")
}

#[cfg(not(windows))]
pub(crate) fn convert_with_report(
    _: &Path,
    _: &Path,
    _: Option<&Path>,
    _: i32,
    _: i32,
    _: &str,
    _: bool,
    _: bool,
    _: bool,
    _: Option<&LoadControl>,
) -> Result<ConvertReport> {
    anyhow::bail!("此系统无本机 Office 转换器")
}

/// Protect the empty directory before writing any decrypted file or launching Office.
/// The owner and LocalSystem receive inheritable access; the parent TEMP ACL is discarded.
#[cfg(windows)]
pub(crate) fn restrict_scratch(path: &Path) -> Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            input: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(path: *const u16, information: u32, descriptor: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }
    let acl: Vec<u16> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)"
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = std::ptr::null_mut();
    let created = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if created == 0 {
        return Err(std::io::Error::last_os_error()).context("无法创建暂存目录权限");
    }
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let assigned = unsafe { SetFileSecurityW(path.as_ptr(), 0x8000_0004, descriptor) };
    let error = (assigned == 0).then(std::io::Error::last_os_error);
    unsafe { LocalFree(descriptor) };
    if let Some(error) = error {
        return Err(error).context("无法保护明文暂存目录");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn build_minimal_wps_cfb(path: &Path, wb_xfs: u16, ext_xfs: u16, wb_sheets: u16, ext_sheets: u16) {
        let mut cf = cfb::create(path).unwrap();
        let push = |out: &mut Vec<u8>, tag: u16, body: &[u8]| {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
        };
        let mut wb = Vec::new();
        push(&mut wb, 0x0809, &[0; 16]);
        for _ in 0..wb_xfs {
            push(&mut wb, 0x00e0, &[0; 20]);
        }
        for i in 0..wb_sheets {
            let mut bs = vec![0u8; 10];
            bs[5] = 0; // ordinary worksheet
            bs[6] = 2; // name len
            bs[7] = 0; // compressed ASCII
            bs[8] = b'S';
            bs[9] = b'1' + (i as u8);
            push(&mut wb, 0x0085, &bs);
        }
        push(&mut wb, 0x000a, &[]);
        cf.create_stream("/Workbook").unwrap().write_all(&wb).unwrap();

        let mut ext = Vec::new();
        push(&mut ext, 0x0809, &[0; 16]);
        let mut payload = vec![0u8; 6 + usize::from(ext_xfs) * 8];
        payload[4..6].copy_from_slice(&ext_xfs.to_le_bytes());
        for (idx, chunk) in payload.chunks(8224).enumerate() {
            push(&mut ext, if idx == 0 { 0x0ffb } else { 0x003c }, chunk);
        }
        for i in 0..ext_sheets {
            let mut body = [0u8; 12];
            body[..2].copy_from_slice(&i.to_le_bytes());
            push(&mut ext, 0x0ff7, &body);
        }
        push(&mut ext, 0x000a, &[]);
        cf.create_stream("/ETExtData").unwrap().write_all(&ext).unwrap();
    }

    #[test]
    fn inspect_accepts_matching_wps_597xf_and_continue_and_rejects_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let ok_597 = dir.path().join("ok_597.xls");
        build_minimal_wps_cfb(&ok_597, 597, 597, 1, 1);
        inspect(&ok_597).expect("597-XF (4782-byte 0x0FFB) matching Workbook must pass");

        let ok_cont = dir.path().join("ok_2564.et");
        build_minimal_wps_cfb(&ok_cont, 2564, 2564, 3, 3);
        inspect(&ok_cont).expect("2564-XF multi-CONTINUE 0x0FFB matching Workbook must pass");

        let bad_xf = dir.path().join("bad_xf.xls");
        build_minimal_wps_cfb(&bad_xf, 64, 65, 1, 1);
        assert!(inspect(&bad_xf).is_err(), "mismatched XF count must fail");

        let bad_sheet = dir.path().join("bad_sheet.et");
        build_minimal_wps_cfb(&bad_sheet, 64, 64, 1, 2);
        assert!(inspect(&bad_sheet).is_err(), "mismatched sheet count must fail");
    }

    #[test]
    fn inspect_accepts_ooxml_package_thumbnail_relationship() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thumb.xlsx");
        crate::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let rels = String::from_utf8(crate::xlsx::read_part(&path, "_rels/.rels").unwrap())
            .unwrap()
            .replace(
                "</Relationships>",
                r#"<Relationship Id="rIdThumb" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail" Target="docProps/thumbnail.jpeg"/></Relationships>"#,
            );
        crate::patch::append_entry(&path, "_rels/.rels", rels.as_bytes()).unwrap();
        crate::patch::append_entry(&path, "docProps/thumbnail.jpeg", &[0xFF, 0xD8, 0xFF, 0xD9])
            .unwrap();
        inspect(&path).expect("standard package thumbnail relationship must pass");
    }

    fn build_biff_with_name_record(path: &Path, name_body: &[u8]) {
        let mut cf = cfb::create(path).unwrap();
        let push = |out: &mut Vec<u8>, tag: u16, body: &[u8]| {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
        };
        let mut wb = Vec::new();
        push(&mut wb, 0x0809, &[0; 16]);
        let mut bs = vec![0u8; 10];
        bs[6] = 2;
        bs[8] = b'S';
        bs[9] = b'1';
        push(&mut wb, 0x0085, &bs);
        push(&mut wb, 0x0018, name_body);
        push(&mut wb, 0x000a, &[]);
        cf.create_stream("/Workbook").unwrap().write_all(&wb).unwrap();
    }

    fn name_record_body(flags: u16, itab: u16, name: &str, wide: bool, rgce: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; 14];
        body[0..2].copy_from_slice(&flags.to_le_bytes());
        body[3] = name.chars().count() as u8;
        body[4..6].copy_from_slice(&(rgce.len() as u16).to_le_bytes());
        body[8..10].copy_from_slice(&itab.to_le_bytes());
        body.push(u8::from(wide));
        if wide {
            for u in name.encode_utf16() {
                body.extend_from_slice(&u.to_le_bytes());
            }
        } else {
            body.extend_from_slice(name.as_bytes());
        }
        body.extend_from_slice(rgce);
        body
    }

    #[test]
    fn inspect_accepts_xlfn_future_function_names_and_rejects_xlm_macros() {
        let dir = tempfile::tempdir().unwrap();
        for (file, body) in [
            ("iferror.et", name_record_body(0x000B, 0, "_xlfn.IFERROR", false, &[0x1c, 0x1d])),
            ("xlookup.xls", name_record_body(0x000B, 0, "_xlfn.XLOOKUP", false, &[])),
            ("wide.et", name_record_body(0x000B, 0, "_xlfn.SUMIFS", true, &[0x1c, 0x1d])),
        ] {
            let p = dir.path().join(file);
            build_biff_with_name_record(&p, &body);
            inspect(&p).unwrap_or_else(|e| panic!("{file} must pass: {e:#}"));
        }

        for (file, body) in [
            // fProc bit set (command macro / XLM procedure)
            ("fproc.xls", name_record_body(0x000F, 0, "_xlfn.IFERROR", false, &[0x1c, 0x1d])),
            // Non-_xlfn macro name
            ("macro.xls", name_record_body(0x000B, 0, "Auto_Open", false, &[0x1c, 0x1d])),
            // Executable formula token instead of passive #NAME? stub
            ("exec_rgce.xls", name_record_body(0x000B, 0, "_xlfn.IFERROR", false, &[0x1e, 0x01, 0x00])),
            // Sheet-scoped itab != 0
            ("scoped.xls", name_record_body(0x000B, 1, "_xlfn.IFERROR", false, &[0x1c, 0x1d])),
            // External-call future function
            ("webservice.xls", name_record_body(0x000B, 0, "_xlfn.WEBSERVICE", false, &[0x1c, 0x1d])),
        ] {
            let p = dir.path().join(file);
            build_biff_with_name_record(&p, &body);
            assert!(inspect(&p).is_err(), "{file} must be rejected");
        }
    }

    #[test]
    fn rgce_is_passive_allows_tan_and_blocks_xlm_cetab_run_and_unsafe_names() {
        // Ftab[17] is TAN() — must pass both PtgFunc and PtgFuncVar!
        let tan_func = [0x1E, 0x01, 0x00, 0x21, 17, 0];
        assert_eq!(rgce_is_passive(&tan_func), Some(true));
        let tan_funcvar = [0x1E, 0x01, 0x00, 0x22, 1, 17, 0];
        assert_eq!(rgce_is_passive(&tan_funcvar), Some(true));

        // Cetab[17] (fCE bit 0x4000 | 17) is XLM RUN() — must be blocked!
        let run_cetab = [0x22, 1, 17, 0x40];
        assert_eq!(rgce_is_passive(&run_cetab), Some(false));
        // CALL(150) & RTD(379) — must be blocked!
        let call_ftab = [0x22, 1, 150, 0];
        assert_eq!(rgce_is_passive(&call_ftab), Some(false));
        let rtd_ftab = [0x22, 2, (379u16 & 0xFF) as u8, (379u16 >> 8) as u8];
        assert_eq!(rgce_is_passive(&rtd_ftab), Some(false));

        // Normal-flag NAME (0x0018) with unsafe name "_xlfn.WEBSERVICE" must set has_unsafe_formula.
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("normal_webservice.xls");
        build_biff_with_name_record(
            &ws_path,
            &name_record_body(0x0000, 0, "_xlfn.WEBSERVICE", false, &[0x1c, 0x1d]),
        );
        let pf = preflight_biff(&ws_path).unwrap().unwrap();
        assert!(pf.has_unsafe_formula && !pf.can_use_office_directly());

        // EXTERNNAME (0x0023) with "SQL.REQUEST" must set has_unsafe_formula and needs_office.
        let ext_path = dir.path().join("extern_sql_request.xls");
        let push = |out: &mut Vec<u8>, tag: u16, body: &[u8]| {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
        };
        let mut wb = Vec::new();
        push(&mut wb, 0x0809, &[0; 16]);
        let mut bs = vec![0u8; 10];
        bs[6] = 2;
        bs[8] = b'S';
        bs[9] = b'1';
        push(&mut wb, 0x0085, &bs);
        let mut ext_name = vec![0u8; 6];
        let sql = b"SQL.REQUEST";
        ext_name.push(sql.len() as u8);
        ext_name.push(0); // compressed 8-bit
        ext_name.extend_from_slice(sql);
        push(&mut wb, 0x0023, &ext_name);
        push(&mut wb, 0x000A, &[]);
        let mut cf = cfb::create(&ext_path).unwrap();
        cf.create_stream("/Workbook").unwrap().write_all(&wb).unwrap();
        drop(cf);
        let pf_ext = preflight_biff(&ext_path).unwrap().unwrap();
        assert!(pf_ext.needs_office && pf_ext.has_unsafe_formula && !pf_ext.can_use_office_directly());
    }

    #[test]
    fn inspect_accepts_empty_wps_allow_edit_user_custom_xml_and_rejects_others() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, item_xml: &str| {
            let path = dir.path().join(name);
            crate::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
            let wb_rels = String::from_utf8(
                crate::xlsx::read_part(&path, "xl/_rels/workbook.xml.rels").unwrap(),
            )
            .unwrap()
            .replace(
                "</Relationships>",
                r#"<Relationship Id="rIdCxml" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml" Target="../customXml/item1.xml"/></Relationships>"#,
            );
            crate::patch::append_entry(&path, "xl/_rels/workbook.xml.rels", wb_rels.as_bytes()).unwrap();
            crate::patch::append_entry(&path, "customXml/item1.xml", item_xml.as_bytes()).unwrap();
            crate::patch::append_entry(
                &path,
                "customXml/itemProps1.xml",
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><ds:datastoreItem ds:itemID="{11111111-1111-1111-1111-111111111111}" xmlns:ds="http://schemas.openxmlformats.org/officeDocument/2006/customXml"><ds:schemaRefs><ds:schemaRef ds:uri="https://web.wps.cn/et/2018/main"/></ds:schemaRefs></ds:datastoreItem>"#,
            )
            .unwrap();
            crate::patch::append_entry(
                &path,
                "customXml/_rels/item1.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXmlProps" Target="itemProps1.xml"/></Relationships>"#,
            )
            .unwrap();
            path
        };

        let ok = make(
            "wps_empty_allow_edit.xlsx",
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><allowEditUser xmlns="https://web.wps.cn/et/2018/main" hasInvisiblePropRange="0"><rangeList master="" otherUserPermission="visible"/></allowEditUser>"#,
        );
        inspect(&ok).expect("empty WPS allowEditUser customXml must pass");

        let bad_invis = make(
            "wps_invisible_range.xlsx",
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><allowEditUser xmlns="https://web.wps.cn/et/2018/main" hasInvisiblePropRange="1"><rangeList master="" otherUserPermission="visible"/></allowEditUser>"#,
        );
        assert!(inspect(&bad_invis).is_err(), "non-zero hasInvisiblePropRange must fail");

        let bad_child = make(
            "wps_nonempty_range.xlsx",
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><allowEditUser xmlns="https://web.wps.cn/et/2018/main" hasInvisiblePropRange="0"><rangeList master="" otherUserPermission="visible"><range ref="A1:B2"/></rangeList></allowEditUser>"#,
        );
        assert!(inspect(&bad_child).is_err(), "non-empty rangeList must fail");

        let bad_custom = make(
            "arbitrary_custom_xml.xlsx",
            r#"<?xml version="1.0" encoding="UTF-8"?><meta><owner>finance</owner></meta>"#,
        );
        assert!(inspect(&bad_custom).is_err(), "arbitrary customXml must fail");
    }

    #[test]
    fn preflight_biff_header_footer_089c_gates_only_diff_first_or_odd_even() {
        fn rec(typ: u16, body: &[u8]) -> Vec<u8> {
            let mut v = Vec::with_capacity(4 + body.len());
            v.extend_from_slice(&typ.to_le_bytes());
            v.extend_from_slice(&(body.len() as u16).to_le_bytes());
            v.extend_from_slice(body);
            v
        }
        fn build_stream(extra: &[u8]) -> Vec<u8> {
            let mut g = Vec::new();
            let mut bof_wb = [0u8; 16];
            bof_wb[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
            bof_wb[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
            g.extend_from_slice(&rec(0x0809, &bof_wb));
            let mut bs = Vec::new();
            bs.extend_from_slice(&0u32.to_le_bytes());
            bs.extend_from_slice(&0u16.to_le_bytes());
            bs.push(6);
            bs.push(0);
            bs.extend_from_slice(b"Sheet1");
            let patch = g.len() + 4;
            g.extend_from_slice(&rec(0x0085, &bs));
            g.extend_from_slice(&rec(0x000A, &[]));
            let off = g.len() as u32;
            g[patch..patch + 4].copy_from_slice(&off.to_le_bytes());
            let mut s = Vec::new();
            let mut bof_ws = [0u8; 16];
            bof_ws[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
            bof_ws[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
            s.extend_from_slice(&rec(0x0809, &bof_ws));
            s.extend_from_slice(extra);
            s.extend_from_slice(&rec(0x000A, &[]));
            g.extend_from_slice(&s);
            if g.len() < 4096 {
                g.resize(4096, 0);
            }
            g
        }

        let dir = tempfile::tempdir().unwrap();
        let mut default_hf = [0u8; 38];
        default_hf[0..2].copy_from_slice(&0x089Cu16.to_le_bytes());
        default_hf[28..30].copy_from_slice(&0x333Cu16.to_le_bytes());
        let clean = dir.path().join("clean_hf.xls");
        crate::ole_write::write(&clean, &build_stream(&rec(0x089C, &default_hf))).unwrap();
        let pf_clean = preflight_biff(&clean).unwrap().unwrap();
        assert!(!pf_clean.needs_office, "default 0x089C must stay native");

        let mut diff_hf = default_hf;
        diff_hf[28..30].copy_from_slice(&0x000Eu16.to_le_bytes());
        let diff = dir.path().join("diff_hf.xls");
        crate::ole_write::write(&diff, &build_stream(&rec(0x089C, &diff_hf))).unwrap();
        let pf_diff = preflight_biff(&diff).unwrap().unwrap();
        assert!(pf_diff.needs_office, "diff-first 0x089C must trigger Office conversion");
    }

    fn build_biff_with_supbook(path: &Path, supbook_body: &[u8]) {
        let mut cf = cfb::create(path).unwrap();
        let push = |out: &mut Vec<u8>, tag: u16, body: &[u8]| {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
        };
        let mut wb = Vec::new();
        let mut bof_wb = [0u8; 16];
        bof_wb[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_wb[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        push(&mut wb, 0x0809, &bof_wb);
        let mut bs = vec![0u8; 10];
        bs[6] = 2;
        bs[8] = b'S';
        bs[9] = b'1';
        push(&mut wb, 0x0085, &bs);
        push(&mut wb, 0x01ae, &[1, 0, 1, 4]); // self-book SUPBOOK
        push(&mut wb, 0x01ae, supbook_body);
        push(&mut wb, 0x000a, &[]);
        cf.create_stream("/Workbook").unwrap().write_all(&wb).unwrap();
    }

    #[test]
    fn inspect_and_preflight_accept_same_sheet_supbook_and_reject_external_or_addin() {
        let dir = tempfile::tempdir().unwrap();

        // 1. CELLAN-written .xls with a workbook-scoped sheetless NAME emits a
        //    compressed same-sheet SUPBOOK ([0, 0, 1, 0, 0, 0]) and must pass
        //    preflight_biff, inspect, and inspect_project.
        let path = dir.path().join("workbook_scoped_name.xls");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "First".into();
        wb.sheets[0].set(0, 0, crate::Cell { value: crate::Value::Number(10.0), formula: None });
        wb.sheets[0].set(0, 1, crate::Cell { value: crate::Value::Empty, formula: Some("=TotalBase*2".into()) });
        let mut second = crate::Sheet::new("Second");
        second.set(0, 0, crate::Cell { value: crate::Value::Number(25.0), formula: None });
        second.set(0, 1, crate::Cell { value: crate::Value::Empty, formula: Some("=TotalBase*2".into()) });
        wb.sheets.push(second);
        wb.names.push(("TotalBase".into(), None, "$A$1".into()));
        crate::formula::recalc_all(&mut wb);
        crate::xls_write::write(&path, &wb).expect("write workbook-scoped name .xls");

        let stream = crate::cfb::read_workbook_stream_file(&path).expect("read /Workbook stream");
        let mut saw_same_sheet_supbook = false;
        let mut off = 0usize;
        while let Some(head) = stream.get(off..off + 4) {
            let tag = u16::from_le_bytes([head[0], head[1]]);
            let size = usize::from(u16::from_le_bytes([head[2], head[3]]));
            let body = &stream[off + 4..off + 4 + size];
            if tag == 0x000A {
                break;
            }
            if tag == 0x01AE && body == [0, 0, 1, 0, 0, 0] {
                saw_same_sheet_supbook = true;
            }
            off += 4 + size;
        }
        assert!(
            saw_same_sheet_supbook,
            "CELLAN-written .xls with workbook-scoped sheetless NAME must contain same-sheet SUPBOOK [0, 0, 1, 0, 0, 0]"
        );

        let pf = preflight_biff(&path).unwrap().unwrap();
        assert!(pf.inspect_raw.is_ok(), "preflight inspect_raw must accept same-sheet SUPBOOK: {:?}", pf.inspect_raw);
        assert!(pf.inspect_stream.is_ok(), "preflight inspect_stream must accept same-sheet SUPBOOK: {:?}", pf.inspect_stream);
        assert!(!pf.preserved_references_only, "same-sheet SUPBOOK must not trigger preserved_references_only");
        assert!(!pf.has_unsafe_formula);
        inspect(&path).expect("inspect must accept CELLAN-written same-sheet SUPBOOK");
        inspect_project(&path, false).expect("inspect_project(false) must accept same-sheet SUPBOOK");
        inspect_project(&path, true).expect("inspect_project(true) must accept same-sheet SUPBOOK");

        // 2. Wide-encoded same-sheet SUPBOOK ([0, 0, 1, 0, 1, 0, 0]) must also pass.
        let wide_path = dir.path().join("wide_same_sheet_supbook.xls");
        build_biff_with_supbook(&wide_path, &[0, 0, 1, 0, 1, 0, 0]);
        let pf_wide = preflight_biff(&wide_path).unwrap().unwrap();
        assert!(pf_wide.inspect_raw.is_ok(), "preflight inspect_raw must accept wide same-sheet SUPBOOK");
        assert!(pf_wide.inspect_stream.is_ok(), "preflight inspect_stream must accept wide same-sheet SUPBOOK");
        inspect(&wide_path).expect("inspect must accept wide same-sheet SUPBOOK");
        inspect_project(&wide_path, false).expect("inspect_project(false) must accept wide same-sheet SUPBOOK");
        inspect_project(&wide_path, true).expect("inspect_project(true) must accept wide same-sheet SUPBOOK");

        // 3. Genuine external, add-in, DDE/OLE, unused-link, and malformed SUPBOOKs must still be rejected.
        for (file, body) in [
            ("external.xls", b"\x01\x00\x09\x00\x00Other.xls\x04\x00\x00Data".as_slice()),
            ("addin.xls", &[1, 0, 1, 0x3a]),
            ("dde.xls", b"\x00\x00\x03\x00\x00a\x03b".as_slice()),
            ("unused.xls", &[0, 0, 1, 0, 0, b' ']),
            ("malformed_same_sheet.xls", &[0, 0, 1, 0, 0, 0, 0]),
        ] {
            let p = dir.path().join(file);
            build_biff_with_supbook(&p, body);
            let err = inspect(&p).expect_err(&format!("{file} must be rejected by inspect"));
            assert!(
                format!("{err:#}").contains("文件含外部或加载项引用"),
                "{file}: unexpected inspect error: {err:#}"
            );
            assert!(
                inspect_project(&p, true).is_err(),
                "{file} must be rejected by inspect_project(true)"
            );
            let pf_bad = preflight_biff(&p).unwrap().unwrap();
            assert!(
                pf_bad.inspect_raw.is_err() && pf_bad.inspect_stream.is_err(),
                "{file} must be rejected by preflight_biff"
            );
        }
    }
}
