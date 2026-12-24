//! 「我的模板」的磁盘读写。全部函数都在后台线程调用。
//!
//! 模板就是 `%LOCALAPPDATA%\CELLAN\templates` 里的普通表格文件，文件夹是唯一依据。
//! `index.json` 只缓存使用时间和缩略图，丢失或损坏时模板仍然可用。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use sheetcore::model::Workbook;

use crate::doc_io::tabs::{rename_file_no_overwrite, validate_workbook_tab_name};
use crate::i18n::pick;
use crate::templates::{Preview, preview_cell};

pub(crate) const EXTENSIONS: &[&str] = &["xlsx", "xlsm", "xltx", "xltm", "xls", "xlsb", "et", "ett"];
const INDEX: &str = "index.json";
const STAGING: &str = ".staging-";
const STALE_STAGING: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
const PREVIEW_ROWS: u32 = 4;
const PREVIEW_COLS: usize = 4;

#[derive(Clone, Debug)]
pub(crate) struct Item {
    /// 模板目录里的文件名，操作时以它定位。
    pub(crate) file: String,
    /// 界面显示的名称，即不带扩展名的文件名。
    pub(crate) name: String,
    pub(crate) used_ms: u64,
    pub(crate) preview: Option<Arc<Preview>>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Index {
    #[serde(default)]
    items: BTreeMap<String, Meta>,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct Meta {
    /// 最近一次添加或使用的时间。
    #[serde(default)]
    used_ms: u64,
    #[serde(default)]
    preview: Option<Preview>,
}

pub(crate) fn dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(base).join("CELLAN").join("templates"))
}

/// 改动文件夹、更新缓存和发回列表在同一把锁里完成，后完成的操作不会被旧列表盖掉。
pub(crate) fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn read_index(dir: &Path) -> Index {
    std::fs::read(dir.join(INDEX)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// 缓存写不进去只影响缩略图和排序，不算操作失败。
fn write_index(dir: &Path, index: &Index) {
    let staged = staging_path(dir, "json");
    let written = serde_json::to_vec(index)
        .map_err(std::io::Error::from)
        .and_then(|bytes| std::fs::write(&staged, bytes))
        .and_then(|()| std::fs::rename(&staged, dir.join(INDEX)));
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
}

fn staging_path(dir: &Path, ext: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(
        "{STAGING}{}-{}-{}.{ext}",
        std::process::id(),
        sheetcore::revision::now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// 尚未落位的文件，中途失败时自动清理。
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

fn stem(file: &str) -> &str {
    Path::new(file).file_stem().and_then(|s| s.to_str()).unwrap_or(file)
}

pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// 目录里的模板文件名。顺手清掉异常退出留下的半成品。
fn files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if name.starts_with(STAGING) {
            if meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STALE_STAGING) {
                let _ = std::fs::remove_file(entry.path());
            }
        } else if !name.starts_with(['.', '~']) && extension(Path::new(&name)).is_some() {
            out.push(name);
        }
    }
    out
}

/// 最近用过的在前。
pub(crate) fn list(dir: &Path) -> Vec<Item> {
    let mut index = read_index(dir);
    let mut items: Vec<Item> = files(dir)
        .into_iter()
        .map(|file| {
            let meta = index.items.remove(&file).unwrap_or_default();
            Item { name: stem(&file).to_owned(), file, used_ms: meta.used_ms, preview: meta.preview.map(Arc::new) }
        })
        .collect();
    items.sort_by(|a, b| b.used_ms.cmp(&a.used_ms).then_with(|| a.name.cmp(&b.name)));
    items
}

fn update_index(dir: &Path, change: impl FnOnce(&mut BTreeMap<String, Meta>)) {
    let mut index = read_index(dir);
    let present = files(dir);
    change(&mut index.items);
    index.items.retain(|file, _| present.contains(file));
    write_index(dir, &index);
}

fn ensure_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("{}{e}", pick("无法创建模板文件夹：", "Could not create the template folder: ")))
}

/// 读取并确认可以作为模板。带密码、带签名和读不完整的文件不收。
fn read(path: &Path) -> Result<Workbook, String> {
    if !path.is_file() {
        return Err(pick("文件不存在或已被移走", "The file no longer exists").into());
    }
    if sheetcore::crypto::needs_password(path) {
        return Err(pick(
            "文件设有打开密码，请先取消密码再作为模板",
            "The file has an open password. Remove it first",
        )
        .into());
    }
    let (wb, diag) = sheetcore::xlsx::load_diag(path)
        .map_err(|e| format!("{}{e:#}", pick("无法读取文件：", "Could not read the file: ")))?;
    if wb.load_incomplete && !sheetcore::xlsx::can_save_compat_diagnostics(&wb, &diag) {
        return Err(pick("文件内容未能完整读取，不能作为模板", "The file could not be read completely").into());
    }
    check(&wb)?;
    Ok(wb)
}

