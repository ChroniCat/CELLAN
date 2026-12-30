//! 「我的模板」的磁盘读写。全部函数都在后台线程调用。
//!
//! 模板就是 `%LOCALAPPDATA%\CELLAN\templates` 里的普通表格文件，文件夹是唯一依据。
//! `index.json` 只缓存使用时间和缩略图，丢失或损坏时模板仍然可用。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use sheetcore::model::Workbook;
use sheetcore::xlsx::SaveTarget;

use crate::doc_io::tabs::{rename_file_no_overwrite, validate_workbook_tab_name};
use crate::i18n::pick;
use crate::templates::{Preview, preview_cell};

pub(crate) mod presets;

pub(crate) const EXTENSIONS: &[&str] = &["xlsx", "xlsm", "xltx", "xltm", "xls", "xlsb", "et", "ett"];
const INDEX: &str = "index.json";
const STAGING: &str = ".staging-";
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
    pub(super) version: Option<TemplateVersion>,
}

/// 只持有后台列目录时的文件身份。列表重新载入即使同名也重新展示替换提示。
#[derive(Clone, Debug)]
pub(crate) struct TemplateVersion(Arc<SaveTarget>);

impl PartialEq for TemplateVersion {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TemplateVersion {}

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
    use std::io::Write;
    let Ok(bytes) = serde_json::to_vec(index) else { return };
    let Ok(mut staged) = Staged::write_new(staging_path(dir, "json"), |f| f.write_all(&bytes)) else {
        return;
    };
    if std::fs::rename(&staged.0, dir.join(INDEX)).is_ok() {
        staged.published();
    }
}

