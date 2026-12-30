//! Common output policy for the verification tools. Sources are read-only, including
//! plan references, and implicit sidecars are destinations just like explicit ones.
use anyhow::{Context, Result, ensure};
use same_file::Handle;
use sha2::{Digest, Sha256};
use sheetcore::xlsx::SaveTarget;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

struct Location<'a> {
    path: &'a Path,
    resolved: PathBuf,
    file: Option<Handle>,
}

impl<'a> Location<'a> {
    fn inspect(path: &'a Path, output: bool) -> Result<Self> {
        let mut current = std::path::absolute(path)?;
        let mut suffix = Vec::new();
        // Resolve a directory junction even when several output components don't exist yet.
        while output && !current.try_exists()? {
            ensure!(
                !current.is_symlink(),
                "输出路径含失效链接：{}",
                path.display()
            );
            let name = current.file_name().context("请指定明确的输出文件名")?;
            #[cfg(windows)]
            ensure!(
                !name.to_string_lossy().ends_with(['.', ' ']),
                "输出路径末尾含点或空格：{}",
                path.display()
            );
            suffix.push(name.to_os_string());
            current.pop();
        }
        let mut resolved = current
            .canonicalize()
            .with_context(|| format!("无法解析文件路径 {}", path.display()))?;
        let file = if suffix.is_empty() {
            if output {
                ensure!(
                    fs::symlink_metadata(path)?.is_file(),
                    "输出位置并非普通文件：{}",
                    path.display()
                );
            }
            if resolved.metadata()?.is_file() {
                Some(Handle::from_path(&resolved)?)
            } else {
                None
            }
        } else {
            ensure!(
                resolved.is_dir(),
                "输出路径的上级不是目录：{}",
                path.display()
            );
            resolved.extend(suffix.into_iter().rev());
            None
        };
        let resolved = sheetcore::path_norm::normalize_path_nfc(&resolved).into_owned();
        #[cfg(windows)]
        let resolved = PathBuf::from(resolved.to_string_lossy().to_lowercase());
        Ok(Self {
            path,
            resolved,
            file,
        })
    }

    fn require_separate(&self, other: &Self) -> Result<()> {
        ensure!(
            !self.resolved.starts_with(&other.resolved)
                && !other.resolved.starts_with(&self.resolved)
                && !(self.file.is_some() && self.file == other.file),
            "输入、输出或报告路径冲突：{} / {}",
            self.path.display(),
            other.path.display()
        );
        Ok(())
    }
}

#[cfg(windows)]
fn check_replaceable(path: &Path) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    // OPEN_EXISTING, with no write, truncate or delete-on-close flags. A reader
    // can permit ordinary reads and still prevent a later atomic replacement.
    const DELETE: u32 = 0x0001_0000;
    ensure!(
        !fs::metadata(path)?.permissions().readonly(),
        "输出文件是只读文件：{}",
        path.display()
    );
    fs::File::options()
        .access_mode(DELETE)
        .share_mode(1 | 2 | 4)
        .open(path)
        .with_context(|| format!("输出文件被占用或无法替换：{}", path.display()))?;
    // SaveTarget also needs a read handle that excludes existing writers.
    fs::File::options()
        .read(true)
        .share_mode(1 | 4)
        .open(path)
        .with_context(|| format!("输出文件仍有写入者或无法核验：{}", path.display()))?;
    Ok(())
}

fn check_paths(inputs: &[&Path], outputs: &[&Path]) -> Result<()> {
    let mut targets: Vec<Location<'_>> = Vec::with_capacity(outputs.len());
    for path in outputs {
        let target = Location::inspect(path, true)?;
        for previous in &targets {
            target.require_separate(previous)?;
        }
        targets.push(target);
    }
    // Bound the number of open handles even when scanning an entire directory.
    for path in inputs {
        let source = Location::inspect(path, false)?;
        for target in &targets {
            source.require_separate(target)?;
        }
    }
    // Run both before generating anything and again before publishing the first
    // result. This is a preflight, not a multi-file lock or rollback protocol.
    #[cfg(windows)]
    for target in targets {
        if let Some(identity) = target.file {
            drop(identity);
            check_replaceable(target.path)?;
        }
    }
    Ok(())
}

// A fresh observation is only for comparison. Never replace the original
// SaveTarget with it, even if a different destination now exists at that path.
pub(super) fn verify_version(path: &Path, expected: Option<[u8; 32]>, role: &str) -> Result<()> {
    ensure!(
        SaveTarget::capture(path)?.expected_digest() == expected,
        "{role}与本轮核定版本不符：{}",
        path.display()
    );
    Ok(())
}

// Retain the original file identity as well as its digest. A same-byte
// replacement by another writer is not the object selected at the start.
// The snapshot holds metadata, not an open handle for each scanned input.
fn verify_selection(selection: SaveTarget, initial: &SaveTarget, role: &str) -> Result<()> {
    if !selection.exists_at_selection() {
        return verify_version(initial.path(), None, role);
    }
    let observed = selection.resolve()
        .with_context(|| format!("{role}已被替换或修改：{}", initial.path().display()))?;
    ensure!(
        observed.expected_digest() == initial.expected_digest(),
        "{role}与本轮核定版本不符：{}",
        initial.path().display()
    );
    Ok(())
}

