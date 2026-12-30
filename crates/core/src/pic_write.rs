//! 插入图片：媒体部件 + drawing + rels + content types。
//! 包结构的增删改跟 chart_write 走同一套（rewrite_with_additions）。

use crate::xml_scope::UnqualifiedAttrs;
use crate::package_rels as rels;
use crate::pic_look::PicLook;
use anyhow::Result;
use std::path::Path;

/// 9525 EMU = 1 像素
const EMU_PER_PX: i64 = 9525;

fn next_index(zip: &mut zip::ZipArchive<std::fs::File>, prefix: &str) -> u32 {
    let mut max = 0u32;
    for i in 0..zip.len() {
        let Ok(f) = zip.by_index(i) else { continue };
        let Ok(name) = f.name().map(|n| n.into_owned()) else { continue };
        if let Some(rest) = name.strip_prefix(prefix) {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<u32>() {
                max = max.max(v);
            }
        }
    }
    max + 1
}

/// 从文件头取像素尺寸（PNG / JPEG / GIF）
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() > 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w, h));
    }
    if bytes.len() > 10 && &bytes[0..3] == b"GIF" {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Some((w, h));
    }
    if bytes.len() > 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            // SOF0..SOF15（跳过 DHT/DAC/RST 等）
            if (0xC0..=0xCF).contains(&marker)
                && marker != 0xC4
                && marker != 0xC8
                && marker != 0xCC
            {
                let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + len;
        }
    }
    None
}

fn drawing_xml(cx: i64, cy: i64, col: u32, row: u32) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
<xdr:oneCellAnchor>\
<xdr:from><xdr:col>{col}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{row}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>\
<xdr:ext cx=\"{cx}\" cy=\"{cy}\"/>\
<xdr:pic>\
<xdr:nvPicPr><xdr:cNvPr id=\"2\" name=\"图片 1\"/><xdr:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></xdr:cNvPicPr></xdr:nvPicPr>\
<xdr:blipFill><a:blip r:embed=\"rId1\"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>\
<xdr:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm>\
<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></xdr:spPr>\
</xdr:pic><xdr:clientData/></xdr:oneCellAnchor></xdr:wsDr>"
    )
}

pub fn insert_picture(
    path: &Path,
    sheet_name: &str,
    bytes: &[u8],
    ext: &str,
    col: u32,
    row: u32,
) -> Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(sheet_path) = targets.get(sheet_name).cloned() else {
        return Err(anyhow::anyhow!("找不到工作表 {sheet_name}"));
    };
    let (w, h) = image_size(bytes).unwrap_or((240, 160));
    let (cx, cy) = (w as i64 * EMU_PER_PX, h as i64 * EMU_PER_PX);

    let sheet_rels_part = rels::part_for(&sheet_path);
    let (media_no, drawing_no) = {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
        (next_index(&mut zip, "xl/media/image"), next_index(&mut zip, "xl/drawings/drawing"))
    };
    let sheet_rels = rels::read(path, &sheet_rels_part)?;
    let has_sheet_rels = sheet_rels.is_some();
    let drawing_rid = rels::next_id_in(sheet_rels.as_deref().unwrap_or_default());

    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let media_part = format!("xl/media/image{media_no}.{ext}");
    let drawing_part = format!("xl/drawings/drawing{drawing_no}.xml");
    let drawing_rels_part = format!("xl/drawings/_rels/drawing{drawing_no}.xml.rels");

    let drawing_body = drawing_xml(cx, cy, col, row);
    let media_rel = crate::fixups::relative_to(&drawing_rels_part, &media_part);
    let drawing_rels = rels::document(&[rels::Rel::office("rId1", "image", media_rel)]);

    let mut additions = vec![
        (media_part.clone(), bytes.to_vec()),
        (drawing_part.clone(), drawing_body.into_bytes()),
        (drawing_rels_part, drawing_rels.into_bytes()),
    ];
    let drawing_link =
        rels::Rel::office(drawing_rid.as_str(), "drawing", crate::fixups::relative_to(&sheet_rels_part, &drawing_part));
    if !has_sheet_rels {
        additions.push((sheet_rels_part.clone(), rels::document(std::slice::from_ref(&drawing_link)).into_bytes()));
    }

    let sheet_path2 = sheet_path.clone();
    let sheet_rels2 = sheet_rels_part.clone();
    let drawing_part2 = drawing_part.clone();
    let ext_list = vec![ext.clone()];
    crate::chart_write::rewrite_with_additions_checked(path, additions, &[&sheet_path, &sheet_rels_part, "[Content_Types].xml"], move |name, buf| {
        if name == sheet_rels2 {
            let xml = crate::xlsx::patch_xml_text(&buf,name)?;
            return Ok(rels::append(&xml, std::slice::from_ref(&drawing_link))?.into_bytes());
        }
        if name == sheet_path2 {
            let xml = crate::xlsx::patch_xml_text(&buf,name)?;
            return Ok(crate::textbox::insert_drawing_tag(&xml, &drawing_rid)?.into_bytes());
        }
        if name == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                return Ok(patch_content_types(&xml, std::slice::from_ref(&drawing_part2), &ext_list).into_bytes());
            }
            return Ok(buf);
        }
        Ok(buf)
    })?;
    Ok(())
}

// ---------------------------------------------------------------- 统一保存

/// 新插入图片的稳定部件名：内容哈希，重复保存不会增生媒体文件
pub fn memory_part(bytes: &[u8], ext: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let ext = if ext == "jpg" { "jpeg".to_string() } else { ext };
    format!("xl/media/sc{h:016x}.{ext}")
}

fn mime_of(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpeg" | "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "emf" => "image/x-emf",
        "wmf" => "image/x-wmf",
        "svg" => "image/svg+xml",
        "wdp" => "image/vnd.ms-photo",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

fn patch_content_types(xml: &str, new_drawings: &[String], exts: &[String]) -> String {
    let mut existing_exts = std::collections::HashSet::<String>::new();
    let mut existing_parts = std::collections::HashSet::<String>::new();
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        for n in doc.descendants().filter(|n| n.is_element()) {
            match n.tag_name().name() {
                "Default" => {
                    if let Some(ext) = n.unqualified_attr("Extension") {
                        existing_exts.insert(ext.to_ascii_lowercase());
                    }
                }
                "Override" => {
                    if let Some(part) = n.unqualified_attr("PartName") {
                        existing_parts.insert(part.to_ascii_lowercase());
                    }
                }
                _ => {}
            }
        }
    }
    let mut additions = String::new();
    for d in new_drawings {
        let part_name = format!("/{}", d.trim_start_matches('/'));
        if existing_parts.insert(part_name.to_ascii_lowercase()) {
            additions.push_str(&format!(
                "<Override PartName=\"{}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawing+xml\"/>",
                crate::xml_text::attr(&part_name)
            ));
        }
    }
    for e in exts {
        let ext = e.trim_start_matches('.').to_ascii_lowercase();
        if !ext.is_empty() && existing_exts.insert(ext.clone()) {
            additions.push_str(&format!(
                "<Default Extension=\"{}\" ContentType=\"{}\"/>",
                crate::xml_text::attr(&ext),
                mime_of(&ext)
            ));
        }
    }
    if additions.is_empty() {
        return xml.to_string();
    }
    if let Some(end) = xml.rfind("</") {
        let mut out = String::with_capacity(xml.len() + additions.len());
        out.push_str(&xml[..end]);
        out.push_str(&additions);
        out.push_str(&xml[end..]);
        out
    } else {
        xml.to_string()
    }
}

