//! Preserve the original binary container around the corpus handled by Excel or WPS.
//! Opaque workbook-level attachments are never passed into the automation instance.
use super::{ensure_unsigned_package, known_package_member};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug)]
pub(crate) struct Original {
    file: PathBuf,
    format: i32,
    pub(crate) project: bool,
    package: Option<Package>,
    _directory: Arc<tempfile::TempDir>,
}

#[derive(Default, Debug)]
struct Package {
    attachments: BTreeSet<String>,
    project_parts: BTreeSet<String>,
    edges: BTreeMap<String, Vec<Edge>>,
    types: BTreeMap<String, String>,
    uids: BTreeMap<String, Vec<[u8; 16]>>,
}

#[derive(Debug)]
struct Edge {
    id: String,
    kind: String,
    target: String,
}

pub(super) fn project_path(path: &Path) -> bool {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(v) => v.to_str(),
            _ => None,
        })
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("_VBA_PROJECT_CUR"))
}
pub(super) fn vba_member(name: &str) -> bool {
    name == "xl/vbaproject.bin"
        || name == "xl/_rels/vbaproject.bin.rels"
        || (name.starts_with("xl/vbaprojectsignature")
            && name.ends_with(".bin")
            && !name[3..].contains('/'))
}

pub(super) fn core_stream(p: &Path) -> bool {
    p.parent() == Some(Path::new("/"))
        && p.file_name().and_then(|s| s.to_str()).is_some_and(|s| {
            [
                "Workbook",
                "Book",
                "ETExtData",
                "\u{1}CompObj",
                "\u{5}SummaryInformation",
                "\u{5}DocumentSummaryInformation",
            ]
            .iter()
            .any(|v| s.eq_ignore_ascii_case(v))
        })
}

pub(super) fn document_property_stream(path: &Path) -> bool {
    core_stream(path) && path.file_name().and_then(|s| s.to_str()).is_some_and(|name| {
        name.starts_with(|c: char| c.is_control())
    })
}

pub(crate) fn has_document_property_streams(path: &Path) -> Result<bool> {
    Ok(cfb::open(path)?.read_root_storage().any(|e|
        e.is_stream() && e.len() > 0 && document_property_stream(e.path())))
}

fn cfb_projection(input: &Path) -> Result<bool> {
    let mut cf = cfb::open_rw(input)?;
    crate::xlsx::ensure_unsigned_biff(&cf)?;
    let roots: Vec<_> = cf
        .read_root_storage()
        .filter(|e| !core_stream(e.path()) && !project_path(e.path()))
        .collect();
    let stream = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut bytes = Vec::new();
    cf.open_stream(stream)?.read_to_end(&mut bytes)?;
    crate::crypto::biff::decrypt_workbook_stream_if_default(&mut bytes)?;
    for entry in &roots {
        let name = entry.name().to_ascii_lowercase();
        // Compound-document subobjects, rights/encryption streams and OLE controls have
        // live bindings. An application-private attachment can be retained only at
        // workbook scope, outside the recorded object/storage bindings.
        ensure!(
            !name.starts_with(|c: char| c.is_control())
                && !name.starts_with("mbd")
                && ![
                    "objectpool",
                    "ctls",
                    "encryptedpackage",
                    "encryptioninfo",
                    "drmcontent",
                    "_signatures",
                    "_xmlsignatures"
                ]
                .contains(&name.as_str()),
            "无法独立迁移含保护、对象或控件的存储 {}",
            entry.name()
        );
        let wide: Vec<_> = entry
            .name()
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let narrow = entry.name().as_bytes();
        ensure!(
            !bytes.windows(wide.len()).any(|v| v == wide)
                && !bytes.windows(narrow.len()).any(|v| v == narrow),
            "工作簿内记录引用了私有存储 {}",
            entry.name()
        );
    }
    for entry in &roots {
        if entry.is_storage() {
            cf.remove_storage_all(entry.path())?;
        } else {
            cf.remove_stream(entry.path())?;
        }
    }
    cf.flush()?;
    Ok(!roots.is_empty())
}