fn staging_path(dir: &Path, ext: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(
        "{STAGING}~$CELLAN-{}-{}-{}.{ext}",
        std::process::id(),
        sheetcore::revision::now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// 只在独占创建成功后才负责清理这个路径。文件已落位后释放所有权。
struct Staged(PathBuf);

impl Staged {
    fn write_new(
        path: PathBuf,
        write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        let mut file = std::fs::File::create_new(&path)?;
        let owned = Self(path);
        let result = write(&mut file);
        drop(file);
        result?;
        Ok(owned)
    }

    fn published(&mut self) {
        self.0.clear();
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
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

// Excel 占位、本模块新暂存及核心写出时的同目录临时文件不进入模板库。
// 兼容旧版的普通点号、波浪号和 .staging- 名称，仍可打开并改名。
fn temporary_stem(name: &str) -> bool {
    name.starts_with("~$") || name.starts_with(".~") || name.starts_with(".staging-~$CELLAN-")
        || [".cellan-copy-", ".cellan-export-"].into_iter().any(|prefix| {
        name.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            && name.len() == prefix.len() + 6
            && name.as_bytes()[prefix.len()..].iter().all(u8::is_ascii_alphanumeric)
    })
}

pub(super) fn validate_template_name(raw: &str) -> Result<String, &'static str> {
    let name = validate_workbook_tab_name(raw)?;
    if temporary_stem(&name) || name.get(..STAGING.len()).is_some_and(|s| s.eq_ignore_ascii_case(STAGING)) {
        return Err(pick(
            "模板名称不能使用 .staging-、~$、.~ 或内部暂存文件名，请换一个名称",
            "Choose a template name without .staging-, ~$, .~ or an internal temporary file name",
        ));
    }
    Ok(name)
}

/// 只读枚举。名称和上次写入时间都不能证明文件属于本次操作。
fn files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if !temporary_stem(stem(&name)) && extension(Path::new(&name)).is_some() {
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
            let version = SaveTarget::capture_deferred(&dir.join(&file))
                .ok().filter(SaveTarget::exists_at_selection).map(|t| TemplateVersion(Arc::new(t)));
            Item { name: stem(&file).to_owned(), file, used_ms: meta.used_ms, preview: meta.preview.map(Arc::new), version }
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

fn save_clean(wb: &Workbook, path: PathBuf) -> Result<Staged, String> {
    let target = SaveTarget::new_file(&path).map_err(save_error)?;
    sheetcore::audit::save_clean_copy_to(&target, wb).map_err(save_error)?;
    Ok(Staged(path))
}

/// 复制一个文件到模板库，返回最终名称。原文件不受影响。
pub(crate) fn add_file(dir: &Path, source: &Path) -> Result<String, String> {
    add_file_with(dir, source, || {})
}

/// `after_read` 只供测试模拟读取和复制之间的换版。
fn add_file_with(dir: &Path, source: &Path, after_read: impl FnOnce()) -> Result<String, String> {
    let ext = extension(source).ok_or_else(|| {
        pick("不支持这种文件，请选择 Excel 或 WPS 表格", "Unsupported file. Choose an Excel or WPS workbook").to_owned()
    })?;
    let source_stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let wanted = validate_template_name(source_stem)?;
    // 预览、是否重写、写出的模板都要来自同一版。读取前后和复制的内容必须一致。
    let digest = |path: &Path| {
        sheetcore::xlsx::SaveTarget::capture(path).ok().and_then(|t| t.expected_digest())
    };
    let before = digest(source);
    let wb = read(source)?;
    after_read();
    let changed = || {
        pick("文件在添加期间发生变化，请重新添加", "The file changed while it was being added. Add it again").to_owned()
    };
    ensure_dir(dir)?;
    // 没有修改记录和外部链接时逐字节复制。否则重写一份：去掉记录，并按新位置换算相对链接。
    let rewrite = has_history(&wb) || !wb.links.is_empty();
    // 模板格式和 WPS 格式只能读，重写时换成对应的工作簿格式。
    let ext = if rewrite && !matches!(ext.as_str(), "xlsx" | "xlsm" | "xls" | "xlsb") {
        extension_for(&wb).to_owned()
    } else {
        ext
    };
    let path = staging_path(dir, &ext);
    let result = if rewrite {
        save_clean(&wb, path)
    } else {
        Staged::write_new(path, |file| {
            // 仅复制内容，不继承旧时间或只读属性。
            let mut input = std::fs::File::open(source)?;
            std::io::copy(&mut input, file)?;
            Ok(())
        }).map_err(|e| save_error(e.into())).and_then(|staged| {
            if before.is_some() && digest(&staged.0) == before { Ok(staged) } else { Err(changed()) }
        })
    };
    let preview = preview(&wb);
    crate::recalc_sched::drop_large_workbook_and_collect(wb);
    let mut staged = result?;
    let name = free_name(dir, &wanted);
    let file = format!("{name}.{ext}");
    rename_file_no_overwrite(&staged.0, &dir.join(&file), false)?;
    staged.published();
    remember(dir, file, preview);
    Ok(name)
}

fn remember(dir: &Path, file: String, preview: Option<Preview>) {
    update_index(dir, |items| {
        items.insert(file, Meta { used_ms: sheetcore::revision::now_ms(), preview });
    });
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

#[derive(Debug)]
pub(crate) enum TemplateSave {
    Complete,
    Partial { written: String, unremoved: Vec<String> },
}

/// 与验证工具一样，只检查现有文件，不截断、不预删。Windows 上有些读者
/// 允许核对内容，却不共享删除。拒绝已有写入者，读取和版本核对仍交给 SaveTarget。
fn check_replaceable(path: &Path) -> Result<(), String> {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    if std::fs::metadata(path).map_err(|e| save_error(e.into()))?.permissions().readonly() {
        return Err(format!("{file}{}", pick(" 是只读文件，无法替换", " is read-only and cannot be replaced")));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        std::fs::File::options().access_mode(DELETE).share_mode(1 | 4).open(path)
            .map_err(|e| format!("{file}{}{e}", pick(" 被占用或无法替换：", " cannot be replaced: ")))?;
    }
    Ok(())
}

/// 空的授权列表只允许新建。替换时，所有同名文件（包括其他格式）都必须是已展示的版本。
pub(crate) fn save_workbook(
    dir: &Path, wb: &Workbook, name: &str, replace: &[TemplateVersion],
) -> Result<TemplateSave, String> {
    let name = validate_template_name(name)?;
    check(wb)?;
    if wb.load_incomplete && wb.biff8_source.is_none() && wb.xlsb_source.is_none() && wb.office_source.is_none() {
        return Err(pick("工作簿内容未能完整读取，不能存为模板", "The workbook was not read completely").into());
    }
    ensure_dir(dir)?;
    let ext = extension_for(wb);
    let path = staging_path(dir, ext);
    if crate::doc_io::save::biff8_unmodeled_loss_prompt(wb, &path).is_some() {
        return Err(pick(
            "这份 .xls 含有暂不支持的对象，直接存会丢失。请先保存文件，再到模板库点「添加文件」",
            "This .xls has objects that would be lost. Save the file, then use Add File in Templates",
        )
        .into());
    }
    let mut staged = save_clean(wb, path)?;
    // 写暂存文件可能耗时。先核对刚才展示的完整集合，再发布第一件。
    let existing: Vec<String> = files(dir).into_iter().filter(|f| same_name(stem(f), &name)).collect();
    if replace.is_empty() && !existing.is_empty() {
        return Err(pick("已有同名模板", "A template with this name already exists").into());
    }
    if replace.len() != existing.len()
        || !existing.iter().all(|f| replace.iter().any(|v| v.0.path() == dir.join(f)))
    {
        return Err(pick("同名模板已变更，请重新确认", "The templates changed. Confirm again.").into());
    }
    let wanted = format!("{name}.{ext}");
    let file = existing.iter().find(|f| same_name(f, &wanted)).cloned().unwrap_or(wanted);
    let target = dir.join(&file);
    // 保留原先的先就位、再清理其他格式的顺序。没有确认过的路径只能新建。
    let mut obsolete = Vec::new();
    for old in replace.iter().filter(|v| v.0.path() != target) {
        let verified = (*old.0).clone().resolve().map_err(save_error)?;
        obsolete.push((old.0.as_ref(), verified.expected_digest()));
    }
    for old in replace {
        check_replaceable(old.0.path())?;
    }
    if let Some(old) = replace.iter().find(|v| v.0.path() == target) {
        old.0.write_export(|tmp| {
            std::fs::rename(&staged.0, tmp)?;
            staged.published();
            Ok(())
        }).map_err(save_error)?;
    } else {
        rename_file_no_overwrite(&staged.0, &target, false)?;
        staged.published();
    }
    // 到此新模板已就位。其余文件若再次变化或被占用，不能把它说成未保存或全部成功。
    #[cfg(all(test, windows))]
    let _hold = super::tests::AFTER_PUBLISH.take().map(|hold| hold(dir));
    let mut unremoved = Vec::new();
    for (old, digest) in obsolete {
        if !old.clone().resolve().is_ok_and(|now| now.expected_digest() == digest)
            || std::fs::remove_file(old.path()).is_err()
        {
            unremoved.push(old.path().file_name().unwrap_or_default().to_string_lossy().into_owned());
        }
    }
    let saved = if unremoved.is_empty() {
        TemplateSave::Complete
    } else {
        TemplateSave::Partial { written: file.clone(), unremoved }
    };
    remember(dir, file, preview(wb));
    Ok(saved)
}

pub(crate) fn rename(dir: &Path, file: &str, name: &str) -> Result<(), String> {
    let name = validate_template_name(name)?;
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

#[cfg(test)]
mod staging_tests {
    use super::{Staged, Workbook, add_file, add_file_with, list, load, read, save_clean, staging_path, stem};
    use crate::test_env::TestEnv;

    fn amounts(values: [f64; 2]) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(sheetcore::Sheet::new("Second"));
        for (sheet, value) in values.into_iter().enumerate() {
            wb.sheets[sheet].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(value), formula: None });
        }
        wb
    }

    fn values(wb: &Workbook) -> [sheetcore::Value; 2] {
        [wb.sheets[0].value(0, 0), wb.sheets[1].value(0, 0)]
    }

    #[test]
    fn m314x_adding_a_file_uses_one_version_for_the_preview_and_the_template() {
        let env = TestEnv::new("m314x-template-source");
        let (dir, source, next) = (env.path("lib"), env.path("book.xlsx"), env.path("next.xlsx"));
        sheetcore::xlsx::save_atomic(&source, &amounts([11.0, 12.0])).unwrap();
        sheetcore::xlsx::save_atomic(&next, &amounts([22.0, 23.0])).unwrap();
        let error = add_file_with(&dir, &source, || std::fs::rename(&next, &source).unwrap()).unwrap_err();
        assert!(error.contains("发生变化"), "{error}");
        assert!(list(&dir).is_empty());
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "the stage must be removed");
        // Added again, the new version is used throughout.
        add_file(&dir, &source).unwrap();
        assert_eq!(values(&read(&dir.join("book.xlsx")).unwrap()), [22.0, 23.0].map(sheetcore::Value::Number));
    }

    #[test]
    fn m314x_a_template_replaced_while_it_opens_never_mixes_two_versions() {
        let env = TestEnv::new("m314x-template-open");
        let (dir, file) = (env.path("lib"), "book.xlsx");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file);
        // edited: how many of the two sheets are changed before the new book is saved.
        for edited in 0..=2usize {
            sheetcore::xlsx::save_atomic(&path, &amounts([123.0, 133.0])).unwrap();
            let opened = read(&path).unwrap();
            let next = env.path("next.xlsx");
            sheetcore::xlsx::save_atomic(&next, &amounts([456.0, 466.0])).unwrap();
            std::fs::rename(&next, &path).unwrap();
            assert!(sheetcore::xlsx::detach_as_new_document(opened, &path, stem(file)).is_err());
            let mut fresh = *load(&dir, file).unwrap();
            let mut expected = [456.0, 466.0];
            for sheet in 0..edited {
                expected[sheet] = 550.0;
                fresh.sheets[sheet].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(550.0), formula: None });
            }
            let out = env.path(&format!("new-{edited}.xlsx"));
            sheetcore::xlsx::save_atomic(&out, &fresh).unwrap();
            assert_eq!(values(&sheetcore::xlsx::load(&out).unwrap()), expected.map(sheetcore::Value::Number));
        }
    }

    #[test]
    fn only_an_exclusive_stage_is_owned_on_error_and_after_handoff() {
        let env = TestEnv::new("template-staging-ownership");
        let path = staging_path(env.root(), "xlsx");
        std::fs::write(&path, b"original").unwrap();
        assert!(Staged::write_new(path.clone(), |_| panic!("must not write to existing file")).is_err());
        assert!(save_clean(&Workbook::new_blank(), path.clone()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");

        let path = staging_path(env.root(), "xlsx");
        assert!(Staged::write_new(path.clone(), |_| Err(std::io::Error::other("write"))).is_err());
        assert!(!path.exists());
        let mut staged = Staged::write_new(path.clone(), |_| Ok(())).unwrap();
        std::fs::rename(&staged.0, env.path("published.xlsx")).unwrap();
        staged.published();
        std::fs::write(&path, b"next owner").unwrap();
        drop(staged);
        assert_eq!(std::fs::read(&path).unwrap(), b"next owner");
    }
}

#[cfg(test)]
mod m5p2c_o_old_template;

pub(crate) fn is_xls(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("xls"))
}