fn edit_as_attr(edit_as: crate::textbox::AnchorEditAs) -> &'static str {
    match edit_as {
        crate::textbox::AnchorEditAs::TwoCell => "twoCell",
        crate::textbox::AnchorEditAs::OneCell => "oneCell",
        crate::textbox::AnchorEditAs::Absolute => "absolute",
    }
}

/// The EXIF orientation of a picture that is turned by it or by the user, and its box on the sheet,
/// in logical pixels.
type TurnedPhoto = (u8, (f32, f32, f32, f32));

/// What the transform of an anchor says about its picture.
struct StoredShape {
    look: PicLook,
    /// `None` leaves the attribute out.
    rot: Option<i64>,
    /// The frame of the stored pixels before the rotation: x, y, width, height.
    frame: (i64, i64, i64, i64),
}

impl StoredShape {
    /// `pic` is already in the box that files keep.
    fn of(pic: &crate::pic::Picture, photo: Option<TurnedPhoto>) -> Self {
        use crate::pic::{px_to_emu, MIN_PICTURE_EMU, PicturePlacement};
        let look = PicLook::of(pic);
        // Other programs show the stored pixels, so the turn that stands the photo up goes into the
        // rotation. Even one of zero is written: without it the photo counts as never turned.
        let look = photo.map_or(look, |(orientation, _)| look.of_stored(orientation));
        let rot = (photo.is_some() || look.rot_deg.abs() > 0.01)
            .then(|| (f64::from(look.rot_deg.rem_euclid(360.0)) * 60_000.0).round() as i64);
        let (cx, cy) = match pic.placement {
            PicturePlacement::TwoCell { .. } => (0, 0),
            PicturePlacement::OneCell { width_emu, height_emu }
            | PicturePlacement::Absolute { width_emu, height_emu, .. } => {
                (width_emu.max(MIN_PICTURE_EMU), height_emu.max(MIN_PICTURE_EMU))
            }
        };
        // Before the rotation the frame lies in the middle of the anchor box.
        let frame = match photo {
            Some((_, (x0, y0, x1, y1))) => {
                let (x, y) = (px_to_emu(x0), px_to_emu(y0));
                let (w, h) = if cx > 0 {
                    (cx, cy)
                } else {
                    (px_to_emu(x1 - x0).max(1), px_to_emu(y1 - y0).max(1))
                };
                if crate::pic_look::lies_across(look.rot_deg) {
                    (x + (w - h) / 2, y + (h - w) / 2, h, w)
                } else {
                    (x, y, w, h)
                }
            }
            None => (0, 0, cx, cy),
        };
        Self { look, rot, frame }
    }

    /// Left, top, right and bottom in thousandths of a percent.
    fn crop(&self) -> [(&'static str, i64); 4] {
        let [l, t, r, b] = self.look.crop.map(|v| (v.clamp(0.0, 0.9) * 100_000.0).round() as i64);
        [("l", l), ("t", t), ("r", r), ("b", b)]
    }

    fn transform_xml(&self, namespace: &str) -> String {
        let rot_attr = self.rot.map_or_else(String::new, |rot| format!(" rot=\"{rot}\""));
        let flip_h_attr = if self.look.flip_h { " flipH=\"1\"" } else { "" };
        let flip_v_attr = if self.look.flip_v { " flipV=\"1\"" } else { "" };
        let (xfrm_x, xfrm_y, xfrm_cx, xfrm_cy) = self.frame;
        format!("<a:xfrm{namespace}{rot_attr}{flip_h_attr}{flip_v_attr}><a:off x=\"{xfrm_x}\" y=\"{xfrm_y}\"/><a:ext cx=\"{xfrm_cx}\" cy=\"{xfrm_cy}\"/></a:xfrm>")
    }

    fn source_rect(&self, namespace: &str) -> String {
        let sides: String = self.crop().iter().map(|(side, v)| format!(" {side}=\"{v}\"")).collect();
        format!("<a:srcRect{namespace}{sides}/>")
    }
}

/// The anchor of `pic`, which is already in the box that files keep.
fn pic_anchor_xml(pic: &crate::pic::Picture, rid: &str, id: u32, photo: Option<TurnedPhoto>) -> String {
    let (r1, c1, r2, c2) = pic.rect;
    let [dx1, dy1, dx2, dy2] = pic.off;
    let name = if pic.name.is_empty() { "图片" } else { pic.name.as_str() };
    let name_esc = crate::xml_text::attr(name);
    let shape = StoredShape::of(pic, photo);
    let look = shape.look;
    let src_rect =
        if look.crop.iter().any(|&v| v > 1e-4) { shape.source_rect("") } else { String::new() };
    let transform = shape.transform_xml("");
    let pic_body = format!(
        "<xdr:pic><xdr:nvPicPr><xdr:cNvPr id=\"{id}\" name=\"{name_esc}\"/><xdr:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></xdr:cNvPicPr></xdr:nvPicPr>\
<xdr:blipFill><a:blip r:embed=\"{rid}\"/>{src_rect}<a:stretch><a:fillRect/></a:stretch></xdr:blipFill>\
<xdr:spPr>{transform}<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></xdr:spPr>\
</xdr:pic><xdr:clientData/>"
    );
    const XMLNS: &str = "xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";
    // Excel declares `r` on each picture and other programs name `xdr` and `a` differently,
    // so a new anchor cannot rely on the declarations of the drawing it is put into.
    match pic.placement {
        crate::pic::PicturePlacement::TwoCell { edit_as } => format!(
            "<xdr:twoCellAnchor {XMLNS} editAs=\"{}\">\
<xdr:from><xdr:col>{c1}</xdr:col><xdr:colOff>{dx1}</xdr:colOff><xdr:row>{r1}</xdr:row><xdr:rowOff>{dy1}</xdr:rowOff></xdr:from>\
<xdr:to><xdr:col>{c2}</xdr:col><xdr:colOff>{dx2}</xdr:colOff><xdr:row>{r2}</xdr:row><xdr:rowOff>{dy2}</xdr:rowOff></xdr:to>\
{pic_body}</xdr:twoCellAnchor>",
            edit_as_attr(edit_as)
        ),
        crate::pic::PicturePlacement::OneCell {
            width_emu,
            height_emu,
        } => {
            let cx = width_emu.max(crate::pic::MIN_PICTURE_EMU);
            let cy = height_emu.max(crate::pic::MIN_PICTURE_EMU);
            format!(
                "<xdr:oneCellAnchor {XMLNS}>\
<xdr:from><xdr:col>{c1}</xdr:col><xdr:colOff>{}</xdr:colOff><xdr:row>{r1}</xdr:row><xdr:rowOff>{}</xdr:rowOff></xdr:from>\
<xdr:ext cx=\"{cx}\" cy=\"{cy}\"/>\
{pic_body}</xdr:oneCellAnchor>",
                dx1.max(0),
                dy1.max(0),
            )
        }
        crate::pic::PicturePlacement::Absolute {
            x_emu,
            y_emu,
            width_emu,
            height_emu,
        } => {
            let x = x_emu.max(0);
            let y = y_emu.max(0);
            let cx = width_emu.max(crate::pic::MIN_PICTURE_EMU);
            let cy = height_emu.max(crate::pic::MIN_PICTURE_EMU);
            format!(
                "<xdr:absoluteAnchor {XMLNS}>\
<xdr:pos x=\"{x}\" y=\"{y}\"/>\
<xdr:ext cx=\"{cx}\" cy=\"{cy}\"/>\
{pic_body}</xdr:absoluteAnchor>"
            )
        }
    }
}

/// 扫描已有 drawing XML 中最大的 `cNvPr id`，用于为新图片分配不冲突的唯一 id。
fn max_cnvpr_id(root: roxmltree::Node<'_, '_>) -> u32 {
    root.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "cNvPr")
        .filter_map(|n| n.unqualified_attr("id").and_then(|v| v.trim().parse::<u32>().ok()))
        .max()
        .unwrap_or(1)
        .max(1)
}


