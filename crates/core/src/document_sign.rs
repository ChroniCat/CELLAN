//! Verify and replace whole-document signatures on a private snapshot.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    path::Path,
};

#[derive(Clone, Debug, serde::Deserialize)]
pub struct SigningCertificate {
    pub thumbprint: String,
    pub subject: String,
    pub expires: String,
}

pub(crate) fn signed_opc<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Result<bool> {
    if zip.file_names().any(|p| {
        !p.ends_with('/')
            && p.get(..15)
                .is_some_and(|s| s.eq_ignore_ascii_case("_xmlsignatures/"))
    }) {
        return Ok(true);
    }
    for name in ["_rels/.rels", "[Content_Types].xml"] {
        if zip.index_for_name(name).is_none() {
            continue;
        }
        let xml = crate::fixups::read_zip_entry_string_limited(
            &mut zip.by_name(name)?,
            crate::fixups::MAX_META_PART_BYTES,
        )?;
        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            // Malformed documents still follow the normal import/repair diagnostics.
            // If they carry signature markers, keep their source write-protected.
            let lower = xml.to_ascii_lowercase();
            if lower.contains("/digital-signature/") || lower.contains("package.digital-signature-")
            {
                return Ok(true);
            }
            continue;
        };
        if doc.descendants().any(|node| {
            if node
                .attribute("Type")
                .is_some_and(|t| t.to_ascii_lowercase().contains("/digital-signature/"))
            {
                return true;
            }
            if !node.attribute("ContentType").is_some_and(|t| {
                t.to_ascii_lowercase()
                    .starts_with("application/vnd.openxmlformats-package.digital-signature-")
            }) {
                return false;
            }
            if node.has_tag_name("Default") {
                return node.attribute("Extension").is_some_and(|ext| {
                    zip.file_names().any(|p| {
                        p.rsplit_once('.')
                            .is_some_and(|(_, e)| e.eq_ignore_ascii_case(ext))
                    })
                });
            }
            node.attribute("PartName")
                .and_then(|p| p.strip_prefix('/'))
                .is_some_and(|p| zip.index_for_name(p).is_some())
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn is_signed(path: &Path) -> Result<bool> {
    if crate::crypto::has_magic(path, b"PK\x03\x04") {
        return signed_opc(&mut zip::ZipArchive::new(File::open(path)?)?);
    }
    if crate::crypto::has_magic(path, &[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]) {
        let file = cfb::open(path)?;
        return Ok(file.exists("/_signatures") || file.exists("/_xmlsignatures"));
    }
    Ok(false)
}

fn digest_reader(reader: &mut impl Read) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().into())
}

fn digest(path: &Path) -> Result<[u8; 32]> {
    let mut reader = File::open(path)?;
    digest_reader(&mut reader)
}

#[cfg(windows)]
fn replace_with_backup(target: &Path, replacement: &Path, backup: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReplaceFileW(
            target: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            reserved1: *mut core::ffi::c_void,
            reserved2: *mut core::ffi::c_void,
        ) -> i32;
    }
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (a, b, c) = (wide(target), wide(replacement), wide(backup));
    if unsafe {
        ReplaceFileW(
            a.as_ptr(),
            b.as_ptr(),
            c.as_ptr(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn replace_verified(
    original: &Path,
    pending: &Path,
    expected: [u8; 32],
    replacement_digest: [u8; 32],
) -> Result<()> {
    replace_verified_using(
        original,
        pending,
        expected,
        replacement_digest,
        replace_with_backup,
    )
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WinFileIdentity {
    volume_serial: u32,
    index_high: u32,
    index_low: u32,
    size_high: u32,
    size_low: u32,
    write_high: u32,
    write_low: u32,
}

#[cfg(windows)]
fn file_identity_from_handle(file: &File) -> Option<WinFileIdentity> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut core::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    if info.volume_serial_number == 0 && info.file_index_high == 0 && info.file_index_low == 0 {
        return None;
    }
    Some(WinFileIdentity {
        volume_serial: info.volume_serial_number,
        index_high: info.file_index_high,
        index_low: info.file_index_low,
        size_high: info.file_size_high,
        size_low: info.file_size_low,
        write_high: info.last_write_time.high,
        write_low: info.last_write_time.low,
    })
}

#[cfg(windows)]
fn file_identity_from_path(path: &Path) -> Option<WinFileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_READ_ATTRIBUTES (0x80) inspects only MFT metadata without requesting data access,
    // avoiding costly Defender on-access scans on newly renamed encrypted CFB files.
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(1 | 2 | 4)
        .open(path)
        .ok()?;
    file_identity_from_handle(&file)
}

#[cfg(windows)]
fn replace_verified_using(
    original: &Path,
    pending: &Path,
    expected: [u8; 32],
    replacement_digest: [u8; 32],
    replace: impl Fn(&Path, &Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let parent = original
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let recovery = tempfile::Builder::new()
        .prefix(".cellan-replace-")
        .tempdir_in(parent)?;
    let previous = recovery.path().join("previous");
    // Deny concurrent writes to the open original. ReplaceFile preserves its
    // DACL/metadata/alternate streams, and captures the exact replaced bytes if
    // another editor concurrently renames a different file into this path.
    static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    let mut locked = File::options()
        .read(true)
        .share_mode(1 | 4)
        .open(original)?;
    ensure!(
        digest_reader(&mut locked)? == expected,
        "原文件已被其他进程修改，请重新打开或另存副本"
    );
    let locked_id = file_identity_from_handle(&locked);
    let pending_id = file_identity_from_path(pending);
    let operation = replace(original, pending, &previous);
    // While `locked` remains open without FILE_SHARE_WRITE, neither its contents nor its NTFS
    // file index can change or be recycled. Matching `previous`'s kernel file identity against
    // `locked` (and `original`'s identity against `pending`) via FILE_READ_ATTRIBUTES avoids two
    // post-replace full-file reads (~250ms Defender scans on encrypted CFB) while still falling
    // back to full SHA-256 verification whenever any identity check differs or is unavailable.
    let (matches_new, matches_prev) = if operation.is_ok() {
        let fast_prev = locked_id.is_some() && file_identity_from_path(&previous) == locked_id;
        let fast_new = pending_id.is_some()
            && matches!(pending.try_exists(), Ok(false))
            && file_identity_from_path(original) == pending_id;
        match (fast_new, fast_prev) {
            (true, true) => (true, true),
            (true, false) => (true, digest(&previous).ok() == Some(expected)),
            (false, true) => (digest(original).ok() == Some(replacement_digest), true),
            (false, false) => {
                if std::fs::metadata(original).is_ok_and(|m| m.len() >= 1024 * 1024) {
                    std::thread::scope(|s| {
                        let h_prev = s.spawn(|| digest(&previous).ok() == Some(expected));
                        let new_ok = digest(original).ok() == Some(replacement_digest);
                        let prev_ok = h_prev.join().unwrap_or(false);
                        (new_ok, prev_ok)
                    })
                } else {
                    let new_ok = digest(original).ok() == Some(replacement_digest);
                    let prev_ok = new_ok && digest(&previous).ok() == Some(expected);
                    (new_ok, prev_ok)
                }
            }
        }
    } else {
        (digest(original).ok() == Some(replacement_digest), false)
    };
    if operation.is_ok() && matches_new && matches_prev {
        return Ok(());
    }
    if !matches!(previous.try_exists(), Ok(false)) {
        // A hard link only succeeds when the destination is still absent. On a
        // volume without hard links the previous version stays in the recovery directory.
        if matches!(original.try_exists(), Ok(false))
            && std::fs::hard_link(&previous, original).is_ok()
        {
            anyhow::bail!("保存未完成，已复原磁盘文件");
        }
        let displaced = recovery.path().join("during-restore");
        if matches_new
            && replace(original, &previous, &displaced).is_ok()
            && digest(&displaced).ok() == Some(replacement_digest)
        {
            anyhow::bail!("保存期间原件已变化，已复原外部修改");
        }
        // If a third writer replaced the path during rollback, its file now
        // occupies 'during-restore'. Keep both versions available to the user.
        let kept = recovery.keep();
        anyhow::bail!(
            "原件在保存期间发生变化，已将恢复文件保留在 {}",
            kept.display()
        );
    }
    operation.context("无法替换原件")?;
    anyhow::bail!("无法核验被替换的原件")
}
#[cfg(not(windows))]
pub(crate) fn replace_verified(_: &Path, _: &Path, _: [u8; 32], _: [u8; 32]) -> Result<()> {
    anyhow::bail!("需要 Windows 个人证书存储")
}

#[cfg(windows)]
fn helper(dir: &Path, request: serde_json::Value) -> Result<String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let file = dir.join("document_sign.ps1");
    std::fs::write(&file, include_bytes!("document_sign.ps1"))?;
    std::fs::write(
        dir.join("document_sign.cs"),
        include_bytes!("document_sign.cs"),
    )?;
    if request["mode"] == "verify-legacy" || request["mode"] == "recalculate-wps" {
        let mut script = b"\xEF\xBB\xBF".to_vec();
        script.extend_from_slice(include_bytes!("office_instance.ps1"));
        std::fs::write(dir.join("office_instance.ps1"), script)?;
    }
    let shell = std::path::PathBuf::from(
        std::env::var_os("SystemRoot").context("找不到 Windows PowerShell")?,
    )
    .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let result_file = tempfile::tempfile_in(dir)?;
    let errors = tempfile::tempfile_in(dir)?;
    let mut child = Command::new(shell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&file)
        .stdin(Stdio::piped())
        .stdout(result_file.try_clone()?)
        .stderr(errors.try_clone()?)
        .creation_flags(0x08000000)
        .spawn()?;
    let write = serde_json::to_writer(child.stdin.take().context("打开签名请求失败")?, &request);
    if let Err(e) = write {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e.into());
    }
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > std::time::Duration::from_secs(180) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("证书操作超时，请重新选择证书");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let contents = |mut file: File, limit: u64| -> Result<String> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(limit).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    ensure!(
        status.success(),
        "签名操作失败。{}",
        contents(errors, 1800)?.trim()
    );
    contents(result_file, 1024 * 1024)
}

#[cfg(not(windows))]
fn helper(_: &Path, _: serde_json::Value) -> Result<String> {
    anyhow::bail!("需要 Windows 个人证书存储")
}

pub fn certificates() -> Result<Vec<SigningCertificate>> {
    let temp = crate::xlsx::private_workbook_dir()?;
    Ok(serde_json::from_str(&helper(
        temp.path(),
        serde_json::json!({"mode":"list"}),
    )?)?)
}

fn run_helper(dir: &Path, request: serde_json::Value) -> Result<()> {
    ensure!(helper(dir, request)?.trim() == "OK", "签名服务未确认成功");
    Ok(())
}

fn unsigned_copy_in(dir: &Path, source: &Path, dest: &Path) -> Result<()> {
    ensure!(!dest.try_exists()?, "暂存副本已存在");
    std::fs::copy(source, dest)?;
    #[cfg(windows)]
    {
        let mut permissions = dest.metadata()?.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            std::fs::set_permissions(dest, permissions)?;
        }
    }
    if crate::crypto::has_magic(dest, b"PK") {
        run_helper(dir, serde_json::json!({"mode":"strip","path":dest}))?;
        // WindowsBase can leave unused psdsor/psdsxs defaults when the prior
        // signer used a service URI. Remove only declarations without a part.
        let mut archive = zip::ZipArchive::new(File::open(dest)?)?;
        let mut types = crate::fixups::read_zip_entry_string_limited(
            &mut archive.by_name("[Content_Types].xml")?,
            crate::fixups::MAX_META_PART_BYTES,
        )?;
        let doc = roxmltree::Document::parse(&types)?;
        let unused: Vec<_> = doc
            .root_element()
            .children()
            .filter(|n| {
                n.has_tag_name("Default")
                    && n.attribute("ContentType").is_some_and(|t| {
                        t.starts_with("application/vnd.openxmlformats-package.digital-signature-")
                    })
                    && n.attribute("Extension").is_some_and(|ext| {
                        !archive.file_names().any(|name| {
                            name.rsplit_once('.')
                                .is_some_and(|(_, e)| e.eq_ignore_ascii_case(ext))
                        })
                    })
            })
            .map(|n| n.range())
            .collect();
        drop(archive);
        if !unused.is_empty() {
            for range in unused.into_iter().rev() {
                types.replace_range(range, "");
            }
            crate::patch::append_entry(dest, "[Content_Types].xml", types.as_bytes())?;
        }
    } else {
        let mut f = cfb::open_rw(dest)?;
        let mut found = false;
        for name in ["/_xmlsignatures", "/_signatures"] {
            if f.is_storage(name) {
                f.remove_storage_all(name)?;
                found = true;
            } else if f.is_stream(name) {
                f.remove_stream(name)?;
                found = true;
            }
        }
        ensure!(found, "没有找到整簿签名");
        f.flush()?;
    }
    ensure!(!is_signed(dest)?, "暂存副本仍含有未识别的整簿签名");
    Ok(())
}

pub(crate) fn unsigned_copy(source: &Path, dest: &Path) -> Result<()> {
    let temp = crate::xlsx::private_workbook_dir()?;
    unsigned_copy_in(temp.path(), source, dest)
}

// MS-XLS 2.1.7.21 excludes the payload of WriteAccess from the global
// substream. The four-byte record header remains in the signed stream.
fn copy_signed_workbook(mut input: impl Read, mut output: impl Write) -> Result<()> {
    let mut global = true;
    loop {
        let mut header = [0; 4];
        if input.read(&mut header[..1])? == 0 {
            break;
        }
        input.read_exact(&mut header[1..])?;
        let id = u16::from_le_bytes([header[0], header[1]]);
        let size = u64::from(u16::from_le_bytes([header[2], header[3]]));
        output.write_all(&header)?;
        let mut chunk = (&mut input).take(size);
        let read = if global && id == 0x005c {
            std::io::copy(&mut chunk, &mut std::io::sink())?
        } else {
            std::io::copy(&mut chunk, &mut output)?
        };
        ensure!(read == size, "签名数据记录不完整");
        if global && id == 0x000a {
            global = false;
        }
        if !global {
            std::io::copy(&mut input, &mut output)?;
            break;
        }
    }
    Ok(())
}

fn compound_action(
    dir: &Path,
    path: &Path,
    thumb: &str,
    sign: bool,
    password: Option<&str>,
) -> Result<()> {
    let data = tempfile::Builder::new()
        .prefix("streams-")
        .tempdir_in(dir)?;
    let mut cf = cfb::open(path)?;
    if cf.exists("/_signatures") {
        ensure!(!sign, "暂存文件仍有原始二进制签名");
        run_helper(
            dir,
            serde_json::json!({"mode":"verify-legacy","path":path,"password":password}),
        )?;
        if !cf.exists("/_xmlsignatures") {
            return Ok(());
        }
    }
    let paths: Vec<_> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_path_buf())
        .collect();
    let mut names = Vec::new();
    let mut signatures = Vec::new();
    for path in paths {
        let name = path
            .components()
            .filter_map(|c| {
                if let std::path::Component::Normal(n) = c {
                    n.to_str()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        let root = name.split('/').next().unwrap_or("");
        if root.eq_ignore_ascii_case("_xmlsignatures") {
            ensure!(name.matches('/').count() == 1, "无法识别的签名存储");
            signatures.push(path);
            continue;
        }
        if [
            "\u{5}Bagaaqy23kudbhchAaq5u2chNd",
            "\u{6}DataSpaces",
            "MsoDataStore",
        ]
        .iter()
        .any(|s| root.eq_ignore_ascii_case(s))
            || [
                "\u{9}DRMContent",
                "_signatures",
                "\u{5}SummaryInformation",
                "\u{5}DocumentSummaryInformation",
            ]
            .iter()
            .any(|s| name.eq_ignore_ascii_case(s))
        {
            continue;
        }
        let mut input = cf.open_stream(path)?;
        let mut output = File::create(data.path().join(names.len().to_string()))?;
        if name.eq_ignore_ascii_case("Workbook") {
            copy_signed_workbook(input, output)?;
        } else {
            std::io::copy(&mut input, &mut output)?;
        }
        names.push(name);
    }
    let xml = data.path().join("signature.xml");
    let run = |mode: &str| {
        run_helper(
            dir,
            serde_json::json!({"mode":mode,"data":data.path(),"names":names,"path":path,"xml":xml,"thumbprint":thumb}),
        )
    };
    if sign {
        ensure!(signatures.is_empty(), "暂存工作簿含旧签名");
        drop(cf);
        run("cfb-sign")?;
        let mut cf = cfb::open_rw(path)?;
        cf.create_storage("/_xmlsignatures")?;
        let name = format!(
            "/_xmlsignatures/{}",
            getrandom::u32().map_err(|e| anyhow::anyhow!("{e}"))?
        );
        std::io::copy(&mut File::open(xml)?, &mut cf.create_stream(name)?)?;
        cf.flush()?;
    } else {
        ensure!(!signatures.is_empty(), "没有可验证的整簿签名");
        if !thumb.is_empty() {
            ensure!(signatures.len() == 1, "新的整簿签名数量不符");
        }
        for name in signatures {
            let mut source = cf.open_stream(name)?;
            ensure!(source.len() <= 16 * 1024 * 1024, "签名数据过大");
            std::io::copy(&mut source, &mut File::create(&xml)?)?;
            run("cfb-verify")?;
        }
    }
    Ok(())
}

fn action(dir: &Path, path: &Path, thumb: &str, sign: bool) -> Result<()> {
    if crate::crypto::has_magic(path, b"PK") {
        run_helper(
            dir,
            serde_json::json!({"mode":if sign{"sign"}else{"verify"},"thumbprint":thumb,"path":path}),
        )
    } else {
        compound_action(dir, path, thumb, sign, None)
    }
}

fn private_edit<T>(
    wb: &crate::Workbook,
    verify: bool,
    f: impl FnOnce(crate::Workbook, &Path, &Path) -> Result<T>,
) -> Result<T> {
    let source = wb.path.as_deref().context("请先打开已签署的工作簿")?;
    let digest0 = wb
        .document_signature_source
        .context("缺少原整簿签名基准，请重新打开文件")?;
    let temp = crate::xlsx::private_workbook_dir()?;
    let ext = source.extension().context("签名文件需要扩展名")?;
    let original = temp.path().join("original").with_extension(ext);
    std::fs::copy(source, &original)?;
    ensure!(digest(&original)? == digest0, "原文件已被修改，请重新打开");
    let plain = temp.path().join("plain").with_extension(ext);
    let password_protected = crate::crypto::needs_password(&original);
    let encrypted_biff = password_protected && cfb::open(&original)?.is_stream("/Workbook");
    let original_cipher = if encrypted_biff {
        crate::crypto::biff::password_mode(&original)?
    } else {
        None
    };
    let payload = if password_protected {
        let key = wb
            .source_encryption
            .as_ref()
            .context("缺少原件的打开密码")?;
        std::fs::write(&plain, crate::crypto::decrypt(&original, &key.password)?)?;
        &plain
    } else {
        &original
    };
    if verify {
        // Excel BIFF signs the on-disk encrypted Workbook stream. Agile/Standard
        // OOXML encrypt the already-signed ZIP package as a separate outer layer.
        if encrypted_biff {
            compound_action(
                temp.path(),
                &original,
                "",
                false,
                wb.source_encryption.as_ref().map(|e| e.password.as_str()),
            )
        } else {
            action(temp.path(), payload, "", false)
        }
        .context("无法验证原有整簿签名")?;
    }
    let clean = temp.path().join("unsigned").with_extension(ext);
    unsigned_copy_in(temp.path(), payload, &clean)?;
    let mut edited = wb.clone();
    edited.path = Some(clean.clone());
    edited.document_signature_source = None;
    edited.decrypted = None;
    edited.base_package = None;
    edited.source_encryption = None;
    // Opening a signed workbook already captured its unsigned normalized model
    // and opaque attachments. Reusing that snapshot keeps the user's baseline
    // exact and avoids a second Office activation selecting a different reader.
    let clean_digest = digest(&clean)?;
    if let Some(source) = &mut edited.office_source {
        let source = std::sync::Arc::make_mut(source);
        source.original_digest = clean_digest;
        source.password_mode = original_cipher;
    }
    if edited.biff8_source.is_some() {
        edited.biff8_source = Some(clean_digest);
    }
    if edited.xlsb_source.is_some() {
        edited.xlsb_source = Some(clean_digest);
    }
    if crate::office_compat::format(&clean).is_some()
        && edited.office_source.is_none()
        && edited.biff8_source.is_none()
        && edited.xlsb_source.is_none()
    {
        let base = crate::xlsx::load(&clean)?;
        edited.office_source = base.office_source;
        edited.biff8_source = base.biff8_source;
        edited.xlsb_source = base.xlsb_source;
        edited.load_incomplete = base.load_incomplete;
    }
    f(edited, temp.path(), &clean)
}

pub(crate) fn with_unsigned_snapshot<T>(
    wb: &crate::Workbook,
    f: impl FnOnce(crate::Workbook) -> Result<T>,
) -> Result<T> {
    private_edit(wb, false, |edited, _, _| f(edited))
}

/// Locate the fixed-size recalculation engine ID within BIFF8 Workbook Globals.
/// Sheet records and private payload bytes may contain the same byte patterns.
fn recalc_field(mut stream: impl Read + Seek) -> Result<(u64, [u8; 4])> {
    let mut found = None;
    loop {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header)?;
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = u16::from_le_bytes([header[2], header[3]]);
        if id == 0x000a {
            break;
        }
        if id != 0x01c1 {
            stream.seek(std::io::SeekFrom::Current(i64::from(len)))?;
            continue;
        }
        ensure!(found.is_none() && len == 8, "重算版本记录重复或长度异常");
        let mut payload = [0; 8];
        stream.read_exact(&mut payload)?;
        ensure!(payload[..4] == [0xc1, 1, 0, 0], "未知的 BIFF 重算版本记录");
        found = Some((stream.stream_position()? - 4, payload[4..].try_into()?));
    }
    found.context("工作簿缺少 BIFF8 重算版本记录")
}

fn formula_caches(
    path: &Path,
) -> Result<std::collections::BTreeMap<(String, u32, u32), calamine::Data>> {
    use calamine::{Reader, Xls};
    let mut book: Xls<_> = calamine::open_workbook(path)?;
    let mut cells = std::collections::BTreeMap::new();
    for sheet in book.sheet_names() {
        let formulas = book.worksheet_formula(&sheet)?;
        let Some((top, left)) = formulas.start() else {
            continue;
        };
        let values = book.worksheet_range(&sheet)?;
        for (r, c, _) in formulas.used_cells() {
            let address = (top + u32::try_from(r)?, left + u32::try_from(c)?);
            let value = values
                .get_value(address)
                .context("公式没有可核验的缓存结果")?;
            cells.insert((sheet.clone(), address.0, address.1), value.clone());
        }
    }
    Ok(cells)
}

// A WPS RecalcId can trigger a recalculation as soon as Excel reopens a valid
// signature. Get this installation's ID by actually calculating the verified
// projection. Never transplant its workbook stream or change calculation mode.
fn prepare_wps_signature(dir: &Path, path: &Path, wb: &crate::Workbook) -> Result<()> {
    if wb.calc_manual || !matches!(crate::office_compat::format(path), Some(65521 | 65522)) {
        return Ok(());
    }
    crate::office_compat::check_project_model(wb, wb.has_vba)?;
    let projection = std::sync::Arc::new(crate::xlsx::private_workbook_dir()?);
    let projected = projection.path().join("wps-workbook.xls");
    let mode = crate::crypto::biff::password_mode(path)?;
    if mode.is_some() {
        let pw = wb.encryption.as_ref().context("缺少 WPS 打开密码")?;
        std::fs::write(&projected, crate::crypto::decrypt(path, &pw.password)?)?;
    } else {
        std::fs::copy(path, &projected)?;
    }
    // The finalized native workbook, minus private attachments, gives Excel
    // the precise cached inputs WPS wrote. Never hand the arbitrary attachments
    // or the owner's original file to an automation server.
    crate::office_compat::attachments::prepare(&projected, &projection, 56, wb.has_vba)?;
    crate::office_compat::inspect_project(&projected, wb.has_vba)?;
    let donor = dir.join("recalculated.xls");
    let status = helper(
        dir,
        serde_json::json!({"mode":"recalculate-wps","path":projected,"donor":donor}),
    )?;
    if status.trim() == "UNAVAILABLE" {
        return Ok(());
    }
    ensure!(status.trim() == "OK", "Excel 未完成重算确认");
    let plain = projected.as_path();
    let (offset, old) = recalc_field(cfb::open(plain)?.open_stream("/Workbook")?)?;
    let (_, new) = recalc_field(cfb::open(&donor)?.open_stream("/Workbook")?)?;
    ensure!(
        formula_caches(plain)? == formula_caches(&donor)?,
        "Excel 重算的公式结果与 WPS 缓存不一致。请核对公式，或选择「仅按 WPS 当前结果签署」"
    );
    if old == new {
        return Ok(());
    }

    // RC4 XORs plaintext with its keystream. BIFF XOR obfuscation rotates
    // plaintext left by five before XOR. The same-length field update leaves
    // every other byte (including FILEPASS, macros and attachments) untouched.
    let mut file = cfb::open_rw(path)?;
    let mut stream = file.open_stream("/Workbook")?;
    stream.seek(std::io::SeekFrom::Start(offset))?;
    let mut bytes = [0u8; 4];
    stream.read_exact(&mut bytes)?;
    for i in 0..4 {
        let delta = old[i] ^ new[i];
        bytes[i] ^= if mode == Some(crate::crypto::biff::PasswordMode::Xor) {
            delta.rotate_left(5)
        } else {
            delta
        };
    }
    stream.seek(std::io::SeekFrom::Start(offset))?;
    stream.write_all(&bytes)?;
    drop(stream);
    file.flush()?;
    drop(file);
    if let Some(pw) = &wb.encryption {
        let checked = crate::crypto::decrypt(path, &pw.password)?;
        let mut cfb = cfb::CompoundFile::open(std::io::Cursor::new(checked))?;
        ensure!(
            recalc_field(cfb.open_stream("/Workbook")?)? == (offset, new),
            "WPS 密文重算标志核验失败"
        );
    }
    Ok(())
}

pub fn resign_snapshot(
    wb: crate::Workbook,
    thumbprint: &str,
) -> Result<(crate::xlsx::SaveReceipt, crate::Workbook)> {
    resign_snapshot_with_wps_mode(wb, thumbprint, false)
}

pub fn resign_snapshot_with_wps_mode(
    wb: crate::Workbook,
    thumbprint: &str,
    use_wps_results: bool,
) -> Result<(crate::xlsx::SaveReceipt, crate::Workbook)> {
    ensure!(
        thumbprint.len() == 40 && thumbprint.bytes().all(|b| b.is_ascii_hexdigit()),
        "请选择有效的个人签名证书"
    );
    let source = wb.path.as_deref().context("没有已打开的签名工作簿")?;
    ensure!(
        !wb.file_sharing
            .as_ref()
            .is_some_and(|p| p.requires_password()),
        "原文件设有修改密码，请先授权"
    );
    ensure!(!source.metadata()?.permissions().readonly(), "原文件为只读");
    let expected = wb.document_signature_source.context("缺少原签名摘要")?;
    let ext = source.extension().context("缺少扩展名")?;
    let (receipt, mut edited) = private_edit(&wb, true, |mut edited, dir, clean| {
        let binary = crate::crypto::has_magic(clean, &[0xd0, 0xcf, 0x11, 0xe0]);
        if !binary {
            edited.encryption = None;
        }
        let (mut receipt, mut result) = crate::xlsx::save_snapshot_with_receipt(clean, edited)?;
        if binary && let Some(key) = &wb.encryption {
            ensure!(
                crate::crypto::needs_password(clean),
                "BIFF8 原件的打开密码未保留"
            );
            crate::crypto::verify_password(clean, &key.password)?;
        }
        let use_cached_wps =
            use_wps_results && matches!(crate::office_compat::format(clean), Some(65521 | 65522));
        if binary && !use_cached_wps {
            prepare_wps_signature(dir, clean, &result)?;
        }
        action(dir, clean, thumbprint, true)?;
        action(dir, clean, thumbprint, false).context("无法验证新签名")?;
        let path = if let Some(key) = wb.encryption.as_ref().filter(|_| !binary) {
            let encrypted = dir.join("encrypted").with_extension(ext);
            let bytes = std::fs::read(clean)?;
            crate::crypto::encrypt(&encrypted, &bytes, key)?;
            ensure!(
                crate::crypto::decrypt(&encrypted, &key.password)? == bytes,
                "重签后的加密校验失败"
            );
            encrypted
        } else {
            clean.to_path_buf()
        };
        let target_dir = source
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let pending = tempfile::Builder::new()
            .prefix(".cellan-sign-")
            .tempfile_in(target_dir)?
            .into_temp_path();
        std::fs::copy(&path, &pending)?;
        File::options().write(true).open(&pending)?.sync_all()?;
        let output_digest = digest(&pending)?;
        ensure!(output_digest == digest(&path)?, "签名输出暂存校验失败");
        replace_verified(source, &pending, expected, output_digest)?;
        receipt.set_document_signature_source(output_digest);
        receipt.set_source_encryption(wb.encryption.clone());
        result.document_signature_source = Some(output_digest);
        result.encryption.clone_from(&wb.encryption);
        result.source_encryption.clone_from(&wb.encryption);
        Ok((receipt, result))
    })?;
    edited.path.clone_from(&wb.path);
    edited.decrypted = None;
    edited.base_package = None;
    Ok((receipt, edited))
}

#[cfg(all(test, windows))]
mod replacement_tests {
    #[test]
    fn locates_only_one_recalc_id_in_workbook_globals() {
        use std::io::Cursor;
        let mut sample = Vec::new();
        // An unrelated record also contains a byte pattern resembling RecalcId.
        sample.extend_from_slice(&[0xff, 0x20, 4, 0, 0xc1, 1, 8, 0]);
        let record = [0xc1, 1, 8, 0, 0xc1, 1, 0, 0, 0x35, 0xea, 2, 0];
        sample.extend_from_slice(&record);
        let mut duplicate = sample.clone();
        duplicate.extend_from_slice(&record);
        duplicate.extend_from_slice(&[10, 0, 0, 0]);
        assert!(super::recalc_field(Cursor::new(duplicate)).is_err());
        sample.extend_from_slice(&[10, 0, 0, 0]);
        sample.extend_from_slice(&record);
        assert_eq!(
            super::recalc_field(Cursor::new(sample)).unwrap(),
            (16, [0x35, 0xea, 2, 0])
        );
    }

    use super::*;

    #[test]
    fn preserves_versions_renamed_into_place_during_commit_and_rollback() {
        for concurrent_rollback in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("original");
            let pending = dir.path().join("pending");
            std::fs::write(&original, b"opened").unwrap();
            std::fs::write(&pending, b"my confirmed changes").unwrap();
            let attempts = std::cell::Cell::new(0);
            let err = replace_verified_using(
                &original,
                &pending,
                digest(&original).unwrap(),
                digest(&pending).unwrap(),
                |target, replacement, backup| {
                    let attempt = attempts.get();
                    attempts.set(attempt + 1);
                    if attempt == 0 || concurrent_rollback {
                        let other = dir.path().join("other");
                        std::fs::write(
                            &other,
                            if attempt == 0 {
                                b"first".as_slice()
                            } else {
                                b"later"
                            },
                        )?;
                        std::fs::rename(other, target)?;
                    }
                    replace_with_backup(target, replacement, backup)
                },
            )
            .unwrap_err();
            assert_eq!(attempts.get(), 2, "{err:#}");
            assert_eq!(std::fs::read(&original).unwrap(), b"first");
            if concurrent_rollback {
                let recovery = std::fs::read_dir(dir.path())
                    .unwrap()
                    .flatten()
                    .find(|e| e.file_type().unwrap().is_dir())
                    .unwrap()
                    .path();
                assert!(err.to_string().contains(&recovery.display().to_string()));
                assert_eq!(
                    std::fs::read(recovery.join("during-restore")).unwrap(),
                    b"later"
                );
            }
        }
    }
}
