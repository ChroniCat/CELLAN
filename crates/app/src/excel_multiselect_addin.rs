//! Export the optional Excel add-in for explicit installation by the user.
use anyhow::Result;
use std::path::PathBuf;

pub(super) fn export() -> Result<Option<PathBuf>> {
    let Some(folder) = crate::native_dialog::FileDialog::new()
        .set_title("选择 Excel 多选加载项的导出目录")
        .pick_folder()
    else {
        return Ok(None);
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
    let out = sheetcore::xlsx::export_folder(&folder, "CELLAN Excel 多选加载项", 2, |stage| {
        for (name, body) in files {
            std::fs::write(stage.join(name), body)?;
        }
        Ok(())
    })?;
    Ok(Some(out))
}