/// Image relationships of a drawing: id to the part it names.
pub(crate) fn image_parts(old_rels: &str, draw_part: &str) -> std::collections::HashMap<String, String> {
    let rels_part = rels::part_for(draw_part);
    rels::list(old_rels)
        .into_iter()
        .filter(|rel| rel.has_type("image"))
        .map(|rel| (rel.id, crate::fixups::resolve_target(&rels_part, &rel.target)))
        .collect()
}

/// Canonical authored anchor identity of a picture (ignoring derived `rect.2/rect.3` cache
/// for `OneCell` and derived `rect`/`off` cache for `Absolute` so post-layout reconciliation
/// never breaks untouched-anchor verbatim preservation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnchorPlace {
    TwoCell {
        edit_as: crate::textbox::AnchorEditAs,
        rect: (u32, u32, u32, u32),
        off: [i64; 4],
    },
    OneCell {
        row: u32,
        col: u32,
        col_off: i64,
        row_off: i64,
        width_emu: i64,
        height_emu: i64,
    },
    Absolute {
        x_emu: i64,
        y_emu: i64,
        width_emu: i64,
        height_emu: i64,
    },
}

impl AnchorPlace {
    fn of_picture(pic: &crate::pic::Picture) -> Self {
        match pic.placement {
            crate::pic::PicturePlacement::TwoCell { edit_as } => Self::TwoCell {
                edit_as,
                rect: pic.rect,
                off: pic.off,
            },
            crate::pic::PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => Self::OneCell {
                row: pic.rect.0,
                col: pic.rect.1,
                col_off: pic.off[0],
                row_off: pic.off[1],
                width_emu: width_emu.max(crate::pic::MIN_PICTURE_EMU),
                height_emu: height_emu.max(crate::pic::MIN_PICTURE_EMU),
            },
            crate::pic::PicturePlacement::Absolute {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
            } => Self::Absolute {
                x_emu: x_emu.max(0),
                y_emu: y_emu.max(0),
                width_emu: width_emu.max(crate::pic::MIN_PICTURE_EMU),
                height_emu: height_emu.max(crate::pic::MIN_PICTURE_EMU),
            },
        }
    }

    fn of_parsed(entry: &crate::pic::ParsedDrawingPic) -> Self {
        match entry.placement {
            crate::pic::PicturePlacement::TwoCell { edit_as } => Self::TwoCell {
                edit_as,
                rect: entry.rect,
                off: entry.off,
            },
            crate::pic::PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => Self::OneCell {
                row: entry.rect.0,
                col: entry.rect.1,
                col_off: entry.off[0],
                row_off: entry.off[1],
                width_emu: width_emu.max(crate::pic::MIN_PICTURE_EMU),
                height_emu: height_emu.max(crate::pic::MIN_PICTURE_EMU),
            },
            crate::pic::PicturePlacement::Absolute {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
            } => Self::Absolute {
                x_emu: x_emu.max(0),
                y_emu: y_emu.max(0),
                width_emu: width_emu.max(crate::pic::MIN_PICTURE_EMU),
                height_emu: height_emu.max(crate::pic::MIN_PICTURE_EMU),
            },
        }
    }
}

/// Where a picture is: its frame here, and the box that files keep of it.
#[derive(Clone, Copy, Debug)]
struct Place {
    frame: AnchorPlace,
    file: AnchorPlace,
}

impl Place {
    /// `boxed` is `pic` in the box of its file.
    fn of(pic: &crate::pic::Picture, boxed: &crate::pic::Picture) -> Self {
        Self { frame: AnchorPlace::of_picture(pic), file: AnchorPlace::of_picture(boxed) }
    }

    /// The boxes match right after a save, the frames right after loading. Turning one into the
    /// other can be an EMU off.
    fn same(self, other: Self) -> bool {
        self.frame == other.frame || self.file == other.file
    }
}

/// The picture in the box that its file keeps.
fn boxed<'a>(
    pic: &'a crate::pic::Picture,
    sheet: &crate::model::Sheet,
) -> std::borrow::Cow<'a, crate::pic::Picture> {
    if pic.lies_across() {
        std::borrow::Cow::Owned(pic.swap_box(&sheet.cols, &sheet.rows, true))
    } else {
        std::borrow::Cow::Borrowed(pic)
    }
}

struct ExistingAnchor<'a, 'input> {
    part: String,
    place: Place,
    node: roxmltree::Node<'a, 'input>,
    entry: crate::pic::ParsedDrawingPic,
}

/// Whether an anchor shows the picture as it looks now, here and in other programs.
fn shows(entry: &crate::pic::ParsedDrawingPic, look: PicLook, orientation: impl Fn() -> u8) -> bool {
    entry.look(&orientation).same(look)
        && !(entry.upright_in_file
            && (crate::pic_look::lies_across(entry.rot_deg) || orientation() != 1))
}

fn extract_existing_pic_anchors<'a, 'input>(
    xml: &str,
    root: roxmltree::Node<'a, 'input>,
    rid_to_part: &std::collections::HashMap<String, String>,
    sheet: &crate::model::Sheet,
    orientation: impl Fn(&str) -> u8,
) -> Vec<ExistingAnchor<'a, 'input>> {
    let mut out = Vec::new();
    let xdr = root.tag_name().namespace().unwrap_or_default();
    // 与读取列表保持相同的图片属性解析。只认原生顶层锚点，不移出 MC 选择项或组合形状。
    for node in root.children().filter(|&n| crate::xml_scope::is_anchor(n, xdr)) {
        if crate::xml_scope::child(node, "pic").is_some()
            && let Some(entry) = crate::pic::parse_picture_node(xml, node)
            && let Some(part) = rid_to_part.get(&entry.rid)
        {
            let file = AnchorPlace::of_parsed(&entry);
            let frame = if entry.swapped(entry.look(|| orientation(part))) {
                let boxed = crate::pic::Picture {
                    rect: entry.rect,
                    off: entry.off,
                    placement: entry.placement,
                    ..Default::default()
                };
                AnchorPlace::of_picture(&boxed.swap_box(&sheet.cols, &sheet.rows, false))
            } else {
                file
            };
            out.push(ExistingAnchor {
                part: part.clone(),
                place: Place { frame, file },
                node,
                entry,
            });
        }
    }
    out
}

