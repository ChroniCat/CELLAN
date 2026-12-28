//! Common output policy for the verification tools. Sources are read-only, including
//! plan references, and implicit sidecars are destinations just like explicit ones.
use anyhow::{Context, Result, ensure};
use same_file::Handle;
use sheetcore::xlsx::SaveTarget;
use std::fs;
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

/// All writers finish before the first publication. SaveTarget then checks and
/// commits each file individually, in order (primary result before its reports).
pub fn write_outputs<'a, T>(
    inputs: impl IntoIterator<Item = &'a Path>,
    outputs: &[&Path],
    write: impl FnOnce(&[PathBuf]) -> Result<T>,
) -> Result<T> {
    let inputs: Vec<_> = inputs.into_iter().collect();
    check_paths(&inputs, outputs)?;
    let targets = outputs
        .iter()
        .map(|p| SaveTarget::capture(p))
        .collect::<Result<Vec<_>>>()?;
    for target in &targets {
        if let Some(parent) = target.path().parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
    }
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
            paths[rest.len()] = temp.to_owned();
            stage(rest, paths, write)
        })
    }

    let mut paths = vec![PathBuf::new(); targets.len()];
    stage(&targets, &mut paths, |staged| {
        let result = write(staged)?;
        check_paths(&inputs, outputs)?;
        Ok(result)
    })
}
