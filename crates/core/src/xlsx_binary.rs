#[path = "xlsb_format.rs"]
mod format;
#[path = "xlsb_native.rs"]
pub(super) mod native;
use super::*;
use calamine::{SheetType, SheetVisible, Sheets, Xlsb};

pub(super) fn load_xlsb(
    path: &Path,
    has_vba: bool,
    control: Option<&LoadControl>,
) -> Result<(Workbook, LoadDiag)> {
    let source_digest = native::digest(path)?;
    let book: Xlsb<_> = calamine::open_workbook(path)?;
    let mut wb = Workbook::new_blank();
    wb.path = Some(path.to_owned());
    wb.date_system = if book.has_1904_epoch() {
        DateSystem::D1904
    } else {
        DateSystem::D1900
    };
    wb.has_vba = has_vba;
    wb.sheets.clear();
    let mut diag = LoadDiag::default();
    let sheets = book.sheets_metadata().to_vec();
    let mut reader = Sheets::Xlsb(book);
    for meta in sheets {
        if control.is_some_and(LoadControl::is_cancelled) {
            anyhow::bail!(LOAD_CANCELLED_ERR);
        }
        if meta.typ != SheetType::WorkSheet {
            continue;
        }
        let mut sh = Sheet::new(meta.name);
        sh.loading = true;
        load_legacy_sheet(
            &mut reader,
            &mut sh,
            &mut wb.styles,
            wb.date_system,
            &mut diag,
        );
        sh.loading = false;
        sh.edited = false;
        sh.hidden = meta.visible != SheetVisible::Visible;
        sh.very_hidden = meta.visible == SheetVisible::VeryHidden;
        wb.sheets.push(sh);
    }
    anyhow::ensure!(!wb.sheets.is_empty(), "XLSB 文件没有可导入的工作表");
    format::apply(path, &mut wb)?;
    anyhow::ensure!(
        native::digest(path)? == source_digest,
        "正在读取时 XLSB 文件被其他进程修改"
    );
    wb.xlsb_source = Some(source_digest);
    diag.push(None, "xl/workbook.bin", "XLSB 兼容导入", "已导入单元格、可解析的公式、常用样式、合并区域、行列尺寸和工作表可见性。可原位保存符合条件的原有数值、布尔值与纯文本编辑。其他改动请另存 XLSX，复杂填充、对象和保护设置可能不能完整转换。".into(), true);
    wb.load_incomplete = true;
    Ok((wb, diag))
}

/// BIFF records that the native XLS writer cannot reproduce from the grid.
/// Check the actual record headers so loss is still detected when the reader
/// never instantiated the object in the workbook model.
pub(super) fn diagnose_biff(stream: &[u8], diag: &mut LoadDiag) {
    let mut missing = std::collections::BTreeSet::new();
    let mut at = 0;
    while let Some(header) = stream.get(at..at + 4) {
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        at += 4;
        if at + len > stream.len() {
            break;
        }
        let item = match id {
            0x1b0 | 0x1b1 | 0x879 | 0x87a => Some("条件格式"),
            0x1b2 | 0x1be => Some("数据验证"),
            0xec | 0x5d => Some("图形、图表或嵌入对象"),
            0x1c => Some("批注"),
            0xb0 => Some("数据透视表"),
            0x9b | 0x9d | 0x9e | 0x87e => Some("筛选条件"),
            0x1b8 if crate::xls_hyperlink::decode(&stream[at..at + len]).is_none() => {
                Some("复杂超链接")
            }
            0x800 => Some("超链接提示文本"),
            0x18 => Some("定义名称"),
            _ => None,
        };
        if let Some(item) = item {
            missing.insert(item);
        }
        at += len;
    }
    if !missing.is_empty() {
        diag.push(
            None,
            "Workbook",
            "BIFF8 兼容导入",
            format!(
                "原文件包含{}，原生写入器无法完整重建这些记录。请另存副本。",
                missing.into_iter().collect::<Vec<_>>().join("、")
            ),
            true,
        );
    }
}

/// Protection records in Globals use the same IDs as worksheet records and end at the first EOF.
pub(super) fn read_access(stream: &[u8], wb: &mut Workbook) {
    let mut protection = crate::protection::WorkbookProtection {
        lock_structure: false,
        ..Default::default()
    };
    let mut at = 0;
    while let Some(header) = stream.get(at..at + 4) {
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        at += 4;
        let Some(body) = stream.get(at..at + len) else {
            break;
        };
        at += len;
        if id == 0xa {
            break;
        }
        let Some(first) = body.first_chunk::<2>().copied().map(u16::from_le_bytes) else {
            continue;
        };
        match id {
            0x12 => protection.lock_structure = first != 0,
            0x19 => protection.lock_windows = first != 0,
            0x13 => protection.legacy = (first != 0).then_some(first),
            0x5b if body.len() >= 6 => {
                let reservation = u16::from_le_bytes([body[2], body[3]]);
                let count = usize::from(u16::from_le_bytes([body[4], body[5]]));
                let user = if count == 0 {
                    String::new()
                } else if body.get(6).is_some_and(|v| v & 1 != 0) {
                    String::from_utf16_lossy(
                        &body
                            .get(7..7 + 2 * count)
                            .unwrap_or_default()
                            .chunks_exact(2)
                            .map(|u| u16::from_le_bytes([u[0], u[1]]))
                            .collect::<Vec<_>>(),
                    )
                } else {
                    body.get(7..7 + count)
                        .unwrap_or_default()
                        .iter()
                        .map(|&c| char::from(c))
                        .collect()
                };
                wb.file_sharing = Some(crate::file_sharing::FileSharing::new(
                    first != 0,
                    user,
                    (reservation != 0).then_some(reservation),
                ));
            }
            _ => {}
        }
    }
    wb.protection =
        (protection.lock_structure || protection.lock_windows || protection.has_password())
            .then_some(protection);
}