fn xlsx_copy_allowed(wb: &Workbook) -> Result<(), String> {
    check(wb)?;
    if wb.has_vba || sheetcore::xlsx::has_biff8_only_vba(wb) || wb.has_biff8_unmodeled_objects() {
        return Err(pick(
            "XLSX 无法完整保留此文件中的宏或旧版对象。请打开原文件，检查后再另存为。",
            "This conversion cannot preserve macros or legacy objects. Open and review the file before saving a copy.",
        ).into());
    }
    if wb.file_sharing.as_ref().is_some_and(|s| s.requires_password()) || has_history(wb) {
        return Err(pick(
            "请先打开原文件，确认修改权限与修订记录后再另存为。",
            "Open this file and review its write permissions and history before saving a copy.",
        ).into());
    }
    Ok(())
}

/// 首页最近列表按 NFC 合并，磁盘却可以同时存在两种拼写。后台只枚举一次，
/// 不逐个打开文件，只记录当前名称及其带序号副本占用的编号。
fn recent_xlsx_name(dir: &Path, stem: &str) -> Result<String, String> {
    use crate::recent::normalize_path_for_compare;

    let plain = normalize_path_for_compare(Path::new(&format!("{stem}.xlsx")));
    let prefix = normalize_path_for_compare(Path::new(&format!("{stem} (")));
    let mut occupied = std::collections::HashSet::new();
    let mut reserve = |file: &Path| {
        if !file.extension().is_some_and(|e| e.eq_ignore_ascii_case("xlsx")) {
            return;
        }
        let key = normalize_path_for_compare(file);
        if key == plain {
            occupied.insert(1u32);
        } else if let Some(digits) = key.strip_prefix(&prefix).and_then(|s| s.strip_suffix(").xlsx"))
            && let Ok(n) = digits.parse::<u32>()
            && n >= 2 && n.to_string() == digits
        {
            occupied.insert(n);
        }
    };
    let failed = |e: std::io::Error| {
        format!("{} {e}", pick("无法核对副本名称。", "Could not check the copy name."))
    };
    let folder = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    for entry in std::fs::read_dir(folder).map_err(failed)? {
        reserve(Path::new(&entry.map_err(failed)?.file_name()));
    }
    // 父目录也可能只有组合拼写不同。核对最近记录时不访问其他目录。
    for row in crate::recent::load_entries() {
        if row.path.parent().is_some_and(|p| crate::recent::same(p, dir))
            && let Some(file) = row.path.file_name()
        {
            reserve(Path::new(file));
        }
    }
    for n in 1..=u32::MAX {
        if occupied.contains(&n) {
            continue;
        }
        let name = if n == 1 { stem.to_owned() } else { format!("{stem} ({n})") };
        // 保留文件系统对别名和刚出现的同名文件的检查。
        if !dir.join(format!("{name}.xlsx")).try_exists().map_err(failed)? {
            return Ok(name);
        }
    }
    Err(pick("没有可用的副本名称", "No available name for the copy").into())
}