fn metadata(zip: &mut zip::ZipArchive<File>, part: &str) -> Result<String> {
    let mut f = zip.by_name(part)?;
    Ok(crate::fixups::read_zip_entry_string_limited(
        &mut f,
        crate::fixups::MAX_META_PART_BYTES,
    )?)
}

const REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CT_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
fn office_type(kind: &str) -> bool {
    kind.starts_with("http://schemas.openxmlformats.org/")
        || kind.starts_with("http://schemas.microsoft.com/")
        || kind.starts_with("http://purl.oclc.org/ooxml/")
}
fn passive_relation(kind: &str) -> bool {
    office_type(kind)
        && matches!(
            kind.rsplit('/').next().unwrap_or_default(),
            "officeDocument"
                | "core-properties"
                | "extended-properties"
                | "custom-properties"
                | "thumbnail"
                | "worksheet"
                | "styles"
                | "theme"
                | "sharedStrings"
                | "calcChain"
                | "drawing"
                | "vmlDrawing"
                | "chart"
                | "image"
                | "comments"
                | "table"
                | "hyperlink"
                | "printerSettings"
                | "sheetMetadata"
                | "chartStyle"
                | "chartColorStyle"
                | "xlBinaryIndex"
        )
}

fn read_package(input: &Path, project: bool) -> Result<Package> {
    ensure_unsigned_package(input)?;
    let mut zip = zip::ZipArchive::new(File::open(input)?)?;
    let mut all = BTreeSet::new();
    for name in zip.file_names() {
        let name = name?;
        if name.ends_with('/') {
            continue;
        }
        ensure!(
            !name.starts_with('/')
                && !name.contains('\\')
                && name
                    .split('/')
                    .all(|s| !s.is_empty() && s != "." && s != "..")
                && all.insert(name.as_ref().to_owned()),
            "不规范或重复的包部件 {name}"
        );
    }
    let mut keep = BTreeSet::from(["[Content_Types].xml".to_owned()]);
    let mut data = Package::default();
    let mut remaining = vec![("_rels/.rels".to_string(), false)];
    while let Some((rels, in_project)) = remaining.pop() {
        if !keep.insert(rels.clone()) {
            continue;
        }
        if in_project {
            data.project_parts.insert(rels.clone());
        }
        let xml = metadata(&mut zip, &rels)?;
        let doc = roxmltree::Document::parse(&xml)?;
        ensure!(
            doc.root_element().has_tag_name((REL_NS, "Relationships")),
            "无效关系根"
        );
        let mut ids = BTreeSet::new();
        for n in doc.root_element().children().filter(|n| n.is_element()) {
            ensure!(
                n.has_tag_name((REL_NS, "Relationship")),
                "关系文件含未识别元素"
            );
            let kind = n.attribute("Type").context("缺少关系类型")?;
            let id = n.attribute("Id").context("缺少关系标识")?;
            ensure!(!id.is_empty() && ids.insert(id), "缺失或重复的关系标识");
            let target = n.attribute("Target").context("缺少关系目标")?;
            if n.attribute("TargetMode") == Some("External") {
                ensure!(
                    passive_relation(kind) && kind.ends_with("/hyperlink"),
                    "含外部关联"
                );
                continue;
            }
            let abs = crate::fixups::resolve_target(&rels, target);
            ensure!(all.contains(&abs), "找不到关系部件 {abs}");
            let vba = project
                && office_type(kind)
                && vba_member(&abs.to_ascii_lowercase())
                && (kind.ends_with("/vbaProject")
                    || (in_project
                        && kind
                            .rsplit('/')
                            .next()
                            .unwrap_or_default()
                            .starts_with("vbaProjectSignature")));
            if passive_relation(kind) || vba {
                ensure!(
                    known_package_member(&abs.to_ascii_lowercase()) || vba,
                    "无法核验标准部件 {abs}"
                );
                keep.insert(abs.clone());
                if vba {
                    data.project_parts.insert(abs.clone());
                }
                let children = crate::hyperlinks::rels_part(&abs);
                if all.contains(&children) {
                    remaining.push((children, vba));
                }
            } else {
                ensure!(
                    !office_type(kind)
                        && (rels == "_rels/.rels" || rels == "xl/_rels/workbook.bin.rels")
                        && !in_project,
                    "无法迁移工作表、对象或外部数据关系 {kind}"
                );
                ensure!(
                    n.attributes().all(|a| a.namespace().is_none()
                        && matches!(a.name(), "Type" | "Target" | "TargetMode" | "Id")),
                    "私有关联包含附加属性"
                );
                if rels != "_rels/.rels" {
                    let mut source = zip.by_name("xl/workbook.bin")?;
                    let mut bytes = Vec::new();
                    source.read_to_end(&mut bytes)?;
                    let wide: Vec<_> = id.encode_utf16().flat_map(u16::to_le_bytes).collect();
                    ensure!(
                        !id.is_empty()
                            && !bytes.windows(wide.len()).any(|v| v == wide)
                            && !bytes.windows(id.len()).any(|v| v == id.as_bytes()),
                        "工作簿记录中含位置相关的私有关系 {id}"
                    );
                }
                data.edges.entry(rels.clone()).or_default().push(Edge {
                    id: id.into(),
                    kind: kind.into(),
                    target: target.into(),
                });
            }
        }
    }
    for name in keep.iter().filter(|name| {
        name.as_str() == "xl/workbook.bin"
            || name.as_str() == "xl/styles.bin"
            || (name.starts_with("xl/worksheets/") && name.ends_with(".bin"))
    }) {
        let ids =
            super::records::inspect_biff12(&mut zip.by_name(name)?, &name.to_ascii_lowercase())?;
        if !ids.is_empty() {
            data.uids.insert(name.clone(), ids);
        }
    }
    data.attachments = all.difference(&keep).cloned().collect();
    for (owner, edges) in &data.edges {
        for edge in edges {
            let target = crate::fixups::resolve_target(owner, &edge.target);
            ensure!(
                data.attachments.contains(&target),
                "私有关系 {} 直接引用需重建的部件 {target}",
                edge.id
            );
        }
    }
    for name in data.attachments.iter().filter(|p| p.ends_with(".rels")) {
        let xml = metadata(&mut zip, name)?;
        let doc = roxmltree::Document::parse(&xml)?;
        for node in doc.root_element().children().filter(|n| n.is_element()) {
            let target = node.attribute("Target").context("私有部件关系缺少目标")?;
            ensure!(
                node.has_tag_name((REL_NS, "Relationship"))
                    && node.attribute("TargetMode") != Some("External")
                    && data
                        .attachments
                        .contains(&crate::fixups::resolve_target(name, target)),
                "私有部件引用外部对象或随行列移动的部件 {name}"
            );
        }
    }
    ensure!(
        !project
            || data
                .project_parts
                .iter()
                .any(|n| n.eq_ignore_ascii_case("xl/vbaProject.bin")),
        "VBA 工程关系与原件不符"
    );
    let types = metadata(&mut zip, "[Content_Types].xml")?;
    let doc = roxmltree::Document::parse(&types)?;
    for part in data.attachments.iter().chain(&data.project_parts) {
        if let Some(ct) = part_type(&doc, part) {
            data.types.insert(part.clone(), ct.to_owned());
        }
    }
    Ok(data)
}

