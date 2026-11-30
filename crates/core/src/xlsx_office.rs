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
    office::check_project_model(raw, raw.has_vba)?;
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
    let wps_origin = office::has_wps_extension(&input);
    let attachments = office::attachments::prepare(&input, &directory, format, raw.has_vba)?;
    office::inspect_project(&input, raw.has_vba)?;
    let normalized = directory.path().join(if raw.has_vba {
        "source.xlsm"
    } else {
        "source.xlsx"
    });
    office::convert(
        &input,
        &normalized,
        None,
        format,
        if raw.has_vba { 52 } else { 51 },
        "",
        raw.calc_manual,
        raw.has_vba,
        wps_origin,
        ctrl.as_deref(),
    )?;
    let (mut wb, mut diag) = load_rust(&normalized, ctrl)?;
    anyhow::ensure!(
        !diag.has_fatal(),
        "中间工作簿无法完整读取：{}",
        diag.summary()
    );
    anyhow::ensure!(
        binary::native::digest(path)? == digest,
        "打开期间来源已变化，请重新打开"
    );
    office::check_project_model(&wb, raw.has_vba)?;
    if let Some(parts) = &attachments {
        diag.push(
            None,
            "Workbook",
            "原生格式附属部件",
            format!(
                "已保留 {}。专有部件内的地址不随行列移动。",
                parts.description()?
            ),
            false,
        );
    }
    std::fs::remove_file(input)?;
    wb.path = Some(path.to_path_buf());
    wb.office_source = Some(Arc::new(Source {
        original_digest: digest,
        attachments: attachments.clone(),
        simple_biff_source: attachments.is_none()
            && format == 56
            && !raw.load_incomplete
            && crate::xls_write::lossy_features(raw).is_empty(),
        wps_origin,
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

fn resolved_rich_run(
    run: &crate::richtext::RichRun,
    style: &crate::style::CellStyle,
) -> crate::richtext::RichRun {
    let mut out = run.clone();
    if run.is_plain() {
        // OOXML omits <rPr> on a run that inherits the cell's base font; WPS
        // materializes those inherited attributes on .xlsx -> .et -> .xlsx roundtrips.
        out.bold = style.bold;
        out.italic = style.italic;
        out.underline = style.underline || style.double_underline || style.accounting_underline;
        out.strikethrough = style.strikethrough;
        out.vert_align = style.vert_align;
    }
    if out.color.is_none() {
        out.color = Some(style.color);
    }
    if out.size.is_none() {
        out.size = Some(style.size);
    }
    if out.font.is_none() {
        out.font = Some(style.font.clone());
    }
    out
}

fn equivalent_rich_maps(
    expected: &Workbook,
    a: &crate::model::Sheet,
    actual: &Workbook,
    b: &crate::model::Sheet,
) -> bool {
    if a.rich.len() != b.rich.len() {
        return false;
    }
    a.rich.iter().all(|(&(r, c), runs_a)| {
        let Some(runs_b) = b.rich.get(&(r, c)) else {
            return false;
        };
        if runs_a.len() != runs_b.len() {
            return false;
        }
        let style_a = expected.styles.get(a.style_of(r, c));
        let style_b = actual.styles.get(b.style_of(r, c));
        runs_a
            .iter()
            .zip(runs_b)
            .all(|(ra, rb)| resolved_rich_run(ra, style_a) == resolved_rich_run(rb, style_b))
    })
}

fn normalize_number_format(fmt: &str) -> String {
    let mut out = String::with_capacity(fmt.len());
    let mut chars = fmt.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if ch == '"' {
            in_quotes = !in_quotes;
            out.push(ch);
        } else if !in_quotes && ch == '\\' {
            if let Some(&next) = chars.peek() {
                // WPS escapes literal punctuation like `-` as `\-` when roundtripping BIFF8.
                if matches!(next, '-' | '+' | ' ' | '(' | ')' | '/' | ':' | '$') {
                    out.push(chars.next().unwrap());
                    continue;
                }
            }
            out.push(ch);
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn equivalent_style(a: &crate::style::CellStyle, b: &crate::style::CellStyle) -> bool {
    if a == b {
        return true;
    }
    let mut na = a.clone();
    let mut nb = b.clone();
    na.format = normalize_number_format(&a.format);
    nb.format = normalize_number_format(&b.format);
    na == nb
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
                && equivalent_rich_maps(expected, a, actual, b),
            "原生复开工作表对象属性改变：{}",
            a.name
        );
        for (pos, _, style) in a.iter_with_styles() {
            let Some(id) = style else { continue };
            let old = expected.styles.get(id);
            let new = actual.styles.get(b.style_of(pos.row, pos.col));
            anyhow::ensure!(
                equivalent_style(old, new),
                "原生复开格式改变：{} R{}C{}",
                a.name,
                pos.row + 1,
                pos.col + 1
            );
        }
    }
    Ok(())
}

fn vba_bindings(path: &Path) -> Result<std::collections::BTreeMap<String, Option<String>>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let parts: Vec<_> = zip
        .file_names()
        .filter(|n| {
            *n == "xl/workbook.xml"
                || (n.starts_with("xl/worksheets/")
                    && !n["xl/worksheets/".len()..].contains('/')
                    && n.ends_with(".xml"))
        })
        .map(str::to_owned)
        .collect();
    let mut bindings = std::collections::BTreeMap::new();
    for part in parts {
        // The code name lives in the early worksheet properties, before sheetData.
        let mut xml = quick_xml::Reader::from_reader(std::io::BufReader::new(zip.by_name(&part)?));
        let mut buf = Vec::new();
        let value = loop {
            match xml.read_event_into(&mut buf)? {
                quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e) => {
                    match e.local_name().as_ref() {
                        "workbookPr" | "sheetPr" => {
                            break e
                                .try_get_attribute("codeName")?
                                .map(|a| {
                                    a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                        .map(|v| v.into_owned())
                                })
                                .transpose()?;
                        }
                        "sheetData" | "sheets" => break None,
                        _ => {}
                    }
                }
                quick_xml::events::Event::Eof => break None,
                _ => {}
            }
            buf.clear();
        };
        bindings.insert(part, value);
    }
    Ok(bindings)
}

pub(super) fn stage(path: &Path, wb: &Workbook) -> Result<SaveReceipt> {
    let format = office::format(path).context("不支持的原生格式")?;
    office::check_model(wb)?;
    let directory = Arc::new(private_workbook_dir()?);
    let attachments = wb
        .office_source
        .as_ref()
        .and_then(|s| s.attachments.clone());
    if let Some(original) = &attachments {
        anyhow::ensure!(
            original.same_format(format),
            "此副本含原格式私有部件，请选择原文件格式"
        );
    }
    if attachments.is_some() {
        let source = wb
            .office_source
            .as_ref()
            .context("缺少原格式工作簿的来源")?;
        let (baseline, diag) = load_rust(&source.normalized, None)?;
        anyhow::ensure!(!diag.has_fatal(), "无法验证原工作簿保护");
        if let Some(protection) = &baseline.protection {
            anyhow::ensure!(
                wb.protection.as_ref() == Some(protection),
                "不能在附属部件写回时移除或更改工作簿保护"
            );
            if protection.lock_structure {
                anyhow::ensure!(
                    baseline
                        .sheets
                        .iter()
                        .map(|s| (&s.name, s.visibility()))
                        .eq(wb.sheets.iter().map(|s| (&s.name, s.visibility()))),
                    "工作簿结构受保护"
                );
            }
        }
        for before in baseline
            .sheets
            .iter()
            .filter(|s| s.protection.as_ref().is_some_and(|p| p.sheet))
        {
            let after = wb
                .sheets
                .iter()
                .find(|s| s.name == before.name)
                .context("不能删除或重命名受保护的工作表")?;
            anyhow::ensure!(
                biff8::same_sheet_metadata(before, after)
                    && before.len() == after.len()
                    && before
                        .iter()
                        .all(|(p, c)| after.get(p.row, p.col).is_some_and(|v| v.same_input(&c))),
                "工作表「{}」受保护",
                before.name
            );
        }
    }
    let normalized = directory.path().join(if wb.has_vba {
        "edited.xlsm"
    } else {
        "edited.xlsx"
    });
    let output = directory
        .path()
        .join("output")
        .with_extension(path.extension().unwrap_or_default());
    let echo = directory.path().join(if wb.has_vba {
        "reopened.xlsm"
    } else {
        "reopened.xlsx"
    });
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
    office::inspect_project(&normalized, wb.has_vba)?;
    if wb.has_vba {
        let before = wb.office_source.as_ref().context("缺少 VBA 工作簿的来源")?;
        anyhow::ensure!(
            vba_bindings(&before.normalized)? == vba_bindings(&normalized)?,
            "VBA 工程所绑定的工作簿或工作表 CodeName 发生变化"
        );
    }
    let (expected, diag) = load_rust(&normalized, None)?;
    anyhow::ensure!(!diag.has_fatal(), "暂存模型含读取错误");
    let password = wb
        .encryption
        .as_ref()
        .map(|e| e.password.as_str())
        .unwrap_or_default();
    let wps_origin = wb
        .office_source
        .as_ref()
        .is_some_and(|s| s.wps_origin);
    office::convert(
        &normalized,
        &output,
        Some(&echo),
        format,
        format,
        if format == 50 { "" } else { password },
        wb.calc_manual,
        wb.has_vba,
        wps_origin,
        None,
    )?;
    // WPS keeps the native workbook's open password on this verification copy
    // even when SaveAs explicitly requests an empty password.
    if crate::crypto::needs_password(&echo) {
        let plain = crate::crypto::decrypt(&echo, password).context("解密原生复开验证副本失败")?;
        std::fs::write(&echo, plain)?;
    }
    let (actual, diag) = load_rust(&echo, None)?;
    anyhow::ensure!(!diag.has_fatal(), "原生复开模型无法完整读取");
    verify_cells(&expected, &actual)?;
    let biff_password = matches!(format, 56 | 65521 | 65522);
    let actual_cipher = if biff_password {
        crate::crypto::biff::password_mode(&output)?
    } else {
        None
    };
    if biff_password {
        let source = wb.office_source.as_ref().and_then(|s| s.password_mode);
        crate::crypto::biff::verify_native_cipher(source, actual_cipher)?;
    }
    if let Some(original) = &attachments {
        original.restore(&output)?;
    }
    if format == 50
        && let Some(key) = &wb.encryption
    {
        // The XLSB attachment graph lives inside the OPC package. Encrypt only
        // after restoring its relationships, declarations, project and payloads.
        let plain = std::fs::read(&output)?;
        crate::crypto::encrypt(&output, &plain, key)?;
        anyhow::ensure!(
            crate::crypto::decrypt(&output, &key.password)? == plain,
            "加密后的 XLSB 包与已核验的原格式内容不一致"
        );
    } else if !password.is_empty() {
        anyhow::ensure!(
            actual_cipher.is_some(),
            "原生工作簿未以可验证的打开密码加密"
        );
        // Verify the assembled native document, including the actual FILEPASS /
        // Workbook stream written into the original compound container.
        crate::crypto::verify_password(&output, password)?;
    }
    std::fs::copy(&output, path)?;
    receipt.office_source = Some(Arc::new(Source {
        original_digest: binary::native::digest(&output)?,
        attachments,
        simple_biff_source: false,
        wps_origin,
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
            attachments: None,
            simple_biff_source: true,
            wps_origin: source.wps_origin,
            password_mode: crate::crypto::biff::password_mode(path)?,
            _directory: directory,
        }));
        receipt.source_encryption = wb.encryption.clone();
        receipt.cleared_audit = true;
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{richtext::RichRun, style::CellStyle};

    #[test]
    fn equivalent_rich_maps_matches_inherited_run0_and_rejects_real_diffs() {
        let mut expected = Workbook::new_blank();
        let mut actual = Workbook::new_blank();
        let mut base = CellStyle::default();
        base.bold = true;
        base.size = 11.0;
        base.font = "宋体".into();
        base.color = [0x11, 0x22, 0x33];
        let sid_a = expected.styles.intern(base.clone());
        let sid_b = actual.styles.intern(base.clone());
        expected.sheet_mut(0).set_style(0, 0, sid_a);
        actual.sheet_mut(0).set_style(0, 0, sid_b);

        // Expected run 0 omits <rPr> (inherits base font), actual materializes it.
        expected.sheet_mut(0).rich.insert(
            (0, 0),
            vec![
                RichRun::plain("合并"),
                RichRun {
                    color: Some([0xFF, 0x00, 0x00]),
                    ..RichRun::plain("标题")
                },
            ],
        );
        actual.sheet_mut(0).rich.insert(
            (0, 0),
            vec![
                RichRun {
                    bold: true,
                    size: Some(11.0),
                    font: Some("宋体".into()),
                    color: Some([0x11, 0x22, 0x33]),
                    ..RichRun::plain("合并")
                },
                RichRun {
                    color: Some([0xFF, 0x00, 0x00]),
                    size: Some(11.0),
                    font: Some("宋体".into()),
                    ..RichRun::plain("标题")
                },
            ],
        );
        assert!(equivalent_rich_maps(
            &expected,
            expected.sheet(0),
            &actual,
            actual.sheet(0),
        ));

        // Actual color change must fail.
        actual.sheet_mut(0).rich.get_mut(&(0, 0)).unwrap()[0].color = Some([0x00, 0xFF, 0x00]);
        assert!(!equivalent_rich_maps(
            &expected,
            expected.sheet(0),
            &actual,
            actual.sheet(0),
        ));
    }

    #[test]
    fn equivalent_style_normalizes_wps_escaped_number_format_punctuation() {
        let mut a = CellStyle::default();
        let mut b = CellStyle::default();
        a.format = r#"yyyy"年"m"月"d"日";-;-;@"#.into();
        b.format = r#"yyyy"年"m"月"d"日";\-;\-;@"#.into();
        assert!(equivalent_style(&a, &b));

        // Real format changes must not match.
        b.format = r#"yyyy"年"m"月"d"日";0.00;\-;@"#.into();
        assert!(!equivalent_style(&a, &b));

        // Escapes inside quoted literals are preserved verbatim.
        a.format = r#""a-b"0"#.into();
        b.format = r#""a\-b"0"#.into();
        assert!(!equivalent_style(&a, &b));

        // Non-punctuation escapes like \0 vs 0 must not match.
        a.format = "0".into();
        b.format = r"\0".into();
        assert!(!equivalent_style(&a, &b));
    }
}