/// 正在编辑的工作簿和磁盘文件共用的限制。
pub(crate) fn check(wb: &Workbook) -> Result<(), String> {
    if wb.lacks_local_open_password() {
        return Err(pick(
            "原协作工作簿设有打开密码，不能直接存为未加密模板；请先另存为带密码的本地副本，或在原文件取消密码后再操作",
            "The shared workbook has an open password on the host and cannot be saved as an unencrypted template. Save a password-protected copy or remove the password on the host first",
        )
        .into());
    }
    if wb.encryption.is_some() || wb.source_encryption.is_some() {
        return Err(pick(
            "工作簿设有打开密码，请先取消密码再存为模板",
            "The workbook has an open password. Remove it first",
        )
        .into());
    }
    if wb.document_signature_source.is_some() {
        return Err(pick(
            "工作簿带有整簿签名，请先另存为未签名副本",
            "The workbook is digitally signed. Save an unsigned copy first",
        )
        .into());
    }
    Ok(())
}

fn has_history(wb: &Workbook) -> bool {
    wb.audit.log.is_some() || wb.audit.stripped_marker.is_some() || wb.audit.parse_error.is_some()
}

/// 名称不重复，扩展名不同也算重名。
fn free_name(dir: &Path, wanted: &str) -> String {
    let taken: Vec<String> = files(dir).iter().map(|f| stem(f).to_owned()).collect();
    let free = |name: &str| !taken.iter().any(|t| same_name(t, name));
    if free(wanted) {
        return wanted.to_owned();
    }
    (2..).map(|n| format!("{wanted} ({n})")).find(|n| free(n)).unwrap_or_default()
}

fn save_error(e: anyhow::Error) -> String {
    format!("{}{e:#}", pick("无法写入模板：", "Could not write the template: "))
}

fn save_clean(wb: &Workbook, path: &Path) -> Result<(), String> {
    sheetcore::audit::save_clean_copy(path, wb).map_err(save_error)
}

/// 复制一个文件到模板库，返回最终名称。原文件不受影响。
pub(crate) fn add_file(dir: &Path, source: &Path) -> Result<String, String> {
    let ext = extension(source).ok_or_else(|| {
        pick("不支持这种文件，请选择 Excel 或 WPS 表格", "Unsupported file. Choose an Excel or WPS workbook").to_owned()
    })?;
    let source_stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let wanted = validate_workbook_tab_name(source_stem)?;
    let wb = read(source)?;
    ensure_dir(dir)?;
    // 没有修改记录和外部链接时逐字节复制。否则重写一份：去掉记录，并按新位置换算相对链接。
    let rewrite = has_history(&wb) || !wb.links.is_empty();
    // 模板格式和 WPS 格式只能读，重写时换成对应的工作簿格式。
    let ext = if rewrite && !matches!(ext.as_str(), "xlsx" | "xlsm" | "xls" | "xlsb") {
        extension_for(&wb).to_owned()
    } else {
        ext
    };
    let staged = Staged(staging_path(dir, &ext));
    let rewritten = if rewrite {
        save_clean(&wb, &staged.0)
    } else {
        std::fs::copy(source, &staged.0).map(|_| ()).map_err(|e| save_error(e.into()))
    };
    let preview = preview(&wb);
    crate::recalc_sched::drop_large_workbook_and_collect(wb);
    rewritten?;
    clear_readonly(&staged.0);
    let name = free_name(dir, &wanted);
    let file = format!("{name}.{ext}");
    rename_file_no_overwrite(&staged.0, &dir.join(&file), false)?;
    remember(dir, file, preview);
    Ok(name)
}

fn remember(dir: &Path, file: String, preview: Option<Preview>) {
    update_index(dir, |items| {
        items.insert(file, Meta { used_ms: sheetcore::revision::now_ms(), preview });
    });
}

/// 从只读介质复制来的文件会带着只读属性，之后就无法重命名和删除。
fn clear_readonly(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
}

/// 保留原内容所需的格式：旧版文件的宏和对象只能留在原格式里。
fn extension_for(wb: &Workbook) -> &'static str {
    if wb.biff8_source.is_some() || sheetcore::xlsx::has_biff8_only_vba(wb) {
        "xls"
    } else if wb.xlsb_source.is_some() {
        "xlsb"
    } else if wb.has_vba {
        "xlsm"
    } else {
        "xlsx"
    }
}