// All three JSONL producers append LF to every record. Count and hash the
// same bytes in one pass, even when a single snapshot spans many blocks.
fn jsonl_digest(path: &Path, expected: usize) -> Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut rows = 0;
    let mut complete = true;
    let mut has_content = false;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        let block = &buffer[..n];
        digest.update(block);
        for fragment in block.split_inclusive(|&byte| byte == b'\n') {
            has_content |= !fragment.trim_ascii().is_empty();
            complete = fragment.ends_with(b"\n");
            if complete {
                ensure!(has_content, "第 {} 行为空白行", rows + 1);
                rows += 1;
                has_content = false;
            }
        }
    }
    ensure!(complete, "末行缺少换行符");
    ensure!(rows == expected, "应有 {expected} 条记录，实际 {rows} 条");
    Ok(digest.finalize().into())
}

/// Workbooks and their reports must all be non-empty.
pub fn write_outputs<'a, T>(
    inputs: impl IntoIterator<Item = &'a Path>,
    outputs: &[&Path],
    write: impl FnOnce(&[PathBuf]) -> Result<T>,
) -> Result<T> {
    write_outputs_with_jsonl(inputs, outputs, write, |_| [])
}

/// Only the leading JSONL roles can be empty, and only at zero rows. Use the
/// producer's counters, not extensions (the CLI accepts arbitrary output names).
pub fn write_outputs_with_jsonl<'a, T, const N: usize>(
    inputs: impl IntoIterator<Item = &'a Path>,
    outputs: &[&Path],
    write: impl FnOnce(&[PathBuf]) -> Result<T>,
    rows: impl FnOnce(&T) -> [usize; N],
) -> Result<T> {
    ensure!(!outputs.is_empty() && N <= outputs.len(), "本轮输出清单不完整");
    let mut inputs: Vec<_> = inputs.into_iter().collect();
    inputs.sort_unstable();
    inputs.dedup();
    check_paths(&inputs, outputs)?;
    let selections = outputs
        .iter()
        .map(|p| SaveTarget::capture_deferred(p))
        .collect::<Result<Vec<_>>>()?;
    let targets = selections.iter().cloned().map(SaveTarget::resolve)
        .collect::<Result<Vec<_>>>()?;
    // Stream each distinct input path once here and once after generation.
    // The scan root may be a directory. Its enumerated files are separate inputs.
    let mut sources = Vec::new();
    for path in &inputs {
        if !path.metadata()?.is_dir() {
            let source = SaveTarget::capture_deferred(path)?;
            ensure!(source.exists_at_selection(), "输入文件已移走：{}", path.display());
            sources.push((source.clone().resolve()?, source));
        }
    }
    for target in &targets {
        if let Some(parent) = target.path().parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
    }
    // write_export reserves empty files. Mark those reservations so that
    // truncating a JSONL to zero records is distinguishable from skipping it.
    // A single NUL cannot be any workbook, JSON(L) or Markdown emitted here.
    const UNWRITTEN: &[u8] = b"\0";
    // Only the one to four fixed output roles are nested, never the inputs.
    fn stage<T>(
        targets: &[SaveTarget],
        paths: &mut [PathBuf],
        write: impl FnOnce(&[PathBuf]) -> Result<T>,
    ) -> Result<T> {
        let Some((target, rest)) = targets.split_last() else {
            return write(paths);
        };
        target.write_export(|temp| {
            fs::write(temp, UNWRITTEN)?;
            paths[rest.len()] = temp.to_owned();
            stage(rest, paths, write)
        })
    }

    let mut paths = vec![PathBuf::new(); targets.len()];
    let (result, versions) = stage(&targets, &mut paths, |staged| {
        let result = write(staged)?;
        let rows = rows(&result);
        let unwritten: [u8; 32] = Sha256::digest(UNWRITTEN).into();
        let mut versions = Vec::with_capacity(staged.len());
        for (index, path) in staged.iter().enumerate() {
            if let Some(&count) = rows.get(index) {
                let digest = jsonl_digest(path, count)
                    .with_context(|| format!("本轮 JSONL 核验失败：{}", outputs[index].display()))?;
                versions.push(Some(digest));
                continue;
            }
            let version = SaveTarget::capture(path)?.expected_digest();
            ensure!(
                version.is_some() && version != Some(unwritten) && path.metadata()?.len() > 0,
                "本轮未生成输出或输出为空：{}",
                outputs[index].display()
            );
            versions.push(version);
        }
        let mut paths = outputs.to_vec();
        paths.extend(staged.iter().map(PathBuf::as_path));
        check_paths(&inputs, &paths)?;
        for (initial, selection) in sources {
            verify_selection(selection, &initial, "输入文件")?;
        }
        // Check the whole group before unwinding the first write_export.
        for (selection, target) in selections.into_iter().zip(&targets) {
            verify_selection(selection, target, "输出目标")?;
        }
        Ok((result, versions))
    })?;
    // Each SaveTarget still commits individually. A later conflict can leave
    // earlier members published. Do not accept a mixed delivery as success.
    for (path, version) in outputs.iter().zip(versions) {
        verify_version(path, version, "已发布文件")?;
    }
    Ok(result)
}