fn part_type<'a>(doc: &'a roxmltree::Document, part: &str) -> Option<&'a str> {
    let root = doc.root_element();
    root.children()
        .find(|n| {
            n.has_tag_name((CT_NS, "Override"))
                && n.attribute("PartName").and_then(|s| s.strip_prefix('/')) == Some(part)
        })
        .or_else(|| {
            root.children().find(|n| {
                n.has_tag_name((CT_NS, "Default"))
                    && part.rsplit_once('.').is_some_and(|(_, ext)| {
                        n.attribute("Extension")
                            .is_some_and(|s| s.eq_ignore_ascii_case(ext))
                    })
            })
        })
        .and_then(|n| n.attribute("ContentType"))
}

fn project_zip(input: &Path, data: &Package) -> Result<()> {
    let mut zip = zip::ZipArchive::new(File::open(input)?)?;
    let mut edits = Vec::new();
    for (name, attrs) in &data.edges {
        let mut xml = metadata(&mut zip, name)?;
        let doc = roxmltree::Document::parse(&xml)?;
        let spans: Vec<_> = doc
            .root_element()
            .children()
            .filter(|n| attrs.iter().any(|e| n.attribute("Id") == Some(&e.id)))
            .map(|n| n.range())
            .collect();
        for s in spans.into_iter().rev() {
            xml.replace_range(s, "");
        }
        edits.push((name.clone(), xml.into_bytes()));
    }
    let mut xml = metadata(&mut zip, "[Content_Types].xml")?;
    let doc = roxmltree::Document::parse(&xml)?;
    let spans: Vec<_> = doc
        .root_element()
        .children()
        .filter(|n| {
            n.attribute("PartName")
                .and_then(|s| s.strip_prefix('/'))
                .is_some_and(|p| data.attachments.contains(p))
        })
        .map(|n| n.range())
        .collect();
    for s in spans.into_iter().rev() {
        xml.replace_range(s, "");
    }
    drop(zip);
    edits.push(("[Content_Types].xml".into(), xml.into_bytes()));
    crate::patch::remove_entries(input, &data.attachments.iter().cloned().collect::<Vec<_>>())?;
    crate::patch::append_entries(input, &edits)?;
    Ok(())
}

