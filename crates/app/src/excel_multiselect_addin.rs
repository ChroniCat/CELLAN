//! Export the optional Excel add-in for explicit installation by the user.
use anyhow::{Context, Result};
use std::path::PathBuf;

pub(super) fn export() -> Result<Option<PathBuf>> {
    let Some(folder) = rfd::FileDialog::new()
        .set_title("选择 Excel 多选加载项的导出目录")
        .pick_folder()
    else {
        return Ok(None);
    };
    let mut ordinal = 1;
    let out = loop {
        let name = if ordinal == 1 {
            "CELLAN Excel 多选加载项".to_string()
        } else {
            format!("CELLAN Excel 多选加载项 ({ordinal})")
        };
        let path = folder.join(name);
        match std::fs::create_dir(&path) {
            Ok(()) => break path,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => ordinal += 1,
            Err(e) => return Err(e.into()),
        }
    };
    let files = [
        (
            "install.ps1",
            include_str!("../../../tools/excel-multiselect/install.ps1"),
        ),
        (
            "CellanExcelMultiSelect.cs",
            include_str!("../../../tools/excel-multiselect/CellanExcelMultiSelect.cs"),
        ),
        (
            "README.md",
            include_str!("../../../tools/excel-multiselect/README.md"),
        ),
    ];
    for (i, (name, body)) in files.iter().enumerate() {
        if let Err(e) = std::fs::write(out.join(name), body) {
            for (created, _) in &files[..=i] {
                let _ = std::fs::remove_file(out.join(created));
            }
            let _ = std::fs::remove_dir(&out);
            return Err(e).context("导出 Excel 加载项时写入失败");
        }
    }
    Ok(Some(out))
}