/// 只使用磁盘上已保存的版本。模板还要核对用户选中时的身份，转换不改动原件。
pub(crate) fn convert_xls(path: &Path, version: Option<&TemplateVersion>) -> Result<PathBuf, String> {
    let changed = || pick("源文件已更改，请刷新后重试", "Source changed. Refresh and try again.").to_string();
    if !is_xls(path) || !path.is_file() {
        return Err(pick("找不到所选 XLS 文件", "The selected XLS file was not found").into());
    }
    let dir = path.parent().ok_or_else(changed)?;
    let original = match version {
        Some(v) if v.0.path() == path => (*v.0).clone().resolve().map_err(|_| changed())?,
        Some(_) => return Err(changed()),
        None => SaveTarget::capture(path).map_err(|_| changed())?,
    };
    let digest = original.expected_digest().ok_or_else(changed)?;
    if sheetcore::crypto::needs_password(path) {
        return Err(pick("请先打开带密码的文件，再选择另存为", "Open the password-protected file and use Save As").into());
    }
    let (wb, diag) = sheetcore::xlsx::load_diag(path).map_err(|e| e.to_string())?;
    xlsx_copy_allowed(&wb)?;
    if wb.load_incomplete || diag.has_fatal() {
        return Err(pick("文件未能完整读取，未生成副本", "The file could not be read completely. No copy created.").into());
    }
    if SaveTarget::capture(path).ok().and_then(|t| t.expected_digest()) != Some(digest) {
        return Err(changed());
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).ok_or_else(changed)?;
    let name = if version.is_some() {
        free_name(dir, &format!("{stem} (XLSX)"))
    } else {
        recent_xlsx_name(dir, stem)?
    };
    let file = format!("{name}.xlsx");
    let destination = dir.join(&file);
    // 最后一步由统一保存入口再核对目标，避免检查后出现的文件被覆盖。
    let target = SaveTarget::new_file(&destination).map_err(|e| e.to_string())?;
    let (_, written) = sheetcore::xlsx::save_snapshot_to_target(&target, wb)
        .map_err(|e| e.to_string())?;
    if version.is_some() {
        remember(dir, file, preview(&written));
    }
    Ok(destination)
}

#[cfg(test)]
mod m5p2c_o_convert;

#[cfg(test)]
mod m5p2c_o_convert_identity;
