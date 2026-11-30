//! Optional desktop conversion of passive workbooks with an isolated Office instance.
use crate::{Workbook, xlsx::LoadControl};
use anyhow::{Context, Result, ensure};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[path = "office_records.rs"]
mod records;
#[path = "office_attachments.rs"]
pub(crate) mod attachments;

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
    pub(crate) attachments: Option<Arc<attachments::Original>>,
    pub(crate) simple_biff_source: bool,
    pub(crate) wps_origin: bool,
    pub(crate) password_mode: Option<crate::crypto::biff::PasswordMode>,
    pub(crate) _directory: Arc<tempfile::TempDir>,
}

pub(crate) fn has_wps_extension(path: &Path) -> bool {
    format(path) == Some(56) && cfb::open(path).is_ok_and(|cf| cf.is_stream("ETExtData"))
}

impl Source {
    /// The original container carries private attachments or an unchanged VBA project.
    pub fn has_private_parts(&self) -> bool { self.attachments.is_some() }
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
            && wb.sheets.iter().all(|s| s
                .formula_cells()
                .all(|(_, c)| c.formula.as_deref().is_none_or(passive_formula))),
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
        let name = member.name().to_ascii_lowercase();
        if !name.starts_with("customxml/") || member.size() > 256 * 1024 {
            continue;
        }
        let mut data = String::new();
        if member.read_to_string(&mut data).is_err() {
            continue;
        }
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
            let original = member.name().to_owned();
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
                let mut data = String::new();
                member.read_to_string(&mut data)?;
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
        for e in cf.walk().filter(|e| e.is_stream()) {
            let name = e.name().to_ascii_lowercase();
            ensure!(
                matches!(
                    name.as_str(),
                    "workbook"
                        | "book"
                        | "\u{1}compobj"
                        | "etextdata"
                        | "\u{5}summaryinformation"
                        | "\u{5}documentsummaryinformation"
                ) && e.path().parent() == Some(Path::new("/")) || (project && attachments::project_path(e.path())),
                "文件含额外嵌入流，无法核验转换"
            );
        }
        let wps_ext = if cf.is_stream("ETExtData") {
            Some(records::inspect_wps_extension(&mut cf.open_stream("ETExtData")?)?)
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
                    body.len() == 4 && body[2..] == [1, 4],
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
        if let Some(ext) = wps_ext {
            ensure!(
                ext.xf_count == xf_count
                    && (ext.sheet_count == 0 || ext.sheet_count == sheet_count),
                "WPS 扩展流与工作簿样式或工作表数量不匹配，无法验证其中的位置引用"
            );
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
    use base64::Engine;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let script = concat!(
        include_str!("office_instance.ps1"),
        "\n",
        include_str!("office_convert.ps1")
    );
    let script = base64::engine::general_purpose::STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let shell =
        PathBuf::from(std::env::var_os("SystemRoot").context("无法定位 Windows PowerShell")?)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let widths = if echo.is_some() { inherited_width_ranges(source)? } else { Vec::new() };
    let mut child = Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &script,
        ])
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("无法启动本机 Office 转换器")?;
    let (provider, fallback_provider) = if native > 65000 {
        ("Ket.Application", None)
    } else if native == 56 && wps_origin {
        ("Ket.Application", Some("Excel.Application"))
    } else if native == 56 {
        ("Excel.Application", Some("Ket.Application"))
    } else {
        ("Excel.Application", None)
    };
    let req = serde_json::json!({"source":source,"target":target,"echo":echo,"inheritedWidths":widths,"format":output,"password":password,"manual":manual,"project":project,"provider":provider,"fallbackProvider":fallback_provider});
    let write = (|| -> Result<()> {
        let mut pipe = child.stdin.take().context("转换通道不可用")?;
        serde_json::to_writer(&mut pipe, &req)?;
        pipe.flush()?;
        Ok(())
    })();
    if let Err(e) = write {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if control.is_some_and(LoadControl::is_cancelled)
            || start.elapsed() > Duration::from_secs(90)
        {
            let _ = child.kill();
            let _ = child.wait();
            if control.is_some_and(LoadControl::is_cancelled) {
                anyhow::bail!(crate::xlsx::LOAD_CANCELLED_ERR)
            }
            anyhow::bail!("本机 Office 转换超时");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success() && String::from_utf8_lossy(&result.stdout).trim() == "OK",
        "本机 Office 转换失败，原件保留。{}",
        String::from_utf8_lossy(&result.stderr)
            .trim()
            .chars()
            .take(450)
            .collect::<String>()
    );
    Ok(())
}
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
}
