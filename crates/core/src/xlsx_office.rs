//! Keep the normalized source private and verify changes against the provider's native re-open.
use super::*;
use crate::office_compat::{self as office, Source};
use std::sync::Arc;

pub(super) fn load(
    path: &Path,
    raw: &Workbook,
    ctrl: Option<Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    let format = office::format(path).context("不支持的原生格式")?;
    office::check_model(raw)?;
    let directory = Arc::new(private_workbook_dir()?);
    let input = directory
        .path()
        .join("input")
        .with_extension(path.extension().unwrap_or_default());
    std::fs::copy(path, &input)?;
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(&input)?.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            std::fs::set_permissions(&input, permissions)?;
        }
    }
    let digest = binary::native::digest(&input)?;
    office::inspect(&input)?;
    let normalized = directory.path().join("source.xlsx");
    office::convert(
        &input,
        &normalized,
        None,
        format,
        51,
        "",
        raw.calc_manual,
        ctrl.as_deref(),
    )?;
    let (mut wb, diag) = load_rust(&normalized, ctrl)?;
    anyhow::ensure!(
        !diag.has_fatal(),
        "中间工作簿无法完整读取：{}",
        diag.summary()
    );
    anyhow::ensure!(
        binary::native::digest(path)? == digest,
        "打开期间来源已变化，请重新打开"
    );
    office::check_model(&wb)?;
    std::fs::remove_file(input)?;
    wb.path = Some(path.to_path_buf());
    wb.office_source = Some(Arc::new(Source {
        original_digest: digest,
        simple_biff_source: format == 56
            && !raw.load_incomplete
            && crate::xls_write::lossy_features(raw).is_empty(),
        password_mode: None,
        normalized,
        _directory: directory,
    }));
    Ok((wb, diag))
}

pub(super) fn uses_provider(wb: &Workbook, target: &Path) -> bool {
    let Some(fmt) = office::format(target) else {
        return false;
    };
    if !office::enabled() || wb.load_incomplete {
        return false;
    }
    if let Some(source) = &wb.office_source {
        if fmt == 56
            && source.simple_biff_source
            && source.password_mode.is_some()
            && wb.names.is_empty()
            && crate::xls_write::lossy_features(wb).is_empty()
        {
            return false;
        }
        return true;
    }
    if wb
        .path
        .as_deref()
        .is_some_and(|p| office::format(p).is_some() && same_file(p, target))
    {
        return false;
    }
    fmt != 56
        || !crate::xls_write::lossy_features(wb).is_empty()
        || !wb.names.is_empty()
        || !wb.links.is_empty()
        || !wb.sources.is_empty()
        || !wb.external_pivots.is_empty()
}

// Excel assigns a fresh revision UID to a hyperlink when exporting the BIFF
// representation to OOXML. All navigation, tooltip and range fields remain significant.
fn equivalent_link(a: &crate::hyperlinks::Hyperlink, b: &crate::hyperlinks::Hyperlink) -> bool {
    let without_revision = |link: &crate::hyperlinks::Hyperlink| {
        let mut link = link.clone();
        let prefix = link.attributes.iter().find_map(|(name, value)| {
            (value == "http://schemas.microsoft.com/office/spreadsheetml/2014/revision")
                .then(|| name.strip_prefix("xmlns:"))
                .flatten()
                .map(str::to_owned)
        });
        if let Some(prefix) = prefix {
            link.attributes.retain(|(name, _)| {
                name != &format!("{prefix}:uid") && name != &format!("xmlns:{prefix}")
            });
        }
        link.attributes.sort();
        link
    };
    without_revision(a) == without_revision(b)
}

fn verify_cells(expected: &Workbook, actual: &Workbook) -> Result<()> {
    anyhow::ensure!(
        expected.sheets.len() == actual.sheets.len()
            && expected.protection == actual.protection
            && expected.date_system == actual.date_system,
        "原生复开工作表数不一致"
    );
    for (a, b) in expected.sheets.iter().zip(&actual.sheets) {
        anyhow::ensure!(
            a.name == b.name
                && a.hidden == b.hidden
                && a.very_hidden == b.very_hidden
                && a.freeze == b.freeze,
            "原生复开工作表或冻结状态改变：{}",
            a.name
        );
        anyhow::ensure!(
            a.hidden_rows.iter().eq(b.hidden_rows.iter())
                && a.hidden_cols.iter().eq(b.hidden_cols.iter())
                && a.hidden_rows_user.iter().eq(b.hidden_rows_user.iter()),
            "原生复开隐藏行列改变：{}",
            a.name
        );
        anyhow::ensure!(
            a.iter().count() == b.iter().count(),
            "原生复开单元格数量改变：{}",
            a.name
        );
        for (pos, av) in a.iter() {
            let other = b.get(pos.row, pos.col);
            anyhow::ensure!(
                other.is_some_and(|v| av.same_input(&v)),
                "原生复开单元格内容或公式改变：{} R{}C{}",
                a.name,
                pos.row + 1,
                pos.col + 1
            );
        }
        anyhow::ensure!(
            a.notes == b.notes
                && a.charts.len() == b.charts.len()
                && a.dv == b.dv
                && a.hyperlinks.len() == b.hyperlinks.len()
                && a.hyperlinks.iter().all(|(key, link)| b
                    .hyperlinks
                    .get(key)
                    .is_some_and(|other| equivalent_link(link, other)))
                && a.filter == b.filter
                && a.cf.blocks == b.cf.blocks
                && a.merges == b.merges
                && a.protection == b.protection
                && a.rich == b.rich,
            "原生复开工作表对象属性改变：{}",
            a.name
        );
        for (pos, _, style) in a.iter_with_styles() {
            let Some(id) = style else { continue };
            let old = expected.styles.get(id);
            let new = actual.styles.get(b.style_of(pos.row, pos.col));
            anyhow::ensure!(
                old == new,
                "原生复开格式改变：{} R{}C{}",
                a.name,
                pos.row + 1,
                pos.col + 1
            );
        }
    }
    Ok(())
}

