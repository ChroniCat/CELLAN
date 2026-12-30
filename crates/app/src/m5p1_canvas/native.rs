#![cfg(test)]
//! 带 Excel“放置在单元格中”图片的合成文件，以及从保存后的部件逐层追到像素的核对。

use super::*;
use sheetcore::{fixups, model::cell_name};

pub(crate) const RED: [u8; 3] = [255, 0, 0];
pub(crate) const GREEN: [u8; 3] = [0, 255, 0];
pub(crate) const BLUE: [u8; 3] = [0, 0, 255];

pub(crate) fn png(rgb: [u8; 3]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(16, 16, image::Rgb(rgb))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn part(path: &Path, name: &str) -> String {
    String::from_utf8(xlsx::read_part(path, name).unwrap()).unwrap()
}

/// 给 `wb` 第一张表的若干格各放一张原生格内图，并写到 `path`。
pub(crate) fn save_with_pictures(path: &Path, wb: &mut Workbook, pictures: &[((u32, u32), [u8; 3])]) {
    for &((r, c), _) in pictures {
        let placeholder =
            Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None };
        wb.sheet_mut(0).set(r, c, placeholder);
    }
    xlsx::save_atomic(path, wb).unwrap();
    let mut sheet = part(path, "xl/worksheets/sheet1.xml");
    let n = pictures.len();
    let (mut parts, mut records, mut metas) = (Vec::new(), String::new(), String::new());
    let (mut values, mut rels, mut links, mut types) =
        (String::new(), String::new(), String::new(), String::new());
    let or = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    for (i, &((r, c), rgb)) in pictures.iter().enumerate() {
        let (id, at) = (i + 1, cell_name(r, c));
        let cell = format!(r#"<c r="{at}""#);
        assert!(sheet.contains(&cell));
        sheet = sheet.replace(&cell, &format!(r#"{cell} vm="{id}""#));
        records.push_str(&format!(r#"<bk><extLst><ext uri="{{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}}"><xlrd:rvb i="{i}"/></ext></extLst></bk>"#));
        metas.push_str(&format!(r#"<bk><rc t="1" v="{i}"/></bk>"#));
        values.push_str(&format!(r#"<rv s="0"><v>{i}</v><v>5</v></rv>"#));
        rels.push_str(&format!(r#"<rel r:id="rId{id}"/>"#));
        links.push_str(&format!(r#"<Relationship Id="rId{id}" Type="{or}/image" Target="../media/incell{id}.png"/>"#));
        types.push_str(&format!(r#"<Override PartName="/xl/media/incell{id}.png" ContentType="image/png"/>"#));
        parts.push((format!("xl/media/incell{id}.png"), png(rgb)));
    }
    let rd = "http://schemas.microsoft.com/office/spreadsheetml/2017/richdata";
    let ms = "http://schemas.microsoft.com/office/2017/06/relationships";
    let mut book_links = String::new();
    for (name, ty, rel, xml) in [
        (
            "metadata.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml",
            format!("{or}/sheetMetadata"),
            format!(r#"<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xlrd="{rd}"><metadataTypes count="1"><metadataType name="XLRICHVALUE" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1"/></metadataTypes><futureMetadata name="XLRICHVALUE" count="{n}">{records}</futureMetadata><valueMetadata count="{n}">{metas}</valueMetadata></metadata>"#),
        ),
        (
            "richData/rdrichvalue.xml",
            "application/vnd.ms-excel.rdrichvalue+xml",
            format!("{ms}/rdRichValue"),
            format!(r#"<rvData xmlns="{rd}" count="{n}">{values}</rvData>"#),
        ),
        (
            "richData/rdrichvaluestructure.xml",
            "application/vnd.ms-excel.rdrichvaluestructure+xml",
            format!("{ms}/rdRichValueStructure"),
            format!(r#"<rvStructures xmlns="{rd}" count="1"><s t="_localImage"><k n="_rvRel:LocalImageIdentifier" t="i"/><k n="CalcOrigin" t="i"/></s></rvStructures>"#),
        ),
        (
            "richData/rdRichValueTypes.xml",
            "application/vnd.ms-excel.rdrichvaluetypes+xml",
            format!("{ms}/rdRichValueTypes"),
            format!(r#"<rvTypesInfo xmlns="{rd}2"/>"#),
        ),
        (
            "richData/richValueRel.xml",
            "application/vnd.ms-excel.richvaluerel+xml",
            "http://schemas.microsoft.com/office/2022/10/relationships/richValueRel".to_owned(),
            format!(r#"<richValueRels xmlns="http://schemas.microsoft.com/office/spreadsheetml/2022/richvaluerel" xmlns:r="{or}">{rels}</richValueRels>"#),
        ),
    ] {
        book_links.push_str(&format!(r#"<Relationship Id="rIdPic{}" Type="{rel}" Target="{name}"/>"#, parts.len()));
        types.push_str(&format!(r#"<Override PartName="/xl/{name}" ContentType="{ty}"/>"#));
        parts.push((format!("xl/{name}"), xml.into_bytes()));
    }
    parts.push((
        "xl/richData/_rels/richValueRel.xml.rels".into(),
        format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{links}</Relationships>"#).into_bytes(),
    ));
    parts.push(("xl/worksheets/sheet1.xml".into(), sheet.into_bytes()));
    for (name, end, extra) in [
        ("xl/_rels/workbook.xml.rels", "</Relationships>", book_links),
        ("[Content_Types].xml", "</Types>", types),
    ] {
        parts.push((name.into(), part(path, name).replace(end, &(extra + end)).into_bytes()));
    }
    fixups::write_parts(path, &parts).unwrap();
}

/// `tag` 元素里名为 `name` 的属性。
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let tag = &tag[..tag.find('>')?];
    let from = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    tag[from..].split('"').next()
}

/// 文件中某格的格内图颜色：从单元格的 vm 经富值和关系追到媒体文件并解码。
pub(crate) fn picture_color(path: &Path, (r, c): (u32, u32)) -> Option<[u8; 3]> {
    let sheet = part(path, "xl/worksheets/sheet1.xml");
    let (_, cell) = sheet.split_once(&format!(r#"<c r="{}""#, cell_name(r, c)))?;
    let vm: usize = attr(&format!(" {cell}"), "vm")?.parse().unwrap();
    let meta = part(path, "xl/metadata.xml");
    let nth = |s: &str, open: &str, i: usize| s.split(open).nth(i + 1).map(str::to_owned);
    let values = meta.split("<valueMetadata").nth(1)?;
    let record: usize = attr(&nth(values, "<rc", vm - 1)?, "v")?.parse().unwrap();
    let future = meta.split("<futureMetadata").nth(1)?.split("</futureMetadata>").next()?;
    let value: usize = attr(&nth(future, "<xlrd:rvb", record)?, "i")?.parse().unwrap();
    let rich = nth(&part(path, "xl/richData/rdrichvalue.xml"), "<rv ", value)?;
    let rel: usize = rich.split("<v>").nth(1)?.split('<').next()?.parse().unwrap();
    let id = nth(&part(path, "xl/richData/richValueRel.xml"), "<rel", rel)?;
    let id = attr(&id, "r:id")?.to_owned();
    let links = part(path, "xl/richData/_rels/richValueRel.xml.rels");
    let link = links.split("<Relationship ").find(|l| attr(&format!(" {l}"), "Id") == Some(&*id))?;
    let link = format!(" {link}");
    let target = attr(&link, "Target").unwrap().trim_start_matches("../");
    let bytes = xlsx::read_part(path, &format!("xl/{target}")).unwrap();
    Some(image::load_from_memory(&bytes).unwrap().to_rgb8().get_pixel(0, 0).0)
}

#[test]
fn m5p1_native_picture_fixture_reads_back_its_own_colors() {
    let env = TestEnv::new("m5p1-native");
    let path = env.path("pictures.xlsx");
    let mut wb = Workbook::new_blank();
    save_with_pictures(&path, &mut wb, &[((0, 0), RED), ((1, 0), GREEN), ((4, 2), BLUE)]);
    let wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheet(0).rich_vm.len(), 3);
    let (copy, _) = reopen(&env, "copy", &wb);
    for file in [&path, &copy] {
        let seen = [(0, 0), (1, 0), (4, 2), (3, 3)].map(|at| picture_color(file, at));
        assert_eq!(seen, [Some(RED), Some(GREEN), Some(BLUE), None]);
    }
}
