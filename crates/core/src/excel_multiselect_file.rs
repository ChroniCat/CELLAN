//! Export a separate workbook whose validation lists work in Excel without an add-in.
use crate::{Workbook, crypto, dv, model::BasePackage, office_compat, xlsx};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

fn xml(zip: &mut zip::ZipArchive<File>, part: &str) -> Result<String> {
    let mut entry = zip.by_name(part).with_context(|| format!("缺少 {part}"))?;
    Ok(crate::fixups::read_zip_entry_string_limited(
        &mut entry,
        crate::fixups::MAX_META_PART_BYTES,
    )?)
}

// Preserve the VBA project, its relationships, and reachable project signatures
// byte-for-byte. Whole-workbook signatures cover the changed validation itself.
fn project_parts(path: &Path) -> Result<BTreeMap<String, [u8; 32]>> {
    use sha2::{Digest, Sha256};
    let mut zip = zip::ZipArchive::new(File::open(path)?)?;
    let types = xml(&mut zip, "[Content_Types].xml")?;
    let types = roxmltree::Document::parse(&types)?;
    ensure!(
        !types
            .descendants()
            .filter_map(|n| n.attribute("ContentType"))
            .any(|s| s.to_ascii_lowercase().contains("macrosheet")),
        "含 Excel 4.0 宏表的工作簿不能转换多选规则"
    );
    let workbook_rels = "xl/_rels/workbook.xml.rels";
    let rels = xml(&mut zip, workbook_rels)?;
    let rels = roxmltree::Document::parse(&rels)?;
    let mut pending = Vec::new();
    for node in rels.descendants().filter(|n| {
        n.attribute("Type")
            .is_some_and(|t| t.ends_with("/vbaProject"))
    }) {
        ensure!(
            node.attribute("TargetMode") != Some("External"),
            "VBA 工程关系不完整"
        );
        pending.push(crate::fixups::resolve_target(
            workbook_rels,
            node.attribute("Target").context("VBA 工程缺少目标")?,
        ));
    }
    let content_type = |part: &str| -> Result<&str> {
        let extension = part.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
        types
            .root_element()
            .children()
            .find(|n| {
                n.has_tag_name("Override")
                    && n.attribute("PartName").and_then(|p| p.strip_prefix('/')) == Some(part)
            })
            .or_else(|| {
                types.root_element().children().find(|n| {
                    n.has_tag_name("Default")
                        && n.attribute("Extension")
                            .is_some_and(|e| e.eq_ignore_ascii_case(extension))
                })
            })
            .and_then(|n| n.attribute("ContentType"))
            .context("VBA 工程的内容类型缺失")
    };
    if !pending.is_empty() {
        ensure!(
            content_type("xl/workbook.xml")?
                .to_ascii_lowercase()
                .contains("macroenabled"),
            "VBA 工程与工作簿内容类型不一致"
        );
    }
    let mut parts = BTreeMap::new();
    let mut chunk = [0u8; 65_536];
    while let Some(part) = pending.pop() {
        if parts.contains_key(&part) {
            continue;
        }
        let mut hash = Sha256::new();
        hash.update(content_type(&part)?.as_bytes());
        hash.update([0]);
        let mut file = zip
            .by_name(&part)
            .with_context(|| format!("VBA 工程缺少部件 {part}"))?;
        loop {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            hash.update(&chunk[..n]);
        }
        drop(file);
        parts.insert(part.clone(), hash.finalize().into());
        let link = crate::hyperlinks::rels_part(&part);
        if zip.index_for_name(&link).is_some() {
            let text = xml(&mut zip, &link)?;
            let doc = roxmltree::Document::parse(&text)?;
            for n in doc.descendants().filter(|n| n.has_tag_name("Relationship")) {
                if n.attribute("TargetMode") != Some("External") {
                    pending.push(crate::fixups::resolve_target(
                        &link,
                        n.attribute("Target").context("工程关系缺少目标")?,
                    ));
                }
            }
            parts.insert(link, Sha256::digest(text.as_bytes()).into());
        }
    }
    Ok(parts)
}