/// 只改锚点直接子元素的位置/尺寸，保留局部声明、边框、矢量原图与超链接。
/// 锚点类型变了时返回 `None`。
fn place_edits(
    xml: &str,
    anchor: roxmltree::Node<'_, '_>,
    old: Place,
    new: Place,
) -> anyhow::Result<Option<Vec<crate::xml_scope::Edit>>> {
    use crate::pic::{edit_pair, edit_point, MIN_PICTURE_EMU};
    let mut edits = Vec::new();
    match (old.file, new.file) {
        (
            AnchorPlace::TwoCell { edit_as: old_ea, .. },
            AnchorPlace::TwoCell {
                edit_as: new_ea,
                rect: (r1, c1, r2, c2),
                off: [dx1, dy1, dx2, dy2],
            },
        ) if old_ea == new_ea => {
            edit_point(xml, anchor, "from", (c1, dx1, r1, dy1), &mut edits)?;
            edit_point(xml, anchor, "to", (c2, dx2, r2, dy2), &mut edits)?;
        }
        (
            AnchorPlace::OneCell { .. },
            AnchorPlace::OneCell { row, col, col_off, row_off, width_emu, height_emu },
        ) => {
            edit_point(xml, anchor, "from", (col, col_off.max(0), row, row_off.max(0)), &mut edits)?;
            edit_pair(xml, anchor, "ext", ("cx", width_emu.max(MIN_PICTURE_EMU)),
                ("cy", height_emu.max(MIN_PICTURE_EMU)), &mut edits)?;
        }
        (
            AnchorPlace::Absolute { .. },
            AnchorPlace::Absolute { x_emu, y_emu, width_emu, height_emu },
        ) => {
            edit_pair(xml, anchor, "pos", ("x", x_emu.max(0)), ("y", y_emu.max(0)), &mut edits)?;
            edit_pair(xml, anchor, "ext", ("cx", width_emu.max(MIN_PICTURE_EMU)),
                ("cy", height_emu.max(MIN_PICTURE_EMU)), &mut edits)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(edits))
}

fn moved_pic_anchor(
    xml: &str,
    anchor: roxmltree::Node<'_, '_>,
    old: Place,
    new: Place,
) -> anyhow::Result<Option<String>> {
    place_edits(xml, anchor, old, new)?
        .map(|edits| crate::xml_scope::edited_fragment(xml, anchor.range(), edits))
        .transpose()
}

/// 裁剪、旋转、镜像和移动都改在原锚点上，说明文字、链接和边框不动。
/// 锚点结构不认识，或改完读回的样子不对时返回 `None`，由调用方重建。
fn restyled_pic_anchor(
    xml: &str,
    known: &ExistingAnchor<'_, '_>,
    pic: &crate::pic::Picture,
    place: Place,
    photo: TurnedPhoto,
) -> Option<String> {
    use crate::xml_scope::{child, set_number};
    let mut edits = place_edits(xml, known.node, known.place, place).ok()??;
    let main = crate::xml_scope::drawing_main(known.node.tag_name().namespace()?)?;
    let inner = |parent: roxmltree::Node<'_, '_>, name: &str| {
        parent.children().find(|n| n.has_tag_name((main, name))).map(|n| n.id())
    };
    let doc = known.node.document();
    let node = child(known.node, "pic")?;
    let shape = StoredShape::of(pic, Some(photo));

    let sp = child(node, "spPr")?;
    let transform = inner(sp, "xfrm").and_then(|id| doc.get_node(id));
    if let Some(xfrm) = transform
        && inner(xfrm, "off").is_some() && inner(xfrm, "ext").is_some()
    {
        set_number(xml, xfrm, "rot", shape.rot?, &mut edits).ok()?;
        for (name, on) in [("flipH", shape.look.flip_h), ("flipV", shape.look.flip_v)] {
            if on || xfrm.unqualified_attr_node(name).is_some() {
                set_number(xml, xfrm, name, i64::from(on), &mut edits).ok()?;
            }
        }
        let (x, y, cx, cy) = shape.frame;
        for (part, first, second) in [("off", ("x", x), ("y", y)), ("ext", ("cx", cx), ("cy", cy))] {
            let pair = doc.get_node(inner(xfrm, part)?)?;
            for (name, value) in [first, second] {
                set_number(xml, pair, name, value, &mut edits).ok()?;
            }
        }
    } else {
        // 仅用锚点定位的图片允许省略变换。补全几何信息，保留同级的说明、链接和边框。
        let transform_xml = shape.transform_xml(&format!(r#" xmlns:a="{main}""#));
        if let Some(xfrm) = transform {
            edits.push((xfrm.range(), transform_xml));
        } else {
            let gt = crate::xml_scope::open_tag_end(xml, sp.range().start).ok()?;
            if xml.as_bytes()[gt - 1] == b'/' {
                let name = crate::xml_scope::tag_qname(&xml[sp.range()]);
                edits.push((gt - 1..gt + 1, format!(">{transform_xml}</{name}>")));
            } else {
                edits.push((gt + 1..gt + 1, transform_xml));
            }
        }
    }

    if shape.look.crop.iter().zip(&known.entry.crop).any(|(a, b)| (a - b).abs() >= 1e-3) {
        let fill = child(node, "blipFill")?;
        if let Some(rect) = inner(fill, "srcRect") {
            let rect = doc.get_node(rect)?;
            for (side, value) in shape.crop() {
                if value != 0 || rect.unqualified_attr_node(side).is_some() {
                    set_number(xml, rect, side, value, &mut edits).ok()?;
                }
            }
        } else {
            let blip = doc.get_node(inner(fill, "blip")?)?.range();
            // blip 的前缀可能仅在其自身有效。
            let rect = shape.source_rect(&format!(r#" xmlns:a="{main}""#));
            edits.push((blip.end..blip.end, rect));
        }
    }
    let block = crate::xml_scope::edited_fragment(xml, known.node.range(), edits).ok()?;
    let entry = crate::pic::parse_pic_anchor_entry(&block)?;
    shows(&entry, PicLook::of(pic), || photo.0).then_some(block)
}

/// 替换原图片锚点块里的 `*:embed="..."`（或 `embed="..."`），其余属性/样式原样保留。
fn rebind_pic_anchor_rid(block: &str, new_rid: &str) -> String {
    crate::pic::rebind_blip_embed_rid(block, new_rid)
}

fn rewrite_drawing(mut kept: String, anchors: &str) -> String {
    if anchors.is_empty() {
        return kept;
    }
    if let Ok(doc) = roxmltree::Document::parse(&kept) {
        let root = doc.root_element();
        if root.tag_name().name() == "wsDr" {
            let range = root.range();
            let raw = &kept[range.clone()];
            if raw.ends_with("/>") {
                let qname = raw
                    .strip_prefix('<')
                    .and_then(|s| {
                        s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                            .next()
                    })
                    .unwrap_or("wsDr");
                let cut = range.end - 2;
                let mut out =
                    String::with_capacity(kept.len() + anchors.len() + qname.len() + 4);
                out.push_str(&kept[..cut]);
                out.push('>');
                out.push_str(anchors);
                out.push_str("</");
                out.push_str(qname);
                out.push('>');
                out.push_str(&kept[range.end..]);
                return out;
            }
            if let Some(close_rel) = raw.rfind("</") {
                kept.insert_str(range.start + close_rel, anchors);
                return kept;
            }
        }
    }
    if let Some(i) = kept.rfind("</xdr:wsDr>") {
        kept.insert_str(i, anchors);
    } else if let Some(i) = kept.rfind("</wsDr>") {
        kept.insert_str(i, anchors);
    } else {
        return format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">{anchors}</xdr:wsDr>"
        );
    }
    kept
}


/// Check the exact clean-sheet rendering used by `apply`. An original anchor
/// containing an effect, link or custom attribute is not interchangeable with
/// the in-memory picture. Compare the embedded bytes too, not just their name.
pub(crate) fn can_rebuild_drawing<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    sheet: &crate::Sheet,
    drawing: &str,
) -> bool {
    use std::io::Read;
    let drawing_rels = rels::part_for(drawing);
    let mut links = Vec::new();
    let mut anchors = String::new();
    let mut buf = [0u8; 16 * 1024];
    for (i, pic) in sheet.pictures.iter().enumerate() {
        let Some(data) = &pic.data else { return false };
        if data.is_empty()
            || pic.lies_across()
            || crate::image_embed::exif_orientation(&data[..data.len().min(crate::image_embed::EXIF_HEAD_BYTES)]) != 1
            || memory_part(data, &pic.ext) != pic.part
            || zip.index_for_name(&rels::part_for(&pic.part)).is_some()
        {
            return false;
        }
        let Ok(mut entry) = zip.by_name(&pic.part) else { return false };
        if entry.size() != data.len() as u64 {
            return false;
        }
        for chunk in data.chunks(buf.len()) {
            let actual = &mut buf[..chunk.len()];
            if entry.read_exact(actual).is_err() || actual != chunk {
                return false;
            }
        }
        let id = format!("rIdPic{}", i + 1);
        anchors.push_str(&pic_anchor_xml(pic, &id, i as u32 + 2, None));
        links.push(rels::Rel::office(id, "image", crate::fixups::relative_to(&drawing_rels, &pic.part)));
    }
    !links.is_empty()
        && crate::xlsx::read_zip_text(zip, drawing)
            .is_ok_and(|raw| raw == rewrite_drawing(String::new(), &anchors))
        && crate::xlsx::read_zip_text(zip, &drawing_rels)
            .is_ok_and(|raw| raw == rels::document(&links))
}

/// Relationship of a picture that the original package already named without containing it,
/// such as the `../NULL` Excel leaves behind for a lost picture.
fn lost_picture(
    old_rels: &str,
    rid_to_part: &std::collections::HashMap<String, String>,
    part: &str,
) -> Option<rels::Rel> {
    rels::list(old_rels).into_iter().find(|rel| rid_to_part.get(&rel.id).is_some_and(|known| known == part))
}


#[derive(Debug)]
struct DroppedAnchor {
    sheet: u64,
    part: String,
    place: Place,
    xml: String,
}

/// Anchors a save took out of the package. `Picture` does not model borders, effects or links, so
/// undoing the deletion after that save needs them. Shared with the copies that saves work on.
#[derive(Clone, Debug, Default)]
pub struct DroppedAnchors(std::sync::Arc<std::sync::Mutex<Vec<DroppedAnchor>>>);

impl DroppedAnchors {
    const LIMIT: usize = 256;

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<DroppedAnchor>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn keep(&self, anchor: DroppedAnchor) {
        let mut list = self.list();
        list.retain(|a| {
            (a.sheet, &a.part, a.place.file) != (anchor.sheet, &anchor.part, anchor.place.file)
        });
        if list.len() >= Self::LIMIT {
            list.remove(0);
        }
        list.push(anchor);
    }

    fn find(
        &self,
        sheet: u64,
        pic: &crate::pic::Picture,
        place: Place,
        orientation: impl Fn() -> u8,
    ) -> Option<String> {
        let list = self.list();
        let known = list
            .iter()
            .find(|a| a.sheet == sheet && a.part == pic.part && a.place.same(place))?;
        let entry = crate::pic::parse_pic_anchor_entry(&known.xml)?;
        shows(&entry, PicLook::of(pic), orientation).then(|| known.xml.clone())
    }
}

/// Whether an anchor from an earlier save still fits: its prefixes are declared, and besides the
/// picture `rid` it only refers to hyperlinks, whose relationships outlive the picture.
fn dropped_anchor_fits(
    drawing: &str,
    block: &str,
    hyperlinks: &std::collections::HashSet<String>,
    rid: &str,
) -> bool {
    let body = rewrite_drawing(drawing.to_owned(), block);
    let Ok(doc) = roxmltree::Document::parse(&body) else {
        return false;
    };
    doc.root_element().children().rfind(|n| n.is_element()).is_some_and(|anchor| {
        anchor
            .descendants()
            .flat_map(|n| n.attributes())
            .filter(|a| a.namespace().is_some_and(|ns| ns.ends_with("/relationships")))
            .all(|a| a.value().is_empty() || a.value() == rid || hyperlinks.contains(a.value()))
    })
}

/// 保存收尾：把内存里的图片写回各表 drawing（只处理 dirty 的表）
pub fn apply(path: &Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    let lying = |s: &crate::model::Sheet| {
        s.pictures.iter().any(|p| p.lies_across())
    };
    let shifts = if wb.sheets.iter().any(&lying) { wb.unsaved_shifts() } else { Vec::new() };
    // The box of a picture that lies across covers other cells than its frame, so new column
    // widths and row heights change the two differently.
    let dirty = |s: &crate::model::Sheet| {
        s.pictures_dirty
            || (lying(s) && (s.layout_dirty || shifts.iter().any(|shift| shift.0 == s.name)))
    };
    if !wb.sheets.iter().any(&dirty) {
        return Ok(());
    }
    let targets = crate::patch::sheet_targets(path)?;
    // 阶段感知部件清单：复用 STAGE_ZIP（支持虚拟只读基准），避免重复打开 350+ MiB 压缩包。
    let existing_parts: std::collections::HashSet<String> =
        crate::patch::stage_entries(path).into_iter().collect();
    let mut added_parts: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut additions: Vec<(String, Vec<u8>)> = Vec::new();
    let mut patch: Vec<(String, String)> = Vec::new();
    let mut exts: Vec<String> = Vec::new();
    let mut new_drawings: Vec<String> = Vec::new();
    let mut touched = false;
    let orientations = std::cell::RefCell::new(std::collections::HashMap::<String, u8>::new());
    let mut next = crate::textbox::next_drawing_no(path)?;
    for sheet in &wb.sheets {
        if !dirty(sheet) {
            continue;
        }
        let Some(sheet_part) = targets.get(&sheet.name).cloned() else { continue };
        let sheet_bytes = crate::patch::stage_read_part(path,&sheet_part).ok_or_else(|| anyhow::anyhow!("缺少工作表 {sheet_part}"))?;
        let sheet_xml = crate::xlsx::patch_xml_text(&sheet_bytes,&sheet_part)?;
        let (draw_part, draw_rels, rid) =
            crate::textbox::ensure_drawing(path, &sheet_part, &sheet_xml, &mut next)?;
        let existing = if rid.is_none() {
            let bytes = crate::patch::stage_read_part(path, &draw_part)
                .ok_or_else(|| anyhow::anyhow!("无法读取原有绘图 {draw_part}"))?;
            crate::xlsx::patch_xml_text(&bytes, &draw_part)?.into_owned()
        } else {
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"></xdr:wsDr>"
                    .to_string()
        };
        let old_rels = if existing_parts.contains(&draw_rels) {
            rels::require(path, &draw_rels)?
        } else { rels::document(&[]) };
        let listed = image_parts(&old_rels, &draw_part);
        let doc = roxmltree::Document::parse(&existing)?;
        let root = doc.root_element();
        anyhow::ensure!(
            root.tag_name().name() == "wsDr"
                && root.tag_name().namespace().and_then(crate::xml_scope::drawing_main).is_some(),
            "绘图部件 {draw_part} 的根元素或命名空间不受支持"
        );
        let mut existing_pics = extract_existing_pic_anchors(&existing, root, &listed, sheet, |part| {
            *orientations.borrow_mut().entry(part.to_owned()).or_insert_with(|| {
                crate::patch::stage_read_head(path, part, crate::image_embed::EXIF_HEAD_BYTES)
                    .map_or(1, |head| crate::image_embed::exif_orientation(&head))
            })
        });
        let boxes: Vec<_> = sheet.pictures.iter().map(|pic| boxed(pic, sheet)).collect();
        let places: Vec<_> =
            sheet.pictures.iter().zip(&boxes).map(|(pic, boxed)| Place::of(pic, boxed)).collect();
        // 两张图片可以共用同一份媒体，交换位置时链接和说明仍属于各自的对象。
        // 先在新旧两边各数一次，避免先处理的副本占用原图的锚点。
        let mut named = std::collections::HashMap::new();
        for pic in &sheet.pictures {
            if !pic.name.is_empty() {
                named.entry(pic.name.as_str()).or_insert((0usize, 0usize)).0 += 1;
            }
        }
        for known in &existing_pics {
            if let Some(counts) = named.get_mut(known.entry.name.as_str()) {
                counts.1 += 1;
            }
        }
        let unique = |name: &str| named.get(name) == Some(&(1, 1));
        let slots: Vec<_> = existing_pics.iter().map(|p| p.node.range()).collect();
        let mut matched = Vec::with_capacity(slots.len());
        // 每个可重绑的独立图片只消费一次关系引用。保留 MC、填充和矢量原图等额外引用，
        // 包括等号前后有空白或值含字符实体的关系。按属性一次计数，避免对每个 ID 扫一遍绘图。
        let mut refs = std::collections::HashMap::new();
        for attr in root.descendants().flat_map(|n| n.attributes()) {
            if listed.contains_key(attr.value()) {
                *refs.entry(attr.value()).or_insert(0usize) += 1;
            }
        }
        for known in &existing_pics {
            if let Some(count) = refs.get_mut(known.entry.rid.as_str()) {
                *count = count.saturating_sub(1);
            }
        }
        // 图片关系重建，图表等其他关系保留；仍保留的绘图内容所引用的图片（形状填充、链接、矢量原图）也留下。
        let kept_rels = rels::remove(&old_rels, |rel| {
            rel.has_type("image") && refs.get(rel.id.as_str()).copied().unwrap_or(0) == 0
        })?
        .unwrap_or_else(|| old_rels.clone());
        let mut used_rids: std::collections::HashSet<String> =
            rels::list(&kept_rels).into_iter().map(|rel| rel.id).collect();
        let hyperlinks: std::collections::HashSet<String> =
            rels::list(&kept_rels).into_iter().filter(|rel| rel.has_type("hyperlink")).map(|rel| rel.id).collect();
        let mut new_links = Vec::new();
        let mut next_pic_rid = 1usize;
        let mut next_id = max_cnvpr_id(root).saturating_add(1);
        let mut anchors = String::new();
        for ((pic, boxed), &place) in sheet.pictures.iter().zip(&boxes).zip(&places) {
            let rid_i = loop {
                let candidate = format!("rIdPic{next_pic_rid}");
                next_pic_rid += 1;
                if used_rids.insert(candidate.clone()) {
                    break candidate;
                }
            };
            let mut lost = None;
            // Undoing a deletion brings the bytes back in memory. If they are still the ones the
            // package holds, its anchor (border, effects, name, link) is still there to reuse.
            let packaged = pic.data.as_ref().is_some_and(|data| {
                existing_parts.contains(&pic.part)
                    && crate::patch::stage_read_part(path, &pic.part).as_ref() == Some(data.as_ref())
            });
            let media = if let Some(data) = pic.data.as_ref().filter(|_| !packaged) {
                let part = memory_part(data, &pic.ext);
                if !existing_parts.contains(&part) && added_parts.insert(part.clone()) {
                    additions.push((part.clone(), data.as_ref().clone()));
                }
                part
            } else {
                if !existing_parts.contains(&pic.part) && !added_parts.contains(&pic.part) {
                    lost = lost_picture(&old_rels, &listed, &pic.part);
                    anyhow::ensure!(
                        lost.is_some(),
                        "图片资源尚未下载完成或原包缺失（{}），无法保存",
                        pic.part
                    );
                }
                pic.part.clone()
            };
            let fname = media.rsplit('/').next().unwrap_or("image1.png");
            let link = lost.unwrap_or_else(|| {
                rels::Rel::office("", "image", crate::fixups::relative_to(&draw_rels, &media))
            });
            new_links.push(rels::Rel { id: rid_i.clone(), ..link });
            let ext = if pic.ext.is_empty() {
                fname.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_else(|| "png".into())
            } else {
                pic.ext.to_ascii_lowercase()
            };
            if !ext.is_empty() && !exts.contains(&ext) {
                exts.push(ext);
            }
            let orientation = || {
                *orientations.borrow_mut().entry(media.clone()).or_insert_with(|| {
                    let limit = crate::image_embed::EXIF_HEAD_BYTES;
                    match &pic.data {
                        Some(data) => crate::image_embed::exif_orientation(&data[..data.len().min(limit)]),
                        None => crate::patch::stage_read_head(path, &media, limit)
                            .map_or(1, |head| crate::image_embed::exif_orientation(&head)),
                    }
                })
            };
            let identified = unique(&pic.name);
            let candidate = |known: &ExistingAnchor<'_, '_>| {
                known.part == media
                    && (known.entry.name == pic.name || (!identified && !unique(&known.entry.name)))
            };
            let same_look =
                |known: &ExistingAnchor<'_, '_>| candidate(known) && shows(&known.entry, PicLook::of(pic), orientation);
            let mut source = existing_pics
                .iter()
                .position(|known| known.place.same(place) && same_look(known))
                .map(|pos| (pos, existing[existing_pics[pos].node.range()].to_owned()));
            // Leave the anchors of pictures that did not move to those pictures.
            if source.is_none()
                && let Some(pos) = existing_pics.iter().position(|known| {
                    same_look(known) && (identified || !places.iter().any(|other| other.same(known.place)))
                })
            {
                let known = &existing_pics[pos];
                source = moved_pic_anchor(&existing, known.node, known.place, place)?
                    .map(|block| (pos, block));
            }
            let photo = || {
                let cols = crate::pic::visible_axis_cow(&sheet.cols, &sheet.hidden_cols, None);
                let rows = crate::pic::visible_axis_cow(
                    &sheet.rows,
                    &sheet.hidden_rows,
                    Some(&sheet.hidden_rows_user),
                );
                (orientation(), boxed.bounds_px(&cols, &rows))
            };
            // The picture itself changed. Fall back to position only for ambiguous names.
            if source.is_none() {
                let others = || {
                    sheet.pictures.iter().zip(&places).filter(|(other, _)| !std::ptr::eq(*other, pic))
                };
                let shown_by = |known: &ExistingAnchor<'_, '_>, other: &crate::pic::Picture| {
                    other.part == known.part && shows(&known.entry, PicLook::of(other), orientation)
                };
                let stayed = |known: &ExistingAnchor<'_, '_>| {
                    known.place.same(place)
                        && !others().any(|(other, at)| at.same(known.place) && shown_by(known, other))
                };
                let named = |known: &ExistingAnchor<'_, '_>| {
                    known.entry.name == pic.name
                        && !others().any(|(other, at)| {
                            (other.part == known.part && at.same(known.place))
                                || (other.name == known.entry.name && shown_by(known, other))
                        })
                };
                let find = |fits: &dyn Fn(&ExistingAnchor<'_, '_>) -> bool| {
                    existing_pics.iter().position(|known| candidate(known) && (identified || fits(known)))
                };
                source = find(&stayed).or_else(|| find(&named)).and_then(|pos| {
                    restyled_pic_anchor(&existing, &existing_pics[pos], boxed, place, photo())
                        .map(|block| (pos, block))
                });
            }
            if let Some((pos, block)) = source {
                let slot = existing_pics.remove(pos).node.range();
                matched.push((slot.start, rebind_pic_anchor_rid(&block, &rid_i)));
            } else {
                let id = next_id;
                next_id = next_id.saturating_add(1);
                let restored = wb
                    .dropped_pic_anchors
                    .find(sheet.identity, pic, place, orientation)
                    .map(|xml| {
                        let block = rebind_pic_anchor_rid(&xml, &rid_i);
                        crate::textbox::patch_cnvpr_attr(&block, "id", &id.to_string())
                    })
                    .filter(|block| dropped_anchor_fits(&existing, block, &hyperlinks, &rid_i));
                anchors.push_str(&restored.unwrap_or_else(|| {
                    let turned = orientation() != 1 || pic.lies_across();
                    pic_anchor_xml(boxed, &rid_i, id, turned.then(photo))
                }));
            }
        }
        for ExistingAnchor { part, place, node, .. } in existing_pics {
            wb.dropped_pic_anchors.keep(DroppedAnchor {
                sheet: sheet.identity,
                part,
                place,
                xml: existing[node.range()].to_owned(),
            });
        }
        let drawing_rels = rels::append(&kept_rels, &new_links)?;
        let kept_drawing = crate::xml_scope::drawing_slots(&existing, &slots, matched);
        let body = rewrite_drawing(kept_drawing, &anchors);
        if existing_parts.contains(&draw_part) {
            crate::textbox::patch_sheet_drawing(&mut patch, &draw_part, body);
            if existing_parts.contains(&draw_rels) {
                patch.push((draw_rels.clone(), drawing_rels));
            } else {
                additions.push((draw_rels.clone(), drawing_rels.into_bytes()));
            }
        } else {
            additions.push((draw_part.clone(), body.into_bytes()));
            additions.push((draw_rels.clone(), drawing_rels.into_bytes()));
            new_drawings.push(draw_part.clone());
        }
        if let Some(rid) = rid {
            let srels_name = rels::part_for(&sheet_part);
            let target = crate::fixups::relative_to(&srels_name, &draw_part);
            let old = rels::read(path, &srels_name)?.unwrap_or_else(|| rels::document(&[]));
            let srels = rels::append(&old, &[rels::Rel::office(rid.as_str(), "drawing", target)])?;
            if existing_parts.contains(&srels_name) {
                patch.push((srels_name, srels));
            } else {
                additions.push((srels_name, srels.into_bytes()));
            }
            patch.push((
                sheet_part.clone(),
                crate::textbox::insert_drawing_tag(&sheet_xml, &rid)?,
            ));
        }
        touched = true;
    }
    if !touched {
        return Ok(());
    }
    let targets: Vec<_> = patch.iter().map(|(name, _)| name.as_str())
        .chain(std::iter::once("[Content_Types].xml")).collect();
    crate::chart_write::rewrite_with_additions_pub(path, additions, &targets, |part, buf| {
        if let Some((_, body)) = patch.iter().find(|(n, _)| n == part) {
            return body.clone().into_bytes();
        }
        if part == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                return patch_content_types(&xml, &new_drawings, &exts).into_bytes();
            }
        }
        buf
    })?;
    Ok(())
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_extents_preserve_same_named_extension_attributes() {
        use crate::xml_scope::{XDR, child, edited_fragment};
        for attrs in [
            "v:cx='333' cx='960000' v:cy='444' cy='840000'",
            "cx='960000' v:cx='333' cy='840000' v:cy='444'",
            "v:cx='333' v:cy='444'",
        ] {
            let xml = format!("<d:oneCellAnchor xmlns:d='{XDR}' xmlns:v='urn:vendor'><d:ext {attrs}/></d:oneCellAnchor>");
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let mut edits = Vec::new();
            crate::pic::edit_pair(&xml, doc.root_element(), "ext", ("cx", 1_200_000), ("cy", 1_300_000), &mut edits).unwrap();
            let saved = edited_fragment(&xml, 0..xml.len(), edits).unwrap();
            let saved_doc = roxmltree::Document::parse(&saved).unwrap();
            let size = child(saved_doc.root_element(), "ext").unwrap();
            for (name, actual, extension) in [("cx", "1200000", "333"), ("cy", "1300000", "444")] {
                let values: Vec<_> = size.attributes().filter(|a| a.name() == name && a.namespace().is_none())
                    .map(|a| a.value()).collect();
                assert_eq!(values, [actual], "{saved}");
                assert_eq!(size.attribute(("urn:vendor", name)), Some(extension));
            }
        }
    }

    #[test]
    fn moving_picture_preserves_local_marker_declarations_media_and_alternate_content() {
        use crate::pic::{Picture, PicturePlacement};
        use crate::xml_scope::{MC, XDR, child};
        const PNG: &[u8] = &[
            137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,1,0,0,0,1,8,2,0,0,0,144,119,83,222,
            0,0,0,12,73,68,65,84,8,215,99,248,207,192,0,0,3,1,1,0,24,221,141,176,0,0,0,0,73,69,78,68,174,66,96,130,
        ];
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("local.xlsx");
        let moved = dir.path().join("moved.xlsx");
        let drawing = "xl/drawings/drawing1.xml";
        let mut wb = crate::model::Workbook::new_blank();
        let part = memory_part(PNG, "png");
        let picture = Picture {
            name: "合成图片".to_owned(),
            rect: (1, 2, 5, 6),
            off: [25, 75, 0, 0],
            placement: PicturePlacement::OneCell { width_emu: 960_000, height_emu: 840_000 },
            part: part.clone(),
            data: Some(std::sync::Arc::new(PNG.to_vec())),
            ext: "png".into(),
            ..Picture::default()
        };
        wb.sheets[0].pictures.push(picture.clone());
        wb.sheets[0].pictures_dirty = true;
        crate::xlsx::save(&source, &wb).unwrap();
        let read = |path: &Path| String::from_utf8(crate::fixups::read_part(path, drawing).unwrap()).unwrap();
        let xml = read(&source);
        let rid = crate::pic::parse_drawing(&xml)[0].5.clone();
        let other = pic_anchor_xml(&picture, &rid, 77, None)
            .replace(&format!(r#"r:embed="{rid}""#), &format!("r:embed = '{rid}'"));
        let alt = format!(r#"<k:AlternateContent xmlns:k="{MC}"><k:Choice Requires="a">{other}</k:Choice><k:Fallback>{other}</k:Fallback></k:AlternateContent>"#);
        // 扩展里也可引用同一幅图，但嵌套锚点、同名异 URI 锚点都不属于可移动图片。
        let nested = pic_anchor_xml(&picture, &rid, 78, None);
        let shadow = pic_anchor_xml(&picture, &rid, 79, None)
            .replace("xdr:oneCellAnchor", "v:oneCellAnchor");
        let extra = format!("<v:metadata>{nested}</v:metadata>{shadow}");
        let marker = format!(r#"<local:from xmlns:local = '{XDR}'><local:col>2</local:col><!--保留--><xdr:colOff>25</xdr:colOff><local:row>1</local:row><local:rowOff>75</local:rowOff></local:from>"#);
        let mut xml = xml.replacen("<xdr:wsDr ", &format!(
            r#"<xdr:wsDr xmlns:v="urn:extra" xmlns:k="{MC}" k:Ignorable="v" "#
        ), 1).replace("</xdr:wsDr>", &format!("{alt}{extra}</xdr:wsDr>"));
        let from = xml.find("<xdr:from>").unwrap();
        let end = xml.find("</xdr:from>").unwrap() + "</xdr:from>".len();
        xml.replace_range(from..end, &marker);
        let xml = xml.replacen("<xdr:ext ", &format!("<size:ext xmlns:size='{XDR}' "), 1);
        roxmltree::Document::parse(&xml).unwrap();
        crate::patch::append_entry(&source, drawing, xml.as_bytes()).unwrap();
        let mut wb = crate::xlsx::load(&source).unwrap();
        assert_eq!(wb.sheets[0].pictures.len(), 1);
        let pic = &mut wb.sheets[0].pictures[0];
        pic.rect.0 = 4;
        pic.rect.1 = 7;
        pic.off = [125, 275, 0, 0];
        wb.sheets[0].pictures_dirty = true;
        wb.dirty = true;
        crate::xlsx::save(&moved, &wb).unwrap();
        let xml = read(&moved);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let anchor = child(doc.root_element(), "oneCellAnchor").unwrap();
        let from = child(anchor, "from").unwrap();
        assert_eq!(child(from, "col").unwrap().text(), Some("7"));
        assert_eq!(child(from, "row").unwrap().text(), Some("4"));
        assert_eq!(child(anchor, "ext").unwrap().attribute("cx"), Some("960000"));
        assert!(xml.contains("<size:ext xmlns:size='") && xml.contains("<!--保留-->"));
        assert!(xml.contains(&alt));
        let rels = crate::package_rels::part_for(drawing);
        let links = image_parts(&crate::package_rels::require(&moved, &rels).unwrap(), drawing);
        assert_eq!(links.get(&rid), Some(&part));
        assert_eq!(crate::fixups::read_part(&moved, &part).unwrap(), PNG);
        assert!(xml.contains(&extra));
        let mut loaded = crate::xlsx::load(&moved).unwrap();
        assert_eq!(loaded.sheets[0].pictures.len(), 1);
        let pic = &loaded.sheets[0].pictures[0];
        assert_eq!((pic.rect.0, pic.rect.1, pic.off[0], pic.off[1], &pic.part),
            (4, 7, 125, 275, &part));
        assert_eq!(pic.placement, picture.placement);
        assert_eq!(child(anchor, "ext").unwrap().attribute("cy"), Some("840000"));
        // A single-cell anchor persists its origin and size. The lower right
        // marker is derived on import using the actual row and column sizes.
        let sh = &loaded.sheets[0];
        let span = |pixels: f32| (f64::from(pixels) * crate::pic::EMU_PER_PX).round() as i64;
        assert_eq!(span(sh.cols.pos(pic.rect.3) - sh.cols.pos(7)) + pic.off[2] - 125, 960_000);
        assert_eq!(span(sh.rows.pos(pic.rect.2) - sh.rows.pos(4)) + pic.off[3] - 275, 840_000);
        loaded.sheets[0].pictures[0].rect.0 += 1;
        loaded.sheets[0].pictures_dirty = true;
        loaded.dirty = true;
        let again = dir.path().join("again.xlsx");
        crate::xlsx::save(&again, &loaded).unwrap();
        let xml = read(&again);
        assert!(xml.contains(&extra) && xml.contains(&alt));
        let doc = roxmltree::Document::parse(&xml).unwrap();
        assert_eq!(doc.root_element().children().filter(|n| crate::xml_scope::is_anchor(*n, XDR)).count(), 1);
        let links = image_parts(&crate::package_rels::require(&again, &rels).unwrap(), drawing);
        assert_eq!(links.get(&rid), Some(&part));
        let reloaded = crate::xlsx::load(&again).unwrap();
        assert_eq!(reloaded.sheets[0].pictures.len(), 1);
        assert_eq!(reloaded.sheets[0].pictures[0].rect.0, 5);
    }

    #[test]
    fn m5_rewrite_drawing_handles_custom_prefix_and_self_closing_wsdr() {
        let anchor = pic_anchor_xml(
            &crate::pic::Picture {
                name: "图\x0B片\x0C1".into(),
                rect: (0, 0, 2, 2),
                off: [0, 0, 0, 0],
                ..Default::default()
            },
            "rId9",
            9,
            None,
        );
        // 1) Custom namespace prefix `<d:wsDr>` with existing chart anchor must preserve chart and append picture.
        let prefixed = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<d:wsDr xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
            r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
            r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
            r#"<d:twoCellAnchor><d:graphicFrame><d:nvGraphicFramePr><d:cNvPr id="2" name="Chart 1"/></d:nvGraphicFramePr></d:graphicFrame><d:clientData/></d:twoCellAnchor>"#,
            r#"</d:wsDr>"#
        );
        let merged = rewrite_drawing(prefixed.to_string(), &anchor);
        let doc = roxmltree::Document::parse(&merged).expect("custom-prefixed wsDr must remain valid XML");
        assert_eq!(doc.root_element().tag_name().name(), "wsDr");
        assert!(merged.contains(r#"name="Chart 1""#), "existing chart wiped: {merged}");
        assert!(merged.contains(r#"r:embed="rId9""#), "new picture missing: {merged}");
        assert!(!merged.contains('\x0B') && !merged.contains('\x0C'));

        // 2) Self-closing `<xdr:wsDr .../>` and `<d:wsDr .../>` must expand cleanly.
        for self_closing in [
            r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/>"#,
            r#"<d:wsDr xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/>"#,
        ] {
            let expanded = rewrite_drawing(self_closing.to_string(), &anchor);
            let doc = roxmltree::Document::parse(&expanded).expect("expanded self-closing wsDr must be valid XML");
            assert_eq!(doc.root_element().tag_name().name(), "wsDr");
            assert!(
                doc.descendants().any(|n| n.is_element() && n.tag_name().name() == "pic"),
                "picture missing in expanded drawing: {expanded}"
            );
        }
    }
}