pub(super) fn stage(path: &Path, wb: &Workbook) -> Result<SaveReceipt> {
    let format = office::format(path).context("不支持的原生格式")?;
    office::check_model(wb)?;
    let directory = Arc::new(private_workbook_dir()?);
    let normalized = directory.path().join("edited.xlsx");
    let output = directory
        .path()
        .join("output")
        .with_extension(path.extension().unwrap_or_default());
    let echo = directory.path().join("reopened.xlsx");
    let mut copy = wb.clone();
    if let Some(source) = &wb.office_source {
        copy.path = Some(source.normalized.clone());
    } else if let Some(base) = wb
        .path
        .as_deref()
        .filter(|p| p.exists() && crate::crypto::has_magic(p, b"PK"))
    {
        office::inspect(base)?;
    }
    copy.office_source = None;
    if copy.source_encryption.is_some() && wb.office_source.is_none() {
        anyhow::bail!("请先另存已验证的 XLSX 副本再转换此加密底稿");
    }
    copy.encryption = None;
    copy.source_encryption = None;
    copy.xlsb_source = None;
    copy.biff8_source = None;
    let mut receipt = write_ooxml_with_cache(&normalized, &mut Cow::Owned(copy), None, None)?;
    office::inspect(&normalized)?;
    let (expected, diag) = load_rust(&normalized, None)?;
    anyhow::ensure!(!diag.has_fatal(), "暂存模型含读取错误");
    let password = wb
        .encryption
        .as_ref()
        .map(|e| e.password.as_str())
        .unwrap_or_default();
    office::convert(
        &normalized,
        &output,
        Some(&echo),
        format,
        format,
        password,
        wb.calc_manual,
        None,
    )?;
    let (actual, diag) = load_rust(&echo, None)?;
    anyhow::ensure!(!diag.has_fatal(), "原生复开模型无法完整读取");
    verify_cells(&expected, &actual)?;
    let actual_cipher = if format == 56 {
        crate::crypto::biff::password_mode(&output)?
    } else {
        None
    };
    if format == 56 {
        let source = wb.office_source.as_ref().and_then(|s| s.password_mode);
        crate::crypto::biff::verify_native_cipher(source, actual_cipher)?;
    }
    if !password.is_empty() {
        crate::crypto::verify_password(&output, password)?;
    }
    std::fs::copy(&output, path)?;
    receipt.office_source = Some(Arc::new(Source {
        original_digest: binary::native::digest(&output)?,
        simple_biff_source: false,
        password_mode: actual_cipher,
        normalized,
        _directory: directory,
    }));
    std::fs::remove_file(output)?;
    std::fs::remove_file(echo)?;
    receipt.source_encryption = wb.encryption.clone();
    Ok(receipt)
}

pub(super) fn simple_biff_receipt(path: &Path, wb: &Workbook) -> Result<SaveReceipt> {
    let mut receipt = SaveReceipt {
        source_encryption: wb.encryption.clone(),
        cleared_audit: true,
        ..Default::default()
    };
    if let Some(source) = &wb.office_source {
        let directory = Arc::new(private_workbook_dir()?);
        let normalized = directory.path().join("edited.xlsx");
        let mut copy = wb.clone();
        copy.path = Some(source.normalized.clone());
        copy.office_source = None;
        copy.source_encryption = None;
        copy.encryption = None;
        receipt = write_ooxml_with_cache(&normalized, &mut Cow::Owned(copy), None, None)?;
        receipt.office_source = Some(Arc::new(Source {
            original_digest: binary::native::digest(path)?,
            normalized,
            simple_biff_source: true,
            password_mode: crate::crypto::biff::password_mode(path)?,
            _directory: directory,
        }));
        receipt.source_encryption = wb.encryption.clone();
        receipt.cleared_audit = true;
    }
    Ok(receipt)
}