/// Write a new file without changing the open workbook, publishing only after the
/// regular workbook saver has verified the complete, optionally encrypted package.
pub fn export(wb: &Workbook, target: &Path) -> Result<usize> {
    let destination = xlsx::SaveTarget::new_file(target)?;
    let ext = if wb.has_vba { "xlsm" } else { "xlsx" };
    ensure!(
        target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(ext)),
        "请为这份副本选择 .{ext} 文件名"
    );
    ensure!(
        !target.try_exists()? && !wb.path.as_ref().is_some_and(|p| xlsx::same_file(p, target)),
        "请为多选副本选择新的文件名，原工作簿和已有文件将保留"
    );
    ensure!(
        !wb.load_incomplete && wb.biff8_source.is_none() && wb.xlsb_source.is_none(),
        "当前只读到了部分原格式内容，无法完整导出多选副本"
    );
    ensure!(
        !wb.lacks_local_open_password(),
        "原工作簿受打开密码保护，当前会话未持有该密码，禁止直接导出明文多选副本"
    );
    let (mut copy, count) = dv::excel_multiselect_copy(wb)?;
    let scratch = xlsx::private_workbook_dir()?;
    let mut project = BTreeMap::new();
    let base = wb
        .office_source
        .as_ref()
        .map(|s| &s.normalized)
        .or(wb.decrypted.as_ref())
        .or(wb.path.as_ref())
        .or_else(|| wb.base_package.as_ref().map(|base| &base.path));
    if let Some(source) = base {
        ensure!(source.is_file(), "原工作簿的保存基准已不存在，无法核验副本");
        let packaged = crypto::has_magic(source, b"PK") || crypto::is_encrypted(source);
        if packaged {
            // Check and serialize precisely the same bytes even if another
            // process replaces the user's source while the export runs.
            let snapshot = scratch.path().join(format!("source.{ext}"));
            if crypto::is_encrypted(source) {
                let key = wb
                    .source_encryption
                    .as_ref()
                    .or(wb.encryption.as_ref())
                    .context("缺少原工作簿的打开密码")?;
                std::fs::write(&snapshot, crypto::decrypt(source, &key.password)?)?;
            } else {
                std::fs::copy(source, &snapshot)?;
            }
            office_compat::ensure_unsigned_package(&snapshot)?;
            project = project_parts(&snapshot)?;
            copy.path = None;
            copy.decrypted = None;
            copy.office_source = None;
            copy.base_package = Some(BasePackage::borrowed(snapshot));
        }
    }
    ensure!(
        wb.has_vba == !project.is_empty(),
        "无法核验原工作簿的 VBA 工程，不能导出副本"
    );
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let pending = tempfile::Builder::new()
        .prefix(".cellan-multi-")
        .suffix(&format!(".{ext}"))
        .tempfile_in(parent)?
        .into_temp_path();
    xlsx::save_atomic(&pending, &copy)?;
    if !project.is_empty() {
        let clear = scratch.path().join("verified.xlsm");
        let check = if let Some(enc) = &copy.encryption {
            std::fs::write(&clear, crypto::decrypt(&pending, &enc.password)?)?;
            clear.as_path()
        } else {
            pending.as_ref()
        };
        ensure!(
            project_parts(check)? == project,
            "副本的 VBA 工程或其签名发生变化，已取消导出"
        );
    }
    destination.commit_export(&pending).context("无法写入新副本，目标文件可能已被创建")?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dv::{DataValidation, DvKind};

    fn workbook_with_multiselect() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].dv.push(DataValidation {
            ranges: vec![(0, 0, 5, 0)],
            kind: DvKind::List,
            f1: "\"甲,乙,丙\"".into(),
            multi_select: true,
            ..Default::default()
        });
        wb
    }

    #[test]
    fn h21_export_blocks_guest_without_open_password_and_allows_encrypted_copy() {
        let dir = tempfile::tempdir().unwrap();
        let blocked_target = dir.path().join("guest_plaintext.xlsx");

        let mut guest_wb = workbook_with_multiselect();
        guest_wb.host_has_open_password = true;
        guest_wb.encryption = None;
        assert!(guest_wb.lacks_local_open_password());

        let err = export(&guest_wb, &blocked_target)
            .expect_err("guest without open password must not silently export plaintext copy");
        assert!(err.to_string().contains("打开密码"), "{err:#}");
        assert!(
            !blocked_target.exists(),
            "blocked export must not create target file"
        );

        // Once the guest sets a local open password for the copy, export succeeds and stays encrypted.
        let encrypted_target = dir.path().join("guest_encrypted.xlsx");
        guest_wb.encryption = Some(crypto::EncryptionSettings {
            password: "copy-secret-2026".into(),
            spin: 1000,
        });
        assert!(!guest_wb.lacks_local_open_password());
        let count = export(&guest_wb, &encrypted_target)
            .expect("export with local open password must succeed");
        assert!(count > 0);
        assert!(crypto::is_encrypted(&encrypted_target));
        assert!(crypto::verify_password(&encrypted_target, "copy-secret-2026").is_ok());
    }
}