pub(crate) fn prepare(
    input: &Path,
    dir: &Arc<tempfile::TempDir>,
    format: i32,
    project: bool,
) -> Result<Option<Arc<Original>>> {
    prepare_inner(input, dir, format, project, None)
}

/// Fast path for BIFF8 files that already passed `office_compat::preflight_biff`:
/// avoids redundant CFB opens and redundant full-stream `inspect` scans.
pub(crate) fn prepare_preflighted(
    input: &Path,
    dir: &Arc<tempfile::TempDir>,
    format: i32,
    project: bool,
    has_extra_streams: bool,
) -> Result<Option<Arc<Original>>> {
    prepare_inner(input, dir, format, project, Some(has_extra_streams))
}

fn prepare_inner(
    input: &Path,
    dir: &Arc<tempfile::TempDir>,
    format: i32,
    project: bool,
    preflight_extra: Option<bool>,
) -> Result<Option<Arc<Original>>> {
    let zip = preflight_extra.is_none() && crate::crypto::has_magic(input, b"PK");
    let inventory = if zip {
        Some(read_package(input, project)?)
    } else {
        None
    };
    let extra = if let Some(extra) = preflight_extra {
        extra
    } else if let Some(p) = &inventory {
        !p.attachments.is_empty() || !p.edges.is_empty()
    } else {
        cfb::open(input)?
            .read_root_storage()
            .any(|entry| !core_stream(entry.path()) && !project_path(entry.path()))
    };
    if !project && !extra {
        if preflight_extra.is_none() {
            super::inspect(input)?;
        }
        return Ok(None);
    }
    let file = dir
        .path()
        .join("native-original")
        .with_extension(input.extension().context("缺少原格式")?);
    fs::copy(input, &file)?;
    let package = if let Some(data) = inventory {
        project_zip(input, &data)?;
        Some(data)
    } else {
        crate::xlsx::check_detached_biff_source(input)?;
        if extra {
            cfb_projection(input)?;
        }
        None
    };
    if preflight_extra.is_none() || extra {
        super::inspect_project(input, project)?;
    }
    Ok(Some(Arc::new(Original {
        file,
        format,
        project,
        package,
        _directory: dir.clone(),
    })))
}

fn insert_xml(xml: &mut String, inner: &str) -> Result<()> {
    if inner.is_empty() {
        return Ok(());
    }
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let range = root.range();
    let end = xml[range.clone()]
        .rfind("</")
        .map(|n| range.start + n)
        .context("无效的 XML 根元素")?;
    xml.insert_str(end, inner);
    Ok(())
}

impl Original {
    pub(crate) fn capture_native_properties(path: &Path, cached: Option<&[u8]>, expected: [u8;32]) -> Result<Arc<Self>> {
        let directory = Arc::new(crate::xlsx::private_workbook_dir()?);
        let file = directory.path().join("native-properties.xls");
        if let Some(bytes) = cached {
            fs::write(&file, bytes)?;
        } else {
            fs::copy(path, &file)?;
        }
        ensure!(digest(&mut File::open(&file)?)? == expected, "复制 OLE 文档属性期间原件已变化");
        Ok(Arc::new(Self { file, format: 56, project: false, package: None, _directory: directory }))
    }