/// 把工作簿快照存成模板。`replace` 为假时遇到同名模板会报错，不会覆盖。
pub(crate) fn save_workbook(dir: &Path, wb: &Workbook, name: &str, replace: bool) -> Result<(), String> {
    let name = validate_workbook_tab_name(name)?;
    check(wb)?;
    if wb.load_incomplete && wb.biff8_source.is_none() && wb.xlsb_source.is_none() && wb.office_source.is_none() {
        return Err(pick("工作簿内容未能完整读取，不能存为模板", "The workbook was not read completely").into());
    }
    ensure_dir(dir)?;
    let existing: Vec<String> = files(dir).into_iter().filter(|f| same_name(stem(f), &name)).collect();
    if !replace && !existing.is_empty() {
        return Err(pick("已有同名模板", "A template with this name already exists").into());
    }
    let ext = extension_for(wb);
    let staged = Staged(staging_path(dir, ext));
    if crate::doc_io::save::biff8_unmodeled_loss_prompt(wb, &staged.0).is_some() {
        return Err(pick(
            "这份 .xls 含有暂不支持的对象，直接存会丢失。请先保存文件，再到模板库点「添加文件」",
            "This .xls has objects that would be lost. Save the file, then use Add File in Templates",
        )
        .into());
    }
    save_clean(wb, &staged.0)?;
    let file = format!("{name}.{ext}");
    let target = dir.join(&file);
    // 先让新文件就位，再清理同名的其他格式，任何一步失败都不会两头落空。
    if replace {
        std::fs::rename(&staged.0, &target).map_err(|e| save_error(e.into()))?;
    } else {
        rename_file_no_overwrite(&staged.0, &target, false)?;
    }
    for old in existing.iter().filter(|old| !same_name(old, &file)) {
        let _ = std::fs::remove_file(dir.join(old));
    }
    remember(dir, file, preview(wb));
    Ok(())
}

pub(crate) fn rename(dir: &Path, file: &str, name: &str) -> Result<(), String> {
    let name = validate_workbook_tab_name(name)?;
    if stem(file) == name {
        return Ok(());
    }
    if files(dir).iter().any(|f| f != file && same_name(stem(f), &name)) {
        return Err(pick("已有同名模板", "A template with this name already exists").into());
    }
    let ext = Path::new(file).extension().and_then(|e| e.to_str()).unwrap_or("xlsx");
    let renamed = format!("{name}.{ext}");
    let meta = read_index(dir).items.remove(file);
    rename_file_no_overwrite(&dir.join(file), &dir.join(&renamed), same_name(file, &renamed))?;
    update_index(dir, |items| {
        items.remove(file);
        items.insert(renamed, meta.unwrap_or_default());
    });
    Ok(())
}

pub(crate) fn delete(dir: &Path, file: &str) -> Result<(), String> {
    match std::fs::remove_file(dir.join(file)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}{e}", pick("无法删除模板：", "Could not delete the template: ")))
        }
        _ => {
            update_index(dir, |items| {
                items.remove(file);
            });
            Ok(())
        }
    }
}

/// 读出模板的独立副本：没有路径，保存时必须另选位置，所以不会写回模板。
pub(crate) fn load(dir: &Path, file: &str) -> Result<Box<Workbook>, String> {
    let path = dir.join(file);
    sheetcore::xlsx::detach_as_new_document(read(&path)?, &path, stem(file))
        .map(Box::new)
        .map_err(|e| format!("{}{e:#}", pick("无法从模板新建：", "Could not create from the template: ")))
}

/// 记下使用时间。手动放进文件夹的模板第一次使用时补上缩略图。
pub(crate) fn touch(dir: &Path, file: &str, preview: Option<Preview>) {
    update_index(dir, |items| {
        let meta = items.entry(file.to_owned()).or_default();
        meta.used_ms = sheetcore::revision::now_ms();
        meta.preview = preview;
    });
}

/// 第一张可见表的表头和前几行。
pub(crate) fn preview(wb: &Workbook) -> Option<Preview> {
    let visible = |i: &usize| !wb.sheets[*i].hidden && !wb.sheets[*i].very_hidden;
    let si = (0..wb.sheets.len()).filter(visible).find(|&i| wb.sheets[i].used_bounds().is_some())?;
    let layout = sheetcore::sheet_split::detect_layout(&wb.sheets[si], (0, 0))?;
    let top = layout.header.unwrap_or(layout.rows.0);
    let cell = |r: u32, c: u32| {
        let mut cell = preview_cell(wb, si, r, c);
        if cell.text.chars().count() > 24 {
            cell.text = cell.text.chars().take(24).collect();
        }
        cell
    };
    let shown = |c: &u32| (top..top + PREVIEW_ROWS).any(|r| !preview_cell(wb, si, r, *c).text.is_empty());
    let end = layout.cols.1.min(layout.cols.0.saturating_add(63));
    let cols: Vec<u32> = (layout.cols.0..=end).filter(shown).take(PREVIEW_COLS).collect();
    if cols.is_empty() {
        return None;
    }
    let cells = (top..top + PREVIEW_ROWS).map(|r| cols.iter().map(|&c| cell(r, c)).collect()).collect();
    Some(Preview { cells, total_row: Vec::new() })
}
