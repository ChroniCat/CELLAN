//! VBA 宏保留：我们不执行宏，但打开/保存 .xlsm 时不能把它弄丢。
//!
//! umya 写出的永远是普通 xlsx（没有 vbaProject.bin、workbook 的 content type 也变回
//! 非宏版本）。所以保存后用这里把宏部件塞回去，并把内容类型与关系补上。

use anyhow::Result;
use std::path::Path;

const VBA_PART: &str = "xl/vbaProject.bin";
const VBA_TYPE: &str = "application/vnd.ms-office.vbaProject";
const MACRO_WORKBOOK: &str = "application/vnd.ms-excel.sheet.macroEnabled.main+xml";
const PLAIN_WORKBOOK: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml";
const VBA_REL: &str = "http://schemas.microsoft.com/office/2006/relationships/vbaProject";

/// 只读取原包部件，供 OOXML 保存时逐字节保留，不能把二进制工程转作此用途。
pub(crate) fn ooxml_vba(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    crate::fixups::read_zip_part_limited(&mut zip, VBA_PART, crate::fixups::MAX_SHEET_PART_BYTES)
}

/// 查看和导出使用同一只读工程格式。BIFF8 工程只复制指定子存储的内容。
pub fn read_vba(path: &Path) -> Option<Vec<u8>> {
    ooxml_vba(path).or_else(|| read_binary_project(path).ok())
}

fn read_binary_project(path: &Path) -> Result<Vec<u8>> {
    use std::io::Cursor;
    let mut src = cfb::open(path)?;
    let root = src.walk().find(|e| e.is_storage()
        && e.name().eq_ignore_ascii_case("_VBA_PROJECT_CUR")
        && e.path().parent() == Some(Path::new("/")))
        .map(|e| e.path().to_path_buf()).ok_or_else(|| anyhow::anyhow!("工作簿不含 VBA 工程"))?;
    let mut out = cfb::CompoundFile::create(Cursor::new(Vec::new()))?;
    let mut size = 0u64;
    let mut streams = Vec::new();
    for entry in src.walk_storage(&root)? {
        let rel = entry.path().strip_prefix(&root)?;
        if rel.as_os_str().is_empty() { continue; }
        let dest = Path::new("/").join(rel);
        if entry.is_storage() {
            out.create_storage_all(&dest)?;
        } else if entry.is_stream() {
            size = size.saturating_add(entry.len());
            anyhow::ensure!(size <= crate::fixups::MAX_SHEET_PART_BYTES, "VBA 工程数据过大");
            streams.push((entry.path().to_path_buf(), dest, entry.len()));
        }
    }
    anyhow::ensure!(!streams.is_empty(), "VBA 工程没有可读取的数据");
    for (source, dest, size) in streams {
        let mut input = src.open_stream(source)?;
        let mut output = out.create_stream(dest)?;
        anyhow::ensure!(std::io::copy(&mut input, &mut output)? == size, "VBA 工程流不完整");
    }
    out.flush()?;
    Ok(out.into_inner().into_inner())
}

pub(crate) fn binary_project(path: &Path) -> bool {
    crate::crypto::has_magic(path, &[0xD0, 0xCF, 0x11, 0xE0])
        && crate::xls_read::has_vba_project(path).unwrap_or(false)
}

/// 保存后把宏塞回文件
pub fn restore_vba(path: &Path, vba: &[u8]) -> Result<()> {
    use crate::package_rels as rels;
    // 1) 补内容类型与关系
    let linked = rels::ensure_type(&rels::require(path, rels::WORKBOOK)?, "vbaProject", |id| {
        rels::Rel::new(id, VBA_REL, "vbaProject.bin")
    })?;
    crate::patch::rewrite_zip_where(path, |name| matches!(name, "[Content_Types].xml" | rels::WORKBOOK), |name, buf| {
        if name == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                let mut x = xml;
                if !x.contains("vbaProject.bin") {
                    x = x.replace(
                        "</Types>",
                        &format!("<Override PartName=\"/{VBA_PART}\" ContentType=\"{VBA_TYPE}\"/></Types>"),
                    );
                }
                // workbook 的类型要改成 macroEnabled，否则 Excel 认为宏没启用
                for old in [
                    PLAIN_WORKBOOK,
                    "application/vnd.ms-excel.template.macroEnabled.main+xml",
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml",
                ] {
                    x = x.replace(old, MACRO_WORKBOOK);
                }
                return x.into_bytes();
            }
        }
        if name == rels::WORKBOOK {
            return linked.clone().map_or(buf, String::into_bytes);
        }
        buf
    })?;
    // 2) 追加部件本体
    crate::patch::append_entry(path, VBA_PART, vba)?;
    Ok(())
}

/// 文件里是否含宏
pub fn has_macros(path: &Path) -> bool {
    std::fs::File::open(path).ok().and_then(|f| zip::ZipArchive::new(f).ok())
        .is_some_and(|zip| zip.index_for_name(VBA_PART).is_some())
        || binary_project(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_xlsm(path: &Path) {
        // 造一个带「宏部件」的最小 xlsm：xlsx 结构 + vbaProject.bin
        let wb = crate::model::Workbook::new_blank();
        let tmp = path.with_extension("xlsx");
        crate::xlsx::save(&tmp, &wb).unwrap();
        crate::patch::append_entry(&tmp, VBA_PART, b"\x00fake vba".as_slice()).unwrap();
        // 补内容类型
        crate::patch::rewrite_zip(&tmp, |name, buf| {
            if name == "[Content_Types].xml" {
                if let Ok(xml) = String::from_utf8(buf.clone()) {
                    let x = xml
                        .replace(
                            "</Types>",
                            &format!("<Override PartName=\"/{VBA_PART}\" ContentType=\"{VBA_TYPE}\"/></Types>"),
                        )
                        .replace(PLAIN_WORKBOOK, MACRO_WORKBOOK);
                    return x.into_bytes();
                }
            }
            if name == "xl/_rels/workbook.xml.rels" {
                if let Ok(xml) = String::from_utf8(buf.clone()) {
                    let add = format!(
                        "<Relationship Id=\"rIdVba1\" Type=\"{VBA_REL}\" Target=\"vbaProject.bin\"/>"
                    );
                    return xml.replace("</Relationships>", &format!("{add}</Relationships>")).into_bytes();
                }
            }
            buf
        })
        .unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    #[test]
    fn detects_and_restores_vba() {
        let dir = std::env::temp_dir();
        let p = dir.join(format!("vba_test_{}.xlsm", std::process::id()));
        let _ = std::fs::remove_file(&p);
        make_xlsm(&p);
        assert!(has_macros(&p), "应检测到宏");

        // 模拟一次保存（会把宏丢掉）
        let mut wb = crate::xlsx::load(&p).expect("读入");
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell { value: crate::model::Value::Number(42.0), formula: None },
        );
        let vba = read_vba(&p).expect("读到宏");
        crate::xlsx::save(&p, &wb).expect("保存");
        restore_vba(&p, &vba).expect("恢复宏");

        assert!(has_macros(&p), "保存后宏应还在");
        let back = crate::xlsx::load(&p).expect("再读");
        assert_eq!(back.sheet(0).get(0, 0).unwrap().value.display(), "42");
        let _ = std::fs::remove_file(&p);
    }
}