    /// A provider can add streams when an originally simple workbook gains a
    /// drawing or a project. Keep its entire output and overlay only the passive
    /// property streams from the captured, digest-verified native input.
    pub(crate) fn restore_properties_to_provider(&self, output: &Path) -> Result<()> {
        let mut source = cfb::open(&self.file)?;
        let mut saved = cfb::open_rw(output)?;
        let parts: Vec<_> = source.read_root_storage()
            .filter(|e| e.is_stream() && document_property_stream(e.path())).collect();
        for part in &parts {
            let copied = io::copy(&mut source.open_stream(part.path())?, &mut saved.create_stream(part.path())?)?;
            ensure!(copied == part.len(), "OLE 文档属性流未完整写入");
        }
        saved.flush()?;
        for part in parts {
            ensure!(digest(&mut source.open_stream(part.path())?)? == digest(&mut saved.open_stream(part.path())?)?,
                "OLE 文档属性流核验不一致");
        }
        Ok(())
    }

    pub(crate) fn description(&self) -> Result<String> {
        let mut names: Vec<String> = if let Some(data) = &self.package {
            data.attachments.iter().cloned().collect()
        } else {
            cfb::open(&self.file)?
                .read_root_storage()
                .filter(|e| (!core_stream(e.path()) || document_property_stream(e.path())) && !project_path(e.path()))
                .map(|e| e.name().trim_start_matches(|c: char| c.is_control()).to_owned())
                .collect()
        };
        if self.project {
            names.push("VBA 工程".into());
        }
        let count = names.len();
        names.truncate(12);
        let mut message = names.join("、");
        if count > 12 {
            message.push_str(&format!("等 {count} 项"));
        }
        Ok(message)
    }
    pub(crate) fn same_format(&self, fmt: i32) -> bool {
        self.format == fmt
    }
    pub(crate) fn restore(&self, output: &Path) -> Result<()> {
        if let Some(data) = &self.package {
            self.restore_package(output, data)
        } else {
            let mut donor = cfb::open(output)?;
            let entries: Vec<_> = donor
                .read_root_storage()
                .filter(|e| e.is_stream() && core_stream(e.path()))
                .collect();
            ensure!(
                entries
                    .iter()
                    .any(|e| e.name().eq_ignore_ascii_case("Workbook")
                        || e.name().eq_ignore_ascii_case("Book")),
                "保存件缺少工作簿流"
            );
            let temp = tempfile::NamedTempFile::new_in(output.parent().context("缺少输出目录")?)?
                .into_temp_path();
            fs::copy(&self.file, &temp)?;
            let mut dest = cfb::open_rw(&temp)?;
            if dest.is_stream("ETExtData") && !donor.is_stream("ETExtData") {
                ensure!(self.format == 56, "原生保存件缺少 WPS 扩展流");
                dest.remove_stream("/ETExtData")?;
            }
            if donor.is_stream("ETExtData") {
                super::records::inspect_wps_extension(&mut donor.open_stream("ETExtData")?)?;
            }
            for e in entries {
                // Preserve original document properties/author data. Only the worksheet
                // stream and the WPS native extension stream belong to this conversion.
                if e.name().starts_with(|c: char| c.is_control()) {
                    continue;
                }
                let path = if e.name().eq_ignore_ascii_case("Workbook") && dest.is_stream("/Book") {
                    Path::new("/Book")
                } else if e.name().eq_ignore_ascii_case("Book") && dest.is_stream("/Workbook") {
                    Path::new("/Workbook")
                } else {
                    e.path()
                };
                let mut input = donor.open_stream(e.path())?;
                let mut out = dest.create_stream(path)?;
                ensure!(
                    io::copy(&mut input, &mut out)? == e.len(),
                    "工作簿流未完整写入"
                );
            }
            dest.into_inner().sync_all()?;
            drop(donor);
            let mut verified = cfb::open(&temp)?;
            let mut original = cfb::open(&self.file)?;
            let entries: Vec<_> = original
                .walk()
                .filter(|e| e.is_stream() && (!core_stream(e.path()) || document_property_stream(e.path())))
                .collect();
            for e in entries {
                let mut a = verified.open_stream(e.path())?;
                let mut b = original.open_stream(e.path())?;
                ensure!(
                    digest(&mut a)? == digest(&mut b)?,
                    "私有流发生变化：{}",
                    e.path().display()
                );
            }
            drop(verified);
            temp.persist(output)?;
            Ok(())
        }
    }
    fn restore_package(&self, output: &Path, data: &Package) -> Result<()> {
        let mut src = zip::ZipArchive::new(File::open(&self.file)?)?;
        let mut zip = zip::ZipArchive::new(File::open(output)?)?;
        for (part, expected) in &data.uids {
            ensure!(
                &super::records::inspect_biff12(
                    &mut zip.by_name(part)?,
                    &part.to_ascii_lowercase()
                )? == expected,
                "Excel 原格式的对象标识改变：{part}"
            );
        }
        let mut edits = Vec::new();
        for (name, edges) in &data.edges {
            let mut xml = metadata(&mut zip, name)?;
            let doc = roxmltree::Document::parse(&xml)?;
            let mut add = String::new();
            for e in edges {
                ensure!(
                    !doc.root_element()
                        .children()
                        .any(|n| n.attribute("Id") == Some(&e.id)),
                    "私有关系标识 {} 已被占用",
                    e.id
                );
                use crate::model::xml_escape as esc;
                add += &format!(
                    r#"<Relationship xmlns="{REL_NS}" Id="{}" Type="{}" Target="{}"/>"#,
                    esc(&e.id),
                    esc(&e.kind),
                    esc(&e.target)
                );
            }
            insert_xml(&mut xml, &add)?;
            edits.push((name.clone(), xml.into_bytes()));
        }
        let mut xml = metadata(&mut zip, "[Content_Types].xml")?;
        let doc = roxmltree::Document::parse(&xml)?;
        let mut add = String::new();
        use crate::model::xml_escape as esc;
        for (part, ct) in &data.types {
            if part_type(&doc, part) != Some(ct.as_str()) {
                ensure!(
                    !doc.root_element().children().any(|n| n
                        .attribute("PartName")
                        .and_then(|s| s.strip_prefix('/'))
                        == Some(part)),
                    "私有部件类型冲突 {part}"
                );
                add += &format!(
                    r#"<Override xmlns="{CT_NS}" PartName="/{}" ContentType="{}"/>"#,
                    esc(part),
                    esc(ct)
                );
            }
        }
        insert_xml(&mut xml, &add)?;
        edits.push(("[Content_Types].xml".into(), xml.into_bytes()));
        drop(zip);
        crate::patch::append_entries(output, &edits)?;
        let mut zip = zip::ZipArchive::new(File::open(output)?)?;
        let temp = tempfile::NamedTempFile::new_in(output.parent().context("缺少输出目录")?)?;
        let (file, temp) = temp.into_parts();
        let mut result = zip::ZipWriter::new(file);
        for i in 0..zip.len() {
            let entry = zip.by_index(i)?;
            let entry_name = entry.name()?.into_owned();
            if data.project_parts.contains(&entry_name) {
                continue;
            }
            ensure!(
                !data.attachments.contains(&entry_name),
                "输出占用了私有附件路径 {entry_name}"
            );
            result.raw_copy_file(entry)?;
        }
        for part in data.attachments.iter().chain(&data.project_parts) {
            result.raw_copy_file(src.by_name(part)?)?;
        }
        result.finish()?.sync_all()?;
        drop(zip);
        let mut saved = zip::ZipArchive::new(File::open(&temp)?)?;
        for part in data.attachments.iter().chain(&data.project_parts) {
            ensure!(
                digest(&mut src.by_name(part)?)? == digest(&mut saved.by_name(part)?)?,
                "私有或 VBA 部件发生变化：{part}"
            );
        }
        drop(saved);
        temp.persist(output)?;
        Ok(())
    }
}
fn digest(input: &mut impl Read) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut bytes = [0u8; 65536];
    loop {
        let n = input.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        h.update(&bytes[..n]);
    }
    Ok(h.finalize().into())
}
