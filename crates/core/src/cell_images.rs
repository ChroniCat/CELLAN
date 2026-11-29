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

#[derive(Debug, Clone, PartialEq)]
pub struct CellImage {
    pub data: Arc<Vec<u8>>,
    pub ext: String,
    pub alt: String,
    pub width: u32,
    pub height: u32,
}
pub type Assets = BTreeMap<String, CellImage>;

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

/// Keep assets available in memory for redo without writing photos from undone insertions.
pub(crate) fn write_workbook(path: &Path, book: &Workbook) -> Result<()> {
    if book.cell_images.is_empty() {
        return Ok(());
    }
    let mut used = Assets::new();
    for sheet in &book.sheets {
        for (loc, cell) in sheet.formula_cells() {
            let Some(formula) = cell.formula.as_deref() else {
                continue;
            };
            if !formula.to_ascii_uppercase().contains("DISPIMG") {
                continue;
            }
            // A dynamic identifier (or a nested call) can refer to any package image.
            let Ok(node) =
                crate::formula::compile_at(formula.trim_start_matches('='), loc.row, loc.col)
            else {
                return write(path, &book.cell_images);
            };
            let Node::Func(name, args) = node.as_ref() else {
                return write(path, &book.cell_images);
            };
            if !name.to_ascii_uppercase().ends_with("DISPIMG") {
                return write(path, &book.cell_images);
            }
            let Some(Node::Text(id)) = args.first() else {
                return write(path, &book.cell_images);
            };
            if let Some(asset) = book.cell_images.get(id.as_ref()) {
                used.insert(id.to_string(), asset.clone());
            }
        }
    }
    write(path, &used)
}

fn write(path: &Path, assets: &Assets) -> Result<()> {
    use sha2::{Digest, Sha256};
    if assets.is_empty() {
        return Ok(());
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let index = xml(&mut zip, PART)?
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
    let mut rels=xml(&mut zip,RELS)?.unwrap_or_else(||r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"></Relationships>"#.into());
    let mut types = xml(&mut zip, "[Content_Types].xml")?.context("缺少内容类型")?;
    let mut wb_rels = xml(&mut zip, "xl/_rels/workbook.xml.rels")?.context("缺少工作簿关系")?;
    let mut entries = vec![];
    let mut media_names: HashSet<String> = zip.file_names().map(str::to_owned).collect();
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
    drop(zip);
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

pub fn resolve(book: &Workbook, si: usize, r: u32, c: u32, formula: &str) -> Option<ImageSpec> {
    let raw = formula
        .trim()
        .trim_start_matches('=')
        .trim_start_matches('@');
    let first = raw.split_once('(')?.0.trim().to_ascii_uppercase();
    let name = first.rsplit('.').next()?;
    if !matches!(name, "DISPIMG" | "IMAGE") {
        return None;
    }
    let node = crate::formula::compile_at(raw, r, c).ok()?;
    let Node::Func(_, nodes) = node.as_ref() else {
        return None;
    };
    let mut calc = Calc::new(book);
    let args = nodes
        .iter()
        .map(|n| calc.eval_node(n, si))
        .collect::<Vec<_>>();
    spec_from_args(name == "IMAGE", &args)
}
